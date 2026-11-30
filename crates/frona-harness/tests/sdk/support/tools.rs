use frona_harness::tools::{ToolError, tool};

/// Add two numbers.
#[tool]
pub(crate) async fn add(left: i64, right: i64) -> Result<i64, ToolError> {
    Ok(left + right)
}
