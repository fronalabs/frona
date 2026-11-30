//! Revise an empty title and accept the normalized title.
mod support;

use frona_harness::{harness::Harness, turn::Decision};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Draft {
    title: String,
}
struct PublishedTitle(String); // Application result need not implement Serialize or JsonSchema.

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let harness = Harness::new(support::title_revision_model()?);
    let title = harness
        .run("Name the article")
        .structured::<Draft>()
        .inspect(async |draft| {
            let normalized = draft.title.trim();
            Ok::<_, String>(if normalized.is_empty() {
                Decision::revise("Supply a nonempty title")
            } else {
                Decision::accept(PublishedTitle(normalized.to_owned()))
            })
        })
        .await?;
    println!("{}", title.0);
    Ok(())
}
