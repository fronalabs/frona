//! Session-bound restore input, independent of the storage implementation.
use std::collections::{HashMap, HashSet};

use rig_core::completion::{message::UserContent, request::ToolDefinition};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    harness::report::ActionPosition,
    persistence::{HistoryDecodeError, HistoryRecord, HistoryReplay},
};

#[derive(Debug, thiserror::Error)]
pub enum SessionHistoryError {
    #[error(transparent)]
    Protocol(#[from] HistoryDecodeError),
    #[error("invalid session history: {0}")]
    Invalid(String),
    #[error("could not read session history: {0}")]
    Source(#[source] Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryMode {
    Steer,
    Queue,
}

/// The acceptance order is the order of the entries in SessionHistory::turns.
/// Transcript position is assigned only when the input is delivered.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedTurn {
    pub id: String,
    pub request_id: String,
    pub user_message_id: String,
    pub input: Vec<UserContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    pub delivery: DeliveryMode,
    pub expected_turn: Option<String>,
    pub transcript_position: Option<usize>,
    pub assistant_message_id: Option<String>,
    pub context: Option<PreparedContext>,
    pub state: TurnState,
}

impl SavedTurn {
    pub(crate) fn response_id(&self, session: Uuid) -> String {
        self.assistant_message_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v5(&session, self.id.as_bytes()).to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnState {
    Queued,
    Active,
    Suspended { request_id: String },
    Redirected { to: String },
    Completed { answer: String },
    CommandHandled { command: String },
    Cancelled,
    Failed { reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedExternalRequest {
    pub id: String,
    pub turn_id: String,
    pub origin: ActionPosition,
    pub observation: ActionPosition,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub result: Option<crate::conversation::ActionResolution>,
    pub request: serde_json::Value,
    #[serde(flatten, with = "saved_decision")]
    pub decision: Option<serde_json::Value>,
    pub consumed: bool,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub denied: bool,
}

// Older snapshots wrote pending decisions as null. An explicit marker lets a
// new snapshot carry an approved null without granting approval to a legacy request.
mod saved_decision {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    #[derive(Serialize, Deserialize)]
    struct Fields {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<Value>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        null_response_received: bool,
    }

    pub fn serialize<S: Serializer>(
        value: &Option<Value>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Fields {
            decision: value.clone(),
            null_response_received: value == &Some(Value::Null),
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Value>, D::Error> {
        let fields = Fields::deserialize(deserializer)?;
        Ok(fields
            .decision
            .or_else(|| fields.null_response_received.then_some(Value::Null)))
    }
}

/// Frozen configuration used to rebuild the next outbound request. Applications
/// can bind a stable (non-secret) key to their model and authorization policy.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedContext {
    /// Host summary and stable ID of the first retained transcript row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Box<(rig_core::completion::Message, String)>>,
    pub binding: String,
    pub instructions: String,
    pub tools: Vec<ToolDefinition>,
    pub schema: Option<serde_json::Value>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
}

impl PreparedContext {
    pub fn request(
        &self,
        conversation: &crate::conversation::Conversation,
    ) -> Result<crate::inference::ModelRequest, crate::conversation::ConversationError> {
        Ok(crate::inference::ModelRequest {
            system: self.instructions.clone(),
            messages: conversation.request_messages()?,
            tools: self.tools.clone(),
            schema: self.schema.clone(),
            max_tokens: self.max_tokens,
            temperature: self.temperature,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallBinding {
    pub position: ActionPosition,
    pub id: String,
}

/// An application's frozen transcript predating SDK event capture. Row ends
/// refer to positions in this immutable prefix. No entry can schedule a tool.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ArchivedTranscript {
    pub messages: Vec<rig_core::completion::Message>,
    pub rows: Vec<(String, usize)>,
    /// Original durable call IDs address historical rows only. A missing slot
    /// means the source did not preserve an unambiguous proposal ordinal.
    #[serde(default)]
    pub tool_calls: Vec<ArchivedToolCall>,
    #[serde(default)]
    pub replay_warnings: Vec<String>,
    pub summary_end: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchivedToolCall {
    pub id: String,
    pub message_id: String,
    pub response: u32,
    pub slot: Option<usize>,
    pub provider_call_id: String,
}

impl ArchivedTranscript {
    fn validate(&self) -> Result<(), SessionHistoryError> {
        crate::conversation::HistoryView::persisted(&self.messages)
            .map_err(|e| SessionHistoryError::Invalid(e.to_string()))?;
        let mut ids = HashSet::new();
        let mut end = self.summary_end;
        for (id, next) in &self.rows {
            if !ids.insert(id) || *next < end {
                return Err(SessionHistoryError::Invalid(
                    "invalid archived row range".into(),
                ));
            }
            end = *next;
        }
        if end != self.messages.len() {
            return Err(SessionHistoryError::Invalid(
                "incomplete archived transcript".into(),
            ));
        }
        Ok(())
    }
}

/// Conversation records retain complete provider replies, proposal slots, paired
/// observations, compaction evidence, and explicit application checkpoints.
/// Response ownership is separate because multiple inputs may precede one reply.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionHistory {
    pub conversation_id: Uuid,
    #[serde(default)]
    pub archive: ArchivedTranscript,
    pub next_event_sequence: u64,
    pub records: Vec<HistoryRecord>,
    pub turns: Vec<SavedTurn>,
    /// Only an explicitly imported protocol prefix can omit turn ownership.
    pub imported_responses: usize,
    pub response_owners: Vec<String>,
    pub call_bindings: Vec<CallBinding>,
    pub external_requests: Vec<SavedExternalRequest>,
}

impl SessionHistory {
    pub fn empty(conversation_id: Uuid) -> Self {
        Self {
            conversation_id,
            archive: ArchivedTranscript::default(),
            next_event_sequence: 0,
            records: Vec::new(),
            turns: Vec::new(),
            imported_responses: 0,
            response_owners: Vec::new(),
            call_bindings: Vec::new(),
            external_requests: Vec::new(),
        }
    }

    /// Materialize exactly what a new provider invocation sees. Archived rows
    /// precede the selected SDK view and cannot be addressed as live actions.
    pub fn request(
        &self,
        context: &PreparedContext,
        conversation: &crate::conversation::Conversation,
    ) -> Result<crate::inference::ModelRequest, crate::conversation::ConversationError> {
        let mut request = context.request(conversation)?;
        if !self.archive.messages.is_empty() {
            let mut messages = self.archive.messages.clone();
            messages.append(&mut request.messages);
            request.messages = messages;
        }
        if let Some((summary, first)) = context.summary.as_deref() {
            let offset = if let Some(index) =
                self.archive.rows.iter().position(|(id, _)| id == first)
            {
                index
                    .checked_sub(1)
                    .map_or(self.archive.summary_end, |i| self.archive.rows[i].1)
            } else {
                let turn = self.turns.iter().find(|t| {
                    &t.user_message_id == first || t.assistant_message_id.as_ref() == Some(first)
                });
                let position = turn
                    .and_then(|t| {
                        if &t.user_message_id == first {
                            return t.transcript_position;
                        }
                        self.response_owners
                            .iter()
                            .position(|owner| owner == &t.id)
                            .and_then(|i| conversation.responses().get(i))
                            .map(|r| r.message_position())
                            .or_else(|| {
                                self.records.iter().find_map(|record| match &record.event {
                                    crate::persistence::HistoryEvent::HostReply(reply)
                                        if &reply.message_id == first =>
                                    {
                                        Some(reply.position)
                                    }
                                    _ => None,
                                })
                            })
                    })
                    .ok_or_else(|| {
                        crate::conversation::ConversationError::InvalidView(
                            "Summary boundary is missing from the transcript".into(),
                        )
                    })?;
                self.archive.messages.len() + position
            };
            if offset > 0 {
                request.messages = crate::conversation::HistoryView::compact_persisted_prefix(
                    &request.messages,
                    offset,
                    summary.clone(),
                )
                .map_err(|e| crate::conversation::ConversationError::InvalidView(e.to_string()))?
                .messages();
            }
        }
        Ok(request)
    }

    /// Resume the original obligation after another turn took the model. The
    /// observation stays paired with its original call and the output is polled.
    pub fn request_for_turn(
        &self,
        turn: &str,
        context: &PreparedContext,
        conversation: &crate::conversation::Conversation,
    ) -> Result<crate::inference::ModelRequest, crate::conversation::ConversationError> {
        let mut request = self.request(context, conversation)?;
        if self
            .response_owners
            .last()
            .is_some_and(|owner| owner != turn)
        {
            let mut handles = Vec::new();
            for external in self
                .external_requests
                .iter()
                .filter(|r| r.turn_id == turn && r.consumed)
            {
                let id = self.call_id(external.origin);
                if conversation
                    .responses()
                    .get(external.origin.response)
                    .and_then(|r| r.actions().get(external.origin.action))
                    .and_then(|a| a.resolution())
                    .is_some_and(|r| {
                        r.output()
                            .metadata
                            .get("running_execution")
                            .and_then(|v| v.as_str())
                            == Some(&id)
                    })
                {
                    handles.push(id);
                }
            }
            if !handles.is_empty() {
                let ids = serde_json::Value::from(handles);
                request.system.push_str(&format!("\nResume the original request for this turn. A human decision was delivered. Use wait(id) to collect the result for each of these executions: {ids}"));
            }
        }
        Ok(request)
    }

    pub fn from_conversation(
        conversation: &crate::conversation::Conversation,
    ) -> Result<Self, SessionHistoryError> {
        let Some(first) = conversation.history().first() else {
            return Err(SessionHistoryError::Invalid(
                "missing opening record".into(),
            ));
        };
        let mut session = Self::empty(first.conversation);
        session.records = conversation.history().to_vec();
        session.next_event_sequence = session.records.len() as u64;
        session.imported_responses = conversation.responses().len();
        Ok(session)
    }

    /// New calls use their unique session/response/slot identity. A database
    /// adapter can preserve existing row IDs using explicit bindings.
    pub fn call_id(&self, position: ActionPosition) -> String {
        self.call_bindings
            .iter()
            .find(|binding| binding.position == position)
            .map(|binding| binding.id.clone())
            .unwrap_or_else(|| {
                format!(
                    "{}-{}-{}",
                    position.conversation, position.response, position.action
                )
            })
    }

    /// Reconstruct protocol state silently. An empty session has no opening
    /// transition yet; queued inputs may already have been accepted.
    pub async fn restore(&self) -> Result<Option<HistoryReplay>, SessionHistoryError> {
        self.archive.validate()?;
        if self.next_event_sequence < self.records.len() as u64 {
            return Err(SessionHistoryError::Invalid(
                "event cursor behind protocol history".into(),
            ));
        }
        let replay = if self.records.is_empty() {
            None
        } else {
            if self.records[0].conversation != self.conversation_id {
                return Err(SessionHistoryError::Invalid(
                    "wrong conversation identity".into(),
                ));
            }
            Some(
                crate::persistence::replay_session_records(&self.records, self.imported_responses)
                    .await?,
            )
        };
        self.validate(replay.as_ref())?;
        Ok(replay)
    }

    fn validate(&self, replay: Option<&HistoryReplay>) -> Result<(), SessionHistoryError> {
        use rig_core::completion::Message;
        let invalid = |s: &str| SessionHistoryError::Invalid(s.to_owned());
        let messages = replay
            .map(|r| r.conversation.messages())
            .unwrap_or_default();
        let responses = replay
            .map(|r| r.conversation.responses())
            .unwrap_or_default();
        let mut turns = HashMap::new();
        let mut request_ids = HashSet::new();
        let mut message_ids = HashSet::new();
        let mut positions = HashSet::new();
        let mut active = false;
        for (i, turn) in self.turns.iter().enumerate() {
            if turns.insert(&turn.id, i).is_some()
                || !request_ids.insert(&turn.request_id)
                || !message_ids.insert(&turn.user_message_id)
                || turn
                    .assistant_message_id
                    .as_ref()
                    .is_some_and(|id| !message_ids.insert(id))
            {
                return Err(invalid("duplicate turn, request or message identity"));
            }
            if matches!(turn.state, TurnState::Completed { .. })
                && turn.assistant_message_id.is_none()
            {
                return Err(invalid("completed turn missing assistant message"));
            }
            if turn.state == TurnState::Active && std::mem::replace(&mut active, true) {
                return Err(invalid("multiple active turns"));
            }
            match turn.transcript_position {
                Some(i)
                    if !positions.insert(i)
                        || !matches!(messages.get(i), Some(Message::User {content}) if !content.iter().any(|p| matches!(p, UserContent::ToolResult(_)))) =>
                {
                    return Err(invalid("invalid delivered message position"));
                }
                None if !matches!(
                    turn.state,
                    TurnState::Queued | TurnState::Cancelled | TurnState::Failed { .. }
                ) =>
                {
                    return Err(invalid("missing delivered message position"));
                }
                _ => {}
            }
        }
        for (i, t) in self.turns.iter().enumerate() {
            if let TurnState::Redirected { to } = &t.state
                && !turns.get(to).is_some_and(|next| {
                    *next > i && self.turns[*next].transcript_position.is_some()
                })
            {
                return Err(invalid("invalid redirection target"));
            }
        }
        // Imported one-shot histories predate user turns; ownership is implicit.
        {
            let responses = responses
                .get(self.imported_responses..)
                .ok_or_else(|| invalid("invalid imported prefix"))?;
            if self.response_owners.len() != responses.len() {
                return Err(invalid("missing response owner"));
            }
            for (owner, response) in self.response_owners.iter().zip(responses) {
                let Some(&index) = turns.get(owner) else {
                    return Err(invalid("unknown response owner"));
                };
                let turn = &self.turns[index];
                if turn.context.is_none()
                    || turn.assistant_message_id.is_none()
                    || !turn
                        .transcript_position
                        .is_some_and(|p| p < response.message_position())
                {
                    return Err(invalid(
                        "response precedes owner or has no assistant message identity",
                    ));
                }
            }
        }
        let mut bound_positions = HashMap::new();
        let mut call_ids = HashSet::new();
        for binding in &self.call_bindings {
            let p = binding.position;
            if bound_positions
                .insert((p.response, p.action), &binding.id)
                .is_some()
                || p.conversation != self.conversation_id
                || responses
                    .get(p.response)
                    .and_then(|r| r.actions().get(p.action))
                    .is_none()
            {
                return Err(invalid("invalid tool-call binding"));
            }
        }
        for (r, response) in responses.iter().enumerate() {
            for slot in 0..response.actions().len() {
                let id = bound_positions
                    .get(&(r, slot))
                    .map(|id| (*id).clone())
                    .unwrap_or_else(|| format!("{}-{r}-{slot}", self.conversation_id));
                if id.is_empty() || !call_ids.insert(id) {
                    return Err(invalid("duplicate or empty tool-call ID"));
                }
            }
        }
        let mut requests = HashMap::new();
        for req in &self.external_requests {
            if requests.insert(&req.id, req).is_some()
                || !turns.contains_key(&req.turn_id)
                || req.consumed && req.decision.is_none()
                || req.result.is_some() && !req.consumed
            {
                return Err(invalid("invalid external request"));
            }
            for pos in [req.origin, req.observation] {
                if pos.conversation != self.conversation_id
                    || responses
                        .get(pos.response)
                        .and_then(|r| r.actions().get(pos.action))
                        .is_none_or(|a| a.kind() != crate::conversation::ActionKind::Tool)
                {
                    return Err(invalid("external request references missing call"));
                }
            }
            if req
                .observation
                .response
                .checked_sub(self.imported_responses)
                .and_then(|i| self.response_owners.get(i))
                != Some(&req.turn_id)
            {
                return Err(invalid("external request owner mismatch"));
            }
        }
        for turn in &self.turns {
            if let TurnState::Suspended { request_id } = &turn.state
                && !requests
                    .get(request_id)
                    .is_some_and(|r| r.turn_id == turn.id)
            {
                return Err(invalid("suspended turn has no pending request"));
            }
        }
        Ok(())
    }
}

impl SessionHistory {
    /// Fold one session journal entry into the portable read model. Sequence
    /// and session checks catch a missing entry before any model is resumed.
    pub fn apply(
        &mut self,
        event: &crate::harness::hooks::HarnessEvent,
    ) -> Result<(), SessionHistoryError> {
        use crate::harness::hooks::{HarnessEvent as E, HitlChange, InputEvent, TurnEvent};
        use crate::persistence::HistoryEvent as H;
        let id = event.id();
        let invalid = |s: &str| SessionHistoryError::Invalid(format!("event {}: {s}", id.sequence));
        if id.session != self.conversation_id || id.sequence != self.next_event_sequence {
            return Err(invalid("session or sequence mismatch"));
        }
        let owner = event.turn();
        let protocol = match event {
            E::Input(e) => {
                match &e.data {
                    InputEvent::Accepted(input) => {
                        if owner != Some(&input.id)
                            || self
                                .turns
                                .iter()
                                .any(|t| t.request_id == input.request_id || t.id == input.id)
                        {
                            return Err(invalid("duplicate or inconsistent input"));
                        }
                        self.turns.push(input.as_ref().clone());
                    }
                    InputEvent::Delivered {
                        message_id,
                        position,
                    } => {
                        let turn = self
                            .turns
                            .iter_mut()
                            .find(|t| Some(t.id.as_str()) == owner)
                            .ok_or_else(|| invalid("unknown input"))?;
                        if &turn.user_message_id != message_id
                            || turn.transcript_position != Some(*position)
                        {
                            return Err(invalid("invalid delivery"));
                        }
                        turn.transcript_position = Some(*position);
                    }
                }
                None
            }
            E::Turn(e) => {
                if let TurnEvent::Handoff { successors } = &e.data {
                    let mut chain = Vec::with_capacity(successors.len() + 1);
                    for id in
                        std::iter::once(owner.ok_or_else(|| invalid("missing handoff owner"))?)
                            .chain(successors.iter().map(String::as_str))
                    {
                        let index = self
                            .turns
                            .iter()
                            .position(|t| t.id == id)
                            .ok_or_else(|| invalid("unknown handoff turn"))?;
                        if chain.last().is_some_and(|old| *old >= index)
                            || self.turns[index].state.terminal()
                            || self.turns[index].transcript_position.is_none()
                        {
                            return Err(invalid("invalid handoff chain"));
                        }
                        chain.push(index);
                    }
                    if chain.len() < 2 {
                        return Err(invalid("empty handoff"));
                    }
                    for adjacent in chain.windows(2) {
                        self.turns[adjacent[0]].state = TurnState::Redirected {
                            to: self.turns[adjacent[1]].id.clone(),
                        };
                    }
                    self.next_event_sequence += 1;
                    return Ok(());
                }
                let turn = self
                    .turns
                    .iter_mut()
                    .find(|t| Some(t.id.as_str()) == owner)
                    .ok_or_else(|| invalid("unknown turn"))?;
                if matches!(
                    turn.state,
                    TurnState::Completed { .. }
                        | TurnState::CommandHandled { .. }
                        | TurnState::Redirected { .. }
                        | TurnState::Cancelled
                        | TurnState::Failed { .. }
                ) {
                    return Err(invalid("terminal turn already has an outcome"));
                }
                turn.state = match &e.data {
                    TurnEvent::Started {
                        assistant_message_id,
                        context,
                    } => {
                        turn.assistant_message_id = Some(assistant_message_id.clone());
                        turn.context = Some(context.clone());
                        TurnState::Active
                    }
                    TurnEvent::Resumed => TurnState::Active,
                    TurnEvent::Suspended { request_id } => TurnState::Suspended {
                        request_id: request_id.clone(),
                    },
                    TurnEvent::Handoff { .. } => unreachable!("handled above"),
                    TurnEvent::Completed { answer } => TurnState::Completed {
                        answer: answer.clone(),
                    },
                    TurnEvent::CommandHandled { command } => TurnState::CommandHandled {
                        command: command.clone(),
                    },
                    TurnEvent::Cancelled => TurnState::Cancelled,
                    TurnEvent::Failed { reason } => TurnState::Failed {
                        reason: reason.clone(),
                    },
                };
                None
            }
            E::Hitl(e) => {
                let hitl = &e.data;
                match &hitl.change {
                    HitlChange::Requested {
                        prompt,
                        origin,
                        observation,
                        request,
                    } => {
                        if self
                            .external_requests
                            .iter()
                            .any(|r| r.id == hitl.request_id)
                            || self.call_id(*origin) != hitl.origin_call_id
                            || self.call_id(*observation) != hitl.observing_call_id
                        {
                            return Err(invalid("invalid request identity"));
                        }
                        let turn = self
                            .turns
                            .iter_mut()
                            .find(|turn| Some(turn.id.as_str()) == owner)
                            .ok_or_else(|| invalid("unknown approval owner"))?;
                        if turn.state == TurnState::Active {
                            turn.state = TurnState::Suspended {
                                request_id: hitl.request_id.clone(),
                            };
                        }
                        self.external_requests.push(SavedExternalRequest {
                            id: hitl.request_id.clone(),
                            turn_id: owner
                                .ok_or_else(|| invalid("missing request owner"))?
                                .to_string(),
                            origin: *origin,
                            observation: *observation,
                            prompt: prompt.clone(),
                            result: None,
                            request: request.clone(),
                            decision: None,
                            consumed: false,
                            revoked: false,
                            denied: false,
                        });
                    }
                    HitlChange::Observed { observation } => {
                        if self.call_id(*observation) != hitl.observing_call_id {
                            return Err(invalid("invalid observing call"));
                        }
                        let prior = self
                            .external_requests
                            .iter()
                            .find(|r| r.id == hitl.request_id)
                            .ok_or_else(|| invalid("unknown request"))?;
                        if prior.consumed
                            || prior.revoked
                            || self.call_id(prior.origin) != hitl.origin_call_id
                        {
                            return Err(invalid("request cannot be transferred"));
                        }
                        let turn = self
                            .turns
                            .iter_mut()
                            .find(|turn| Some(turn.id.as_str()) == owner)
                            .ok_or_else(|| invalid("unknown observing turn"))?;
                        let r = self
                            .external_requests
                            .iter_mut()
                            .find(|r| r.id == hitl.request_id)
                            .expect("validated request");
                        r.turn_id = turn.id.clone();
                        r.observation = *observation;
                        if turn.state == TurnState::Active {
                            turn.state = TurnState::Suspended {
                                request_id: hitl.request_id.clone(),
                            };
                        }
                    }
                    change => {
                        let stored = self
                            .external_requests
                            .iter()
                            .find(|r| r.id == hitl.request_id)
                            .ok_or_else(|| invalid("unknown external request"))?;
                        if owner != Some(stored.turn_id.as_str())
                            || self.call_id(stored.origin) != hitl.origin_call_id
                            || self.call_id(stored.observation) != hitl.observing_call_id
                        {
                            return Err(invalid("external request attribution changed"));
                        }
                        let r = self
                            .external_requests
                            .iter_mut()
                            .find(|r| r.id == hitl.request_id)
                            .ok_or_else(|| invalid("unknown external request"))?;
                        match change {
                            HitlChange::Revoked if !r.consumed && !r.revoked => r.revoked = true,
                            HitlChange::Resolved { response }
                                if r.decision.is_none() && !r.revoked =>
                            {
                                r.decision = Some(response.clone())
                            }
                            HitlChange::Denied { reason } if r.decision.is_none() && !r.revoked => {
                                r.denied = true;
                                r.decision = Some(serde_json::json!({"denied":reason}))
                            }
                            HitlChange::Consumed
                                if r.decision.is_some() && !r.consumed && !r.revoked =>
                            {
                                r.consumed = true
                            }
                            HitlChange::Finished { result } if r.consumed && r.result.is_none() => {
                                r.result = Some(result.clone())
                            }
                            _ => return Err(invalid("invalid decision transition")),
                        }
                    }
                };
                None
            }
            E::Open(e) => Some(H::Opened {
                initial: e.data.initial.clone(),
                instructions: e.data.instructions.clone(),
                mode: e.data.mode.clone(),
            }),
            E::HostReply(e) => {
                let turn = self
                    .turns
                    .iter_mut()
                    .find(|t| Some(t.id.as_str()) == owner)
                    .ok_or_else(|| invalid("unknown host reply owner"))?;
                if turn.state != TurnState::Queued || turn.transcript_position.is_none() {
                    return Err(invalid("host reply requires a delivered input"));
                }
                turn.assistant_message_id = Some(e.data.message_id.clone());
                turn.state = TurnState::Completed {
                    answer: e.data.text.clone(),
                };
                Some(H::HostReply(e.data.clone()))
            }
            E::Message(e) => {
                if let Some(owner) = owner {
                    let turn = self
                        .turns
                        .iter_mut()
                        .find(|t| t.id == owner)
                        .ok_or_else(|| invalid("unknown message owner"))?;
                    if turn.input != e.data.content || turn.transcript_position.is_some() {
                        return Err(invalid("authored input differs or was already appended"));
                    }
                    turn.transcript_position = Some(e.data.position);
                }
                Some(H::User {
                    message: e.data.position,
                    content: e.data.content.clone(),
                })
            }
            E::Response(e) => {
                if let Some(owner) = owner {
                    self.response_owners.push(owner.to_owned())
                } else if self.turns.is_empty() {
                    self.imported_responses += 1;
                } else {
                    return Err(invalid("unowned session response"));
                }
                Some(H::Response {
                    response: e.data.response,
                    message: e.data.message,
                    origin: e.data.origin.clone(),
                    offered_tools: e.data.offered_tools.clone(),
                    output: e.data.output.clone(),
                })
            }
            E::ToolCall(e) => {
                self.capture_binding(&e.data.call)?;
                Some(H::ToolStarted {
                    action: e.data.call.position,
                    ordinal: e.data.ordinal,
                })
            }
            E::ToolResult(e) => {
                self.capture_binding(&e.data.call)?;
                Some(H::ActionResolved {
                    action: e.data.call.position,
                    resolution: e.data.resolution.clone(),
                })
            }
            E::Submission(e) => {
                self.capture_binding(&e.data.call)?;
                Some(H::SubmissionCompleted {
                    action: e.data.call.position,
                    acknowledgement: e.data.acknowledgement.clone(),
                    kind: e.data.kind,
                })
            }
            E::Compaction(e) => Some(H::Compacted {
                view: e.data.view.clone(),
                summarizer: e.data.summarizer.clone(),
                output: e.data.output.clone(),
            }),
            E::Checkpoint(e) => Some(H::Checkpoint {
                checkpoint: e.data.clone(),
            }),
            E::Finish(e) => Some(H::Finished { kind: e.data }),
            E::Stop(e) => Some(H::Stopped {
                category: e.data.category,
                message: e.data.message.clone(),
            }),
        };
        if let Some(event) = protocol {
            self.records.push(HistoryRecord {
                version: 2,
                conversation: id.session,
                seq: self.records.len() as u64,
                event,
            })
        }
        self.next_event_sequence += 1;
        Ok(())
    }

    fn capture_binding(
        &mut self,
        call: &crate::harness::hooks::CallIdentity,
    ) -> Result<(), SessionHistoryError> {
        if self.call_id(call.position) != call.id {
            if self
                .call_bindings
                .iter()
                .any(|b| b.position == call.position)
            {
                return Err(SessionHistoryError::Invalid("call identity changed".into()));
            }
            self.call_bindings.push(CallBinding {
                position: call.position,
                id: call.id.clone(),
            });
        }
        Ok(())
    }
}

/// The session's ordered history, shared with the dispatcher that publishes its transitions.
#[derive(Clone)]
pub(crate) struct SessionSnapshot(std::sync::Arc<std::sync::RwLock<SessionHistory>>);

impl SessionSnapshot {
    pub(crate) fn new(history: SessionHistory) -> Self {
        Self(std::sync::Arc::new(std::sync::RwLock::new(history)))
    }

    pub(crate) fn read<T>(&self, read: impl FnOnce(&SessionHistory) -> T) -> T {
        read(&self.0.read().expect("history lock poisoned"))
    }

    pub(crate) fn call_id(&self, position: ActionPosition) -> String {
        self.read(|history| history.call_id(position))
    }

    pub(crate) fn apply(
        &self,
        event: &crate::harness::hooks::HarnessEvent,
    ) -> Result<(), SessionHistoryError> {
        self.0.write().expect("history lock poisoned").apply(event)
    }
}
