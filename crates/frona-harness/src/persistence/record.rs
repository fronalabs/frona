//! Reliable, awaited transition commits. Encoding and file I/O are backend
//! concerns. Completion acknowledges durable work; interrupted writes remain
//! uncertain and require explicit reconciliation.

use std::sync::Arc;

use rig_core::completion::{message::UserContent, request::ToolDefinition};
use uuid::Uuid;

use crate::{
    conversation::ActionResolution, harness::report::ActionPosition, inference::ModelOutput,
    tools::ToolOutput,
};

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum HistoryMode {
    Text,
    Structured(serde_json::Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SubmissionCompletion {
    Schema,
    Application,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HistoryCompletion {
    Text { response: usize },
    Protocol,
}

/// Owned transition data shared by memory history and the versioned codec.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum HistoryEvent {
    HostReply(crate::harness::hooks::HostReply),
    Opened {
        #[serde(deserialize_with = "crate::persistence::record::required")]
        initial: Option<Vec<UserContent>>,
        instructions: String,
        mode: HistoryMode,
    },
    User {
        message: usize,
        content: Vec<UserContent>,
    },
    Response {
        response: usize,
        message: usize,
        #[serde(deserialize_with = "crate::persistence::record::required")]
        origin: Option<String>,
        offered_tools: Vec<ToolDefinition>,
        output: ModelOutput,
    },
    ToolStarted {
        action: ActionPosition,
        ordinal: u64,
    },
    ActionResolved {
        action: ActionPosition,
        resolution: ActionResolution,
    },
    SubmissionCompleted {
        action: ActionPosition,
        #[serde(with = "tool_output")]
        acknowledgement: ToolOutput,
        kind: SubmissionCompletion,
    },
    Compacted {
        view: crate::conversation::CompactedView,
        summarizer: String,
        output: ModelOutput,
    },
    Finished {
        kind: HistoryCompletion,
    },
    Checkpoint {
        checkpoint: HistoryCheckpoint,
    },
    Stopped {
        category: crate::harness::report::FailureKind,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryOperation {
    Resume,
    HostReply,
    Open,
    User,
    Response,
    ToolStart,
    ActionResolution,
    SubmissionCompletion,
    Compact,
    Finish,
    Stop,
    Checkpoint,
}

impl HistoryEvent {
    pub fn operation(&self) -> HistoryOperation {
        match self {
            Self::HostReply(_) => HistoryOperation::HostReply,
            Self::Opened { .. } => HistoryOperation::Open,
            Self::User { .. } => HistoryOperation::User,
            Self::Response { .. } => HistoryOperation::Response,
            Self::ToolStarted { .. } => HistoryOperation::ToolStart,
            Self::ActionResolved { .. } => HistoryOperation::ActionResolution,
            Self::SubmissionCompleted { .. } => HistoryOperation::SubmissionCompletion,
            Self::Compacted { .. } => HistoryOperation::Compact,
            Self::Finished { .. } => HistoryOperation::Finish,
            Self::Stopped { .. } => HistoryOperation::Stop,
            Self::Checkpoint { .. } => HistoryOperation::Checkpoint,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HistoryRecord {
    pub version: u32,
    pub conversation: Uuid,
    pub seq: u64,
    pub event: HistoryEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryWritePhase {
    Open,
    Read,
    Revalidate,
    Truncate,
    Serialize,
    Append,
    Flush,
    Synchronize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceOutcome {
    NotWritten,
    Unknown,
}

/// SDK-controlled model/tool dispatch associated with the failed transition.
/// This does not describe prior inspector/application side effects or rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectState {
    Prevented,
    InProgress,
    Returned,
    /// This transition has no associated SDK model/tool dispatch. Application
    /// code, including an inspector, may already have produced its own effects.
    NoEffect,
}

/// The last acknowledged position is a lower bound, never proof that a failed
/// write left no bytes. The unsaved candidate is available on the conversation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{operation:?} record {attempted_seq} failed during {phase:?}: {cause}")]
pub struct HistoryFailure {
    pub acknowledged_seq: Option<u64>,
    /// Failed record position, or the next position for Resume setup (which
    /// prepares storage without writing a history event).
    pub attempted_seq: u64,
    pub operation: HistoryOperation,
    pub phase: HistoryWritePhase,
    pub persistence: PersistenceOutcome,
    pub effect: EffectState,
    pub cause: String,
}

#[derive(Debug)]
pub struct HistoryWriteError {
    pub phase: HistoryWritePhase,
    pub cause: String,
}

/// Reads the model-facing message history from a bound conversation source.
/// Loading preserves the backend's saved compaction and does not run tools or models.
/// An unfinished history may contain proposals still awaiting a tool result.
#[async_trait::async_trait]
pub trait HistoryReader: Send + Sync {
    type Error: std::error::Error + Send + Sync;

    async fn read_messages(&self) -> Result<Vec<rig_core::completion::Message>, Self::Error>;
}

/// Required durable writes complete before dependent state changes or effects.
/// An error or dropped commit may leave an uncertain write; callers must
/// reconcile the stable `(conversation, seq)` identity before resuming.
/// Implementations must not acknowledge queued background work as committed.
#[async_trait::async_trait]
pub trait HistoryWriter: Send + Sync + std::fmt::Debug {
    async fn commit(&mut self, record: &HistoryRecord) -> Result<(), HistoryWriteError>;
}

#[derive(Debug, Default)]
pub(crate) struct MemoryHistory {
    records: Vec<HistoryRecord>,
}

#[derive(Debug, Default)]
pub(crate) struct RecordLog {
    memory: MemoryHistory,
    writer: Option<Box<dyn HistoryWriter>>,
    pub(crate) hooks: Option<crate::harness::hooks::Hooks>,
    pub(crate) turn: Option<String>,
    failure: Option<Arc<HistoryFailure>>,
    candidate: Option<HistoryRecord>,
    detached_failures: Vec<Arc<HistoryFailure>>,
}

impl RecordLog {
    pub(crate) fn from_records(records: Vec<HistoryRecord>) -> Self {
        Self {
            memory: MemoryHistory { records },
            ..Self::default()
        }
    }

    pub fn records(&self) -> &[HistoryRecord] {
        &self.memory.records
    }
    pub fn failure(&self) -> Option<&Arc<HistoryFailure>> {
        self.failure.as_ref()
    }
    pub fn candidate(&self) -> Option<&HistoryRecord> {
        self.candidate.as_ref()
    }
    pub fn detached_failures(&self) -> &[Arc<HistoryFailure>] {
        &self.detached_failures
    }

    pub(crate) fn attach(&mut self, writer: Box<dyn HistoryWriter>) {
        assert!(self.can_attach_new(), "attach history before execution");
        self.writer = Some(writer);
    }

    pub(crate) fn can_attach_new(&self) -> bool {
        self.memory.records.is_empty()
            && self.writer.is_none()
            && self.failure.is_none()
            && self.candidate.is_none()
            && self.detached_failures.is_empty()
    }

    #[cfg(feature = "jsonl")]
    pub(crate) fn attach_restored(&mut self, writer: Box<dyn HistoryWriter>) {
        assert!(self.writer.is_none() && self.failure.is_none() && self.candidate.is_none());
        self.writer = Some(writer);
    }

    pub async fn commit(
        &mut self,
        conversation: Uuid,
        event: HistoryEvent,
        effect: EffectState,
        responses: &[crate::conversation::ResponseRecord],
    ) -> Result<(), Arc<HistoryFailure>> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        let record = HistoryRecord {
            version: 2,
            conversation,
            seq: self.memory.records.len() as u64,
            event,
        };
        if self.writer.is_some() || self.hooks.is_some() {
            // Install uncertain-write evidence before yielding. If the caller
            // drops this future, no later transition can silently proceed.
            self.candidate = Some(record.clone());
            self.failure = Some(Arc::new(HistoryFailure {
                acknowledged_seq: self.memory.records.last().map(|r| r.seq),
                attempted_seq: record.seq,
                operation: record.event.operation(),
                phase: HistoryWritePhase::Append,
                persistence: PersistenceOutcome::Unknown,
                effect,
                cause: "history commit interrupted before acknowledgement".into(),
            }));
            if let Some(writer) = &mut self.writer
                && let Err(error) = writer.commit(&record).await
            {
                return Err(self.fail(record.event.operation(), effect, error, Some(record)));
            }
            if let Some(hooks) = &self.hooks
                && let Err(error) = hooks
                    .emit(conversation, |id| {
                        crate::harness::hooks::HarnessEvent::protocol(
                            &record,
                            responses,
                            self.turn.as_deref(),
                            id,
                            hooks,
                        )
                    })
                    .await
            {
                return Err(self.fail(
                    record.event.operation(),
                    effect,
                    HistoryWriteError {
                        phase: HistoryWritePhase::Append,
                        cause: error.to_string(),
                    },
                    Some(record),
                ));
            }
            self.failure = None;
            self.candidate = None;
        }
        self.memory.records.push(record);
        Ok(())
    }

    /// Explicit payload serialization can fail before a record exists. Keep
    /// failure evidence without inventing a placeholder payload/candidate.
    pub(crate) fn serialization_failed(
        &mut self,
        operation: HistoryOperation,
        cause: String,
    ) -> Arc<HistoryFailure> {
        self.fail(
            operation,
            EffectState::NoEffect,
            HistoryWriteError {
                phase: HistoryWritePhase::Serialize,
                cause,
            },
            None,
        )
    }

    #[cfg(feature = "jsonl")]
    pub(crate) fn resume_failed(
        &mut self,
        phase: HistoryWritePhase,
        cause: String,
    ) -> Arc<HistoryFailure> {
        self.fail(
            HistoryOperation::Resume,
            EffectState::Prevented,
            HistoryWriteError { phase, cause },
            None,
        )
    }

    fn fail(
        &mut self,
        operation: HistoryOperation,
        effect: EffectState,
        error: HistoryWriteError,
        candidate: Option<HistoryRecord>,
    ) -> Arc<HistoryFailure> {
        let failure = Arc::new(HistoryFailure {
            acknowledged_seq: self.memory.records.last().map(|r| r.seq),
            attempted_seq: self.memory.records.len() as u64,
            operation,
            phase: error.phase,
            persistence: if matches!(
                error.phase,
                HistoryWritePhase::Serialize
                    | HistoryWritePhase::Open
                    | HistoryWritePhase::Read
                    | HistoryWritePhase::Revalidate
            ) {
                PersistenceOutcome::NotWritten
            } else {
                PersistenceOutcome::Unknown
            },
            effect,
            cause: error.cause,
        });
        self.candidate = candidate;
        self.failure = Some(failure.clone());
        // The failed writer can never be used again by this state.
        self.writer = None;
        self.hooks = None;
        failure
    }

    pub fn detach(&mut self) -> bool {
        let Some(failure) = self.failure.take() else {
            return false;
        };
        self.detached_failures.push(failure);
        self.writer = None;
        self.hooks = None;
        true
    }

    pub fn take_candidate(&mut self) -> Option<HistoryRecord> {
        self.candidate.take()
    }
}

/// Opaque application checkpoint associated with the immediately preceding prefix.
/// Application schema compatibility and typed decoding belong to the caller.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HistoryCheckpoint {
    pub schema: String,
    pub version: u64,
    #[serde(deserialize_with = "crate::persistence::record::required")]
    pub payload: serde_json::Value,
    pub through_seq: u64,
}

// ToolOutput deliberately does not implement Serialize: its IntoToolOutput impl
// must remain distinct from the blanket serializable-result convenience impl.
pub(crate) mod tool_output {
    use crate::tools::ToolOutput;
    use serde::{Deserialize, Deserializer, Serializer, ser::SerializeStruct};
    #[derive(Deserialize)]
    struct Wire {
        content: Vec<crate::tools::ToolContent>,
        #[serde(deserialize_with = "crate::persistence::record::required")]
        metadata: serde_json::Value,
    }
    pub fn serialize<S: Serializer>(output: &ToolOutput, serializer: S) -> Result<S::Ok, S::Error> {
        let mut wire = serializer.serialize_struct("ToolOutput", 2)?;
        wire.serialize_field("content", &output.content)?;
        wire.serialize_field("metadata", &output.metadata)?;
        wire.end()
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ToolOutput, D::Error> {
        let wire = Wire::deserialize(deserializer)?;
        Ok(ToolOutput {
            content: wire.content,
            metadata: wire.metadata,
        })
    }
}

// Require the field to exist even when its value may explicitly be null. Serde's
// default Option/Value missing-field behavior would hide truncated payloads.
pub(crate) fn required<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer)
}
