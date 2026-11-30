//! Send a correction immediately and queue a message for later.
mod support;

use frona_harness::harness::Harness;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = support::release_notes_model()?;
    let chat = Harness::new(model).session().start().await?;

    let draft = chat.send("Draft release notes for the login fix.").await?;
    let cancel_draft = false;
    if cancel_draft {
        draft.cancel().await?;
        println!("{:?}", draft.wait().await?);
        return Ok(());
    }

    // Send the user's correction immediately, before waiting for an answer.
    let correction = chat.send("Keep it to one sentence.").await?;
    let title = chat.queue("Then suggest a title.").await?;

    println!("{:?}", draft.wait().await?);
    println!("{:?}", correction.wait().await?);
    println!("{:?}", title.wait().await?);
    Ok(())
}
