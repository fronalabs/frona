//! Explicit bridge for runtime AgentTool implementations. This module owns the
//! identity dependency; the portable SDK tool module does not import it.

use async_trait::async_trait;
use base64::Engine;
use frona_harness::tools::{Tool, ToolContext, ToolError, ToolResult};
use rig_core::completion::message::{DocumentSourceKind, Image, ImageMediaType, MimeType};
use rig_core::completion::request::ToolDefinition;
use serde_json::Value;

use crate::{core::error::AppError, inference::request::InferenceContext};

use super::{AgentTool, ToolOutput};
use crate::{
    inference::{
        hitl::Hitl,
        tool_call::{TaskEvent, ToolStatus},
    },
    storage::Attachment,
};

/// Bind one advertised runtime tool function and its real context. Output
/// mapping is deliberately explicit: HITL/task/attachment/system-prompt effects
/// belong to the runtime integration and must not silently become plain text.
pub struct AgentToolAdapter<F, T, C> {
    tool: T,
    context: C,
    definition: ToolDefinition,
    map_output: F,
}

impl<F, T, C> AgentToolAdapter<F, T, C>
where
    F: FnMut(ToolOutput) -> ToolResult + Send,
    T: std::ops::Deref + Send,
    T::Target: AgentTool,
    C: std::ops::Deref<Target = InferenceContext> + Send,
{
    pub fn new(tool: T, context: C, name: &str, map_output: F) -> Result<Self, AppError> {
        let definition = tool
            .definitions()
            .into_iter()
            .find(|definition| definition.id == name)
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "tool '{}' does not advertise '{name}'",
                    tool.name()
                ))
            })?;
        Ok(Self {
            tool,
            context,
            definition: ToolDefinition {
                name: definition
                    .id
                    .try_into()
                    .map_err(|_| AppError::Validation("tool name cannot be empty".into()))?,
                description: definition.description,
                parameters: definition.parameters,
                annotations: Default::default(),
            },
            map_output,
        })
    }
}

#[async_trait]
impl<F, T, C> Tool for AgentToolAdapter<F, T, C>
where
    F: FnMut(ToolOutput) -> ToolResult + Send,
    T: std::ops::Deref + Send,
    T::Target: AgentTool,
    C: std::ops::Deref<Target = InferenceContext> + Send,
{
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    async fn call(
        &mut self,
        arguments: Value,
        context: &ToolContext<'_>,
    ) -> ToolResult<frona_harness::tools::ToolOutcome> {
        let output = self
            .tool
            .execute_controlled(&self.definition.name, arguments, &self.context, context)
            .await
            .map_err(legacy_error)?;
        (self.map_output)(output).map(frona_harness::tools::ToolOutcome::Finished)
    }
}

/// Convert model-facing text/images and success status only. Callers must first
/// handle or explicitly refuse host effects (attachments, HITL, task lifecycle,
/// pending external work and system-prompt changes); this pure conversion does
/// not interpret them or authorize dropping them.
pub fn content_result(output: &ToolOutput) -> ToolResult {
    let mut content = vec![frona_harness::tools::ToolContent::text(
        output.text_content(),
    )];
    for image in output.images() {
        content.push(frona_harness::tools::ToolContent::Image(Image {
            data: DocumentSourceKind::Base64(
                base64::engine::general_purpose::STANDARD.encode(&image.bytes),
            ),
            media_type: ImageMediaType::from_mime_type(&image.media_type),
            detail: None,
            native: None,
        }));
    }
    let result = frona_harness::tools::ToolOutput::content(content);
    if output.is_success() {
        Ok(result)
    } else {
        Err(ToolError::Feedback(result))
    }
}

/// Preserve controls when a runtime tool calls a portable nested operation.
pub fn runtime_error(error: ToolError) -> AppError {
    match error {
        ToolError::Stop(stop) => AppError::Inference(Box::new(
            frona_harness::inference::InferenceError::Stop(stop),
        )),
        ToolError::Failed(error) => AppError::Tool(error.to_string()),
        ToolError::Feedback(output) => AppError::Tool(format!("{output:?}")),
    }
}

