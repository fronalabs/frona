//! A deterministic application-owned client, used only by these examples.
//! See the rig example for a provider-backed model.
#![allow(dead_code)] // Each example uses a different subset of this small fixture.

use async_trait::async_trait;
use frona_harness::inference::{
    Capabilities, InferenceError, Model, ModelAdapter, ModelError, ModelOutput, ModelRequest,
    Usage, UsageReport, provider::StreamToken,
};
use rig_core::completion::{
    AssistantContent,
    message::{ToolCall, ToolFunction},
};
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Mutex};
use tokio::sync::mpsc;

struct LocalClient<F>(Mutex<F>);

#[async_trait]
impl<F> ModelAdapter for LocalClient<F>
where
    F: FnMut(ModelRequest) -> Result<ModelOutput, InferenceError> + Send + 'static,
{
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tools: true,
            streaming: true,
            ..Default::default()
        }
    }

    async fn generate(
        &self,
        request: ModelRequest,
        tokens: Option<mpsc::Sender<StreamToken>>,
    ) -> Result<ModelOutput, InferenceError> {
        let output = self.0.lock().unwrap()(request)?;
        if let Some(tokens) = tokens {
            for content in &output.content {
                if let AssistantContent::Text(text) = content {
                    // Observation is optional: a disconnected observer is not a failure.
                    let _ = tokens.send(StreamToken::Text(text.text.clone())).await;
                }
            }
        }
        Ok(output)
    }
}

pub(super) fn model(outputs: Vec<ModelOutput>) -> Result<Model<'static>, ModelError> {
    let mut outputs = VecDeque::from(outputs);
    respond_with(move |_| {
        outputs.pop_front().ok_or_else(|| {
            InferenceError::InferenceFailed("example exhausted its scripted responses".into())
        })
    })
}

pub(super) fn respond_with(
    respond: impl FnMut(ModelRequest) -> Result<ModelOutput, InferenceError> + Send + 'static,
) -> Result<Model<'static>, ModelError> {
    Model::from_adapter("example", "local", LocalClient(Mutex::new(respond)))
}

fn tool_call(name: &str, arguments: Value) -> ModelOutput {
    output(vec![call(name, name, arguments)])
}

pub(super) fn output(content: Vec<AssistantContent>) -> ModelOutput {
    // The fixture knows its accounting value. Real adapters must report provenance honestly.
    ModelOutput::new(content, UsageReport::Reported(Usage::new().total_tokens(3)))
}

pub(super) fn text(value: &str) -> ModelOutput {
    output(vec![AssistantContent::text(value)])
}

pub(super) fn call(id: &str, name: &str, arguments: Value) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall::from_wire(
        id,
        ToolFunction::new(name.try_into().unwrap(), arguments),
    ))
}

fn submission(arguments: Value) -> ModelOutput {
    output(vec![call("answer", "submit", arguments)])
}

/// Text and string-valued JSON tool results, in model-visible transcript order.
fn tool_results(request: &ModelRequest) -> Vec<&str> {
    use frona_harness::tools::ToolContent;
    use rig_core::message::{Message, UserContent};
    let mut values = Vec::new();
    for message in &request.messages {
        let Message::User { content } = message else {
            continue;
        };
        for item in content {
            let UserContent::ToolResult(result) = item else {
                continue;
            };
            for part in &result.content {
                match part {
                    ToolContent::Text(text) => values.push(text.text.as_str()),
                    ToolContent::Json {
                        value: Value::String(text),
                    } => values.push(text.as_str()),
                    _ => {}
                }
            }
        }
    }
    values
}

/// Simulate a provider that checks both tools and follows the compiler handle it receives.
pub fn build_model() -> Result<Model<'static>, ModelError> {
    respond_with(move |request| {
        let results = tool_results(&request);
        let Some(last) = results.last() else {
            return Ok(output(vec![
                call("manifest", "check_manifest", json!({})),
                call("build", "compile", json!({})),
            ]));
        };
        if let Ok(running) = serde_json::from_str::<Value>(last)
            && let Some(id) = running.get("execution_id")
        {
            let cancel = request.messages.iter().any(|message| {
                matches!(message, rig_core::message::Message::User { content } if content.iter().any(|item|
                    matches!(item, rig_core::message::UserContent::Text(text) if text.text.contains("cancel"))))
            });
            return Ok(tool_call(
                if cancel { "cancel" } else { "wait" },
                json!({"id":id}),
            ));
        }
        Ok(text(last))
    })
}

pub fn demo_chat_model() -> Result<Model<'static>, ModelError> {
    model(vec![
        text("Hello"),
        submission(json!({"title":"Notes"})),
        text("I’ll remember the title Notes."),
        text("Notes"),
    ])
}

pub fn editor_model() -> Result<Model<'static>, ModelError> {
    model(vec![text("We finished the review.")])
}

pub fn research_model() -> Result<Model<'static>, ModelError> {
    model(vec![text("A researched fact")])
}

pub fn research_agent_model() -> Result<Model<'static>, ModelError> {
    model(vec![
        tool_call("research", json!({"question":"Research the question"})),
        text("Answer based on the researched fact"),
    ])
}

pub fn release_notes_model() -> Result<Model<'static>, ModelError> {
    model(vec![
        text("The release fixes the login bug."),
        text("Release notes"),
    ])
}

pub fn progress_model() -> Result<Model<'static>, ModelError> {
    model(vec![text("A complete answer")])
}

pub fn title_revision_model() -> Result<Model<'static>, ModelError> {
    model(vec![
        submission(json!({"title":""})),
        submission(json!({"title":"  A useful title  "})),
    ])
}

pub fn title_review_model() -> Result<Model<'static>, ModelError> {
    model(vec![submission(json!({"title":"Candidate"}))])
}

pub fn publish_model() -> Result<Model<'static>, ModelError> {
    respond_with(|request| {
        Ok(match tool_results(&request).last() {
            None => tool_call("publish", json!({})),
            Some(result) => text(result),
        })
    })
}

pub fn notes_model() -> Result<Model<'static>, ModelError> {
    model(vec![
        tool_call("read", json!({"path":"notes.txt"})),
        text("The notes contain one example sentence"),
    ])
}

pub fn lookup_model() -> Result<Model<'static>, ModelError> {
    model(vec![output(vec![
        call("one", "lookup", json!({"key":"public"})),
        call("two", "lookup", json!({"key":"private"})),
    ])])
}

pub fn summary_model() -> Result<Model<'static>, ModelError> {
    model(vec![text("Used only the permitted record")])
}

pub fn arithmetic_model() -> Result<Model<'static>, ModelError> {
    model(vec![
        output(vec![
            call("sum", "add", json!({"left":2,"right":3})),
            call("trace", "identify", json!({"prefix":"operation"})),
        ]),
        text("The sum is 5"),
    ])
}

pub fn project_chat_model() -> Result<Model<'static>, ModelError> {
    model(vec![text("The project is Frona."), text("Frona.")])
}
