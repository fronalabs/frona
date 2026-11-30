//! Persistent history is a frozen request prefix, not a fabricated SDK event log.
//!
//! The adapter preserves native builder output and stored-row provenance. New
//! model responses/actions belong to the shared SDK Conversation; prefix-local
//! positions are not its action IDs or evidence of live feedback delivery.
//!
//! Runtime integration must append `Conversation::request_messages()` from the
//! new live turn to this prefix, then record only new responses/actions through
//! that Conversation. A fresh `Conversation::default()` avoids repeating the
//! input already present in the persisted prefix. Prefix positions must never
//! be passed as live original positions when recording report delivery.
//!
//! Controlled preparation shares the live budget, cancellation and report with
//! the main turn, including actual summary generation and provider retries.

use frona_harness::{
    conversation::HistoryView,
    inference::{ModelGroup, ModelRequest, context::InputTokenEstimate},
};
use rig_core::completion::request::ToolDefinition;

use crate::{
    agent::context::AgentContextScope,
    core::error::AppError,
    inference::conversation::{ConversationBuilder, ConversationContext, ModelConversationHistory},
};

use super::{
    compactor::{ChatCompactor, CompactionContext, validate_initial_context},
    message::models::Message,
    service::ChatService,
};

/// Canonical rows and their exact native projection, including saved context.
/// No model/tool, live source capture, or message update occurs while loading.
pub struct PersistentConversation {
    chat_id: String,
    stored_messages: Vec<Message>,
    stored_calls: Vec<crate::inference::tool_call::ToolCall>,
    model_history: ModelConversationHistory,
    input_token_estimate: Option<InputTokenEstimate>,
    compacted: bool,
}

/// Live dependencies are supplied only at the explicit compaction boundary.
pub struct PersistentRequest<'a> {
    pub agent_context: AgentContextScope<'a>,
    pub system_prompt: &'a str,
    pub model_group: &'a ModelGroup,
    pub tools: &'a [ToolDefinition],
}

/// Reads an authorized chat prefix through the same projection used by live requests.
pub struct ChatHistoryReader<'a> {
    pub service: &'a ChatService,
    pub chat_id: &'a str,
    pub through_message: Option<&'a str>,
    pub builder: &'a dyn ConversationBuilder,
    pub context: &'a ConversationContext,
}

pub(crate) fn chat_session_id(chat: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("frona/chat/{chat}").as_bytes(),
    )
}

impl ChatHistoryReader<'_> {
    async fn authorized_prefix(&self) -> Result<PersistentConversation, AppError> {
        self.service
            .get_chat(&self.context.user_id, self.chat_id)
            .await?;
        PersistentConversation::load(
            self.service,
            self.chat_id,
            self.through_message,
            self.builder,
            self.context,
        )
        .await
    }
}

#[async_trait::async_trait]
impl frona_harness::persistence::HistoryReader for ChatHistoryReader<'_> {
    type Error = AppError;

    async fn read_messages(&self) -> Result<Vec<rig_core::completion::Message>, AppError> {
        Ok(self.authorized_prefix().await?.into_model_history().history)
    }
}

/// Historical chats retain the original authorized provider projection. Legacy
/// rows lack SDK admission records and therefore supply no recoverable actions.
#[async_trait::async_trait]
impl frona_harness::persistence::SessionHistoryReader for ChatHistoryReader<'_> {
    async fn load(
        &mut self,
    ) -> Result<frona_harness::session::SessionHistory, frona_harness::session::SessionHistoryError>
    {
        let source = |e: AppError| frona_harness::session::SessionHistoryError::Source(Box::new(e));
        self.service
            .get_chat(&self.context.user_id, self.chat_id)
            .await
            .map_err(source)?;
        if let Some(history) =
            super::service::session_store::ChatSessionStore::read(self.service, self.chat_id)
                .await?
        {
            if self.through_message.is_some() {
                return Err(frona_harness::session::SessionHistoryError::Invalid(
                    "Use a session event cursor for a managed chat prefix".into(),
                ));
            }
            return Ok(history);
        }
        self.service
            .ensure_legacy_session_idle(self.chat_id)
            .await
            .map_err(source)?;
        let legacy = PersistentConversation::load(
            self.service,
            self.chat_id,
            self.through_message,
            self.builder,
            self.context,
        )
        .await
        .map_err(source)?;
        let archive = legacy.into_archive();
        let mut history =
            frona_harness::session::SessionHistory::empty(chat_session_id(self.chat_id));
        history.archive = archive;
        Ok(history)
    }
}

