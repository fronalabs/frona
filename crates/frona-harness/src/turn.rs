//! Configuration and execution of a single turn.

use std::{future::IntoFuture, marker::PhantomData, num::NonZeroUsize, pin::Pin};

use rig_core::completion::{
    message::{ToolResultContent, UserContent},
    request::ToolDefinition,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::inference::observation::Observations;
pub mod dispatch;
mod step;
pub(crate) use step::{StepError, model_step};
use step::{invoke_observed, streams_tokens};

use crate::{
    conversation::{
        ActionResolution, Conversation, ConversationError, PendingAction, PendingActionView,
        ResponseActions,
    },
    harness::{
        budget::{Budget, DefaultBudget},
        execution::{ExecutionControl, ExecutionStop},
        progress::{Progress, ProgressOwner, ProgressReceiver, RefinementStage},
        report::{ReportHandle, RunOutcome, RunRecorder},
    },
    inference::{Model, ModelError, ModelRequest},
    tools::{
        CallbackHook, ToolCallHook, ToolDecision, ToolDispatchError, ToolOutput,
        ToolRegistrationError, ToolRegistry,
    },
};

pub(crate) mod automatic;
mod builder;
mod manual;
mod refinement;
pub(crate) mod submission;
pub use automatic::Incomplete;
pub use builder::{Structured, Text, TurnBuilder};
pub use manual::{ManualError, ManualTurn, ModelCall, ToolSelection};
pub use refinement::Decision;
pub use submission::{Submission, SubmissionError, submission_tool};

struct ResponseLimit {
    maximum: usize,
    remaining: usize,
}

type StartHook<'a> = Box<dyn FnMut(CancellationToken) -> Box<dyn Send + 'a> + Send + 'a>;

pub(super) struct TurnCore<'a> {
    start_hooks: Vec<StartHook<'a>>,
    run_guards: Vec<Box<dyn Send + 'a>>,
    model: Model<'a>,
    conversation: Conversation,
    recorder: RunRecorder,
    progress: ProgressOwner,
    tools: ToolRegistry<'a>,
    budget: Box<dyn Budget + 'a>,
    cancellation: CancellationToken,
    instructions: String,
    submission: Option<ToolDefinition>,
    setup_error: Option<ManualError>,
    tool_hooks: Vec<Box<dyn ToolCallHook + 'a>>,
    max_concurrent_tool_calls: NonZeroUsize,
    compaction: crate::conversation::CompactionConfig,
    compaction_configured: bool,
    observer: Option<Box<dyn crate::inference::observation::InferenceObserver + 'a>>,
    exploration_turns: Option<usize>,
    submission_attempts: Option<ResponseLimit>,
    model_responses: Option<ResponseLimit>,
    resume_pending: bool,
    resume_response: bool,
}

