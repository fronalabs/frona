use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use frona_harness::inference::{
    Capabilities, InferenceError, Model, ModelAdapter, ModelOutput, ModelRequest, Usage,
    UsageReport, provider::StreamToken,
};
use rig_core::completion::{
    AssistantContent,
    message::{ToolCall, ToolFunction},
};
use serde_json::Value;
use tokio::sync::mpsc;

struct Script {
    outputs: Mutex<VecDeque<Result<ModelOutput, InferenceError>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}
#[async_trait]
impl ModelAdapter for Script {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tools: true,
            ..Capabilities::default()
        }
    }
    async fn generate(
        &self,
        request: ModelRequest,
        _: Option<mpsc::Sender<StreamToken>>,
    ) -> Result<ModelOutput, InferenceError> {
        self.requests.lock().unwrap().push(request);
        self.outputs
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call")
    }
}
pub(crate) fn model(
    outputs: Vec<Result<ModelOutput, InferenceError>>,
) -> (Model<'static>, Arc<Mutex<Vec<ModelRequest>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let model = Model::from_adapter(
        "local",
        "script",
        Script {
            outputs: Mutex::new(outputs.into()),
            requests: requests.clone(),
        },
    )
    .unwrap();
    (model, requests)
}
pub(crate) fn output(content: Vec<AssistantContent>) -> ModelOutput {
    ModelOutput::new(content, UsageReport::Reported(Usage::new().total_tokens(3)))
}
pub(crate) fn text(text: &str) -> ModelOutput {
    output(vec![AssistantContent::text(text)])
}
pub(crate) fn call(id: &str, name: &str, arguments: Value) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall::from_wire(
        id,
        ToolFunction::new(name.try_into().unwrap(), arguments),
    ))
}
