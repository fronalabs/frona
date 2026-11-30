//! Save application state beside a stopped dialogue; load first, then explicitly resume.
mod support;
use frona_harness::{harness::Harness, persistence::jsonl::Jsonl, turn::Decision};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct Draft {
    title: String,
}
#[derive(Serialize, Deserialize)]
struct ReviewState {
    minimum_title_length: usize,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?; // Use an application-owned durable path in production.
    let path = directory.path().join("review.jsonl");
    let harness = Harness::new(support::title_review_model()?);
    let state = ReviewState {
        minimum_title_length: 3,
    };
    let outcome = harness
        .run("Suggest a title")
        .jsonl(Jsonl::create(&path)?)
        .structured::<Draft>()
        .inspect(async |draft| Ok::<_, String>(Decision::stop("Review later").retain(draft.title)))
        .await;
    let unfinished = match outcome {
        Ok(title) => {
            println!("{title}");
            return Ok(());
        }
        Err(unfinished) => unfinished,
    };
    let mut conversation = *unfinished.conversation;
    conversation
        .save_checkpoint("title-review", 1, &state)
        .await?;
    drop(conversation); // Release this writer before loading again.

    let loaded = Jsonl::open(&path).await?; // Pure load: no tools, models, inspector, or writes.
    let restored: ReviewState = loaded
        .load_checkpoint("title-review", 1)?
        .ok_or("missing application checkpoint")?
        .payload;
    let accepted = harness
        .resume(loaded)
        .structured::<Draft>()
        .inspect(async |draft| {
            Ok::<_, String>(
                if draft.title.trim().chars().count() < restored.minimum_title_length {
                    Decision::revise("Suggest a longer title")
                } else {
                    Decision::accept(draft.title.trim().to_owned())
                },
            )
        })
        .await?;
    println!("Accepted title: {accepted}");
    Ok(())
}
