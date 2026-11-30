//! Return a pending request and publish the draft when the host approves it.
mod support;

use frona_harness::{
    harness::Harness,
    session::TurnResult,
    tools::{Tool, ToolOutcome, tool},
};
use serde_json::json;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let approved = true; // In an app, this comes from the editor.
    let model = support::publish_model()?;
    let publish = tool("publish", "Publish a draft", |_: serde_json::Value| async {
        Ok(ToolOutcome::PendingInput {
            prompt: "Publish the draft?".into(),
            request: json!({"draft":"example"}),
        })
    })?
    .with_resume(|request, _answer| async move {
        println!("Publishing {}", request["draft"]);
        Ok("Draft published")
    });
    let chat = Harness::new(model).session().tool(publish).start().await?;
    let turn = chat.send("Publish my draft").await?;
    loop {
        match turn.wait().await? {
            TurnResult::NeedsInput { requests } => {
                for request in requests {
                    println!("{}", request.prompt);
                    if approved {
                        chat.resolve(&request.id, serde_json::Value::Null).await?;
                    } else {
                        chat.deny(&request.id, "Editor declined".into()).await?;
                    }
                }
            }
            TurnResult::Completed { answer } => {
                println!("{answer}");
                return Ok(());
            }
            other => return Err(format!("Turn ended with {other:?}").into()),
        }
    }
}
