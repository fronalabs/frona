use super::*;
#[derive(Debug, thiserror::Error)]
pub enum ManualError {
    #[error(transparent)]
    Resume(#[from] ResumeError),
    #[cfg(feature = "jsonl")]
    #[error(transparent)]
    HistorySetup(crate::persistence::jsonl::JsonlError),
    #[error(transparent)]
    Compaction(#[from] crate::conversation::CompactionError),
    #[error(transparent)]
    Setup(#[from] ToolRegistrationError),
    #[error(transparent)]
    Conversation(ConversationError),
    #[error(transparent)]
    Submission(SubmissionError),
    #[error(transparent)]
    Dispatch(ToolDispatchError),
    #[error(transparent)]
    Model(#[from] ModelError),
    #[error(transparent)]
    Stop(#[from] ExecutionStop),
    #[error("cannot replay history to {model}: {reason}")]
    Incompatible { model: String, reason: &'static str },
    #[error("application abandoned refinement: {0}")]
    Abandoned(String),
    #[error("application inspector failed: {0}")]
    Inspector(String),
    #[error("application tool hook failed: {0}")]
    ToolHook(String),
    #[error("submission budget exhausted after {maximum} response attempts")]
    SubmissionAttemptsExhausted { maximum: usize },
    #[error("model response limit exhausted after {maximum} responses")]
    ModelResponsesExhausted { maximum: usize },
    #[error("the current response has no final text")]
    NoText,
}

impl From<ConversationError> for ManualError {
    fn from(error: ConversationError) -> Self {
        match error {
            ConversationError::Storage(failure) => {
                Self::Stop(ExecutionStop::Storage(Box::new((*failure).clone())))
            }
            error => Self::Conversation(error),
        }
    }
}
impl From<SubmissionError> for ManualError {
    fn from(error: SubmissionError) -> Self {
        match error {
            SubmissionError::Conversation(error @ ConversationError::Storage(_)) => error.into(),
            error => Self::Submission(error),
        }
    }
}
impl From<ToolDispatchError> for ManualError {
    fn from(error: ToolDispatchError) -> Self {
        match error {
            ToolDispatchError::Conversation(error @ ConversationError::Storage(_)) => error.into(),
            ToolDispatchError::ToolHook(error) => Self::ToolHook(error),
            ToolDispatchError::Stop(stop @ ExecutionStop::Storage(_)) => Self::Stop(stop),
            error => Self::Dispatch(error),
        }
    }
}

/// Call selection changes the next request only, never history or allowance.
#[derive(Debug, Clone, Copy, Default)]
pub enum ToolSelection {
    #[default]
    All,
    None,
}

/// A manual driver owns the same configured core used by automatic drivers.
/// Model calls expose every action before any application tool can execute.
///
/// ```compile_fail,E0382
/// use frona_harness::{turn::ManualTurn, conversation::PendingAction};
/// async fn twice(session: &mut ManualTurn<'_>, action: PendingAction) {
///     let _ = session.execute(action).await;
///     let _ = session.execute(action).await;
/// }
/// ```
pub struct ManualTurn<'a, Mode = Text> {
    pub(crate) core: TurnCore<'a>,
    pub(super) mode: PhantomData<fn() -> Mode>,
}

impl<'a, Mode> ManualTurn<'a, Mode> {
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.core.cancellation.clone()
    }

    pub(crate) async fn incomplete<A>(
        mut self,
        reason: ManualError,
        retained: Option<A>,
    ) -> Incomplete<A> {
        let reason = self.core.fail(reason).await;
        let report = Box::new(self.core.recorder.0.snapshot());
        Incomplete {
            reason,
            retained,
            report,
            conversation: Box::new(self.core.conversation),
        }
    }

    /// Detach a storage-stopped session explicitly, preserving live borrowed
    /// dependencies. The old report remains final; this creates a fresh scope.
    pub fn into_memory(mut self) -> Result<Self, ManualError> {
        self.core.conversation = self.core.conversation.into_memory()?;
        self.core.close_scope();
        self.core.recorder = RunRecorder::new();
        self.core.progress = ProgressOwner::default();
        self.core.conversation = self
            .core
            .conversation
            .with_report(self.core.recorder.0.clone())
            .with_progress(self.core.progress.publisher());
        self.core.start_scope();
        Ok(self)
    }

    pub async fn adopt_pending_write(&mut self) -> Result<(), ManualError> {
        let result = self.core.conversation.adopt_pending_write().await;
        self.core.result(result).await
    }

    pub fn discard_pending_write(&mut self) -> Result<(), ManualError> {
        Ok(self.core.conversation.discard_pending_write()?)
    }

    pub fn report(&self) -> ReportHandle {
        self.core.recorder.0.clone()
    }

    /// Observe this session without driving it. Subscribing after termination
    /// returns a closed receiver; earlier notifications are not replayed.
    pub fn subscribe_progress(&self) -> ProgressReceiver {
        self.subscribe_progress_with_capacity(ProgressOwner::DEFAULT_CAPACITY)
    }

    pub fn subscribe_progress_with_capacity(&self, capacity: NonZeroUsize) -> ProgressReceiver {
        self.core.progress.subscribe(capacity)
    }

    pub(crate) fn refinement_progress(&self, stage: RefinementStage) {
        if let Some(response) = self.core.conversation.responses().len().checked_sub(1) {
            self.core
                .progress
                .publisher()
                .emit(|| Progress::Refinement { response, stage });
        }
    }

    pub fn conversation(&self) -> &Conversation {
        &self.core.conversation
    }
    pub fn action(&self, action: &PendingAction) -> Result<PendingActionView<'_>, ManualError> {
        Ok(self.core.conversation.action(action)?)
    }
    /// Recover ownership of unresolved actions after a precondition error or a
    /// discarded handle. Reissued handles still validate authoritative state.
    pub fn pending_actions(&self) -> Result<ResponseActions, ManualError> {
        Ok(self.core.conversation.pending_actions()?)
    }
    pub fn call_model(&mut self) -> ModelCall<'_, 'a> {
        let model = self.core.model.clone();
        ModelCall {
            core: &mut self.core,
            model,
            tools: ToolSelection::All,
        }
    }
    pub async fn execute(
        &mut self,
        action: PendingAction,
    ) -> Result<ActionResolution, ManualError> {
        self.core.execute(action).await
    }
    /// Execute sibling ordinary calls using this run's concurrency limit.
    pub async fn execute_tools(
        &mut self,
        actions: &[PendingAction],
    ) -> Result<Vec<ActionResolution>, ManualError> {
        // Keep the dispatcher's borrowed tool handles out of the verifier's future
        // type so callers can spawn a run when their verifier is Send.
        let batch: futures::future::BoxFuture<'_, _> = Box::pin(self.core.execute_tools(actions));
        batch.await
    }

    pub async fn reject(
        &mut self,
        action: PendingAction,
        feedback: impl Into<String>,
    ) -> Result<ActionResolution, ManualError> {
        self.core.check_active().await?;
        let feedback = feedback.into();
        if self.core.conversation.action(&action)?.kind
            == crate::conversation::ActionKind::Submission
        {
            // A text-only run can still receive an unoffered submit call. It
            // must remain explicitly rejectable without enabling acceptance.
            let result = self
                .core
                .conversation
                .revise_submission(&action, feedback.clone())
                .await;
            self.core.result(result).await?;
            Ok(ActionResolution::Rejected(ToolOutput::text(feedback)))
        } else {
            let result = self
                .core
                .conversation
                .reject_tool(&action, ToolOutput::text(feedback))
                .await;
            self.core.result(result).await
        }
    }
    /// Add caller feedback only when no proposal requires a paired result.
    pub async fn feedback(&mut self, feedback: impl Into<String>) -> Result<(), ManualError> {
        self.core.check_active().await?;
        let result = self
            .core
            .conversation
            .push_user(vec![UserContent::text(feedback)])
            .await;
        self.core.result(result).await
    }
    pub async fn stop(&mut self, reason: impl Into<String>) -> ManualError {
        self.core
            .fail(ExecutionStop::Stopped(reason.into()).into())
            .await
    }
}

impl<T: DeserializeOwned + JsonSchema> ManualTurn<'_, Structured<T>> {
    /// Decoding may pair repair feedback; Ready still requires explicit resolve.
    pub async fn submission(
        &mut self,
        action: &PendingAction,
    ) -> Result<Submission<T>, ManualError> {
        self.core.check_active().await?;
        match self.core.conversation.submission(action).await {
            Err(error @ SubmissionError::Schema(_)) => Err(self.core.fail(error.into()).await),
            result => {
                let submission = self.core.result(result).await?;
                self.refinement_progress(match &submission {
                    Submission::Ready(_) => RefinementStage::Ready,
                    Submission::Repaired { .. } => RefinementStage::Repaired,
                });
                Ok(submission)
            }
        }
    }
    pub async fn revise(
        &mut self,
        action: PendingAction,
        feedback: impl Into<String>,
    ) -> Result<(), ManualError> {
        self.core.check_active().await?;
        let result = self
            .core
            .conversation
            .revise_submission(&action, feedback)
            .await;
        self.core.result(result).await?;
        self.refinement_progress(RefinementStage::Revised);
        Ok(())
    }
    pub async fn accept<A>(
        &mut self,
        action: PendingAction,
        accepted: A,
    ) -> Result<A, ManualError> {
        self.complete_submission(
            action,
            accepted,
            crate::persistence::SubmissionCompletion::Application,
        )
        .await
    }

    pub(crate) async fn complete_submission<A>(
        &mut self,
        action: PendingAction,
        accepted: A,
        kind: crate::persistence::SubmissionCompletion,
    ) -> Result<A, ManualError> {
        self.core.check_active().await?;
        let result = self
            .core
            .conversation
            .accept_submission_with_kind(&action, accepted, kind)
            .await;
        let accepted = self.core.result(result).await?;
        self.core.check_completion().await?;
        self.core.recorder.0.finish(RunOutcome::Completed);
        self.refinement_progress(RefinementStage::Accepted);
        self.core.close_scope();
        Ok(accepted)
    }
    pub async fn repair_missing_submission(&mut self) -> Result<(), ManualError> {
        self.core.check_active().await?;
        let result = self.core.conversation.repair_missing_submission().await;
        self.core.result(result).await?;
        self.refinement_progress(RefinementStage::MissingSubmission);
        Ok(())
    }
}

impl ManualTurn<'_, Text> {
    pub async fn finish(&mut self) -> Result<String, ManualError> {
        self.core.check_active().await?;
        self.core.conversation.require_ready()?;
        let text = self
            .core
            .conversation
            .final_text()
            .ok_or(ManualError::NoText)?;
        let result = self
            .core
            .conversation
            .finish_with_kind(crate::persistence::HistoryCompletion::Text {
                response: self.core.conversation.responses().len() - 1,
            })
            .await;
        self.core.result(result).await?;
        self.core.check_completion().await?;
        self.core.recorder.0.finish(RunOutcome::Completed);
        self.core.close_scope();
        Ok(text)
    }
}

/// Awaiting this builder makes one explicit model invocation, with shared
/// admission and compaction. Resumed manual turns must recover first.
pub struct ModelCall<'s, 'a> {
    core: &'s mut TurnCore<'a>,
    model: Model<'s>,
    tools: ToolSelection,
}

impl<'s> ModelCall<'s, '_> {
    pub fn model(mut self, model: &Model<'s>) -> Self {
        self.model = model.clone();
        self
    }
    pub fn application_tools(mut self, selection: ToolSelection) -> Self {
        self.tools = selection;
        self
    }
}

impl<'s> IntoFuture for ModelCall<'s, '_> {
    type Output = Result<ResponseActions, ManualError>;
    type IntoFuture = Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 's>>;
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.core.call_model(&self.model, self.tools).await })
    }
}
