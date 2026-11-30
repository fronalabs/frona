//! Validation and transcript transitions for pending tool actions.
use super::{
    ActionKind, ActionResolution, ActionStatus, Conversation, ConversationError, PendingAction,
};
use crate::{
    harness::{execution::ExecutionStop, report::FailureKind},
    tools::{ToolDispatchError, ToolOutput},
};

impl Conversation {
    pub(crate) async fn stop_dispatch_error(
        &mut self,
        error: ToolDispatchError,
    ) -> ToolDispatchError {
        let category = match &error {
            ToolDispatchError::Stop(stop) => stop.failure_kind(),
            ToolDispatchError::Recovery(_) => FailureKind::Setup,
            ToolDispatchError::ToolHook(_) => FailureKind::ToolHook,
            _ => FailureKind::Protocol,
        };
        match self.stop_with_reason(category, error.to_string()).await {
            Err(error) => error.into(),
            Ok(()) => error,
        }
    }

    /// Pair rejection feedback without invoking a tool or charging its allowance.
    /// This accepts only an unstarted ordinary proposal; submissions have their
    /// own typed resolution path. Rejection itself needs no execution budget.
    pub async fn reject_tool(
        &mut self,
        handle: &PendingAction,
        feedback: ToolOutput,
    ) -> Result<ActionResolution, ToolDispatchError> {
        self.require_tool_proposal(handle)?;
        let resolution = ActionResolution::Rejected(feedback);
        self.resolve(handle, resolution.clone()).await?;
        Ok(resolution)
    }

    /// Inspect a validated, unstarted ordinary proposal before host-side writes.
    /// This checks canonical identity, state and pending storage obligations; it
    /// does not authorize the tool or reserve admission. Execution revalidates.
    pub fn tool_proposal(
        &self,
        handle: &PendingAction,
    ) -> Result<crate::conversation::PendingActionView<'_>, ToolDispatchError> {
        self.require_tool_proposal(handle)?;
        Ok(self.action(handle)?)
    }

    /// Inspect any unstarted proposal, including a submission the host may reject.
    /// This validates identity and storage state before required host writes.
    pub fn action_proposal(
        &self,
        handle: &PendingAction,
    ) -> Result<crate::conversation::PendingActionView<'_>, ToolDispatchError> {
        self.require_action_proposal(handle)?;
        Ok(self.action(handle)?)
    }

    /// Stop with a typed host execution failure, retaining unfinished actions.
    /// A failed required stop write takes precedence over the supplied reason.
    /// The returned error is the authoritative stop; this never completes work.
    pub async fn stop_execution(&mut self, stop: ExecutionStop) -> ToolDispatchError {
        self.stop_dispatch_error(stop.into()).await
    }

    pub(crate) fn require_tool_proposal(
        &self,
        handle: &PendingAction,
    ) -> Result<(), ToolDispatchError> {
        self.require_action_proposal(handle)?;
        if self.action(handle)?.kind != ActionKind::Tool {
            return Err(ToolDispatchError::Submission);
        }
        Ok(())
    }

    fn require_action_proposal(&self, handle: &PendingAction) -> Result<(), ToolDispatchError> {
        self.require_storage_ready()?;
        if let Some(failure) = self.history_failure() {
            return Err(ExecutionStop::Storage(Box::new(failure.clone())).into());
        }
        if self.pending_write().is_some() {
            return Err(ConversationError::PendingWrite.into());
        }
        let view = self.action(handle)?;
        if view.status == ActionStatus::Started {
            return Err(ConversationError::AlreadyStarted.into());
        }
        Ok(())
    }
}
