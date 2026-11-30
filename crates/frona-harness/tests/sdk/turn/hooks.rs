use frona_harness::inference::{ModelOutput, UsageReport};
use rig_core::completion::message::{ToolCall, ToolFunction};
use serde_json::json;

#[derive(Debug)]
struct CountingHook {
    name: &'static str,
    seen: std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    fail_on_return: bool,
    fail: bool,
}
#[async_trait::async_trait]
impl frona_harness::harness::hooks::HarnessHook for CountingHook {
    fn name(&self) -> &str {
        self.name
    }
    async fn on_tool_call(
        &mut self,
        event: &frona_harness::harness::hooks::Event<frona_harness::harness::hooks::ToolStarted>,
    ) -> frona_harness::harness::hooks::HookResult {
        assert_eq!(event.data.call.proposal.function.name.as_str(), "count");
        self.seen.lock().unwrap().push(self.name);
        if self.fail && !self.fail_on_return {
            return Err("stop before dispatch".into());
        }
        Ok(())
    }
    async fn on_tool_result(
        &mut self,
        _: &frona_harness::harness::hooks::Event<frona_harness::harness::hooks::ToolObservation>,
    ) -> frona_harness::harness::hooks::HookResult {
        self.seen.lock().unwrap().push(self.name);
        if self.fail && self.fail_on_return {
            return Err("stop after dispatch".into());
        }
        Ok(())
    }
}
#[tokio::test]
async fn ordered_hooks_fail_the_call_at_the_effect_boundary() {
    use frona_harness::{harness::Harness, inference::Model, tools::tool};
    use rig_core::completion::AssistantContent;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    for after in [true, false] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let fired = Arc::new(AtomicUsize::new(0));
        let count = fired.clone();
        let hook = |name| CountingHook {
            name,
            seen: seen.clone(),
            fail_on_return: after,
            fail: name == "two",
        };
        let model = Model::from_adapter("test", "test", TestModel).unwrap();
        let run = Harness::new(model)
            .run("Count")
            .hooks(vec![Box::new(hook("one"))])
            .hook(hook("two"))
            .hooks(vec![Box::new(hook("three"))])
            .tool(
                tool("count", "count calls", move |_: serde_json::Value| {
                    count.fetch_add(1, Ordering::SeqCst);
                    async { Ok("done") }
                })
                .unwrap(),
            );
        let err = run.await.unwrap_err();
        assert!(err.to_string().contains("two"), "{err}");
        assert_eq!(fired.load(Ordering::SeqCst), usize::from(after));
        assert_eq!(
            *seen.lock().unwrap(),
            if after {
                vec!["one", "two", "three", "one", "two"]
            } else {
                vec!["one", "two"]
            }
        );
    }

    struct TestModel;
    #[async_trait::async_trait]
    impl frona_harness::inference::ModelAdapter for TestModel {
        fn capabilities(&self) -> frona_harness::inference::Capabilities {
            frona_harness::inference::Capabilities {
                tools: true,
                streaming: true,
                ..Default::default()
            }
        }
        async fn generate(
            &self,
            _: frona_harness::inference::ModelRequest,
            _: Option<tokio::sync::mpsc::Sender<frona_harness::inference::provider::StreamToken>>,
        ) -> Result<ModelOutput, frona_harness::inference::InferenceError> {
            Ok(ModelOutput::new(
                vec![AssistantContent::ToolCall(ToolCall::from_wire(
                    "call",
                    ToolFunction::new("count".try_into().unwrap(), json!({})),
                ))],
                UsageReport::Unavailable,
            ))
        }
    }
}
