//! Process-local execution handles exposed by completed chat tool calls.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use frona_harness::tools::{ToolExecutionError, ToolExecutions, ToolWait};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(crate) struct ChatExecutions {
    handles: Mutex<HashMap<String, ChatExecution>>,
}

struct ChatExecution {
    user_id: String,
    chat_id: String,
    manager: Arc<ToolExecutions>,
    effect_owner: Option<String>,
    effects_persisted: bool,
}

impl ChatExecutions {
    pub fn has_handles(&self, user_id: &str, chat_id: &str) -> bool {
        self.handles
            .lock()
            .expect("chat executions poisoned")
            .values()
            .any(|entry| entry.user_id == user_id && entry.chat_id == chat_id)
    }

    pub fn expose(
        &self,
        user_id: &str,
        chat_id: &str,
        id: &str,
        manager: &Arc<ToolExecutions>,
    ) -> Result<(), ToolExecutionError> {
        let mut handles = self.handles.lock().expect("chat executions poisoned");
        let std::collections::hash_map::Entry::Vacant(entry) = handles.entry(id.to_owned()) else {
            return Err(ToolExecutionError::Duplicate);
        };
        entry.insert(ChatExecution {
            user_id: user_id.into(),
            chat_id: chat_id.into(),
            manager: manager.clone(),
            effect_owner: None,
            effects_persisted: false,
        });
        Ok(())
    }

    fn claim(&self, id: &str, poll: &str) -> Result<Option<String>, ToolExecutionError> {
        let mut handles = self.handles.lock().expect("chat executions poisoned");
        let entry = handles.get_mut(id).ok_or(ToolExecutionError::Unavailable)?;
        if let Some(owner) = &entry.effect_owner {
            return Ok(Some(owner.clone()));
        }
        entry.effect_owner = Some(poll.to_owned());
        Ok(None)
    }

    pub(crate) fn persisted(&self, id: &str, poll: &str) {
        let mut handles = self.handles.lock().expect("chat executions poisoned");
        if let Some(entry) = handles.get_mut(id)
            && entry.effect_owner.as_deref() == Some(poll)
        {
            entry.effects_persisted = true;
        }
    }

    pub(super) async fn wait(
        &self,
        user_id: &str,
        chat_id: &str,
        id: &str,
    ) -> Result<
        Arc<frona_harness::tools::ToolResult<frona_harness::tools::ToolOutcome>>,
        ToolExecutionError,
    > {
        let manager = self
            .handles
            .lock()
            .expect("chat executions poisoned")
            .get(id)
            .filter(|entry| entry.user_id == user_id && entry.chat_id == chat_id)
            .map(|entry| entry.manager.clone())
            .ok_or(ToolExecutionError::Unavailable)?;
        manager.wait(id).await
    }

    async fn observe(
        &self,
        user_id: &str,
        chat_id: &str,
        id: &str,
        steer: &CancellationToken,
        batch: &frona_harness::tools::ToolBatchWait,
    ) -> Result<ToolWait, ToolExecutionError> {
        tokio::select! {
            biased;
            result = self.wait(user_id, chat_id, id) => result.map(ToolWait::Finished),
            _ = steer.cancelled() => Ok(ToolWait::Running(id.to_owned())),
            _ = batch.elapsed() => Ok(ToolWait::Running(id.to_owned())),
        }
    }
}

pub(super) struct WaitTool<'a> {
    pub definition: rig_core::completion::request::ToolDefinition,
    pub service: &'a crate::chat::service::ChatService,
    pub poll_id: String,
    pub claim: Option<String>,
    pub state: &'a ChatExecutions,
    pub user_id: &'a str,
    pub chat_id: &'a str,
    pub steer: &'a CancellationToken,
    pub batch: frona_harness::tools::ToolBatchWait,
}

impl Drop for WaitTool<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.claim {
            let mut handles = self.state.handles.lock().expect("chat executions poisoned");
            if let Some(entry) = handles.get_mut(id)
                && !entry.effects_persisted
                && entry.effect_owner.as_deref() == Some(&self.poll_id)
            {
                entry.effect_owner = None;
            }
        }
    }
}

pub(crate) fn wait_definition() -> rig_core::completion::request::ToolDefinition {
    rig_core::completion::request::ToolDefinition {
        name: "wait".try_into().unwrap(),
        description: "Retrieve the result of a running tool execution in this chat. If still running, poll the same ID again.".into(),
        parameters: serde_json::json!({"type":"object","properties":{"id":{"type":"string","description":"The execution_id returned by the original tool call"}},"required":["id"],"additionalProperties":false}),
        annotations: Default::default(),
    }
}

