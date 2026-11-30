//! File-bound history and hook for reusable sessions.
use super::*;
use crate::{
    harness::hooks::*,
    persistence::SessionHistoryReader,
    session::{SessionHistory, SessionHistoryError},
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct SessionLine {
    version: u32,
    event: HarnessEvent,
}

/// Opening reads and validates a stable prefix. Conversion to a writer is
/// deferred until the first new event; reading or dropping never repairs a file.
#[derive(Debug)]
pub struct JsonlSession {
    history: SessionHistory,
    continuation: Option<JsonlContinuation>,
    writer: Option<JsonlWriter>,
    session: Option<uuid::Uuid>,
    next: u64,
}

impl JsonlSession {
    pub fn create(path: impl AsRef<Path>) -> Result<Self, JsonlError> {
        Ok(Self {
            history: SessionHistory::empty(uuid::Uuid::now_v7()),
            continuation: None,
            writer: Some(Jsonl::create(path)?),
            session: None,
            next: 0,
        })
    }

    pub async fn open(path: impl AsRef<Path>) -> Result<Self, SessionHistoryError> {
        let source_err = |e: JsonlError| SessionHistoryError::Source(Box::new(e));
        let path = absolute(path.as_ref()).map_err(source_err)?;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| source_err(JsonlError::io(&path, JsonlOperation::Read, e)))?;
        let end = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let mut offset = 0;
        let mut history = None;
        for line in bytes[..end].split_inclusive(|b| *b == b'\n') {
            #[derive(Deserialize)]
            struct Version {
                version: u32,
            }
            let version: Version = serde_json::from_slice(line)
                .map_err(|e| SessionHistoryError::Invalid(format!("at byte {offset}: {e}")))?;
            match version.version {
                1 | 2 if history.is_none() => {}
                3 => {
                    let entry: SessionLine = serde_json::from_slice(line).map_err(|e| {
                        SessionHistoryError::Invalid(format!("at byte {offset}: {e}"))
                    })?;
                    if history.is_none() {
                        history = Some(if offset == 0 {
                            SessionHistory::empty(entry.event.id().session)
                        } else {
                            SessionHistory::from_conversation(
                                &decode_jsonl(&bytes[..offset]).await?.replay.conversation,
                            )?
                        });
                    }
                    history.as_mut().expect("initialized").apply(&entry.event)?;
                }
                other => {
                    return Err(SessionHistoryError::Invalid(format!(
                        "unexpected version {other} at byte {offset}"
                    )));
                }
            }
            offset += line.len();
        }
        let history = match history {
            Some(s) => s,
            None => SessionHistory::from_conversation(
                &decode_jsonl(&bytes[..end]).await?.replay.conversation,
            )?,
        };
        history.restore().await?;
        let incomplete_tail = (end < bytes.len()).then_some(end..bytes.len());
        Ok(Self {
            next: history.next_event_sequence,
            session: Some(history.conversation_id),
            history,
            writer: None,
            continuation: Some(JsonlContinuation {
                path,
                bytes,
                incomplete_tail,
            }),
        })
    }

    async fn append(&mut self, event: HarnessEvent) -> HookResult {
        let id = event.id();
        if id.sequence != self.next || self.session.is_some_and(|s| s != id.session) {
            return Err("event belongs to another session or sequence".into());
        }
        if let Some(source) = self.continuation.take() {
            self.writer = Some(tokio::task::spawn_blocking(move || source.prepare()).await??);
        }
        let mut bytes = serde_json::to_vec(&SessionLine { version: 3, event })?;
        bytes.push(b'\n');
        self.writer
            .as_mut()
            .ok_or("reopen session file after interrupted write")?
            .write_bytes(bytes)
            .await
            .map_err(|e| std::io::Error::other(format!("{:?}: {}", e.phase, e.cause)))?;
        self.session = Some(id.session);
        self.next += 1;
        Ok(())
    }
}

#[async_trait::async_trait]
impl SessionHistoryReader for JsonlSession {
    async fn load(&mut self) -> Result<SessionHistory, SessionHistoryError> {
        if self.next != self.history.next_event_sequence {
            return Err(SessionHistoryError::Invalid(
                "reopen the file to load newly written events".into(),
            ));
        }
        Ok(self.history.clone())
    }
}

#[async_trait::async_trait]
impl HarnessHook for JsonlSession {
    async fn on_open(&mut self, event: &Event<Opened>) -> HookResult {
        self.append(HarnessEvent::Open(event.clone())).await
    }
    async fn on_host_reply(&mut self, event: &Event<HostReply>) -> HookResult {
        self.append(HarnessEvent::HostReply(event.clone())).await
    }
    async fn on_message(&mut self, event: &Event<UserMessage>) -> HookResult {
        self.append(HarnessEvent::Message(event.clone())).await
    }
    async fn on_input(&mut self, event: &Event<InputEvent>) -> HookResult {
        self.append(HarnessEvent::Input(event.clone())).await
    }
    async fn on_turn(&mut self, event: &Event<TurnEvent>) -> HookResult {
        self.append(HarnessEvent::Turn(event.clone())).await
    }
    async fn on_model_response(&mut self, event: &Event<ProviderResponse>) -> HookResult {
        self.append(HarnessEvent::Response(event.clone())).await
    }
    async fn on_tool_call(&mut self, event: &Event<ToolStarted>) -> HookResult {
        self.append(HarnessEvent::ToolCall(event.clone())).await
    }
    async fn on_tool_result(&mut self, event: &Event<ToolObservation>) -> HookResult {
        self.append(HarnessEvent::ToolResult(event.clone())).await
    }
    async fn on_hitl(&mut self, event: &Event<HitlEvent>) -> HookResult {
        self.append(HarnessEvent::Hitl(event.clone())).await
    }
    async fn on_compaction(&mut self, event: &Event<CompactionEvent>) -> HookResult {
        self.append(HarnessEvent::Compaction(event.clone())).await
    }
    async fn on_checkpoint(&mut self, event: &Event<HistoryCheckpoint>) -> HookResult {
        self.append(HarnessEvent::Checkpoint(event.clone())).await
    }
    async fn on_finish(
        &mut self,
        event: &Event<crate::persistence::HistoryCompletion>,
    ) -> HookResult {
        self.append(HarnessEvent::Finish(event.clone())).await
    }
    async fn on_stop(&mut self, event: &Event<Stopped>) -> HookResult {
        self.append(HarnessEvent::Stop(event.clone())).await
    }
    async fn on_submission(&mut self, event: &Event<SubmissionAccepted>) -> HookResult {
        self.append(HarnessEvent::Submission(event.clone())).await
    }
}
