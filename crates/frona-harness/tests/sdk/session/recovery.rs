use crate::support::session::{IdleModel, turn};
use frona_harness::{
    conversation::Conversation,
    inference::{ModelOutput, UsageReport},
    session::{PreparedContext, SessionHistory, TurnState},
};
use rig_core::completion::AssistantContent;
use rig_core::completion::message::{ToolCall, ToolFunction};
use serde_json::json;

#[cfg(feature = "jsonl")]
#[tokio::test]
async fn file_and_memory_resume_silently_with_independent_capabilities() {
    use frona_harness::{
        harness::{Harness, hooks::HarnessHook},
        persistence::{SessionHistoryReader, jsonl::JsonlSession},
        session::SessionHistoryError,
    };
    use std::sync::{Arc, Mutex};
    struct Adapter {
        history: SessionHistory,
        trace: Arc<Mutex<Vec<&'static str>>>,
    }
    #[async_trait::async_trait]
    impl SessionHistoryReader for Adapter {
        async fn load(&mut self) -> Result<SessionHistory, SessionHistoryError> {
            self.trace.lock().unwrap().push("load");
            Ok(self.history.clone())
        }
    }
    #[async_trait::async_trait]
    impl HarnessHook for Adapter {
        async fn on_open(
            &mut self,
            _: &frona_harness::harness::hooks::Event<frona_harness::harness::hooks::Opened>,
        ) -> frona_harness::harness::hooks::HookResult {
            self.trace.lock().unwrap().push("open");
            Ok(())
        }
    }
    let harness = Harness::new(
        frona_harness::inference::Model::from_adapter("test", "test", IdleModel).unwrap(),
    );
    let fresh = harness.session().start().await.unwrap();
    let history = fresh.history().await;
    let trace = Arc::new(Mutex::new(vec![]));
    let adapter = || Adapter {
        history: history.clone(),
        trace: trace.clone(),
    };
    harness.session().hook(adapter()).start().await.unwrap();
    harness.session().open_from(adapter()).await.unwrap();
    harness
        .session()
        .hook(adapter())
        .open_from(adapter())
        .await
        .unwrap();
    harness.session().open(adapter()).await.unwrap();
    harness
        .session()
        .hook(adapter())
        .open(adapter())
        .await
        .unwrap();
    assert_eq!(
        trace.lock().unwrap().as_slice(),
        ["open", "load", "load", "load", "load"]
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let first = harness
        .session()
        .hook(JsonlSession::create(&path).unwrap())
        .start()
        .await
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let reopened = harness
        .session()
        .open(JsonlSession::open(&path).await.unwrap())
        .await
        .unwrap();
    assert_eq!(first.id(), reopened.id());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[cfg(feature = "jsonl")]
#[tokio::test]
async fn session_continues_a_finished_legacy_prefix_and_preserves_bytes() {
    use frona_harness::{
        harness::Harness,
        persistence::jsonl::{Jsonl, JsonlSession},
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat");
    let harness = Harness::new(
        frona_harness::inference::Model::from_adapter("test", "test", IdleModel).unwrap(),
    );
    harness
        .run("old")
        .jsonl(Jsonl::create(&path).unwrap())
        .await
        .unwrap();
    let prefix = std::fs::read(&path).unwrap();
    let session = harness
        .session()
        .open(JsonlSession::open(&path).await.unwrap())
        .await
        .unwrap();
    let b = session.send("new").await.unwrap();
    assert_eq!(
        b.wait_until_finished().await.unwrap(),
        TurnState::Completed {
            answer: "done".into()
        }
    );
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.starts_with(&prefix));
    // Every fully written line is a recoverable input to the file reader.
    let copy = dir.path().join("prefix");
    let mut n = prefix.len();
    for line in bytes[prefix.len()..].split_inclusive(|b| *b == b'\n') {
        n += line.len();
        std::fs::write(&copy, &bytes[..n]).unwrap();
        let restored = harness
            .session()
            .open(JsonlSession::open(&copy).await.unwrap())
            .await
            .unwrap();
        let before = restored.history().await;
        if !before.turns.is_empty() {
            restored.resume().await.unwrap();
            let recovered = restored
                .turn(b.id())
                .await
                .unwrap()
                .wait_until_finished()
                .await
                .unwrap();
            assert_eq!(
                recovered,
                TurnState::Completed {
                    answer: "done".into()
                }
            );
            let recovered = restored.history().await;
            assert_eq!(recovered.turns.len(), 1);
            assert_eq!(recovered.response_owners.len(), 1);
            assert_eq!(
                recovered
                    .records
                    .iter()
                    .filter(|r| matches!(
                        r.event,
                        frona_harness::persistence::HistoryEvent::User { .. }
                    ))
                    .count(),
                1
            );
        }
    }
    let fresh = harness
        .session()
        .open(JsonlSession::open(&path).await.unwrap())
        .await
        .unwrap();
    assert_eq!(
        fresh
            .turn(b.id())
            .await
            .unwrap()
            .wait_until_finished()
            .await
            .unwrap(),
        b.wait_until_finished().await.unwrap()
    );
}

#[tokio::test]
async fn recovery_dispatches_only_calls_without_a_recorded_start() {
    use frona_harness::{
        harness::Harness,
        inference::Model,
        persistence::SessionHistoryReader,
        session::SessionHistoryError,
        tools::{ToolRegistry, tool},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct Source(SessionHistory);
    #[async_trait::async_trait]
    impl SessionHistoryReader for Source {
        async fn load(&mut self) -> Result<SessionHistory, SessionHistoryError> {
            Ok(self.0.clone())
        }
    }
    for started in [false, true] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let mut tools = ToolRegistry::default();
        tools
            .register(
                tool("deploy", "Deploy", move |_: serde_json::Value| {
                    count.fetch_add(1, Ordering::SeqCst);
                    async { Ok("deployment finished") }
                })
                .unwrap(),
            )
            .unwrap();
        let mut c = Conversation::new("A");
        let model = Model::from_adapter("test", "test", IdleModel).unwrap();
        let context = PreparedContext {
            summary: None,
            binding: model.config().as_str(),
            instructions: String::new(),
            tools: tools.definitions().cloned().collect(),
            schema: None,
            max_tokens: None,
            temperature: None,
        };
        let mut a = turn("A", 0, TurnState::Active);
        a.assistant_message_id = Some("answer".into());
        a.context = Some(context.clone());
        let proposed = c
            .record_response(
                ModelOutput::new(
                    vec![AssistantContent::ToolCall(ToolCall::from_wire(
                        "p",
                        ToolFunction::new("deploy".try_into().unwrap(), json!({})),
                    ))],
                    UsageReport::Unavailable,
                ),
                context.tools,
            )
            .await
            .unwrap();
        if started {
            c.start(&proposed.actions[0]).await.unwrap();
        }
        let mut saved = SessionHistory::empty(c.history()[0].conversation);
        saved.records = c.history().to_vec();
        saved.next_event_sequence = saved.records.len() as u64 + 3;
        saved.turns.push(a);
        saved.response_owners.push("A".into());
        let session = Harness::new(model)
            .session()
            .tools(tools)
            .open_from(Source(saved))
            .await
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        session.resume().await.unwrap();
        assert_eq!(
            session
                .turn("A")
                .await
                .unwrap()
                .wait_until_finished()
                .await
                .unwrap(),
            TurnState::Completed {
                answer: "done".into()
            }
        );
        assert_eq!(attempts.load(Ordering::SeqCst), usize::from(!started));
        let history = session.history().await;
        let replay = history.restore().await.unwrap().unwrap().conversation;
        assert_eq!(replay.responses()[0].actions()[0].invocation_ordinal(), 1);
        if started {
            let output = replay.responses()[0].actions()[0]
                .resolution()
                .unwrap()
                .output();
            assert!(
                serde_json::to_string(&output.content)
                    .unwrap()
                    .contains("outcome is unknown")
            );
        }
    }
}

#[tokio::test]
async fn recovery_keeps_a_parked_approval_and_pairs_its_interrupted_sibling() {
    use frona_harness::{
        harness::Harness,
        inference::Model,
        persistence::SessionHistoryReader,
        session::{SavedExternalRequest, SessionHistoryError},
    };
    struct Source(SessionHistory);
    #[async_trait::async_trait]
    impl SessionHistoryReader for Source {
        async fn load(&mut self) -> Result<SessionHistory, SessionHistoryError> {
            Ok(self.0.clone())
        }
    }
    let model = Model::from_adapter("test", "test", IdleModel).unwrap();
    let mut c = Conversation::new("A");
    let calls = ["deploy", "audit"].map(|name| {
        AssistantContent::ToolCall(ToolCall::from_wire(
            name,
            ToolFunction::new(name.try_into().unwrap(), json!({})),
        ))
    });
    let batch = c
        .record_response(
            ModelOutput::new(calls.to_vec(), UsageReport::Unavailable),
            vec![],
        )
        .await
        .unwrap();
    for action in &batch.actions {
        c.start(action).await.unwrap();
    }
    let origin = c.action_position(&batch.actions[0]).unwrap();
    let mut saved = SessionHistory::empty(origin.conversation);
    saved.records = c.history().to_vec();
    saved.next_event_sequence = saved.records.len() as u64 + 5;
    let mut active = turn(
        "A",
        0,
        TurnState::Suspended {
            request_id: "approval".into(),
        },
    );
    active.context = Some(PreparedContext {
        summary: None,
        binding: model.config().as_str(),
        instructions: String::new(),
        tools: vec![],
        schema: None,
        max_tokens: None,
        temperature: None,
    });
    active.assistant_message_id = Some("answer".into());
    saved.turns.push(active);
    saved.response_owners.push("A".into());
    saved.external_requests.push(SavedExternalRequest {
        id: "approval".into(),
        turn_id: "A".into(),
        origin,
        observation: origin,
        request: json!("deploy?"),
        prompt: "Deploy?".into(),
        result: None,
        decision: None,
        consumed: false,
        denied: false,
        revoked: false,
    });
    let mut legacy = serde_json::to_value(&saved.external_requests[0]).unwrap();
    legacy["decision"] = serde_json::Value::Null;
    assert!(
        serde_json::from_value::<SavedExternalRequest>(legacy)
            .unwrap()
            .decision
            .is_none()
    );
    for (decision, consumed) in [
        (None, false),
        (Some(json!(null)), false),
        (Some(json!(null)), true),
    ] {
        let mut request = saved.external_requests[0].clone();
        request.decision = decision.clone();
        request.consumed = consumed;
        let restored: SavedExternalRequest =
            serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
        assert_eq!(restored.decision, decision);
        assert_eq!(restored.consumed, consumed);
    }
    let session = Harness::new(model)
        .session()
        .open_from(Source(saved))
        .await
        .unwrap();
    session.resume().await.unwrap();
    let b = session.steer("show diff").await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), b.wait_until_finished())
        .await
        .unwrap()
        .unwrap();
    let history = session.history().await;
    assert!(matches!(
        history.turns[0].state,
        TurnState::Suspended { .. }
    ));
    let replay = history.restore().await.unwrap().unwrap().conversation;
    let slots = replay.responses()[0].actions();
    assert_eq!(
        slots[0].resolution().unwrap().output().metadata["running_execution"],
        history.call_id(origin)
    );
    assert!(
        serde_json::to_string(&slots[1].resolution().unwrap().output().content)
            .unwrap()
            .contains("outcome is unknown")
    );
    assert_eq!(slots[1].invocation_ordinal(), 1);

    // An exposed background tool can receive a decision after both turns end.
    let mut terminal = history;
    terminal.turns[0].state = TurnState::Redirected {
        to: b.id().to_owned(),
    };
    let request = &mut terminal.external_requests[0];
    request.denied = true;
    request.decision = Some(json!({"denied": "withdrawn"}));
    let restored = Harness::new(Model::from_adapter("test", "test", IdleModel).unwrap())
        .session()
        .open_from(Source(terminal))
        .await
        .unwrap();
    restored.resume().await.unwrap();
    assert!(restored.history().await.external_requests[0].consumed);
}

