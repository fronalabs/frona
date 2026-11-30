//! Choose individual actions and the next model while the SDK keeps history and pairing.
mod support;

use frona_harness::{harness::Harness, tools::tool};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize, JsonSchema)]
struct Lookup {
    key: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let first = support::lookup_model()?;
    let second = support::summary_model()?;
    let lookup = tool(
        "lookup",
        "Read an application record",
        |args: Lookup| async move { Ok(json!({"key":args.key,"value":"example record"})) },
    )?;
    let harness = Harness::new(first);
    let mut session = harness
        .run("Answer using permitted records")
        .tool(lookup)
        .manual();
    let turn = session.call_model().await?;
    for action in turn.actions {
        let proposal = session.action(&action)?;
        if proposal.call.function.arguments["key"] == "public" {
            session.execute(action).await?;
        } else {
            session
                .reject(action, "That record is outside this operation's scope")
                .await?;
        }
    }
    // Overrides apply to this call only; raw native history may restrict model switching.
    session.call_model().model(&second).await?;
    let answer = session.finish().await?;
    println!("{answer}");
    Ok(())
}
