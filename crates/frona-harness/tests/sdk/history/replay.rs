use crate::support::session::turn;
use frona_harness::{
    conversation::{ActionResolution, Conversation},
    inference::{ModelOutput, UsageReport},
    session::{PreparedContext, SessionHistory, TurnState},
    tools::ToolOutput,
};
use rig_core::completion::AssistantContent;
use rig_core::completion::message::{Reasoning, ToolCall, ToolFunction, UserContent};
use serde_json::json;

#[tokio::test]
async fn restores_the_next_request_with_signed_duplicate_calls_and_two_steers() {
    let mut live = Conversation::new("A");
    let mut items = vec![
        AssistantContent::Reasoning(Reasoning::new("thinking"))
            .with_native(json!({"signature":"opaque"})),
    ];
    for name in ["read", "compile"] {
        items.push(AssistantContent::ToolCall(ToolCall::from_wire(
            "duplicate",
            ToolFunction::new(name.try_into().unwrap(), json!({})),
        )));
    }
    let actions = live
        .record_response(ModelOutput::new(items, UsageReport::Unavailable), vec![])
        .await
        .unwrap()
        .actions;
    let compiler_position = live.action_position(&actions[1]).unwrap();
    for (call, result) in actions.iter().zip([
        ActionResolution::Result(ToolOutput::text("contents")),
        frona_harness::tools::ToolWait::Running("42".into())
            .resolution()
            .unwrap(),
    ]) {
        live.start(call).await.unwrap();
        live.resolve(call, result).await.unwrap();
    }
    let b = live.messages().len();
    live.push_user(vec![UserContent::text("B")]).await.unwrap();
    live.push_user(vec![UserContent::text("C")]).await.unwrap();
    let ctx = PreparedContext {
        summary: None,
        binding: "test".into(),
        instructions: "Use the new scope".into(),
        tools: vec![],
        schema: None,
        max_tokens: Some(80),
        temperature: Some(0.1),
    };
    let before = ctx.request(&live).unwrap();
    let mut a = turn("A", 0, TurnState::Redirected { to: "B".into() });
    a.assistant_message_id = Some("answer-a".into());
    a.context = Some(ctx.clone());
    let mut c = turn("C", b + 1, TurnState::Active);
    c.context = Some(ctx.clone());
    let mut history = SessionHistory::empty(live.history()[0].conversation);
    history.turns = vec![a, turn("B", b, TurnState::Redirected { to: "C".into() }), c];
    history.records = live.history().to_vec();
    history.next_event_sequence = 30;
    history
        .call_bindings
        .push(frona_harness::session::CallBinding {
            position: compiler_position,
            id: "42".into(),
        });
    history.response_owners.push("A".into());
    let bytes = serde_json::to_vec(&history).unwrap();
    let loaded: SessionHistory = serde_json::from_slice(&bytes).unwrap();
    let replay = loaded.restore().await.unwrap().unwrap();
    let result = replay.conversation.responses()[0].actions()[1]
        .resolution()
        .unwrap()
        .output();
    assert_eq!(
        result.metadata["running_execution"],
        loaded.call_id(history.call_bindings[0].position)
    );
    let after = loaded
        .turns
        .last()
        .unwrap()
        .context
        .as_ref()
        .unwrap()
        .request(&replay.conversation)
        .unwrap();
    assert_eq!(before.messages, after.messages);
    assert_eq!(before.system, after.system);
    assert_eq!(before.max_tokens, after.max_tokens);
    assert_eq!(before.temperature, after.temperature);
    history.response_owners.clear();
    assert!(history.restore().await.is_err());
    history.turns.clear();
    assert!(history.restore().await.is_err());
}
