//! Use an existing Rig client with Frona's loops. Requires OPENAI_API_KEY.
use frona_harness::{harness::Harness, inference::Model, session::TurnResult};
use rig_core::providers::openai::OpenAI;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = OpenAI::from_env()?;
    let model = Model::from_rig(client.responses("gpt-5-mini"))?;
    let chat = Harness::new(model).session().start().await?;
    for question in [
        "Explain Rust ownership in one sentence.",
        "Show me an example of that.",
    ] {
        let result = chat.send_and_wait(question).await?;
        match result {
            TurnResult::Completed { answer } => println!("{answer}"),
            outcome => return Err(format!("Turn ended with {outcome:?}").into()),
        }
    }
    Ok(())
}
