//! Bind ordinary Frona chat to a long-lived SDK session.
use super::{Harness, factory::ChatUsageObserver};
use crate::{
    chat::{
        conversation::ChatHistoryReader,
        models::Chat,
        service::session_store::{ChatSessionStore, SessionLease},
    },
    core::error::AppError,
    inference::{
        conversation::{ConversationContext, DefaultConversationBuilder},
        hitl::{Hitl, HitlOutcome, HitlResponse},
        usage::{InferenceKind, UsageContext},
    },
    tool::{
        InferenceContext,
        sdk_adapter::{ToolEffects, legacy_error},
    },
};
use frona_harness::{
    inference::Model,
    session::{PreparedInput, PreparedTurn, Session, SessionError, TurnHost, TurnPreparation},
    tools::{ToolContext, ToolResult},
};
use rig_core::completion::request::ToolDefinition;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::OnceCell;

type ChatSessionCell = Arc<OnceCell<(Session, SessionLease)>>;

#[derive(Default)]
pub(super) struct ChatSessions {
    chats: Mutex<HashMap<(String, String), ChatSessionCell>>,
}

fn session_error(error: impl std::fmt::Display) -> SessionError {
    SessionError::Interrupted(error.to_string())
}
impl Harness {
    /// Authenticated callers share the same model driver and process-local tools.
    pub async fn open_chat_session(
        self: &Arc<Self>,
        user_id: &str,
        chat_id: &str,
    ) -> Result<Session, AppError> {
        let chat = self.chat_service.get_chat(user_id, chat_id).await?;
        if chat.task_id.is_some() {
            return Err(AppError::Validation(
                "Task chats use the task executor".into(),
            ));
        }
        self.resume_session(chat).await
    }

    pub(crate) async fn open_task_session(
        self: &Arc<Self>,
        task: &crate::agent::task::models::Task,
        chat_id: &str,
    ) -> Result<Session, AppError> {
        let chat = self.chat_service.get_chat(&task.user_id, chat_id).await?;
        if chat.task_id.as_deref() != Some(&task.id) {
            return Err(AppError::Conflict("Task does not own this chat".into()));
        }
        self.resume_session(chat).await
    }

    async fn resume_session(self: &Arc<Self>, chat: Chat) -> Result<Session, AppError> {
        let session = self.load_chat_session(chat).await?;
        session
            .resume()
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;
        Ok(session)
    }

    async fn load_chat_session(self: &Arc<Self>, chat: Chat) -> Result<Session, AppError> {
        let key = (chat.user_id.clone(), chat.id.clone());
        let cell = self
            .sessions
            .chats
            .lock()
            .expect("chat sessions")
            .entry(key)
            .or_default()
            .clone();
        let session = cell
            .get_or_try_init(|| self.build_chat_session(chat, Arc::downgrade(&cell)))
            .await?;
        Ok(session.0.clone())
    }

