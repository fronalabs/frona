//! Annotate ordinary async functions and register them by name.
mod support;

use frona_harness::{
    harness::Harness,
    tools::{ToolContext, ToolError, ToolOutput, tool},
};

/// Add two integers.
#[tool]
async fn add(left: i64, right: i64) -> Result<i64, ToolError> {
    Ok(left + right)
}

/// Identify the current tool invocation.
#[tool]
async fn identify(prefix: String, execution: ToolContext<'_>) -> Result<ToolOutput, ToolError> {
    // The harness supplies execution; only prefix appears in the model's schema.
    Ok(ToolOutput::text(format!(
        "{prefix}:{}",
        execution.call_id.as_deref().unwrap_or("direct call")
    )))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let harness = Harness::new(support::arithmetic_model()?);
    let answer = harness
        .run("Add two and three, then identify this operation")
        .tool(add)
        .tool(identify)
        .await?;
    println!("{answer}");
    Ok(())
}
