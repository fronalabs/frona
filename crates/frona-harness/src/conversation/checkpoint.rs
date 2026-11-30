//! Explicit application state associated with one acknowledged history prefix.

use serde::{Serialize, de::DeserializeOwned};

use super::{Conversation, ConversationError};
use crate::persistence::{EffectState, HistoryCheckpoint, HistoryEvent, HistoryOperation};

use crate::persistence::{CheckpointLoadError, CheckpointRef, LoadedCheckpoint};

impl Conversation {
    /// Save only explicitly supplied application data. The returned sequence
    /// identifies this checkpoint; its through_seq is the preceding record.
    /// Checkpoints may follow completion and never accept or reactivate work.
    /// This is one reliable history write, not a transaction with app effects.
    pub async fn save_checkpoint<T: Serialize + ?Sized>(
        &mut self,
        schema: impl Into<String>,
        version: u64,
        payload: &T,
    ) -> Result<u64, ConversationError> {
        self.ensure_history().await?;
        let payload = serde_json::to_value(payload).map_err(|error| {
            let failure = self
                .history
                .serialization_failed(HistoryOperation::Checkpoint, error.to_string());
            self.mark_stopped();
            ConversationError::Storage(failure)
        })?;
        let through_seq = self.history().last().expect("Opened was ensured").seq;
        self.commit(
            HistoryEvent::Checkpoint {
                checkpoint: HistoryCheckpoint {
                    schema: schema.into(),
                    version,
                    payload,
                    through_seq,
                },
            },
            EffectState::NoEffect,
        )
        .await?;
        Ok(self.history().last().expect("checkpoint committed").seq)
    }

    /// Latest acknowledged checkpoint only. Failed candidates are never exposed
    /// as saved state, and later checkpoints supersede all earlier schemas.
    pub fn checkpoint(&self) -> Option<CheckpointRef<'_>> {
        let mut stale = false;
        for record in self.history().iter().rev() {
            if let HistoryEvent::Checkpoint { checkpoint } = &record.event {
                return Some(CheckpointRef {
                    seq: record.seq,
                    checkpoint,
                    stale,
                });
            }
            stale = true;
        }
        None
    }

    /// Load current compatible app state, or distinguish absent, incompatible,
    /// stale, and unreadable state. This does not restore application control flow.
    pub fn load_checkpoint<T: DeserializeOwned>(
        &self,
        schema: &str,
        version: u64,
    ) -> Result<Option<LoadedCheckpoint<T>>, CheckpointLoadError> {
        self.checkpoint()
            .map(|checkpoint| checkpoint.load(schema, version))
            .transpose()
    }
}
