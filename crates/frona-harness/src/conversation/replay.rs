//! Replay applies only protocol transitions. No runtime/client/callback is accepted.
use super::{Conversation, PendingAction};
use crate::{
    conversation::{
        ActionKind, ActionResolution, ActionStatus, ConversationError, ConversationStatus,
        HistoryView, HistoryViewEntry,
    },
    harness::report::ActionPosition,
    persistence::{HistoryCompletion, HistoryEvent, HistoryRecord, record::RecordLog},
};
use rig_core::completion::{Message, message::UserContent};

impl Conversation {
    pub(crate) fn restore_opening(
        &mut self,
        record: &HistoryRecord,
        initial: Option<&[UserContent]>,
        instructions: &str,
        mode: &crate::persistence::HistoryMode,
    ) {
        if let Some(content) = initial {
            self.messages.push(Message::User {
                content: content.to_vec(),
            });
        }
        self.instructions = instructions.to_owned();
        self.mode = mode.clone();
        self.restore_records(vec![record.clone()]);
    }

    pub(crate) fn restore_records(&mut self, records: Vec<HistoryRecord>) {
        self.history = RecordLog::from_records(records);
    }
}

pub(crate) async fn apply_record(
    conversation: &mut Conversation,
    event: &HistoryEvent,
) -> Result<(), String> {
    let protocol = |e: ConversationError| e.to_string();
    let handle = |position: &ActionPosition| PendingAction {
        conversation: position.conversation,
        response: position.response,
        slot: position.action,
    };
    match event {
        HistoryEvent::Opened { .. } => return Err("duplicate Opened".into()),
        HistoryEvent::HostReply(reply) => {
            if reply.position != conversation.messages.len() {
                return Err("invalid host reply position".into());
            }
            conversation
                .push_host_reply(reply.clone())
                .await
                .map_err(protocol)?;
        }
        HistoryEvent::User { message, content } => {
            if *message != conversation.messages.len() {
                return Err("invalid user position".into());
            }
            conversation
                .push_user(content.clone())
                .await
                .map_err(protocol)?;
        }
        HistoryEvent::Response {
            response,
            message,
            origin,
            offered_tools,
            output,
        } => {
            if *message != conversation.messages.len() || *response != conversation.responses.len()
            {
                return Err("invalid response position".into());
            }
            conversation
                .record_response_from(output.clone(), offered_tools.clone(), origin.clone())
                .await
                .map_err(protocol)?;
        }
        HistoryEvent::ToolStarted { action, ordinal } => {
            let handle = handle(action);
            let state = conversation.validate(&handle).map_err(protocol)?;
            if state.kind != ActionKind::Tool
                || state.invocation_ordinal.checked_add(1) != Some(*ordinal)
            {
                return Err("invalid invocation kind or ordinal".into());
            }
            let state = &mut conversation.responses[handle.response].actions[handle.slot];
            state.status = ActionStatus::Started;
            state.invocation_ordinal = *ordinal;
        }
        HistoryEvent::ActionResolved { action, resolution } => {
            conversation
                .resolve(&handle(action), resolution.clone())
                .await
                .map_err(protocol)?;
        }
        HistoryEvent::SubmissionCompleted {
            action,
            acknowledgement,
            ..
        } => {
            let handle = handle(action);
            let state = conversation.validate(&handle).map_err(protocol)?;
            if state.kind != ActionKind::Submission
                || state.status != ActionStatus::Proposed
                || conversation.pending != 1
            {
                return Err("completion requires the last pending submission".into());
            }
            // Historical evidence does not validate T, invoke an inspector, or
            // materialize A. The live validation bit stays false.
            conversation
                .apply_resolution(&handle, ActionResolution::Result(acknowledgement.clone()));
            conversation.status = ConversationStatus::Finished;
        }
        HistoryEvent::Compacted { view, .. } => {
            conversation.require_ready().map_err(protocol)?;
            if view.source_message_count() != conversation.messages.len() {
                return Err("compaction source prefix mismatch".into());
            }
            if !matches!(
                view.entries().first(),
                Some(HistoryViewEntry::Summary { .. })
            ) {
                return Err("compaction requires a leading summary".into());
            }
            HistoryView::from_compacted(&conversation.messages, view).map_err(|e| e.to_string())?;
            conversation.compacted = Some(view.clone());
        }
        HistoryEvent::Finished { kind } => {
            if let HistoryCompletion::Text { response } = kind
                && (response.checked_add(1) != Some(conversation.responses.len())
                    || conversation.final_text().is_none())
            {
                return Err(
                    "text completion requires the latest tool-free nonempty text response".into(),
                );
            }
            conversation
                .finish_with_kind(*kind)
                .await
                .map_err(protocol)?;
        }
        HistoryEvent::Stopped { .. } => conversation.mark_stopped(),
        HistoryEvent::Checkpoint { .. } => unreachable!("handled before terminal check"),
    }
    Ok(())
}
