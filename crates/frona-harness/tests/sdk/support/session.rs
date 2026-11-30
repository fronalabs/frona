use frona_harness::{
    inference::{ModelOutput, UsageReport},
    session::{DeliveryMode, SavedTurn, TurnState},
};
use rig_core::completion::{AssistantContent, message::UserContent};

pub(crate) fn turn(id: &str, position: usize, state: TurnState) -> SavedTurn {
    SavedTurn {
        id: id.into(),
        request_id: format!("request-{id}"),
        user_message_id: format!("input-{id}"),
        input: vec![UserContent::text(id)],
        metadata: None,
        delivery: DeliveryMode::Steer,
        expected_turn: None,
        transcript_position: Some(position),
        assistant_message_id: None,
        context: None,
        state,
    }
}

pub(crate) struct IdleModel;
#[async_trait::async_trait]
impl frona_harness::inference::ModelAdapter for IdleModel {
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
            vec![AssistantContent::text("done")],
            UsageReport::Unavailable,
        ))
    }
}