/// Preserve terminal categories across legacy wrappers without text matching.
pub fn legacy_error(error: AppError) -> ToolError {
    fn terminal(error: &AppError) -> bool {
        match error {
            AppError::Inference(error) => error.is_terminal(),
            AppError::ToolExecution { source, .. } => terminal(source),
            _ => false,
        }
    }
    if !terminal(&error) {
        return ToolError::failed(error);
    }
    match error {
        AppError::Inference(error) => match error.into_execution_stop() {
            Ok(stop) => stop.into(),
            Err(error) => ToolError::failed(AppError::Inference(Box::new(error))),
        },
        AppError::ToolExecution { source, .. } => legacy_error(*source),
        error => ToolError::failed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frona_harness::{harness::execution::ExecutionStop, inference::InferenceError};

    #[test]
    fn wrapped_cancellation_keeps_control_semantics_without_string_matching() {
        let error = AppError::ToolExecution {
            tool_name: "nested".into(),
            source: Box::new(AppError::Inference(Box::new(InferenceError::Cancelled(
                "user stopped".into(),
            )))),
        };
        assert!(
            matches!(legacy_error(error), ToolError::Stop(ExecutionStop::Cancelled(reason)) if reason == "user stopped")
        );
        assert!(matches!(
            legacy_error(AppError::Tool("cancelled is just text".into())),
            ToolError::Failed(_)
        ));
        for stop in [
            ExecutionStop::BudgetExhausted(frona_harness::harness::budget::BudgetRefusal::Denied(
                "nested".into(),
            )),
            ExecutionStop::Storage("required history failed".into()),
        ] {
            let error = InferenceError::AllFallbacksFailed(vec![InferenceError::ModelFailed {
                provider: "test".into(),
                model: "test".into(),
                retry_count: 0,
                source: Box::new(InferenceError::Stop(stop)),
            }]);
            assert!(matches!(
                legacy_error(AppError::Inference(Box::new(error))),
                ToolError::Stop(_)
            ));
        }
        let wrapped = InferenceError::AllFallbacksFailed(vec![InferenceError::ModelFailed {
            provider: "test".into(),
            model: "test".into(),
            retry_count: 0,
            source: Box::new(InferenceError::Cancelled("nested cancellation".into())),
        }]);
        assert!(
            matches!(legacy_error(AppError::Inference(Box::new(wrapped))),
            ToolError::Stop(ExecutionStop::Cancelled(reason)) if reason == "nested cancellation")
        );
    }
}

/// Host effects travel with the SDK result and are committed by HistoryWriter,
/// including attachments and external waits. They never change model content.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolEffects {
    pub text: String,
    pub success: bool,
    pub duration_ms: u64,
    pub attachments: Vec<Attachment>,
    pub hitl: Option<Hitl>,
    pub task_event: Option<TaskEvent>,
    pub system_prompt: Option<String>,
    pub pending_external: bool,
}
impl ToolEffects {
    pub fn from_output(output: &ToolOutput, duration_ms: u64) -> Self {
        Self {
            text: output.text_content().into(),
            success: output.is_success(),
            duration_ms,
            attachments: output.attachments().to_vec(),
            hitl: output.hitl().cloned(),
            task_event: output.task_event().cloned(),
            system_prompt: output.system_prompt().map(str::to_owned),
            pending_external: output.is_pending_external(),
        }
    }
    pub fn pending(&self) -> bool {
        self.pending_external
            || self
                .hitl
                .as_ref()
                .is_some_and(|h| h.status == ToolStatus::Pending)
    }
    pub fn read(output: &frona_harness::tools::ToolOutput) -> Result<Option<Self>, AppError> {
        output
            .metadata
            .get("frona_effects")
            .map(|v| {
                serde_json::from_value(v.clone()).map_err(|e| AppError::Internal(e.to_string()))
            })
            .transpose()
    }
}

pub(crate) fn project_arguments(name: &str, mut arguments: Value) -> (Value, Option<String>) {
    // A submission is application data; every property belongs to its schema.
    if name == frona_harness::inference::provider::SUBMIT_TOOL_NAME {
        return (arguments, None);
    }
    let description = arguments
        .as_object_mut()
        .and_then(|o| o.remove("description"))
        .and_then(|v| v.as_str().map(str::to_owned));
    (arguments, description)
}
