//! Explicitly coordinated JSONL storage. Replay is asynchronous; transition
//! commits await blocking-pool file writes. No execution happens on open.
mod session;
pub use session::JsonlSession;

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{
    conversation::Conversation,
    persistence::{
        HistoryCheckpoint, HistoryDecodeError, HistoryRecord, HistoryReplay, HistoryWritePhase,
        decode_jsonl, encode_jsonl,
        record::{HistoryWriteError, HistoryWriter},
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonlOperation {
    ResolvePath,
    Create,
    Open,
    Read,
    SynchronizeFile,
    SynchronizeDirectory,
    Truncate,
}

/// Load/setup failures occur before execution. Required transition-write failures
/// instead use `HistoryFailure` and stop the attached conversation.
#[derive(Debug, thiserror::Error)]
pub enum JsonlError {
    #[error("JSONL {operation:?} failed for {path}: {source}")]
    Io {
        path: PathBuf,
        operation: JsonlOperation,
        #[source]
        source: io::Error,
    },
    #[error("invalid JSONL history {path}: {source}")]
    Decode {
        path: PathBuf,
        #[source]
        source: HistoryDecodeError,
    },
    #[error(transparent)]
    InvalidView(#[from] crate::conversation::CompactionError),
    #[error("JSONL history changed since open: {path}")]
    Changed { path: PathBuf },
    #[error("a new JSONL writer must be attached before any history or other writer")]
    AlreadyAttached,
}

impl JsonlError {
    fn io(path: &Path, operation: JsonlOperation, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            operation,
            source,
        }
    }
}

/// Loaded, immutable evidence. Opening never executes, repairs, or attaches a
/// writer. The caller must coordinate all readers/writers; there are no locks.
#[derive(Debug)]
pub struct Jsonl {
    source: JsonlContinuation,
    replay: HistoryReplay,
}

struct JsonlReader(PathBuf);

#[async_trait::async_trait]
impl crate::persistence::HistoryReader for JsonlReader {
    type Error = JsonlError;

    async fn read_messages(&self) -> Result<Vec<rig_core::completion::Message>, Self::Error> {
        let loaded = Jsonl::open(&self.0).await?;
        Ok(loaded.conversation().model_view()?.messages())
    }
}

impl Jsonl {
    /// Bind a path for use with a generic model-history consumer.
    pub fn reader(
        path: impl Into<PathBuf>,
    ) -> impl crate::persistence::HistoryReader<Error = JsonlError> {
        JsonlReader(path.into())
    }

    /// Durably create a new file, refusing to overwrite any existing path.
    /// The empty file is not replayable until its attached conversation commits
    /// `Opened`. This lets run configuration be supplied before the first write.
    /// Setup is synchronous; subsequent required writes are awaited.
    /// A creation/synchronization failure may leave an empty file; no rollback
    /// or overwrite is attempted. Directory durability is implemented on Unix;
    /// other platforms report an explicit unsupported I/O error.
    pub fn create(path: impl AsRef<Path>) -> Result<JsonlWriter, JsonlError> {
        let path = absolute(path.as_ref())?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| JsonlError::io(&path, JsonlOperation::Create, e))?;
        file.sync_all()
            .map_err(|e| JsonlError::io(&path, JsonlOperation::SynchronizeFile, e))?;
        sync_directory(path.parent().expect("absolute file path has parent"))
            .map_err(|e| JsonlError::io(&path, JsonlOperation::SynchronizeDirectory, e))?;
        Ok(JsonlWriter::new(file))
    }

    /// Read and validate a stable file without mutating it. A complete corrupt
    /// record is an error; an unterminated suffix is exposed and never applied.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, JsonlError> {
        let path = absolute(path.as_ref())?;
        use tokio::io::AsyncReadExt;
        let mut file = tokio::fs::File::open(&path)
            .await
            .map_err(|error| JsonlError::io(&path, JsonlOperation::Open, error))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .await
            .map_err(|error| JsonlError::io(&path, JsonlOperation::Read, error))?;
        let decoded = decode_jsonl(&bytes)
            .await
            .map_err(|source| JsonlError::Decode {
                path: path.clone(),
                source,
            })?;
        Ok(Self {
            source: JsonlContinuation {
                path,
                bytes,
                incomplete_tail: decoded.incomplete_tail,
            },
            replay: decoded.replay,
        })
    }

    pub fn conversation(&self) -> &Conversation {
        &self.replay.conversation
    }

    pub fn checkpoint(&self) -> Option<(u64, &HistoryCheckpoint)> {
        self.replay
            .checkpoint
            .as_ref()
            .map(|(seq, saved)| (*seq, saved))
    }

    pub fn checkpoint_stale(&self) -> bool {
        self.replay.checkpoint_stale
    }

    /// Decode the latest checkpoint without opening a writer or restoring any
    /// execution. Raw evidence remains available through `checkpoint` on error.
    pub fn load_checkpoint<T: serde::de::DeserializeOwned>(
        &self,
        schema: &str,
        version: u64,
    ) -> Result<
        Option<crate::persistence::LoadedCheckpoint<T>>,
        crate::persistence::CheckpointLoadError,
    > {
        self.conversation().load_checkpoint(schema, version)
    }

    pub fn incomplete_tail(&self) -> Option<Range<usize>> {
        self.source.incomplete_tail.clone()
    }

    /// Deliberately detach the loaded evidence. Later mutations are memory-only;
    /// this never modifies the source file or accepts unfinished work.
    pub fn into_memory(self) -> HistoryReplay {
        self.replay
    }

    /// Explicitly allow future writes. Under caller-owned coordination, reopen
    /// and compare the entire file to the loaded bytes using the same handle
    /// used for truncation and appends. Only the reported incomplete suffix may
    /// be removed, and that truncation is synchronized before returning.
    /// No action is retried and stopped/terminal status remains unchanged.
    pub fn into_writable(mut self) -> Result<Conversation, JsonlError> {
        let writer = self.source.prepare()?;
        self.replay.conversation.attach_restored_jsonl(writer);
        Ok(self.replay.conversation)
    }

    pub(crate) fn into_pending(self) -> Conversation {
        self.replay.conversation.with_pending_jsonl(self.source)
    }
}