    /// An aborted executor relinquishes its in-flight model request. Recovery
    /// can claim the same journal after the old worker has stopped writing.
    pub(crate) async fn interrupt_task_session(
        &self,
        user: &str,
        chat: &str,
    ) -> Result<(), AppError> {
        let key = (user.to_owned(), chat.to_owned());
        let cell = self
            .sessions
            .chats
            .lock()
            .expect("chat sessions")
            .get(&key)
            .cloned();
        if let Some(cell) = cell
            && let Some((session, lease)) = cell.get()
        {
            session
                .dispose()
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?;
            lease.release().await?;
            let mut chats = self.sessions.chats.lock().expect("chat sessions");
            if chats
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &cell))
            {
                chats.remove(&key);
            }
        }
        Ok(())
    }

    pub(crate) async fn ordinary_session_chat(
        self: &Arc<Self>,
        chat: &Chat,
    ) -> Result<bool, AppError> {
        if chat.task_id.is_some() {
            return Ok(false);
        }
        if self
            .managed_chat_session(&chat.user_id, &chat.id)
            .await?
            .is_some()
        {
            return Ok(true);
        }
        if chat.channel_id.is_some()
            || self.active_sessions.is_registered(&chat.id)
            || self
                .chat_service
                .executions
                .has_handles(&chat.user_id, &chat.id)
        {
            return Ok(false);
        }
        let agent = self
            .agent_service
            .get(&chat.user_id, &chat.agent_id)
            .await?;
        if agent.heartbeat_chat_id.as_ref() == Some(&chat.id) {
            return Ok(false);
        }
        // Legacy admission can record the inbound even before a model is configured.
        if self
            .chat_service
            .model_providers()
            .resolve_with_fallback(
                &frona_harness::inference::ModelRef(agent.model_group.into()),
                &frona_harness::inference::ModelRef::PRIMARY,
            )
            .is_err()
        {
            return Ok(false);
        }
        match self.chat_service.ensure_legacy_session_idle(&chat.id).await {
            Ok(()) => Ok(true),
            Err(AppError::Conflict(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn managed_chat_session(
        self: &Arc<Self>,
        user_id: &str,
        chat_id: &str,
    ) -> Result<Option<Session>, AppError> {
        let chat = self.chat_service.get_chat(user_id, chat_id).await?;
        let cached = self
            .sessions
            .chats
            .lock()
            .expect("chat sessions")
            .get(&(user_id.to_owned(), chat_id.to_owned()))
            .and_then(|cell| cell.get())
            .map(|(session, _)| session.clone());
        if let Some(session) = cached {
            return Ok(Some(session));
        }
        if self.chat_service.has_chat_session(chat_id).await? {
            return self.load_chat_session(chat).await.map(Some);
        }
        Ok(None)
    }

    pub(crate) async fn resolve_chat_approval(
        self: &Arc<Self>,
        call_id: &str,
        request_id: Option<&str>,
        response: HitlResponse,
    ) -> Result<crate::inference::hitl::ResolveOutcome, AppError> {
        use crate::inference::hitl::ResolveOutcome;
        let call = self
            .chat_service
            .get_tool_call(call_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("tool call {call_id}")))?;
        let chat = self
            .chat_service
            .find_chat(&call.chat_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("chat {}", call.chat_id)))?;
        let Some(session) = self.managed_chat_session(&chat.user_id, &chat.id).await? else {
            return self.resolve_and_resume(call_id, response).await;
        };
        let history = session.history().await;
        let mut requests = history.external_requests.iter().filter(|request| {
            history.call_id(request.observation) == call_id
                && request_id.is_none_or(|id| id == request.id)
        });
        let request = requests.next().ok_or_else(|| {
            AppError::Conflict("Approval does not belong to this tool call".into())
        })?;
        if requests.next().is_some() {
            return Err(AppError::Conflict(
                "Multiple approvals use this call. Supply the approval request ID.".into(),
            ));
        }
        session
            .resolve(&request.id, serde_json::to_value(response)?)
            .await
            .map_err(|e| match e {
                SessionError::Conflict(reason) => AppError::Conflict(reason),
                e => AppError::Internal(e.to_string()),
            })?;
        session
            .resume()
            .await
            .map_err(|error| AppError::Internal(error.to_string()))?;
        if request.decision.is_some() {
            return Ok(ResolveOutcome::AlreadyResolved);
        }
        Ok(ResolveOutcome::Resolved {
            should_resume: chat.task_id.is_some(), // Task executor observes the resumed SDK turn.
            user_id: chat.user_id,
            chat_id: chat.id,
            message_id: call.message_id,
            task_id: chat.task_id,
        })
    }

    pub(crate) async fn submit_chat_input(
        self: &Arc<Self>,
        chat: Chat,
        request_id: String,
        target: Option<(String, frona_harness::session::DeliveryMode)>,
        message: crate::chat::message::models::SendMessageRequest,
        text_only: bool,
        command: Option<crate::chat::message::models::MessageCommand>,
    ) -> Result<frona_harness::session::SavedTurn, AppError> {
        let owner = self.clone();
        tokio::spawn(async move {
            use crate::chat::service::session_store::ChatInput;
            let (expected_turn, delivery) = target.unzip();
            // Reconstruct retries from the accepted receipt; files or dynamic context
            // may have changed since the first acknowledgement was lost.
            let mailbox = owner.active_sessions.follow_ups.mailbox(&chat.id);
            let _admission = mailbox.lock().await;
            if let Ok(id) = uuid::Uuid::parse_str(&request_id)
                && owner.chat_service.follow_up_receipt(id).await?.is_some()
            {
                return Err(AppError::Conflict(
                    "Follow-up request ID already used".into(),
                ));
            }
            let session = owner.open_chat_session(&chat.user_id, &chat.id).await?;
            let chat = owner.chat_service.get_chat(&chat.user_id, &chat.id).await?;
            if let Some(prior) = session
                .history()
                .await
                .turns
                .into_iter()
                .find(|t| t.request_id == request_id)
            {
                let original: ChatInput = serde_json::from_value(
                    prior
                        .metadata
                        .clone()
                        .ok_or_else(|| AppError::Conflict("Request ID already used".into()))?,
                )?;
                if original.text_only != text_only
                    || original.content != message.content
                    || original.attachments != message.attachments
                    || message.metadata.as_ref().filter(|v| !v.is_empty())
                        != (!original.message_metadata.is_empty())
                            .then_some(&original.message_metadata)
                    || original.command != command
                    || prior.expected_turn != expected_turn
                    || delivery.is_some_and(|d| d != prior.delivery)
                {
                    return Err(AppError::Conflict(
                        "Request ID already used with different input".into(),
                    ));
                }
                return Ok(prior);
            }
            let title = chat.title.is_none().then(|| {
                (
                    chat.id.clone(),
                    chat.agent_id.clone(),
                    message.content.clone(),
                    owner.broadcast_service.create_event_sender(
                        &chat.user_id,
                        &chat.id,
                        chat.space_id.clone(),
                    ),
                )
            });
            let mut input = owner
                .chat_service
                .session_input(chat, message, text_only, command)
                .await?
                .request_id(request_id);
            input.expected_turn = expected_turn;
            let turn = match delivery {
                Some(mode) => session.send_with_mode(input, mode).await,
                None => session.send(input).await,
            }
            .map_err(|e| match e {
                SessionError::Conflict(reason) => AppError::Conflict(reason),
                e => AppError::Internal(e.to_string()),
            })?;
            if let Some((id, agent, content, events)) = title {
                let service = owner.chat_service.clone();
                tokio::spawn(async move {
                    if let Ok(title) = service.generate_title(&id, &agent, &content).await {
                        events
                            .send_kind(crate::chat::broadcast::BroadcastEventKind::Title { title });
                    }
                });
            }
            session
                .history()
                .await
                .turns
                .into_iter()
                .find(|t| t.id == turn.id())
                .ok_or_else(|| AppError::Internal("Missing admission receipt".into()))
        })
        .await
        .map_err(|error| AppError::Internal(error.to_string()))?
    }

    fn chat_builder(&self) -> DefaultConversationBuilder {
        DefaultConversationBuilder {
            agent_service: self.agent_service.clone(),
            storage_service: self.storage_service.clone(),
            user_service: self.user_service.clone(),
        }
    }

    fn session_builder(
        &self,
        chat: &Chat,
    ) -> Arc<dyn crate::inference::conversation::ConversationBuilder> {
        if chat.task_id.is_some() {
            Arc::new(crate::inference::conversation::TaskConversationBuilder {
                user_service: self.user_service.clone(),
                storage_service: self.storage_service.clone(),
                agent_service: self.agent_service.clone(),
                continuation_prompt: None,
            })
        } else {
            Arc::new(self.chat_builder())
        }
    }

    async fn build_chat_session(
        self: &Arc<Self>,
        chat: Chat,
        cell: Weak<OnceCell<(Session, SessionLease)>>,
    ) -> Result<(Session, SessionLease), AppError> {
        let agent = self
            .agent_service
            .get(&chat.user_id, &chat.agent_id)
            .await?;
        let group = self.chat_service.model_providers().resolve_with_fallback(
            &frona_harness::inference::ModelRef(agent.model_group.into()),
            &frona_harness::inference::ModelRef::PRIMARY,
        )?;
        let context = ConversationContext {
            user_id: chat.user_id.clone(),
            agent_id: chat.agent_id.clone(),
            model_config: group.main.clone(),
        };
        let builder = self.session_builder(&chat);
        let mut store = ChatSessionStore::open(ChatHistoryReader {
            service: &self.chat_service,
            chat_id: &chat.id,
            through_message: None,
            builder: builder.as_ref(),
            context: &context,
        })
        .await
        .map_err(|e| AppError::Conflict(e.to_string()))?;
        let lease = store.acquire(&self.chat_service).await?;
        let key = (chat.user_id.clone(), chat.id.clone());
        let events = self.broadcast_service.create_event_sender(
            &chat.user_id,
            &chat.id,
            chat.space_id.clone(),
        );
        let history = frona_harness::persistence::SessionHistoryReader::load(&mut store)
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let updates = super::chat_updates::ChatUpdates::new(
            chat.task_id.is_some(),
            self.chat_service.clone(),
            chat.user_id.clone(),
            events.clone(),
            &history,
        );
        let host = ChatTurnHost {
            task_budget: chat
                .task_id
                .as_ref()
                .map(|_| Arc::new(frona_harness::harness::budget::DefaultBudget::default())),
            lease: lease.clone(),
            harness: Arc::downgrade(self),
            user: chat.user_id,
            chat: chat.id,
        };
        let result = frona_harness::harness::Harness::new(Model::from_group(group))
            .session()
            .with_shutdown(self.shutdown_token.child_token())
            .host(host)
            .hook(updates)
            .open(store)
            .await;
        let session = match result {
            Ok(session) => session,
            Err(error) => {
                lease.release().await?;
                return Err(AppError::Internal(error.to_string()));
            }
        };
        let owner = Arc::downgrade(self);
        let shutdown = self.shutdown_token.clone();
        let owned = session.clone();
        let retained_lease = lease.clone();
        let mailbox = self.active_sessions.follow_ups.mailbox(&key.1);
        tokio::spawn(async move {
            let _admission = loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break None,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(12)) => {
                        if let Err(error) = lease.renew().await { tracing::warn!(%error, "Lost chat session lease"); break None; }
                        if let Ok(admission) = mailbox.try_lock() && (owned.dispose_if_idle().await || owner.strong_count() == 0) { break Some(admission); }
                    }
                }
            };
            if shutdown.is_cancelled() {
                let _ = owned.shutdown(std::time::Duration::from_secs(5)).await;
            } else {
                let _ = owned.dispose().await;
            }
            if let Err(error) = lease.release().await {
                tracing::warn!(%error, "Failed to release chat session lease");
            }
            if let Some(owner) = owner.upgrade() {
                let mut chats = owner.sessions.chats.lock().expect("chat sessions");
                if chats
                    .get(&key)
                    .is_some_and(|entry| Arc::downgrade(entry).ptr_eq(&cell))
                {
                    chats.remove(&key);
                }
            }
        });
        Ok((session, retained_lease))
    }
}

