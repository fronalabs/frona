use frona_harness::{
    inference::{ModelOutput, UsageReport},
    session::{TurnResult, TurnState},
};
use rig_core::completion::AssistantContent;
use rig_core::completion::message::{ToolCall, ToolFunction};
use serde_json::json;

/// Stop during the generation following a hybrid batch must leave its published
/// compiler running, even when Stop addresses the turn that started the compiler.
#[tokio::test(start_paused = true)]
async fn stop_preserves_a_compiler_published_by_the_same_turn() {
    use frona_harness::{
        harness::Harness,
        inference::{Capabilities, Model, ModelAdapter, ModelRequest},
        tools::{ToolRegistry, tool},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;

    struct CompilerModel {
        step: AtomicUsize,
        generating: Arc<Notify>,
        handle: Arc<std::sync::Mutex<String>>,
    }
    #[async_trait::async_trait]
    impl ModelAdapter for CompilerModel {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                tools: true,
                ..Default::default()
            }
        }
        async fn generate(
            &self,
            request: ModelRequest,
            _: Option<tokio::sync::mpsc::Sender<frona_harness::inference::provider::StreamToken>>,
        ) -> Result<ModelOutput, frona_harness::inference::InferenceError> {
            let call = |name: &str, args| {
                AssistantContent::ToolCall(ToolCall::from_wire(
                    name,
                    ToolFunction::new(name.try_into().unwrap(), args),
                ))
            };
            let content = match self.step.fetch_add(1, Ordering::SeqCst) {
                0 => vec![call("fast", json!({})), call("compile", json!({}))],
                1 => {
                    self.generating.notify_one();
                    return std::future::pending().await;
                }
                2 => vec![call(
                    "wait",
                    json!({"id":self.handle.lock().unwrap().clone()}),
                )],
                _ => {
                    assert!(
                        serde_json::to_string(&request.messages)
                            .unwrap()
                            .contains("compiler finished")
                    );
                    vec![AssistantContent::text("build passed")]
                }
            };
            Ok(ModelOutput::new(content, UsageReport::Unavailable))
        }
    }
    let generating = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let handle = Arc::new(std::sync::Mutex::new(String::new()));
    let harness = Harness::new(
        Model::from_adapter(
            "test",
            "test",
            CompilerModel {
                step: AtomicUsize::new(0),
                generating: generating.clone(),
                handle: handle.clone(),
            },
        )
        .unwrap(),
    );
    let mut tools = ToolRegistry::default();
    tools
        .register(tool("fast", "read", |_: serde_json::Value| async { Ok("ok") }).unwrap())
        .unwrap();
    let release = finish.clone();
    tools
        .register(
            tool("compile", "compile", move |_: serde_json::Value| {
                let release = release.clone();
                async move {
                    release.notified().await;
                    Ok("compiler finished")
                }
            })
            .unwrap(),
        )
        .unwrap();
    let session = harness.session().tools(tools).start().await.unwrap();
    let build = session.send("build").await.unwrap();
    generating.notified().await;
    let history = session.history().await;
    *handle.lock().unwrap() = history
        .records
        .iter()
        .find_map(|r| match &r.event {
            frona_harness::persistence::HistoryEvent::ActionResolved { resolution, .. } => {
                resolution
                    .output()
                    .metadata
                    .get("running_execution")?
                    .as_str()
                    .map(str::to_owned)
            }
            _ => None,
        })
        .unwrap();
    session.cancel_turn(build.id()).await.unwrap();
    assert_eq!(build.wait().await.unwrap(), TurnResult::Cancelled);
    finish.notify_one();
    assert_eq!(
        session
            .send("check compiler")
            .await
            .unwrap()
            .wait_until_finished()
            .await
            .unwrap(),
        TurnState::Completed {
            answer: "build passed".into()
        }
    );
}
