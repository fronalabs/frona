//! Opt into the read/glob bundle for one directory; default runs have no application tools.
mod support;
use frona_harness::{harness::Harness, tools::workspace_read_tools};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let workspace = tempfile::tempdir()?;
    std::fs::write(workspace.path().join("notes.txt"), "A note to summarize")?;
    let harness = Harness::new(support::notes_model()?);
    let answer = harness
        .run("Summarize notes.txt")
        .tools(workspace_read_tools(workspace.path())?)
        .await?;
    println!("{answer}");
    Ok(())
}
