//! Runtime tool execution and host outcomes. Persistence belongs exclusively to
//! the conversation's attached MessageHistoryWriter.
use super::{
    InferenceContext, ToolOutput,
    registry::AgentToolRegistry,
    sdk_adapter::{ToolEffects, content_result, legacy_error, project_arguments},
};
use crate::{
    chat::service::history::MessageHistoryBinding,
    core::{error::AppError, metrics},
    inference::tool_call::{TaskEvent, ToolCallResponse},
    storage::Attachment,
};
use async_trait::async_trait;
use frona_harness::turn::dispatch;
use frona_harness::{
    conversation::{ActionKind, ActionResolution, Conversation, ConversationError, PendingAction},
    harness::{
        execution::{ExecutionControl, ExecutionStop},
        report::ActionPosition,
    },
    inference::submission::call_arguments,
    tools::{self, Tool, ToolContext, ToolDispatchError, ToolError, ToolResult},
    turn::SubmissionError,
};
use rig_core::completion::request::ToolDefinition;
use serde_json::Value;

#[derive(Debug)]
pub struct RuntimeToolOutcome {
    pub pending: Option<ToolCallResponse>,
    pub task_event: Option<TaskEvent>,
    pub system_prompt: Option<String>,
    pub resolution: ActionResolution,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct RuntimeToolBatchError {
    #[source]
    pub error: ToolDispatchError,
    pub attachments: Vec<Attachment>,
}
impl From<ToolDispatchError> for RuntimeToolBatchError {
    fn from(error: ToolDispatchError) -> Self {
        Self {
            error,
            attachments: vec![],
        }
    }
}
impl From<ConversationError> for RuntimeToolBatchError {
    fn from(error: ConversationError) -> Self {
        ToolDispatchError::from(error).into()
    }
}

pub(crate) struct ManagedDispatch {
    pub manager: std::sync::Arc<tools::ToolExecutions>,
    pub control: tools::ManagedToolControl,
    pub batch_grace: std::time::Duration,
    pub steer: tokio_util::sync::CancellationToken,
}

pub struct RuntimeToolDispatcher<'a> {
    managed: Option<&'a ManagedDispatch>,
    history: MessageHistoryBinding,
    registry: &'a AgentToolRegistry,
    context: &'a InferenceContext,
}
impl<'a> RuntimeToolDispatcher<'a> {
    pub async fn new(
        history: MessageHistoryBinding,
        registry: &'a AgentToolRegistry,
        context: &'a InferenceContext,
    ) -> Result<Self, AppError> {
        let message = history.message().await?;
        if message.agent_id.as_deref() != Some(&context.agent.id)
            || history.user_id != context.user.id
            || context.chat.as_ref().map(|c| c.id.as_str()) != Some(message.chat_id.as_str())
        {
            return Err(AppError::Forbidden(
                "Tool dispatch requires the owning context".into(),
            ));
        }
        history.ensure_executing().await?;
        Ok(Self {
            managed: None,
            history,
            registry,
            context,
        })
    }
    pub(crate) fn with_managed(mut self, managed: &'a ManagedDispatch) -> Self {
        self.managed = Some(managed);
        self
    }

