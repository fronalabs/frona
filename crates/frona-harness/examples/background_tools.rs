//! Register ordinary tools and let the model collect or cancel a background build.
mod support;

use frona_harness::{
    harness::Harness,
    session::TurnResult,
    tools::{ToolError, tool},
};
use std::time::Duration;

/// Check the manifest.
#[tool]
async fn check_manifest() -> Result<String, ToolError> {
    Ok("Manifest valid".into())
}

/// Compile the project.
#[tool]
async fn compile() -> Result<String, ToolError> {
    tokio::time::sleep(Duration::from_secs(60)).await;
    Ok("Build succeeded".into())
}

// Virtual time exercises the normal batch grace period without a minute of wall time.
#[tokio::main(flavor = "current_thread", start_paused = true)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = support::build_model()?;
    let chat = Harness::new(model)
        .session()
        .tool(check_manifest)
        .tool(compile)
        .start()
        .await?;
    // Change the prompt to "Check the manifest and cancel the build" to try cancellation.
    let prompt = "Check the manifest and collect the build result.";
    let result = chat.send_and_wait(prompt).await?;
    let TurnResult::Completed { answer } = result else {
        return Err("expected a final answer".into());
    };
    println!("{answer}");
    Ok(())
}
