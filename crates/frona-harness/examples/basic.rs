//! Run text and typed requests, then send two messages in one chat session.
mod support;

use frona_harness::{harness::Harness, session::TurnResult};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Summary {
    title: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // This example runs offline. See rig.rs for a real provider.
    let harness = Harness::new(support::demo_chat_model()?);
    let answer = harness.run("Say hello").await?;
    let summary = harness
        .run("Give these notes a title")
        .structured::<Summary>()
        .await?;
    println!("{answer}: {}", summary.title);
    let chat = harness.session().start().await?;
    chat.send_and_wait("Remember the title Notes.").await?;
    let reply = chat.send_and_wait("What title did I give you?").await?;
    if let TurnResult::Completed { answer } = reply {
        println!("{answer}");
    }
    Ok(())
}
