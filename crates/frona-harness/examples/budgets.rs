//! Reuse one allowance across outer runs and nested model calls inside a tool.
mod support;

use frona_harness::{
    harness::{
        Harness,
        budget::{BudgetLimits, DefaultBudget},
    },
    inference::ModelRequest,
    tools::{ToolContext, ToolError, ToolOutput, tool},
};

/// Research a question under the caller's shared execution budget.
#[tool]
async fn research(question: String, context: ToolContext<'_>) -> Result<ToolOutput, ToolError> {
    let model = support::research_model()?;
    let answer = context
        .complete(&model, ModelRequest::new(question))
        .await?;
    let text = frona_harness::inference::provider::extract_text_from_choice(&answer.content)?;
    Ok(ToolOutput::text(text))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let budget = DefaultBudget::new(BudgetLimits {
        model_attempts: Some(3),
        ..Default::default()
    });
    let harness = Harness::new(support::research_agent_model()?);
    let answer = harness
        .run("Investigate")
        .budget(&budget)
        .tool(research)
        .await?;
    println!("{answer}");
    println!("Model attempts used: {}", budget.snapshot().model_attempts);
    Ok(())
}
