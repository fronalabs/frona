//! Validate and replay durable records without invoking tools or models.
use super::{
    HistoryCheckpoint, HistoryDecodeError, HistoryDecodeErrorKind, HistoryEvent, HistoryRecord,
};
use crate::conversation::{Conversation, ConversationStatus, replay::apply_record};
use rig_core::completion::message::UserContent;

/// Pure reconstructed evidence. Completion is historical protocol evidence and
/// never an accepted application value. No report, budget, or writer is restored.
#[derive(Debug)]
pub struct HistoryReplay {
    pub conversation: Conversation,
    /// Latest opaque checkpoint and its own sequence number. No compatibility fallback.
    pub checkpoint: Option<(u64, HistoryCheckpoint)>,
    pub checkpoint_stale: bool,
}

/// Deterministically reconstruct a complete typed prefix. Stopped diagnostics can
/// be followed by explicit transitions; finished histories allow checkpoints only.
/// Pending submissions always require fresh typed validation before live acceptance.
pub async fn replay_history(
    records: &[HistoryRecord],
) -> Result<HistoryReplay, HistoryDecodeError> {
    replay(records, None).await
}

pub(crate) async fn replay_session_records(
    records: &[HistoryRecord],
    imported_responses: usize,
) -> Result<HistoryReplay, HistoryDecodeError> {
    replay(records, Some(imported_responses)).await
}

async fn replay(
    records: &[HistoryRecord],
    imported_responses: Option<usize>,
) -> Result<HistoryReplay, HistoryDecodeError> {
    let state_error = |seq, message: String| {
        HistoryDecodeError::new(HistoryDecodeErrorKind::InvalidState, seq, message)
    };
    let Some(first) = records.first() else {
        return Err(HistoryDecodeError::new(
            HistoryDecodeErrorKind::MissingOpened,
            0,
            "no complete Opened record",
        ));
    };
    let mut conversation = Conversation::empty_with_id(first.conversation);
    for (index, record) in records.iter().enumerate() {
        let seq = u64::try_from(index).map_err(|e| state_error(u64::MAX, e.to_string()))?;
        if record.version != 2 {
            return Err(HistoryDecodeError::new(
                HistoryDecodeErrorKind::UnsupportedVersion,
                seq,
                "unsupported version",
            ));
        }
        if record.seq != seq || record.conversation != first.conversation {
            return Err(state_error(seq, "sequence or conversation mismatch".into()));
        }
        if index == 0 {
            let HistoryEvent::Opened {
                initial,
                instructions,
                mode,
            } = &record.event
            else {
                return Err(HistoryDecodeError::new(
                    HistoryDecodeErrorKind::MissingOpened,
                    seq,
                    "first record must be Opened",
                ));
            };
            if initial.as_ref().is_some_and(|content| {
                content
                    .iter()
                    .any(|c| matches!(c, UserContent::ToolResult(_)))
            }) {
                return Err(state_error(
                    seq,
                    "initial input contains unpaired results".into(),
                ));
            }
            conversation.restore_opening(record, initial.as_deref(), instructions, mode);
            continue;
        }
        if let HistoryEvent::Checkpoint { checkpoint: saved } = &record.event {
            if saved.through_seq != seq - 1 {
                return Err(state_error(
                    seq,
                    "checkpoint must refer to exactly the preceding prefix".into(),
                ));
            }
            continue;
        }
        if conversation.status() == ConversationStatus::Finished
            && !(imported_responses == Some(conversation.responses().len())
                && matches!(record.event, HistoryEvent::User { .. }))
        {
            return Err(state_error(
                seq,
                "only checkpoints may follow completion".into(),
            ));
        }
        // Stopped is a diagnostic boundary, not acceptance or permanent sealing.
        conversation.reactivate();
        let applied = apply_record(&mut conversation, &record.event).await;
        applied.map_err(|e| state_error(seq, e))?;
    }
    // Keep exact source evidence, including completion kind, raw outputs, and
    // checkpoints. Shared memory transitions above cannot invoke external code.
    conversation.restore_records(records.to_vec());
    let checkpoint = conversation.checkpoint();
    let checkpoint_stale = checkpoint.is_some_and(|saved| saved.stale);
    let checkpoint = checkpoint.map(|saved| (saved.seq, saved.checkpoint.clone()));
    Ok(HistoryReplay {
        conversation,
        checkpoint,
        checkpoint_stale,
    })
}