impl PersistentConversation {
    fn into_archive(self) -> frona_harness::session::ArchivedTranscript {
        use std::collections::HashMap;
        let rows: HashMap<_, _> = self
            .stored_messages
            .iter()
            .map(|row| (row.id.as_str(), row))
            .collect();
        let mut warnings = std::collections::BTreeSet::new();
        let mut calls = Vec::new();
        for row in &self.stored_messages {
            if row.role == super::message::models::MessageRole::Agent
                && row.provider_turns.is_empty()
            {
                warnings.insert(format!(
                    "Message {} predates native provider response capture",
                    row.id
                ));
            }
        }
        for call in self.stored_calls {
            let Some(owner) = rows.get(call.message_id.as_str()) else {
                continue;
            };
            let prefix = format!("{}-{}-", call.message_id, call.turn);
            let slot = call.id.strip_prefix(&prefix).and_then(|n| n.parse().ok());
            if slot.is_none() || !owner.provider_turns.contains_key(&call.turn.to_string()) {
                warnings.insert(format!(
                    "Original proposal order or native content is unavailable for call {}",
                    call.id
                ));
            }
            calls.push(frona_harness::session::ArchivedToolCall {
                id: call.id,
                message_id: call.message_id,
                response: call.turn,
                slot,
                provider_call_id: call.provider_call_id,
            });
        }
        let transcript = self.model_history;
        frona_harness::session::ArchivedTranscript {
            messages: transcript.history,
            rows: transcript
                .row_ids
                .into_iter()
                .zip(transcript.row_ends)
                .collect(),
            summary_end: transcript.summary_end,
            tool_calls: calls,
            replay_warnings: warnings.into_iter().collect(),
        }
    }

    /// Load only through the requested persisted row, excluding later arrivals.
    /// Builders keep ownership of attachments, cross-agent projection, and frozen
    /// processed text. Summary context is loaded by signature, never recollected.
    pub async fn load(
        service: &ChatService,
        chat_id: &str,
        through_message: Option<&str>,
        builder: &dyn ConversationBuilder,
        context: &ConversationContext,
    ) -> Result<Self, AppError> {
        let loaded = service.compactor().load_conversation(chat_id).await?;
        let mut stored_messages = loaded.messages;
        if let Some(id) = through_message {
            let index = stored_messages
                .iter()
                .position(|message| message.id == id)
                .ok_or_else(|| {
                    AppError::Conflict("Requested row is outside the active conversation".into())
                })?;
            stored_messages.truncate(index + 1);
        }
        let tool_calls = service.get_tool_calls(chat_id).await?;
        crate::inference::conversation::validate_provider_turns(&stored_messages, &tool_calls)?;
        let mut model_history = builder
            .build(
                &stored_messages,
                &tool_calls,
                context,
                loaded.summary.as_deref(),
            )
            .await;
        model_history.validate_source(&stored_messages, loaded.summary.as_deref())?;
        model_history.set_summary_context(loaded.agent_context.as_deref());
        HistoryView::persisted(&model_history.history).map_err(invalid_history)?;
        Ok(Self {
            chat_id: chat_id.into(),
            stored_messages,
            stored_calls: tool_calls,
            model_history,
            input_token_estimate: None,
            compacted: false,
        })
    }

    /// Selected persisted rows in the same order as `model_history().row_ids`.
    /// Compacted rows remain untouched in the canonical repository.
    pub fn stored_messages(&self) -> &[Message] {
        &self.stored_messages
    }
    pub fn model_history(&self) -> &ModelConversationHistory {
        &self.model_history
    }
    pub fn into_model_history(self) -> ModelConversationHistory {
        self.model_history
    }
    pub fn input_token_estimate(&self) -> Option<InputTokenEstimate> {
        self.input_token_estimate
    }
    pub fn was_compacted(&self) -> bool {
        self.compacted
    }

    /// Prepare a shared SDK request after optional asynchronous compaction. The
    /// compactor commits its canonical summary/context before exposing the new
    /// view; a failure leaves this adapter's previously selected history intact.
    /// This performs no main-model invocation or tool dispatch.
    pub async fn prepare(
        &mut self,
        compactor: &ChatCompactor,
        request: PersistentRequest<'_>,
        execution: frona_harness::harness::execution::ExecutionControl<'_>,
    ) -> Result<ModelRequest, AppError> {
        let outcome = compactor
            .compact_chat(
                &self.chat_id,
                CompactionContext {
                    agent_context: request.agent_context,
                    system_prompt: request.system_prompt,
                    model_group: request.model_group,
                    model_history: &self.model_history,
                    tools: request.tools,
                },
                execution,
            )
            .await?;
        validate_initial_context(
            &outcome.model_history.history,
            request.system_prompt,
            request.model_group,
            request.tools,
            outcome.input_token_estimate,
        )?;
        let messages = HistoryView::persisted(&outcome.model_history.history)
            .map_err(invalid_history)?
            .messages();
        self.stored_messages
            .retain(|message| outcome.model_history.row_ids.contains(&message.id));
        self.model_history = outcome.model_history;
        self.input_token_estimate = outcome.input_token_estimate;
        self.compacted = outcome.compacted;
        Ok(ModelRequest {
            system: request.system_prompt.into(),
            messages,
            tools: request.tools.to_vec(),
            schema: None,
            // Keep per-model request settings, including fallback output limits.
            max_tokens: None,
            temperature: None,
        })
    }
}

fn invalid_history(error: frona_harness::conversation::CompactionError) -> AppError {
    AppError::Validation(format!("Invalid persisted conversation: {error}"))
}
