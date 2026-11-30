use super::HistoryCheckpoint;
use serde::de::DeserializeOwned;

/// Borrowed evidence for the latest checkpoint. Raw payload access remains
/// available when typed loading fails, so the caller can reconcile deliberately.
#[derive(Debug, Clone, Copy)]
pub struct CheckpointRef<'a> {
    pub seq: u64,
    pub checkpoint: &'a HistoryCheckpoint,
    pub stale: bool,
}

/// Decoded application data, not an accepted refinement result or continuation.
#[derive(Debug, PartialEq, Eq)]
pub struct LoadedCheckpoint<T> {
    pub seq: u64,
    pub through_seq: u64,
    pub payload: T,
}

#[derive(Debug, thiserror::Error)]
pub enum CheckpointLoadError {
    #[error("checkpoint {seq} uses application schema {schema:?} version {version}")]
    Incompatible {
        seq: u64,
        schema: String,
        version: u64,
    },
    #[error("checkpoint {seq} is stale: execution continued after prefix {through_seq}")]
    Stale { seq: u64, through_seq: u64 },
    #[error("cannot decode checkpoint {seq}: {source}")]
    Decode {
        seq: u64,
        #[source]
        source: serde_json::Error,
    },
}

impl CheckpointRef<'_> {
    /// Check application identity, then freshness, then decode. No older
    /// checkpoint is selected on failure; the original evidence remains readable.
    pub fn load<T: DeserializeOwned>(
        self,
        schema: &str,
        version: u64,
    ) -> Result<LoadedCheckpoint<T>, CheckpointLoadError> {
        if self.checkpoint.schema != schema || self.checkpoint.version != version {
            return Err(CheckpointLoadError::Incompatible {
                seq: self.seq,
                schema: self.checkpoint.schema.clone(),
                version: self.checkpoint.version,
            });
        }
        if self.stale {
            return Err(CheckpointLoadError::Stale {
                seq: self.seq,
                through_seq: self.checkpoint.through_seq,
            });
        }
        let payload = T::deserialize(&self.checkpoint.payload).map_err(|source| {
            CheckpointLoadError::Decode {
                seq: self.seq,
                source,
            }
        })?;
        Ok(LoadedCheckpoint {
            seq: self.seq,
            through_seq: self.checkpoint.through_seq,
            payload,
        })
    }
}
