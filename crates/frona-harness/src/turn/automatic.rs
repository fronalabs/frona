//! Automatic orchestration over the same operations exposed by manual turns.

use std::{future::IntoFuture, pin::Pin};

use schemars::JsonSchema;
use serde::de::DeserializeOwned;

use crate::{
    conversation::{ActionKind, Conversation, PendingAction},
    harness::report::ExecutionReport,
    turn::{ManualError, ManualTurn, Structured, Submission, Text, TurnBuilder},
};

/// An automatic run stopped without a completed output. The typed cause and
/// original conversation remain available for inspection; unfinished proposals
/// are not promoted into results. This does not imply durable resumability.
#[derive(thiserror::Error)]
#[error("run incomplete: {reason}")]
pub struct Incomplete<A = ()> {
    #[source]
    pub reason: ManualError,
    pub conversation: Box<Conversation>,
    /// Explicitly retained application progress, never an accepted result.
    pub retained: Option<A>,
    /// Final snapshot from the same recorder exposed by TurnBuilder::report.
    pub report: Box<ExecutionReport>,
}

impl<A> std::fmt::Debug for Incomplete<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Incomplete")
            .field("reason", &self.reason)
            .field("conversation", &self.conversation)
            .field("has_retained", &self.retained.is_some())
            .field("report", &self.report)
            .finish()
    }
}

impl<'a> IntoFuture for TurnBuilder<'a, Text> {
    type Output = Result<String, Incomplete>;
    type IntoFuture = Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let mut session = self.manual();
            match drive_text(&mut session).await {
                Ok(value) => Ok(value),
                Err(reason) => Err(session.incomplete(reason, None).await),
            }
        })
    }
}

impl<'a, T: DeserializeOwned + JsonSchema + Send + 'a> IntoFuture
    for TurnBuilder<'a, Structured<T>>
{
    type Output = Result<T, Incomplete>;
    type IntoFuture = Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let mut session = self.manual();
            match drive_structured(&mut session).await {
                Ok(value) => Ok(value),
                Err(reason) => Err(session.incomplete(reason, None).await),
            }
        })
    }
}

async fn drive_text(session: &mut ManualTurn<'_, Text>) -> Result<String, ManualError> {
    loop {
        let turn = session.next_response().await?;
        if turn.actions.is_empty() {
            return session.finish().await;
        }
        let mut tools = Vec::new();
        for action in turn.actions {
            match session.action(&action)?.kind {
                ActionKind::Tool => {
                    tools.push(action);
                }
                ActionKind::Submission => {
                    session.reject(action, "Structured submission was not offered. Reply with your final answer as text.").await?;
                }
            }
        }
        session.execute_tools(&tools).await?;
    }
}

async fn drive_structured<T: DeserializeOwned + JsonSchema>(
    session: &mut ManualTurn<'_, Structured<T>>,
) -> Result<T, ManualError> {
    let (action, value) = next_submission(session).await?;
    // Direct generation acknowledges schema completion, not domain acceptance.
    session
        .complete_submission(
            action,
            value,
            crate::persistence::SubmissionCompletion::Schema,
        )
        .await
}

/// Shared exploration/repair policy for direct output and application inspection.
pub(crate) async fn next_submission<T: DeserializeOwned + JsonSchema>(
    session: &mut ManualTurn<'_, Structured<T>>,
) -> Result<(PendingAction, T), ManualError> {
    loop {
        let turn = session.next_response().await?;
        let mut submissions = Vec::new();
        // Finish sibling tool effects before choosing any output. A terminal
        // tool stop cannot turn an earlier valid-looking submission into success.
        let mut tools = Vec::new();
        for action in turn.actions {
            match session.action(&action)?.kind {
                ActionKind::Tool => {
                    tools.push(action);
                }
                ActionKind::Submission => submissions.push(action),
            }
        }
        session.execute_tools(&tools).await?;
        if submissions.is_empty() {
            // A resumed mixed batch may already contain a repaired/rejected
            // submission. Its remaining tool siblings do not imply missing submit.
            if !session.conversation().responses()[turn.response_index]
                .actions()
                .iter()
                .any(|action| action.kind() == ActionKind::Submission)
            {
                session.repair_missing_submission().await?;
            }
            continue;
        }
        let mut selected = None;
        for action in submissions {
            if selected.is_some() {
                session.reject(action, "An earlier valid submission was selected. This additional submission was not selected.").await?;
            } else if let Submission::Ready(value) = session.submission(&action).await? {
                selected = Some((action, value));
            }
        }
        if let Some((action, value)) = selected {
            return Ok((action, value));
        }
    }
}