#[cfg(feature = "jsonl")]
#[tokio::test]
async fn two_pending_calls_resume_once_with_both_results_live_and_after_reopen() {
    use frona_harness::{
        harness::Harness,
        inference::{Model, ModelAdapter},
        persistence::jsonl::JsonlSession,
        session::TurnResult,
        tools::{Tool, ToolOutcome, ToolRegistry},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct Batch(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl ModelAdapter for Batch {
        fn capabilities(&self) -> frona_harness::inference::Capabilities {
            IdleModel.capabilities()
        }
        async fn generate(
            &self,
            request: frona_harness::inference::ModelRequest,
            _: Option<tokio::sync::mpsc::Sender<frona_harness::inference::provider::StreamToken>>,
        ) -> Result<ModelOutput, frona_harness::inference::InferenceError> {
            let content = match self.0.fetch_add(1, Ordering::SeqCst) {
                0 => ["first", "second"]
                    .into_iter()
                    .map(|id| {
                        AssistantContent::ToolCall(ToolCall::from_wire(
                            id,
                            ToolFunction::new("review".try_into().unwrap(), json!({"id":id})),
                        ))
                    })
                    .collect(),
                1 => {
                    let messages = serde_json::to_string(&request.messages).unwrap();
                    assert!(
                        messages.contains("first accepted") && messages.contains("second accepted")
                    );
                    assert!(
                        !messages.contains("running_execution")
                            && !messages.contains("execution_id")
                    );
                    vec![AssistantContent::text("done")]
                }
                _ => panic!("extra model call"),
            };
            Ok(ModelOutput::new(content, UsageReport::Unavailable))
        }
    }
    for reopen in [false, true] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let callbacks = Arc::new(AtomicUsize::new(0));
        let harness =
            Harness::new(Model::from_adapter("test", "batch", Batch(attempts.clone())).unwrap());
        let builder = || {
            let mut registry = ToolRegistry::default();
            let callbacks = callbacks.clone();
            registry
                .register(
                    frona_harness::tools::tool(
                        "review",
                        "Review",
                        |args: serde_json::Value| async move {
                            Ok(ToolOutcome::PendingInput {
                                prompt: "Review?".into(),
                                request: args,
                            })
                        },
                    )
                    .unwrap()
                    .with_resume(move |request, answer| {
                        callbacks.fetch_add(1, Ordering::SeqCst);
                        async move {
                            assert_eq!(answer, json!(true));
                            Ok(format!("{} accepted", request["id"].as_str().unwrap()))
                        }
                    }),
                )
                .unwrap();
            harness.session().tools(registry)
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session");
        let mut session = builder()
            .open(JsonlSession::create(&path).unwrap())
            .await
            .unwrap();
        let id = session.send("Review both").await.unwrap().id().to_owned();
        let mut events = session.events(0);
        let mut requests = Vec::new();
        while requests.len() < 2 {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.next())
                .await
                .unwrap()
                .unwrap();
            if let frona_harness::harness::hooks::HarnessEvent::Hitl(e) = event
                && matches!(
                    e.data.change,
                    frona_harness::harness::hooks::HitlChange::Requested { .. }
                )
            {
                requests.push(e.data.request_id);
            }
        }
        drop(events);
        for (index, request) in requests.iter().enumerate() {
            if reopen {
                session.dispose().await.unwrap();
                drop(session);
                session = builder()
                    .open(JsonlSession::open(&path).await.unwrap())
                    .await
                    .unwrap();
                session.resume().await.unwrap();
            }
            let turn = session.turn(&id).await.unwrap();
            let TurnResult::NeedsInput {
                requests: outstanding,
            } = tokio::time::timeout(std::time::Duration::from_secs(5), turn.wait())
                .await
                .unwrap()
                .unwrap()
            else {
                panic!("expected outstanding approvals")
            };
            assert_eq!(
                outstanding.iter().map(|r| &r.id).collect::<Vec<_>>(),
                requests[index..].iter().collect::<Vec<_>>()
            );
            assert!(outstanding.iter().all(|r| r.prompt == "Review?"
                && matches!(r.request["id"].as_str(), Some("first" | "second"))));
            assert!(futures::FutureExt::now_or_never(turn.wait_until_finished()).is_none());
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            session.resolve(request, json!(true)).await.unwrap();
            session.resolve(request, json!(true)).await.unwrap();
            assert_eq!(callbacks.load(Ordering::SeqCst), index + 1);
            if index == 0 {
                assert!(matches!(
                    session.turn(&id).await.unwrap().status().await.unwrap(),
                    TurnState::Suspended { .. }
                ));
            }
        }
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.turn(&id).await.unwrap().wait(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            outcome,
            TurnResult::Completed {
                answer: "done".into()
            }
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}
