use crate::{conversation::ConversationError, harness::execution::ExecutionStop};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecoveryError {
    #[error("history is already completed; recovery cannot recreate an application result")]
    AlreadyCompleted,
    #[error("interrupted tool '{name}' has no restored implementation")]
    MissingTool { name: String },
    #[error("interrupted tool '{name}' was not offered for its recorded request")]
    UnofferedTool { name: String },
    #[error("recovery requires a new, unfinished execution report")]
    FinalizedReport,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolDispatchError {
    #[error(transparent)]
    Conversation(ConversationError),
    #[error("submission actions require submission resolution, not tool dispatch")]
    Submission,
    #[error(transparent)]
    Recovery(#[from] RecoveryError),
    #[error("application tool hook failed: {0}")]
    ToolHook(String),
    #[error(transparent)]
    Stop(#[from] ExecutionStop),
}

impl From<ConversationError> for ToolDispatchError {
    fn from(error: ConversationError) -> Self {
        match error {
            ConversationError::Storage(failure) => {
                Self::Stop(ExecutionStop::Storage(Box::new((*failure).clone())))
            }
            error => Self::Conversation(error),
        }
    }
}
