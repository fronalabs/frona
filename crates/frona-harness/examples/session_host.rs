//! An application handles one command locally and shares a model budget across chat turns.
mod support;

use async_trait::async_trait;
use frona_harness::{
    harness::{
        Harness,
        budget::{BudgetLimits, DefaultBudget},
        hooks::{Event, HarnessHook, HookResult, InputEvent},
    },
    inference::Model,
    session::{PreparedInput, PreparedTurn, SessionError, TurnHost, TurnPreparation},
};
use rig_core::message::UserContent;
use std::sync::Arc;

struct Editor {
    model: Model<'static>,
    budget: Arc<DefaultBudget>,
}

#[async_trait]
impl TurnHost for Editor {
    async fn prepare(&self, input: TurnPreparation<'_>) -> Result<PreparedInput, SessionError> {
        if matches!(input.turn.input.as_slice(), [UserContent::Text(text)] if text.text == "/help")
        {
            return Ok(PreparedInput::Reply {
                text: "Send a paragraph to edit.".into(),
                command: Some("help".into()),
            });
        }
        let mut turn =
            PreparedTurn::new(self.model.clone(), Default::default(), self.budget.clone());
        turn.context.instructions = "Edit the paragraph for clarity.".into();
        Ok(PreparedInput::Model(Box::new(turn)))
    }
}

struct LogAdmissions;
#[async_trait]
impl HarnessHook for LogAdmissions {
    async fn on_input(&mut self, event: &Event<InputEvent>) -> HookResult {
        if let InputEvent::Accepted(turn) = &event.data {
            println!("Accepted {} at sequence {}", turn.id, event.id.sequence);
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = support::editor_model()?;
    let harness = Harness::new(model.clone());
    let budget = Arc::new(DefaultBudget::new(BudgetLimits {
        model_attempts: Some(1),
        ..Default::default()
    }));
    let chat = harness
        .session()
        .host(Editor { model, budget })
        .hook(LogAdmissions)
        .start()
        .await?;
    let help = chat.send_and_wait("/help").await?;
    println!("{:?}", help);
    let edit = chat.send_and_wait("The review was finished by us.").await?;
    println!("{:?}", edit);
    Ok(())
}