fn hook_refs<'a>(hooks: &'a mut [Box<dyn ToolCallHook + '_>]) -> Vec<&'a mut dyn ToolCallHook> {
    hooks
        .iter_mut()
        .map(|hook| &mut **hook as &mut dyn ToolCallHook)
        .collect()
}

impl TurnCore<'_> {
    fn start_scope(&mut self) {
        self.run_guards.extend(
            self.start_hooks
                .iter_mut()
                .map(|hook| hook(self.cancellation.clone())),
        );
    }

    fn close_scope(&mut self) {
        self.progress.close();
        self.run_guards.clear();
    }

    async fn result<T, E: Into<ManualError>>(
        &mut self,
        result: Result<T, E>,
    ) -> Result<T, ManualError> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                let error = error.into();
                Err(
                    if matches!(error, ManualError::Stop(ExecutionStop::Storage(_))) {
                        self.fail(error).await
                    } else {
                        error
                    },
                )
            }
        }
    }

    async fn fail(&mut self, error: ManualError) -> ManualError {
        if self.resume_pending {
            // Preparation may still own a read-only JSONL source. Do not invent
            // an acknowledged in-memory Stopped record for that source.
            self.conversation.mark_stopped();
            self.recorder.incomplete(&error);
            self.close_scope();
            return error;
        }
        self.conversation
            .configure_history(&self.instructions, self.submission.as_ref());
        let error = match self
            .conversation
            .stop_with_reason(
                crate::harness::report::failure_kind(&error),
                error.to_string(),
            )
            .await
        {
            Err(ConversationError::Storage(failure)) => {
                ManualError::Stop(ExecutionStop::Storage(Box::new((*failure).clone())))
            }
            _ => error,
        };
        self.conversation.mark_stopped();
        self.recorder.incomplete(&error);
        self.close_scope();
        error
    }

    async fn check_completion(&mut self) -> Result<(), ManualError> {
        // A writer can observe/cause cancellation while committing.
        // Keep the completed durable evidence, but never return live success
        // after cancellation. Failed writes have already returned as storage stops.
        if self.cancellation.is_cancelled() {
            return Err(self
                .fail(
                    ExecutionStop::Cancelled("execution cancelled during completion".into()).into(),
                )
                .await);
        }
        Ok(())
    }

    async fn check_active(&mut self) -> Result<(), ManualError> {
        if self.resume_pending {
            return Err(ResumeError::PreparationRequired.into());
        }
        self.conversation
            .configure_history(&self.instructions, self.submission.as_ref());
        if let Some(failure) = self.conversation.history_failure() {
            return Err(ExecutionStop::Storage(Box::new(failure.clone())).into());
        }
        if let Some(error) = self.setup_error.take() {
            return Err(self.fail(error).await);
        }
        if self.cancellation.is_cancelled() {
            return Err(self
                .fail(ExecutionStop::Cancelled("execution cancelled".into()).into())
                .await);
        }
        if self.conversation.status() != crate::conversation::ConversationStatus::Active {
            return Err(ConversationError::Terminal.into());
        }
        let result = self.conversation.ensure_history().await;
        self.result(result).await
    }

    fn model_request(&self, selection: ToolSelection) -> ModelRequest {
        let mut tools: Vec<_> = match selection {
            ToolSelection::All => self.tools.definitions().cloned().collect(),
            ToolSelection::None => Vec::new(),
        };
        if let Some(submission) = &self.submission {
            tools.push(submission.clone());
        }
        ModelRequest {
            system: self.instructions.clone(),
            messages: Vec::new(),
            tools,
            schema: None,
            max_tokens: None,
            temperature: None,
        }
    }

    async fn call_model(
        &mut self,
        model: &Model<'_>,
        selection: ToolSelection,
    ) -> Result<ResponseActions, ManualError> {
        self.check_active().await?;
        self.conversation.require_ready()?;
        if let Some(limit) = &self.submission_attempts
            && limit.remaining == 0
        {
            return Err(self
                .fail(ManualError::SubmissionAttemptsExhausted {
                    maximum: limit.maximum,
                })
                .await);
        }
        if let Some(limit) = &self.model_responses
            && limit.remaining == 0
        {
            return Err(self
                .fail(ManualError::ModelResponsesExhausted {
                    maximum: limit.maximum,
                })
                .await);
        }
        let positions = self.conversation.model_view()?.original_positions();
        self.check_compatibility(model, &positions)?;
        let selection = if self.exploration_turns == Some(0) {
            ToolSelection::None
        } else {
            selection
        };
        let mut request = self.model_request(selection);
        let application_tools_offered =
            matches!(selection, ToolSelection::All) && !self.tools.is_empty();
        // Reject unsupported main requests before a summary can consume budget
        // or commit a different view. Invocation repeats the same preflight.
        let publisher = self.progress.publisher();
        model.validate_request(&request, streams_tokens(model, &publisher, true))?;
        let (messages, input, max_tokens) = self.prepare_model_view(model, &request.tools).await?;
        request.messages = messages;
        request.max_tokens = max_tokens;
        let execution = ExecutionControl::new(&*self.budget)
            .with_cancellation(&self.cancellation)
            .with_report(&self.recorder.0)
            .with_input(&input);
        let result = model_step(
            &mut self.conversation,
            model,
            request,
            execution,
            self.progress.publisher(),
            self.observer
                .as_deref()
                .map(Observations::new)
                .unwrap_or_default(),
        )
        .await;
        let actions = match result {
            Ok(actions) => actions,
            Err(StepError::Record(error)) => return self.result(Err(error)).await,
            Err(StepError::Model(error @ ModelError::Unsupported { .. })) => {
                return Err(error.into());
            }
            Err(StepError::Model(ModelError::Provider(error))) => {
                let error = match error.into_execution_stop() {
                    Ok(stop) => stop.into(),
                    Err(error) => ModelError::Provider(error).into(),
                };
                return Err(self.fail(error).await);
            }
            Err(StepError::Model(error)) => return Err(self.fail(error.into()).await),
        };
        if let Some(limit) = &mut self.model_responses {
            limit.remaining = limit.remaining.saturating_sub(1);
        }
        let has_tool = actions.actions.iter().any(|action| {
            self.conversation
                .action(action)
                .is_ok_and(|view| view.kind == crate::conversation::ActionKind::Tool)
        });
        let has_submission = actions.actions.iter().any(|action| {
            self.conversation
                .action(action)
                .is_ok_and(|view| view.kind == crate::conversation::ActionKind::Submission)
        });
        if (has_submission || !(application_tools_offered && has_tool))
            && let Some(limit) = &mut self.submission_attempts
        {
            limit.remaining = limit.remaining.saturating_sub(1);
        }
        if application_tools_offered
            && has_tool
            && let Some(turns) = &mut self.exploration_turns
        {
            *turns = turns.saturating_sub(1);
        }
        Ok(actions)
    }

    fn observations(&self) -> Observations<'_> {
        self.observer
            .as_deref()
            .map(Observations::new)
            .unwrap_or_default()
    }

    fn execution<'s>(
        &'s self,
        input: &'s crate::harness::report::RequestInput,
    ) -> ExecutionControl<'s> {
        ExecutionControl::new(&*self.budget)
            .with_cancellation(&self.cancellation)
            .with_report(&self.recorder.0)
            .with_input(input)
    }

    async fn execute_tools(
        &mut self,
        actions: &[PendingAction],
    ) -> Result<Vec<ActionResolution>, ManualError> {
        self.check_active().await?;
        let execution = ExecutionControl::new(&*self.budget)
            .with_cancellation(&self.cancellation)
            .with_report(&self.recorder.0);
        match dispatch::execute_tools_with_hooks(
            &mut self.conversation,
            actions,
            &mut self.tools,
            execution,
            self.max_concurrent_tool_calls,
            &mut hook_refs(&mut self.tool_hooks),
        )
        .await
        {
            Err(ToolDispatchError::Stop(stop)) => Err(self.fail(stop.into()).await),
            Err(error @ ToolDispatchError::ToolHook(_)) => Err(self.fail(error.into()).await),
            result => self.result(result).await,
        }
    }

    async fn execute(&mut self, action: PendingAction) -> Result<ActionResolution, ManualError> {
        self.check_active().await?;
        // Admission belongs to dispatch, after asynchronous policy has finished.
        let execution = ExecutionControl::new(&*self.budget)
            .with_cancellation(&self.cancellation)
            .with_report(&self.recorder.0);
        match dispatch::execute_tool_with_hooks(
            &mut self.conversation,
            &action,
            &mut self.tools,
            execution,
            &mut hook_refs(&mut self.tool_hooks),
        )
        .await
        {
            Err(ToolDispatchError::Stop(stop)) => Err(self.fail(stop.into()).await),
            Err(error @ ToolDispatchError::ToolHook(_)) => Err(self.fail(error.into()).await),
            result => self.result(result).await,
        }
    }

    fn check_compatibility(
        &self,
        model: &Model<'_>,
        positions: &[usize],
    ) -> Result<(), ManualError> {
        let target = model.config().as_str();
        let incompatible = |reason| ManualError::Incompatible {
            model: target.clone(),
            reason,
        };
        let has_tool_history = self
            .conversation
            .responses()
            .iter()
            .any(|r| positions.contains(&r.message_position()) && !r.actions().is_empty());
        if has_tool_history && !model.capabilities().tools {
            return Err(incompatible("destination does not support tool exchanges"));
        }
        for record in self
            .conversation
            .responses()
            .iter()
            .filter(|r| positions.contains(&r.message_position()))
        {
            if record.origin() == Some(target.as_str()) {
                continue;
            }
            if !record
                .output()
                .content
                .iter()
                .all(crate::inference::model::portable_assistant_content)
            {
                return Err(incompatible(
                    "cross-model replay of signed, opaque, dual-ID or multimodal content is unsupported",
                ));
            }
            for action in record.actions() {
                if action.resolution().is_some_and(|resolution| {
                    resolution
                        .output()
                        .content
                        .iter()
                        .any(|content| matches!(content, ToolResultContent::Image(_)))
                }) {
                    return Err(incompatible(
                        "cross-model replay of image tool results is unsupported",
                    ));
                }
            }
        }
        Ok(())
    }
}

mod compaction;

mod resume;
pub use resume::ResumeError;

#[cfg(test)]
mod tests;
