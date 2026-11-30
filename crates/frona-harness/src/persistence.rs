//! Durable records, replay and storage adapters.
mod codec;
#[cfg(feature = "jsonl")]
pub mod jsonl;
pub(crate) mod record;
use crate::session::{SessionHistory, SessionHistoryError};
pub use codec::{
    DecodedHistory, HistoryDecodeError, HistoryDecodeErrorKind, decode_jsonl, encode_jsonl,
};
pub use record::{
    EffectState, HistoryCheckpoint, HistoryCompletion, HistoryEvent, HistoryFailure, HistoryMode,
    HistoryOperation, HistoryReader, HistoryRecord, HistoryWriteError, HistoryWritePhase,
    HistoryWriter, PersistenceOutcome, SubmissionCompletion,
};
/// A session source can materialize history from application rows or a journal.
#[async_trait::async_trait]
pub trait SessionHistoryReader: Send {
    async fn load(&mut self) -> Result<SessionHistory, SessionHistoryError>;
}

mod checkpoint;
mod replay;
pub use checkpoint::{CheckpointLoadError, CheckpointRef, LoadedCheckpoint};
pub(crate) use replay::replay_session_records;
pub use replay::{HistoryReplay, replay_history};
pub mod compatibility;
