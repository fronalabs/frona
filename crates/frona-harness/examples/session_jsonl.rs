//! Reopen a saved chat and continue the conversation.
mod support;

use frona_harness::{harness::Harness, persistence::jsonl::JsonlSession, session::TurnResult};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("chat.jsonl");
    let harness = Harness::new(support::project_chat_model()?);
    {
        let chat = harness.session().open(JsonlSession::create(&path)?).await?;
        let result = chat
            .send_and_wait("The project is Frona. Remember its name.")
            .await?;
        println!("{:?}", result);
        chat.dispose().await?;
    }

    let file = JsonlSession::open(&path).await?;
    let save_new_messages = true;
    let chat = if save_new_messages {
        harness.session().open(file).await?
    } else {
        harness.session().open_from(file).await?
    };
    chat.resume().await?; // Start any unfinished work recorded in the file.
    let reply = chat.send_and_wait("What was the project called?").await?;
    let TurnResult::Completed { answer } = reply else {
        return Err("expected the follow-up to complete".into());
    };
    println!("{answer}");
    Ok(())
}