#[derive(Clone)]
struct ChatTurnHost {
    task_budget: Option<Arc<frona_harness::harness::budget::DefaultBudget>>,
    lease: SessionLease,
    harness: Weak<Harness>,
    user: String,
    chat: String,
}

impl ChatTurnHost {
    fn harness(&self) -> Result<Arc<Harness>, SessionError> {
        self.harness
            .upgrade()
            .ok_or_else(|| session_error("Frona shut down"))
    }

    async fn tool_context(&self, agent: &str) -> Result<InferenceContext, AppError> {
        let h = self
            .harness()
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let chat = h.chat_service.get_chat(&self.user, &self.chat).await?;
        let user = h
            .user_service
            .find_by_id(&self.user)
            .await?
            .ok_or_else(|| AppError::NotFound("User not found".into()))?;
        let agent = h.agent_service.get(&self.user, agent).await?;
        let events =
            h.broadcast_service
                .create_event_sender(&self.user, &chat.id, chat.space_id.clone());
        let task = h.chat_task(&chat).await?;
        let mut context = InferenceContext::new(
            user,
            agent,
            chat,
            events,
            h.shutdown_token.clone(),
            h.shutdown_token.child_token(),
        );
        context.task = task;
        Ok(context)
    }

    async fn resume_tool(
        &self,
        callback: &str,
        agent: &str,
        prompt: &Hitl,
        decision: Value,
        ctl: &ToolContext<'_>,
    ) -> ToolResult {
        let h = self
            .harness()
            .map_err(frona_harness::tools::ToolError::failed)?;
        let mut ctx = self.tool_context(agent).await.map_err(legacy_error)?;
        ctx.cancel_token = ctl.cancellation.clone();
        let registry = h
            .chat_tools(
                &self.user,
                &ctx.agent,
                crate::inference::request::active_chat(&ctx).map_err(legacy_error)?,
                ctx.task.as_ref(),
            )
            .await;
        if !registry.definitions().iter().any(|d| d.id == callback) {
            return Err(frona_harness::tools::ToolError::failed(
                "Permission to resume this tool was revoked",
            ));
        }
        let tool = h
            .tool_manager
            .find_user_tool_for_resume(&self.user, callback)
            .await
            .ok_or_else(|| {
                frona_harness::tools::ToolError::failed("Tool continuation unavailable")
            })?;
        let decision: HitlResponse =
            serde_json::from_value(decision).map_err(frona_harness::tools::ToolError::failed)?;
        self.lease.check().await.map_err(legacy_error)?;
        match tool
            .on_resume(callback, &prompt.request, decision, &ctx)
            .await
            .map_err(legacy_error)?
        {
            HitlOutcome::Resolved(text) => Ok(frona_harness::tools::ToolOutput::text(text)),
            HitlOutcome::Denied(reason) => Err(frona_harness::tools::ToolError::Feedback(
                frona_harness::tools::ToolOutput::text(reason),
            )),
        }
    }
}