    async fn outcome_at(
        &self,
        position: ActionPosition,
        resolution: ActionResolution,
    ) -> Result<RuntimeToolOutcome, ToolDispatchError> {
        let effects = ToolEffects::read(resolution.output())
            .map_err(|e| ExecutionStop::Storage(Box::new(e)))?;
        let pending = if effects.as_ref().is_some_and(ToolEffects::pending) {
            let record = self
                .history
                .tool_record(position)
                .await
                .map_err(|e| ExecutionStop::Storage(Box::new(e)))?;
            let external = effects
                .as_ref()
                .is_some_and(|effects| effects.pending_external);
            let name = if external {
                Some(
                    self.history
                        .service
                        .callback_name(&record)
                        .await
                        .map_err(|e| ExecutionStop::Storage(Box::new(e)))?,
                )
            } else {
                None
            };
            let mut pending: ToolCallResponse = record.into();
            if let Some(name) = name {
                pending.name = name;
            }
            Some(pending)
        } else {
            None
        };
        let (attachments, task_event, system_prompt) = effects
            .map(|effects| {
                (
                    effects.attachments,
                    effects.task_event,
                    effects.system_prompt,
                )
            })
            .unwrap_or_default();
        Ok(RuntimeToolOutcome {
            pending,
            task_event,
            system_prompt,
            attachments,
            resolution,
        })
    }
    pub async fn execute(
        &mut self,
        conversation: &mut Conversation,
        action: &PendingAction,
        execution: ExecutionControl<'_>,
    ) -> Result<RuntimeToolOutcome, ToolDispatchError> {
        let mut result = self
            .execute_batch(
                conversation,
                std::slice::from_ref(action),
                execution,
                std::num::NonZeroUsize::new(1).unwrap(),
            )
            .await
            .map_err(|e| e.error)?;
        Ok(result.remove(0))
    }
    pub async fn execute_batch(
        &mut self,
        conversation: &mut Conversation,
        actions: &[PendingAction],
        execution: ExecutionControl<'_>,
        maximum: std::num::NonZeroUsize,
    ) -> Result<Vec<RuntimeToolOutcome>, RuntimeToolBatchError> {
        let mut positions = Vec::new();
        let registry = std::sync::Arc::new(self.registry.clone());
        let context = std::sync::Arc::new(self.context.clone());
        let mut calls = Vec::new();
        let mut polls = Vec::new();
        let mut observed_polls = futures::stream::FuturesUnordered::new();
        let wait = self
            .managed
            .map(|managed| tools::ToolBatchWait::new(actions.len(), managed.batch_grace));
        for action in actions {
            let proposal = conversation.action_proposal(action)?;
            positions.push(conversation.action_position(action)?);
            let name = &proposal.call.function.name;
            let offered = proposal.offered_tools.iter().any(|d| &d.name == name);
            if offered
                && name.as_str() == "wait"
                && let (Some(managed), Some(wait)) = (self.managed, &wait)
            {
                conversation.tool_proposal(action)?;
                // A poll may already be ready while new invocations are being admitted.
                if actions.len() > 1 {
                    let args = call_arguments(&proposal.call.function);
                    let id = super::str_arg(&args, "id").unwrap_or("").to_owned();
                    let state = &self.history.service.executions;
                    let user = &self.context.user.id;
                    let chat = &self.context.chat.as_ref().expect("validated chat").id;
                    observed_polls.push(async move { state.wait(user, chat, &id).await });
                }
                polls.push((
                    action,
                    Box::new(super::chat_executions::WaitTool {
                        definition: super::chat_executions::wait_definition(),
                        state: &self.history.service.executions,
                        service: &self.history.service,
                        poll_id: self
                            .history
                            .call_id(conversation.action_position(action)?)
                            .map_err(|e| ExecutionStop::Storage(Box::new(e)))
                            .map_err(ToolDispatchError::from)?,
                        claim: None,
                        user_id: &self.context.user.id,
                        chat_id: &self.context.chat.as_ref().expect("validated chat").id,
                        steer: &managed.steer,
                        batch: wait.clone(),
                    }) as Box<dyn Tool>,
                ));
                continue;
            }
            let definition = self
                .registry
                .definitions()
                .iter()
                .find(|d| d.id == name.as_str());
            let Some(definition) = definition.filter(|_| offered).cloned() else {
                let feedback = if offered {
                    format!("Tool '{name}' is not registered.")
                } else {
                    format!("Tool '{name}' was not offered for this request.")
                };
                self.reject(conversation, action, execution, feedback)
                    .await?;
                if let Some(wait) = &wait {
                    wait.completed();
                }
                continue;
            };
            conversation.tool_proposal(action)?;
            calls.push((
                action,
                Box::new(RuntimeInvocation {
                    definition: ToolDefinition {
                        name: definition
                            .id
                            .try_into()
                            .map_err(|_| ToolDispatchError::ToolHook("empty tool name".into()))?,
                        description: definition.description,
                        parameters: definition.parameters,
                        annotations: Default::default(),
                    },
                    history: self.history.clone(),
                    registry: registry.clone(),
                    context: context.clone(),
                    managed: self.managed.is_some(),
                }) as Box<dyn Tool>,
            ));
        }
        let dispatch = async {
            let resolutions = if let (Some(batch), Some(wait)) = (self.managed, &wait) {
                let managed_calls = calls
                    .into_iter()
                    .map(|(action, tool)| {
                        let position = conversation.action_position(action)?;
                        Ok(tools::ManagedToolCall {
                            action,
                            id: self.history.call_id(position).map_err(|e| {
                                ToolDispatchError::Stop(ExecutionStop::Storage(Box::new(e)))
                            })?,
                            tool,
                        })
                    })
                    .collect::<Result<Vec<_>, ToolDispatchError>>()?;
                batch
                    .manager
                    .execute_managed_tools_in_batch(
                        conversation,
                        managed_calls,
                        batch.control.clone(),
                        wait,
                        &batch.steer,
                    )
                    .await
            } else {
                dispatch::execute_tool_instances(conversation, &mut calls, execution, maximum).await
            };
            match resolutions {
                Ok(_) if !polls.is_empty() => {
                    dispatch::execute_tool_instances(conversation, &mut polls, execution, maximum)
                        .await
                }
                result => result,
            }
        };
        let resolutions = if let Some(wait) = &wait
            && !observed_polls.is_empty()
        {
            use futures::StreamExt;
            tokio::pin!(dispatch);
            tokio::select! {
                biased;
                result = &mut dispatch => result,
                _ = observed_polls.next() => {
                    wait.completed();
                    dispatch.await
                }
            }
        } else {
            dispatch.await
        };
        resolutions.map_err(|error| RuntimeToolBatchError {
            error,
            attachments: positions
                .iter()
                .flat_map(|p| {
                    conversation.responses()[p.response].actions()[p.action]
                        .resolution()
                        .and_then(|r| ToolEffects::read(r.output()).ok().flatten())
                        .map_or_else(Vec::new, |e| e.attachments)
                })
                .collect(),
        })?;
        let mut results = Vec::new();
        for position in positions {
            let resolution = conversation.responses()[position.response].actions()[position.action]
                .resolution()
                .expect("batch resolved")
                .clone();
            results.push(self.outcome_at(position, resolution).await?);
        }
        Ok(results)
    }
    pub async fn reject(
        &self,
        conversation: &mut Conversation,
        action: &PendingAction,
        execution: ExecutionControl<'_>,
        feedback: String,
    ) -> Result<RuntimeToolOutcome, ToolDispatchError> {
        conversation.action_proposal(action)?;
        let position = conversation.action_position(action)?;
        if let Err(e) = execution.check_cancellation() {
            return Err(conversation
                .stop_execution(e.into_execution_stop().expect("cancellation"))
                .await);
        }
        let resolution = if conversation.action(action)?.kind == ActionKind::Submission {
            conversation
                .revise_submission(action, feedback.clone())
                .await
                .map_err(|e| match e {
                    SubmissionError::Conversation(e) => ToolDispatchError::from(e),
                    e => ToolDispatchError::ToolHook(e.to_string()),
                })?;
            ActionResolution::Rejected(tools::ToolOutput::text(feedback))
        } else {
            conversation
                .reject_tool(action, tools::ToolOutput::text(feedback))
                .await?
        };
        if let Err(e) = execution.check_cancellation() {
            return Err(conversation
                .stop_execution(e.into_execution_stop().expect("cancellation"))
                .await);
        }
        self.outcome_at(position, resolution).await
    }
}
struct RuntimeInvocation {
    managed: bool,
    definition: ToolDefinition,
    history: MessageHistoryBinding,
    registry: std::sync::Arc<AgentToolRegistry>,
    context: std::sync::Arc<InferenceContext>,
}
#[async_trait]
impl Tool for RuntimeInvocation {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn call(
        &mut self,
        arguments: Value,
        control: &ToolContext<'_>,
    ) -> ToolResult<tools::ToolOutcome> {
        if !self.managed {
            self.history
                .ensure_executing()
                .await
                .map_err(legacy_error)?;
        }
        let result = call_runtime_tool(
            &self.registry,
            &self.context,
            &self.definition.name,
            arguments,
            control,
        )
        .await;
        if self.managed {
            let output = match &result {
                Ok(output) | Err(ToolError::Feedback(output)) => Some(output),
                _ => None,
            };
            if let Some(output) = output
                && let Some(effects) =
                    ToolEffects::read(output).map_err(|e| ExecutionStop::Storage(Box::new(e)))?
            {
                self.history
                    .attach(&effects.attachments)
                    .await
                    .map_err(|e| ExecutionStop::Storage(Box::new(e)))?;
            }
        }
        result.map(tools::ToolOutcome::Finished)
    }
}
pub async fn invoke_runtime_tool(
    history: &MessageHistoryBinding,
    registry: &AgentToolRegistry,
    ctx: &InferenceContext,
    name: &str,
    arguments: Value,
    control: &ToolContext<'_>,
) -> ToolResult {
    history.ensure_executing().await.map_err(legacy_error)?;
    call_runtime_tool(registry, ctx, name, arguments, control).await
}

