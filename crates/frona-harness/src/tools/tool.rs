//! Tool invocation contracts and typed results.

use async_trait::async_trait;
use rig_core::completion::request::ToolDefinition;
use serde::Serialize;
use serde_json::Value;

use super::ToolContext;
use crate::{
    harness::execution::ExecutionStop,
    inference::{InferenceError, ModelError},
};

pub use rig_core::completion::message::ToolResultContent as ToolContent;

pub type ToolFailure = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("tool failed: {0}")]
    Failed(#[source] ToolFailure),
    /// Ordinary unsuccessful output retaining rich model content and metadata.
    #[error("tool returned unsuccessful output")]
    Feedback(ToolOutput),
    #[error(transparent)]
    Stop(#[from] ExecutionStop),
}

impl ToolError {
    /// Wrap an ordinary error without demoting an already typed SDK stop.
    pub fn failed(error: impl Into<ToolFailure>) -> Self {
        match error.into().downcast::<Self>() {
            Ok(error) => *error,
            Err(error) => match error.downcast::<ExecutionStop>() {
                Ok(stop) => Self::Stop(*stop),
                Err(error) => match error.downcast::<ModelError>() {
                    Ok(error) => Self::from(*error),
                    Err(error) => match error.downcast::<InferenceError>() {
                        Ok(error) => Self::from(*error),
                        Err(error) => Self::Failed(error),
                    },
                },
            },
        }
    }
}

impl From<InferenceError> for ToolError {
    fn from(error: InferenceError) -> Self {
        match error.into_execution_stop() {
            Ok(stop) => Self::Stop(stop),
            Err(error) => Self::Failed(Box::new(error)),
        }
    }
}

impl From<ModelError> for ToolError {
    fn from(error: ModelError) -> Self {
        match error {
            ModelError::Provider(error) => error.into(),
            error => Self::Failed(Box::new(error)),
        }
    }
}

pub type ToolResult<T = ToolOutput> = Result<T, ToolError>;

/// A completed model observation or a request that suspends the owning turn.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolOutcome {
    Finished(ToolOutput),
    PendingInput { prompt: String, request: Value },
}

impl ToolOutcome {
    pub fn into_finished(self) -> ToolResult {
        match self {
            Self::Finished(output) => Ok(output),
            Self::PendingInput { .. } => Err(ToolError::failed(
                "external input requires a harness session",
            )),
        }
    }
}

/// Typed protocol content is retained unchanged, including image fields and
/// explicit JSON. Metadata is application-owned and is not model-facing text.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub content: Vec<ToolContent>,
    pub metadata: Value,
}

impl ToolOutput {
    pub fn content(content: Vec<ToolContent>) -> Self {
        Self {
            content,
            metadata: Value::Null,
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self::content(vec![ToolContent::Text(text.into().into())])
    }

    pub fn json(value: impl Serialize) -> Result<Self, ToolError> {
        let value = serde_json::to_value(value).map_err(ToolError::failed)?;
        Ok(Self::content(vec![ToolContent::Json { value }]))
    }

    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }
}

/// Ordinary serializable results become explicit JSON; a rich ToolOutput keeps
/// its native content and metadata instead of being serialized a second time.
pub trait IntoToolOutput {
    fn into_tool_output(self) -> ToolResult;
}

impl<T: Serialize> IntoToolOutput for T {
    fn into_tool_output(self) -> ToolResult {
        ToolOutput::json(self)
    }
}

impl IntoToolOutput for ToolOutput {
    fn into_tool_output(self) -> ToolResult {
        Ok(self)
    }
}

pub trait IntoToolOutcome {
    fn into_tool_outcome(self) -> ToolResult<ToolOutcome>;
}
impl<T: IntoToolOutput> IntoToolOutcome for T {
    fn into_tool_outcome(self) -> ToolResult<ToolOutcome> {
        self.into_tool_output().map(ToolOutcome::Finished)
    }
}
impl IntoToolOutcome for ToolOutcome {
    fn into_tool_outcome(self) -> ToolResult<ToolOutcome> {
        Ok(self)
    }
}

/// A tool may borrow mutable application state. Invocation lends a Send future
/// from &mut self; neither Sync nor static state is required.
#[async_trait]
pub trait Tool: Send {
    fn definition(&self) -> &ToolDefinition;
    async fn call(
        &mut self,
        arguments: Value,
        context: &ToolContext<'_>,
    ) -> ToolResult<ToolOutcome>;

    /// Attach a continuation to a closure-based tool. Its inputs come from session history.
    fn with_resume<F, Fut, O>(self, callback: F) -> impl Tool
    where
        Self: Sized,
        F: FnMut(Value, Value) -> Fut + Send,
        Fut: Future<Output = Result<O, ToolError>> + Send,
        O: IntoToolOutput,
    {
        Resumable {
            tool: self,
            callback,
        }
    }

    /// Handle a decision on the saved request. The original tool instance may have been dropped.
    async fn on_resume(
        &mut self,
        _request: Value,
        _answer: Value,
        _context: &ToolContext<'_>,
    ) -> ToolResult {
        Err(ToolError::failed("tool does not handle external input"))
    }
}

struct Resumable<T, F> {
    tool: T,
    callback: F,
}
#[async_trait]
impl<T: Tool, F, Fut, O> Tool for Resumable<T, F>
where
    F: FnMut(Value, Value) -> Fut + Send,
    Fut: Future<Output = Result<O, ToolError>> + Send,
    O: IntoToolOutput,
{
    fn definition(&self) -> &ToolDefinition {
        self.tool.definition()
    }
    async fn call(&mut self, args: Value, ctx: &ToolContext<'_>) -> ToolResult<ToolOutcome> {
        self.tool.call(args, ctx).await
    }
    async fn on_resume(
        &mut self,
        request: Value,
        answer: Value,
        _: &ToolContext<'_>,
    ) -> ToolResult {
        (self.callback)(request, answer).await?.into_tool_output()
    }
}
