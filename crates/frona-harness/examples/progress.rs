//! Display streamed text while a run produces its final answer.
mod support;
use frona_harness::harness::{Harness, progress::Progress};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let harness = Harness::new(support::progress_model()?);
    let run = harness.run("Answer briefly");
    let mut progress = run.subscribe_progress();
    let display = async {
        while let Some(event) = progress.recv().await {
            if let Progress::Text { text, .. } = event {
                print!("{text}");
            }
        }
    };
    let (answer, ()) = tokio::join!(async { run.await }, display);
    println!("\nFinal answer: {}", answer?);
    Ok(())
}