pub(crate) async fn call_runtime_tool(
    registry: &AgentToolRegistry,
    ctx: &InferenceContext,
    name: &str,
    arguments: Value,
    control: &ToolContext<'_>,
) -> ToolResult {
    let started = std::time::Instant::now();
    let output = match registry
        .execute_controlled(name, project_arguments(name, arguments).0, ctx, control)
        .await
    {
        Ok(output) => output,
        Err(e) => match legacy_error(e) {
            ToolError::Stop(s) => return Err(s.into()),
            ToolError::Failed(e) => ToolOutput::error(format!("Error: {e}")),
            ToolError::Feedback(_) => unreachable!(),
        },
    };
    let duration = started.elapsed();
    metrics::record_tool_call(
        name,
        &ctx.user.id,
        &ctx.agent.id,
        duration,
        if output.is_success() {
            "success"
        } else {
            "error"
        },
    );
    let metadata = serde_json::json!({"frona_effects":ToolEffects::from_output(&output,duration.as_millis() as u64)});
    match content_result(&output) {
        Ok(output) => Ok(output.with_metadata(metadata)),
        Err(ToolError::Feedback(output)) => {
            Err(ToolError::Feedback(output.with_metadata(metadata)))
        }
        error => error,
    }
}
/// Native server request projection for live SDK messages. Apply this only to
/// the current SDK suffix; PersistentConversation's historical prefix is already
/// frozen. Raw SDK history stays untouched, including description and image data.
pub fn project_messages(
    messages: &[rig_core::completion::Message],
) -> Vec<rig_core::completion::Message> {
    use rig_core::completion::{Message, message::UserContent};
    messages
        .iter()
        .cloned()
        .map(|message| match message {
            Message::Assistant(mut assistant) => {
                project_assistant(&mut assistant);
                Message::Assistant(assistant)
            }
            Message::User { content } => {
                let mut projected = Vec::new();
                for item in content {
                    match item {
                        UserContent::ToolResult(mut result) => {
                            let mut images = Vec::new();
                            result.content.retain(|content| {
                                if let tools::ToolContent::Image(image) = content {
                                    images.push(UserContent::Image(image.clone()));
                                    false
                                } else {
                                    true
                                }
                            });
                            projected.push(UserContent::ToolResult(result));
                            projected.extend(images);
                        }
                        item => projected.push(item),
                    }
                }
                Message::User { content: projected }
            }
            message => message,
        })
        .collect()
}

/// Apply the same argument projection to live and restored assistant turns.
/// The caller passes a view; the original recorded provider output stays intact.
pub(crate) fn project_assistant(assistant: &mut rig_core::message::AssistantMessage) {
    use rig_core::message::AssistantContent;
    for item in &mut assistant.content {
        if let AssistantContent::ToolCall(call) = item {
            call.function = rig_core::message::ToolFunction::new(
                call.function.name.clone(),
                project_arguments(call.function.name.as_str(), call_arguments(&call.function)).0,
            );
        }
    }
}