#[async_trait::async_trait]
impl TurnHost for ChatTurnHost {
    fn project_request(&self, request: &mut frona_harness::inference::ModelRequest) {
        request.messages = crate::tool::runtime_dispatch::project_messages(&request.messages);
    }
    async fn authorize(
        &self,
        _: uuid::Uuid,
        _: &str,
        _: &rig_core::completion::message::ToolCall,
    ) -> Result<bool, SessionError> {
        self.lease.check().await.map_err(session_error)?;
        Ok(true)
    }
    async fn prepare(&self, input: TurnPreparation<'_>) -> Result<PreparedInput, SessionError> {
        self.lease.check().await.map_err(session_error)?;
        let h = self.harness()?;
        let chat = h
            .chat_service
            .get_chat(&self.user, &self.chat)
            .await
            .map_err(session_error)?;
        let mut chat = chat;
        let mut user_row = if chat.task_id.is_none() {
            Some(
                h.chat_service
                    .get_message(&self.user, &input.turn.user_message_id)
                    .await
                    .map_err(session_error)?,
            )
        } else {
            None
        };
        if let Some(agent) = user_row.as_ref().and_then(|row| row.agent_id.as_ref()) {
            chat.agent_id = agent.clone();
        }
        let bound = user_row.as_ref().map(|row| row.id.as_str());
        let mut session = crate::chat::session::ChatSessionContext::build(
            &h,
            &self.user,
            chat.clone(),
            bound,
            h.shutdown_token.child_token(),
            h.session_builder(&chat),
            &[],
            Default::default(),
        )
        .await
        .map_err(session_error)?;
        if let Some(user_row) = user_row.as_mut()
            && let Some(crate::chat::message::models::MessageCommand::Command { name, args }) =
                user_row.command.clone()
            && let Some(command) = h.commands.get(&name)
        {
            use crate::chat::command::{CommandContext, CommandOutcome};
            if name == "clear" {
                return Err(session_error("Start a new chat to clear this conversation"));
            }
            let user = session.tool_ctx.user.clone();
            let mut reply = crate::chat::message::models::Message::builder(
                &self.chat,
                crate::chat::message::models::MessageRole::Agent,
                String::new(),
            )
            .build();
            reply.id = input.assistant_message_id.into();
            let mut ctx = CommandContext {
                harness: &h,
                session: &mut session,
                user: &user,
                chat: &mut chat,
                request: user_row,
                response: &mut reply,
            };
            return match command.run(&args, &mut ctx).await.map_err(session_error)? {
                CommandOutcome::Message(text) => Ok(PreparedInput::Reply {
                    text,
                    command: Some(name),
                }),
                CommandOutcome::End => Ok(PreparedInput::CommandHandled { command: name }),
                CommandOutcome::Prompt(_) => Err(session_error(
                    "Prompt commands must bind their input at admission",
                )),
            };
        }
        let text_only = input
            .turn
            .metadata
            .as_ref()
            .and_then(|v| v.get("text_only"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let registry = session.tool_registry;
        let context = Arc::new(session.tool_ctx);
        let mut tools = frona_harness::tools::ToolRegistry::default();
        for definition in crate::inference::tool_loop::to_rig_tool_definitions(
            registry.definitions(),
            registry.mcp_bridge_mode(),
        ) {
            if text_only {
                break;
            }
            tools
                .register(ChatTool {
                    definition,
                    host: self.clone(),
                    context: context.clone(),
                })
                .map_err(session_error)?;
        }
        let group = session.model_group;
        let mut prepared = PreparedTurn::new(
            Model::from_group(group.clone()),
            tools,
            self.task_budget.clone().unwrap_or_default(),
        );
        if !text_only {
            let events = context.event_tx.clone();
            prepared.on_progress = Some(Arc::new(move |progress| {
                use crate::inference::tool_loop::{InferenceEvent, InferenceEventKind};
                let kind = match progress {
                    frona_harness::harness::progress::Progress::Text { text, .. } => {
                        InferenceEventKind::Text(text.clone())
                    }
                    frona_harness::harness::progress::Progress::Reasoning { text, .. } => {
                        InferenceEventKind::Reasoning(text.clone())
                    }
                    _ => return,
                };
                events.send(InferenceEvent { kind });
            }));
        }
        prepared.execution_controls = !text_only;
        prepared.tool_round_limit = Some(if text_only {
            0
        } else {
            group.inference.max_tool_turns as usize
        });
        if session.model_history.summary_end > 0
            && let Some(first) = session.model_history.row_ids.first()
        {
            prepared.context.summary = Some(Box::new((
                session.model_history.history[0].clone(),
                first.clone(),
            )));
        }
        prepared.context.instructions = session.system_prompt;
        prepared.context.max_tokens = group.max_tokens;
        prepared.context.temperature = group.temperature;
        prepared.observer = Some(Arc::new(ChatUsageObserver {
            service: h.usage_service.clone(),
            context: UsageContext::new(
                InferenceKind::ToolTurn {
                    agent_id: context.agent.id.clone(),
                    chat_id: self.chat.clone(),
                    message_id: input.assistant_message_id.to_owned(),
                    turn_index: 0,
                },
                &self.user,
                group.name,
            ),
        }));
        Ok(PreparedInput::Model(Box::new(prepared)))
    }
}

struct ChatTool {
    definition: ToolDefinition,
    host: ChatTurnHost,
    context: Arc<InferenceContext>,
}

#[async_trait::async_trait]
impl frona_harness::tools::Tool for ChatTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }
    async fn call(
        &mut self,
        args: Value,
        ctl: &ToolContext<'_>,
    ) -> ToolResult<frona_harness::tools::ToolOutcome> {
        let h = self
            .host
            .harness()
            .map_err(frona_harness::tools::ToolError::failed)?;
        let mut context = self
            .host
            .tool_context(&self.context.agent.id)
            .await
            .map_err(legacy_error)?;
        context.cancel_token = ctl.cancellation.clone();
        context.file_paths.clone_from(&self.context.file_paths);
        let registry = h
            .chat_tools(
                &self.host.user,
                &context.agent,
                crate::inference::request::active_chat(&context).map_err(legacy_error)?,
                context.task.as_ref(),
            )
            .await;
        self.host.lease.check().await.map_err(legacy_error)?;
        let output = crate::tool::runtime_dispatch::call_runtime_tool(
            &registry,
            &context,
            &self.definition.name,
            args,
            ctl,
        )
        .await?;
        let Some(effects) = ToolEffects::read(&output).map_err(legacy_error)? else {
            return Ok(frona_harness::tools::ToolOutcome::Finished(output));
        };
        if effects.pending_external && effects.hitl.is_none() {
            return Ok(frona_harness::tools::ToolOutcome::PendingInput {
                prompt: effects.text,
                request: serde_json::json!({"external_callback":true}),
            });
        }
        if let Some(hitl) = effects.hitl {
            return Ok(frona_harness::tools::ToolOutcome::PendingInput {
                prompt: hitl.prompt.clone(),
                request: serde_json::to_value(hitl)
                    .map_err(frona_harness::tools::ToolError::failed)?,
            });
        }
        Ok(frona_harness::tools::ToolOutcome::Finished(output))
    }

    async fn on_resume(
        &mut self,
        request: Value,
        answer: Value,
        ctl: &ToolContext<'_>,
    ) -> ToolResult {
        if let Some(result) = answer.get("recorded_result") {
            let value = result.as_str().ok_or_else(|| {
                frona_harness::tools::ToolError::failed("Invalid recorded callback result")
            })?;
            let output = frona_harness::tools::ToolOutput::text(value);
            return if answer["success"] == true {
                Ok(output)
            } else {
                Err(frona_harness::tools::ToolError::Feedback(output))
            };
        }
        let hitl =
            serde_json::from_value(request).map_err(frona_harness::tools::ToolError::failed)?;
        self.host
            .resume_tool(
                &self.definition.name,
                &self.context.agent.id,
                &hitl,
                answer,
                ctl,
            )
            .await
    }
}