#[async_trait::async_trait]
impl frona_harness::tools::Tool for WaitTool<'_> {
    fn definition(&self) -> &rig_core::completion::request::ToolDefinition {
        &self.definition
    }
    async fn call(
        &mut self,
        args: serde_json::Value,
        _: &frona_harness::tools::ToolContext<'_>,
    ) -> frona_harness::tools::ToolResult<frona_harness::tools::ToolOutcome> {
        use frona_harness::{conversation::ActionResolution, tools::ToolError};
        let id = super::str_arg(&args, "id")
            .ok_or_else(|| ToolError::failed("wait requires an execution id"))?;
        let outcome = self
            .state
            .observe(self.user_id, self.chat_id, id, self.steer, &self.batch)
            .await
            .map_err(ToolError::failed)?;
        let mut resolution = outcome.resolution().map_err(|stop| {
            ToolError::Feedback(frona_harness::tools::ToolOutput::text(format!(
                "Execution {id} ended: {stop}"
            )))
        })?;
        let output = match &mut resolution {
            ActionResolution::Result(output)
            | ActionResolution::Failed(output)
            | ActionResolution::Rejected(output) => output,
        };
        // Execution attachments are already committed to the originating message.
        if let Some(effects) = output.metadata.get_mut("frona_effects") {
            effects["attachments"] = serde_json::json!([]);
        }
        if let Some(effects) =
            super::sdk_adapter::ToolEffects::read(output).map_err(ToolError::failed)?
            && (effects.pending()
                || effects.task_event.is_some()
                || effects.system_prompt.is_some())
        {
            if let Some(owner) = self
                .state
                .claim(id, &self.poll_id)
                .map_err(ToolError::failed)?
            {
                let row = self
                    .service
                    .get_tool_call(&owner)
                    .await
                    .map_err(ToolError::failed)?;
                if effects.pending() {
                    if effects.pending_external
                        && let Some(row) = &row
                        && (!row.success || row.result != effects.text)
                        && !row.result.is_empty()
                    {
                        let output = frona_harness::tools::ToolOutput::text(row.result.clone());
                        return if row.success {
                            Ok(frona_harness::tools::ToolOutcome::Finished(output))
                        } else {
                            Err(ToolError::Feedback(output))
                        };
                    }
                    if let Some(row) = row
                        && let Some(hitl) = row.hitl
                        && hitl.status != crate::inference::tool_call::ToolStatus::Pending
                    {
                        let output = frona_harness::tools::ToolOutput::text(row.result);
                        return if row.success
                            && hitl.status != crate::inference::tool_call::ToolStatus::Denied
                        {
                            Ok(frona_harness::tools::ToolOutcome::Finished(output))
                        } else {
                            Err(ToolError::Feedback(output))
                        };
                    }
                    return Ok(frona_harness::tools::ToolOutcome::Finished(
                        frona_harness::tools::ToolOutput::text(format!(
                            "Awaiting a response on tool call {owner}."
                        )),
                    ));
                }
                output.metadata = serde_json::Value::Null;
            } else {
                self.claim = Some(id.to_owned());
                output.metadata["effect_origin"] = serde_json::json!(id);
            }
        }
        match resolution {
            ActionResolution::Result(result) => Ok(result),
            ActionResolution::Failed(result) | ActionResolution::Rejected(result) => {
                Err(ToolError::Feedback(result))
            }
        }
        .map(frona_harness::tools::ToolOutcome::Finished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frona_harness::{
        harness::budget::DefaultBudget,
        tools::{ManagedToolControl, ToolOutput, tool},
    };
    use tokio::sync::Notify;

    #[tokio::test]
    async fn same_chat_can_poll_after_turn_ends_until_process_restart() {
        let state = ChatExecutions::default();
        let release = Arc::new(Notify::new());
        let steer = CancellationToken::new();
        {
            let manager = Arc::new(ToolExecutions::new(1.try_into().unwrap()));
            let gate = release.clone();
            let build = tool("build", "compile", move |_: serde_json::Value| {
                let gate = gate.clone();
                async move {
                    gate.notified().await;
                    Ok(ToolOutput::text("built"))
                }
            })
            .unwrap();
            manager
                .start(
                    "tc42".into(),
                    "provider".into(),
                    Box::new(build),
                    serde_json::Value::Null,
                    ManagedToolControl {
                        budget: Arc::new(DefaultBudget::default()),
                        cancellation: CancellationToken::new(),
                        report: None,
                        action: None,
                    },
                )
                .unwrap();
            state.expose("u", "c", "tc42", &manager).unwrap();
        }
        let batch = frona_harness::tools::ToolBatchWait::new(1, std::time::Duration::ZERO);
        steer.cancel();
        for (user, chat) in [("u", "other"), ("other", "c")] {
            assert!(matches!(
                state.observe(user, chat, "tc42", &steer, &batch).await,
                Err(ToolExecutionError::Unavailable)
            ));
        }
        assert!(
            matches!(state.observe("u","c","tc42",&steer,&batch).await.unwrap(),ToolWait::Running(id) if id=="tc42")
        );
        release.notify_one();
        assert!(
            matches!(state.observe("u","c","tc42",&CancellationToken::new(),&batch).await.unwrap(),ToolWait::Finished(result) if result.as_ref().as_ref().unwrap() == &frona_harness::tools::ToolOutcome::Finished(ToolOutput::text("built")))
        );
        assert!(matches!(
            ChatExecutions::default()
                .observe("u", "c", "tc42", &steer, &batch)
                .await,
            Err(ToolExecutionError::Unavailable)
        ));
    }
}
