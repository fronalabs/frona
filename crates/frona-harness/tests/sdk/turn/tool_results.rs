use crate::support::{
    model::{call, model, output, text},
    tools::add,
};
use serde_json::json;

#[tokio::test]
async fn standalone_and_session_turns_deliver_the_same_ordered_tool_results() {
    use frona_harness::{harness::Harness, session::TurnResult};
    use rig_core::message::{Message, UserContent};

    let calls = || {
        Ok(output(vec![
            call("first", "add", json!({"left":1,"right":2})),
            call("second", "add", json!({"left":3,"right":4})),
        ]))
    };
    let (model, requests) = model(vec![calls(), Ok(text("done")), calls(), Ok(text("done"))]);
    let harness = Harness::new(model);
    assert_eq!(harness.run("add").tool(add).await.unwrap(), "done");
    let session = harness.session().tool(add).start().await.unwrap();
    let turn = session.send("add").await.unwrap();
    assert_eq!(
        turn.wait().await.unwrap(),
        TurnResult::Completed {
            answer: "done".into()
        }
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for request in [&requests[1], &requests[3]] {
        let [
            Message::User { .. },
            Message::Assistant { .. },
            Message::User { content },
        ] = request.messages.as_slice()
        else {
            panic!("expected the input, assistant calls, then their batched results");
        };
        let results: Vec<_> = content
            .iter()
            .map(|item| {
                let UserContent::ToolResult(result) = item else {
                    panic!("expected tool result")
                };
                (result.call.to_string(), result.content.to_vec())
            })
            .collect();
        assert_eq!(
            results,
            [
                (
                    "first".into(),
                    vec![frona_harness::tools::ToolContent::Json { value: json!(3) }]
                ),
                (
                    "second".into(),
                    vec![frona_harness::tools::ToolContent::Json { value: json!(7) }]
                ),
            ]
        );
    }
}