/// Owned loading evidence retained by Conversation until explicit preparation.
#[derive(Debug)]
pub(crate) struct JsonlContinuation {
    path: PathBuf,
    bytes: Vec<u8>,
    incomplete_tail: Option<Range<usize>>,
}

impl JsonlContinuation {
    pub(crate) fn prepare(&self) -> Result<JsonlWriter, JsonlError> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| JsonlError::io(&self.path, JsonlOperation::Open, e))?;
        if read(&mut file, &self.path)? != self.bytes {
            return Err(JsonlError::Changed {
                path: self.path.clone(),
            });
        }
        if let Some(tail) = &self.incomplete_tail {
            file.set_len(tail.start as u64)
                .map_err(|e| JsonlError::io(&self.path, JsonlOperation::Truncate, e))?;
        }
        file.sync_all()
            .map_err(|e| JsonlError::io(&self.path, JsonlOperation::SynchronizeFile, e))?;
        Ok(JsonlWriter::new(file))
    }
}

impl JsonlError {
    pub(crate) fn resume_phase(&self) -> HistoryWritePhase {
        match self {
            Self::Io {
                operation:
                    JsonlOperation::Open | JsonlOperation::ResolvePath | JsonlOperation::Create,
                ..
            } => HistoryWritePhase::Open,
            Self::Io {
                operation: JsonlOperation::Read,
                ..
            } => HistoryWritePhase::Read,
            Self::Io {
                operation: JsonlOperation::Truncate,
                ..
            } => HistoryWritePhase::Truncate,
            Self::Io {
                operation: JsonlOperation::SynchronizeFile | JsonlOperation::SynchronizeDirectory,
                ..
            } => HistoryWritePhase::Synchronize,
            Self::Changed { .. }
            | Self::Decode { .. }
            | Self::InvalidView(_)
            | Self::AlreadyAttached => HistoryWritePhase::Revalidate,
        }
    }
}

fn absolute(path: &Path) -> Result<PathBuf, JsonlError> {
    if path.is_absolute() {
        Ok(path.to_owned())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| JsonlError::io(path, JsonlOperation::ResolvePath, e))
    }
}

fn read(file: &mut File, path: &Path) -> Result<Vec<u8>, JsonlError> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| JsonlError::io(path, JsonlOperation::Read, e))?;
    Ok(bytes)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "durable directory synchronization is not implemented on this platform",
    ))
}

trait DurableWrite: Write + Send + Sync + std::fmt::Debug {
    fn synchronize(&self) -> io::Result<()>;
}

impl DurableWrite for File {
    fn synchronize(&self) -> io::Result<()> {
        self.sync_all()
    }
}

/// An owned async writer for one conversation. Attach it before execution;
/// the conversation supplies record identity, ordering, and recovery checks.
#[derive(Debug)]
pub struct JsonlWriter {
    file: Option<Box<dyn DurableWrite>>,
}

impl JsonlWriter {
    fn new(file: File) -> Self {
        Self {
            file: Some(Box::new(file)),
        }
    }
}

#[async_trait::async_trait]
impl HistoryWriter for JsonlWriter {
    async fn commit(&mut self, record: &HistoryRecord) -> Result<(), HistoryWriteError> {
        let failure = |phase, cause: String| HistoryWriteError { phase, cause };
        let bytes = encode_jsonl(std::slice::from_ref(record))
            .map_err(|e| failure(HistoryWritePhase::Serialize, e.to_string()))?;
        self.write_bytes(bytes).await
    }
}

impl JsonlWriter {
    async fn write_bytes(&mut self, bytes: Vec<u8>) -> Result<(), HistoryWriteError> {
        let failure = |phase, cause: String| HistoryWriteError { phase, cause };
        let mut file = self.file.take().ok_or_else(|| {
            failure(
                HistoryWritePhase::Append,
                "JSONL commit was interrupted; reconcile before reuse".into(),
            )
        })?;
        let (file, result) = tokio::task::spawn_blocking(move || {
            let result = (|| {
                file.write_all(&bytes)
                    .map_err(|e| failure(HistoryWritePhase::Append, e.to_string()))?;
                file.flush()
                    .map_err(|e| failure(HistoryWritePhase::Flush, e.to_string()))?;
                file.synchronize()
                    .map_err(|e| failure(HistoryWritePhase::Synchronize, e.to_string()))
            })();
            (file, result)
        })
        .await
        .map_err(|e| failure(HistoryWritePhase::Append, e.to_string()))?;
        self.file = Some(file);
        result
    }
}

#[cfg(test)]
mod tests;

/// Conversion preserves deferred file intent; only explicit resume prepares it.
impl From<Jsonl> for Conversation {
    fn from(loaded: Jsonl) -> Self {
        loaded.into_pending()
    }
}
