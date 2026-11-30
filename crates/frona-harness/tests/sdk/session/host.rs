use crate::support::session::IdleModel;
use frona_harness::session::{TurnResult, TurnState};

#[tokio::test]
async fn host_commands_and_preparation_failures_have_turn_local_outcomes() {
    use frona_harness::{
        harness::Harness,
        inference::Model,
        session::{PreparedInput, SessionError, TurnHost, TurnPreparation},
    };
    struct Commands;
    #[async_trait::async_trait]
    impl TurnHost for Commands {
        async fn prepare(&self, input: TurnPreparation<'_>) -> Result<PreparedInput, SessionError> {
            match input.turn.request_id.as_str() {
                "fail" => Err(SessionError::Conflict("agent unavailable".into())),
                "clear" => Ok(PreparedInput::CommandHandled {
                    command: "clear".into(),
                }),
                _ => Ok(PreparedInput::Reply {
                    text: "switched agent".into(),
                    command: Some("switch".into()),
                }),
            }
        }
    }
    let harness = Harness::new(Model::from_adapter("test", "test", IdleModel).unwrap());
    let session = harness.session().host(Commands).start().await.unwrap();
    let mut turns = vec![];
    for command in ["fail", "switch", "clear"] {
        turns.push(
            session
                .queue(frona_harness::session::Input::from(command).request_id(command))
                .await
                .unwrap(),
        );
    }
    assert!(matches!(
        turns[0].wait().await.unwrap(),
        TurnResult::Failed { .. }
    ));
    assert_eq!(
        turns[1].wait_until_finished().await.unwrap(),
        TurnState::Completed {
            answer: "switched agent".into()
        }
    );
    assert_eq!(
        turns[2].wait().await.unwrap(),
        TurnResult::CommandHandled {
            command: "clear".into()
        }
    );
    let replay = session
        .history()
        .await
        .restore()
        .await
        .unwrap()
        .unwrap()
        .conversation;
    assert!(replay.responses().is_empty());
    assert_eq!(
        replay.request_messages().unwrap()[2],
        rig_core::completion::Message::assistant("switched agent")
    );
}
