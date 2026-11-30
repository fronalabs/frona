use crate::support::session::IdleModel;
use frona_harness::{
    inference::{ModelOutput, UsageReport},
    session::{SessionHistory, TurnResult, TurnState},
};
use rig_core::completion::AssistantContent;
use rig_core::completion::message::{ToolCall, ToolFunction};
use serde_json::json;

#[tokio::test]
async fn approval_starts_deployment_during_diff_and_wakes_its_original_turn_once() {
    use frona_harness::{
        harness::Harness,
        inference::{Capabilities, Model, ModelAdapter, ModelRequest},
        tools::{Tool, ToolOutcome, ToolRegistry},
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;
    struct DeployModel {
        step: AtomicUsize,
        streaming: Arc<Notify>,
        release: Arc<Notify>,
        handle: Arc<Mutex<String>>,
    }
    #[async_trait::async_trait]
    impl ModelAdapter for DeployModel {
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
                0 => call("deploy", json!({})),
                1 => {
                    assert!(
                        serde_json::to_string(&request.messages)
                            .unwrap()
                            .contains("execution_id")
                    );
                    call("diff", json!({}))
                }
                2 => {
                    assert!(
                        serde_json::to_string(&request.messages)
                            .unwrap()
                            .contains("actual diff")
                    );
                    self.streaming.notify_one();
                    self.release.notified().await;
                    AssistantContent::text("diff")
                }
                3 => {
                    let id = self.handle.lock().unwrap().clone();
                    assert!(request.system.contains(&id));
                    call("wait", json!({"id":id}))
                }
                4 => {
                    assert!(
                        serde_json::to_string(&request.messages)
                            .unwrap()
                            .contains("deployed")
                    );
                    AssistantContent::text("deployment succeeded")
                }
                _ => panic!("duplicate model resume"),
            };
            Ok(ModelOutput::new(vec![content], UsageReport::Unavailable))
        }
    }
    let (streaming, release, started) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
    );
    let handle = Arc::new(Mutex::new(String::new()));
    let model = Model::from_adapter(
        "test",
        "test",
        DeployModel {
            step: AtomicUsize::new(0),
            streaming: streaming.clone(),
            release: release.clone(),
            handle: handle.clone(),
        },
    )
    .unwrap();
    let mut tools = ToolRegistry::default();
    tools
        .register(
            frona_harness::tools::tool("diff", "Show diff", |_: serde_json::Value| async {
                Ok("actual diff")
            })
            .unwrap(),
        )
        .unwrap();
    let dispatch = started.clone();
    tools
        .register(
            frona_harness::tools::tool("deploy", "Deploy", |_: serde_json::Value| async {
                Ok(ToolOutcome::PendingInput {
                    prompt: "Deploy?".into(),
                    request: json!({"deploy":"prod"}),
                })
            })
            .unwrap()
            .with_resume(move |request, answer| {
                let dispatch = dispatch.clone();
                async move {
                    assert_eq!(request, json!({"deploy":"prod"}));
                    assert_eq!(answer, json!(true));
                    dispatch.notify_one();
                    Ok("deployed")
                }
            }),
        )
        .unwrap();
    let builder = Harness::new(model)
        .session()
        .max_concurrent_tool_calls(1.try_into().unwrap())
        .tools(tools);
    #[cfg(feature = "jsonl")]
    let dir = tempfile::tempdir().unwrap();
    #[cfg(feature = "jsonl")]
    let builder = builder.hook(
        frona_harness::persistence::jsonl::JsonlSession::create(dir.path().join("live")).unwrap(),
    );
    let session = builder.start().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let a = session.send("Deploy").await.unwrap();
        let mut feed = session.events(0);
        let mut prefix = SessionHistory::empty(session.id());
        let id = loop {
            let event = feed.next().await.unwrap();
            prefix.apply(&event).unwrap();
            if let frona_harness::harness::hooks::HarnessEvent::Hitl(event) = event
                && matches!(
                    event.data.change,
                    frona_harness::harness::hooks::HitlChange::Requested { .. }
                )
            {
                break event.data.request_id;
            }
        };
        // A journal can end at the approval event, before the next turn event.
        assert_eq!(
            prefix.turns[0].state,
            TurnState::Suspended {
                request_id: id.clone()
            }
        );
        assert_eq!(prefix.external_requests[0].id, id);
        prefix.restore().await.unwrap();
        let b = session.send("Show diff").await.unwrap();
        streaming.notified().await;
        assert!(matches!(
            a.status().await.unwrap(),
            TurnState::Suspended { .. }
        ));
        let history = session.history().await;
        *handle.lock().unwrap() = history.call_id(history.external_requests[0].origin);
        let restart_snapshot = history;
        #[cfg(feature = "jsonl")]
        std::fs::copy(dir.path().join("live"), dir.path().join("offline")).unwrap();
        let (first, second) = tokio::join!(
            session.resolve(&id, json!(true)),
            session.resolve(&id, json!(true))
        );
        first.unwrap();
        second.unwrap();
        assert!(session.resolve(&id, json!(false)).await.is_err());
        started.notified().await;
        release.notify_one();
        assert_eq!(
            b.wait_until_finished().await.unwrap(),
            TurnState::Completed {
                answer: "diff".into()
            }
        );
        assert_eq!(
            a.wait_until_finished().await.unwrap(),
            TurnState::Completed {
                answer: "deployment succeeded".into()
            }
        );
        let history = session.history().await;
        assert_eq!(
            history.response_owners,
            [a.id(), b.id(), b.id(), a.id(), a.id()]
        );
        history.restore().await.unwrap();

        struct Source(SessionHistory);
        #[async_trait::async_trait]
        impl frona_harness::persistence::SessionHistoryReader for Source {
            async fn load(
                &mut self,
            ) -> Result<SessionHistory, frona_harness::session::SessionHistoryError> {
                Ok(self.0.clone())
            }
        }
        struct RestoreHost {
            model: Model<'static>,
            dispatches: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl frona_harness::session::TurnHost for RestoreHost {
            async fn prepare(
                &self,
                _: frona_harness::session::TurnPreparation<'_>,
            ) -> Result<frona_harness::session::PreparedInput, frona_harness::session::SessionError>
            {
                let mut registry = ToolRegistry::default();
                let count = self.dispatches.clone();
                registry
                    .register(
                        frona_harness::tools::tool(
                            "deploy",
                            "deploy",
                            |_: serde_json::Value| async {
                                panic!("original deployment must never be replayed");
                                #[allow(unreachable_code)]
                                Ok(())
                            },
                        )
                        .unwrap()
                        .with_resume(move |request, decision| {
                            assert_eq!(request, json!({"deploy":"prod"}));
                            assert_eq!(decision, json!(true));
                            count.fetch_add(1, Ordering::SeqCst);
                            async { Ok("deployed") }
                        }),
                    )
                    .unwrap();
                Ok(frona_harness::session::PreparedInput::Model(Box::new(
                    frona_harness::session::PreparedTurn::new(
                        self.model.clone(),
                        registry,
                        Arc::new(frona_harness::harness::budget::DefaultBudget::default()),
                    ),
                )))
            }
        }
        let reboot_model = Model::from_adapter(
            "test",
            "test",
            DeployModel {
                step: AtomicUsize::new(2),
                streaming: streaming.clone(),
                release: release.clone(),
                handle: handle.clone(),
            },
        )
        .unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        // Record the decision with history alone, before any worker is recovered.
        let builder =
            Harness::new(Model::from_adapter("test", "test", IdleModel).unwrap()).session();
        #[cfg(feature = "jsonl")]
        let offline = builder
            .open(
                frona_harness::persistence::jsonl::JsonlSession::open(dir.path().join("offline"))
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
        #[cfg(not(feature = "jsonl"))]
        let offline = builder
            .open_from(Source(restart_snapshot.clone()))
            .await
            .unwrap();
        offline.resolve(&id, json!(true)).await.unwrap();
        let approved = offline.history().await;
        assert_eq!(approved.external_requests[0].decision, Some(json!(true)));
        assert!(!approved.external_requests[0].consumed);
        assert!(offline.resolve(&id, json!(false)).await.is_err());
        let builder = Harness::new(reboot_model.clone())
            .session()
            .host(RestoreHost {
                model: reboot_model,
                dispatches: count.clone(),
            });
        #[cfg(feature = "jsonl")]
        let reboot = builder
            .open(
                frona_harness::persistence::jsonl::JsonlSession::open(dir.path().join("offline"))
                    .await
                    .unwrap(),
            )
            .await
            .unwrap();
        #[cfg(not(feature = "jsonl"))]
        let reboot = builder.open_from(Source(approved)).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 0);
        reboot.resume().await.unwrap();
        release.notify_one();
        assert!(matches!(
            reboot
                .turn(b.id())
                .await
                .unwrap()
                .wait_until_finished()
                .await
                .unwrap(),
            TurnState::Completed { .. }
        ));

        reboot.resolve(&id, json!(true)).await.unwrap();
        reboot.resolve(&id, json!(true)).await.unwrap();
        assert_eq!(
            reboot
                .turn(a.id())
                .await
                .unwrap()
                .wait_until_finished()
                .await
                .unwrap(),
            a.wait_until_finished().await.unwrap()
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        reboot.history().await.restore().await.unwrap();

        // Denial after restart is terminal feedback and has no host callback.
        let denied = Harness::new(Model::from_adapter("test", "test", IdleModel).unwrap())
            .session()
            .open_from(Source(restart_snapshot))
            .await
            .unwrap();
        denied.resume().await.unwrap();
        denied
            .turn(b.id())
            .await
            .unwrap()
            .wait_until_finished()
            .await
            .unwrap();
        denied
            .deny(&id, "deployment declined".into())
            .await
            .unwrap();
        denied
            .deny(&id, "deployment declined".into())
            .await
            .unwrap();
        assert!(denied.resolve(&id, json!(true)).await.is_err());
        denied
            .turn(a.id())
            .await
            .unwrap()
            .wait_until_finished()
            .await
            .unwrap();
        let saved = denied.history().await;
        assert!(saved.external_requests[0].denied && saved.external_requests[0].consumed);
        saved.restore().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn wait_in_b_owns_an_approval_from_a_background_tool_in_a() {
    use frona_harness::{
        harness::Harness,
        inference::{Capabilities, Model, ModelAdapter, ModelRequest},
        tools::{Tool, ToolOutcome, ToolRegistry},
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;
    struct Script {
        step: AtomicUsize,
        id: Arc<Mutex<String>>,
    }
    #[async_trait::async_trait]
    impl ModelAdapter for Script {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                tools: true,
                ..Default::default()
            }
        }
        async fn generate(
            &self,
            _: ModelRequest,
            _: Option<tokio::sync::mpsc::Sender<frona_harness::inference::provider::StreamToken>>,
        ) -> Result<ModelOutput, frona_harness::inference::InferenceError> {
            let call = |name: &str, args| {
                AssistantContent::ToolCall(ToolCall::from_wire(
                    name,
                    ToolFunction::new(name.try_into().unwrap(), args),
                ))
            };
            let next = match self.step.fetch_add(1, Ordering::SeqCst) {
                0 => call("compile", json!({})),
                1 => call("wait", json!({"id":self.id.lock().unwrap().clone()})),
                2 => AssistantContent::text("finished"),
                _ => panic!("extra turn"),
            };
            Ok(ModelOutput::new(vec![next], UsageReport::Unavailable))
        }
    }
    let handle = Arc::new(Mutex::new(String::new()));
    let model = Model::from_adapter(
        "test",
        "test",
        Script {
            step: AtomicUsize::new(0),
            id: handle.clone(),
        },
    )
    .unwrap();
    let release = Arc::new(Notify::new());
    let signal = release.clone();
    let mut tools = ToolRegistry::default();
    tools
        .register(
            frona_harness::tools::tool("compile", "compile", move |_: serde_json::Value| {
                let signal = signal.clone();
                async move {
                    signal.notified().await;
                    Ok(ToolOutcome::PendingInput {
                        prompt: "Authorize upload?".into(),
                        request: json!("upload"),
                    })
                }
            })
            .unwrap()
            .with_resume(|_, _| async { Ok("uploaded") }),
        )
        .unwrap();
    let session = Harness::new(model)
        .session()
        .tools(tools)
        .start()
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut events = session.events(0);
        let a = session.send("build").await.unwrap();
        let origin = loop {
            if let frona_harness::harness::hooks::HarnessEvent::ToolCall(e) =
                events.next().await.unwrap()
            {
                break e.data.call;
            }
        };
        *handle.lock().unwrap() = origin.id;
        let b = session.steer("monitor the build").await.unwrap();
        let observing = loop {
            if let frona_harness::harness::hooks::HarnessEvent::ToolCall(e) =
                events.next().await.unwrap()
            {
                break e.data.call;
            }
        };
        release.notify_one();
        let TurnResult::NeedsInput { requests } = b.wait().await.unwrap() else {
            panic!("the observing turn must present the approval");
        };
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].prompt, "Authorize upload?");
        assert_eq!(requests[0].request, json!("upload"));
        session.resolve(&requests[0].id, json!(true)).await.unwrap();
        assert_eq!(
            a.wait_until_finished().await.unwrap(),
            TurnState::Redirected { to: b.id().into() }
        );
        assert_eq!(
            b.wait_until_finished().await.unwrap(),
            TurnState::Completed {
                answer: "finished".into()
            }
        );
        let history = session.history().await;
        assert_eq!(history.external_requests[0].origin, origin.position);
        assert_eq!(history.external_requests[0].observation, observing.position);
        history.restore().await.unwrap();
    })
    .await
    .unwrap();
}
