//! One authorized chat supplies both the SDK history and the ordered storage hook.
//! Each visible row update commits with the event that reconstructs it on reopen.
use super::{ChatService, Message, MessageRole, MessageStatus};
use crate::{chat::conversation::ChatHistoryReader, core::error::AppError};
use frona_harness::{
    harness::hooks::*,
    persistence::SessionHistoryReader,
    session::{ArchivedTranscript, SessionHistory, SessionHistoryError},
};
use surrealdb::{Surreal, engine::local::Db, method::Transaction, types::SurrealValue};

/// Presentation fields accompanying a frozen model input. They remain owned by
/// Frona even when a model receives expanded skill text or inline image data.
#[derive(serde::Deserialize, serde::Serialize)]
pub struct ChatInput {
    #[serde(default)]
    pub text_only: bool,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<crate::storage::Attachment>,
    pub command: Option<crate::chat::message::models::MessageCommand>,
    #[serde(default)]
    pub message_metadata: std::collections::BTreeMap<String, serde_json::Value>,
    pub processed_content: Option<String>,
    pub agent_context_signature: Option<crate::agent::context::AgentContextSignature>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub context_state: Option<crate::agent::context::AgentContextState>,
}

/// A task turn can be admitted without adding a visible message (executor retries).
#[derive(serde::Serialize, serde::Deserialize)]
struct TaskInput {
    context: Option<Message>,
    signature: Option<crate::agent::context::AgentContextSignature>,
    message: Option<Message>,
    context_state: Option<crate::agent::context::AgentContextState>,
}

pub struct ChatSessionStore {
    task_chat: bool,
    db: Surreal<Db>,
    user_id: String,
    chat_id: String,
    agent_id: String,
    history: SessionHistory,
    import_revision: Option<String>,
    lease: Option<SessionLease>,
}

/// A random token identifies a single tenure. All expiry comparisons use database time.
#[derive(Clone)]
pub(crate) struct SessionLease {
    db: Surreal<Db>,
    chat: String,
    token: String,
    writes: std::sync::Arc<tokio::sync::Mutex<()>>,
}
impl SessionLease {
    pub(crate) async fn renew(&self) -> Result<(), AppError> {
        let _write = self.writes.lock().await;
        let mut result = self
            .db
            .query(
                "UPDATE type::record('chat_session_owner',$chat) SET expires = time::now() + 45s
             WHERE token = $lease_id AND expires > time::now() RETURN VALUE token",
            )
            .bind(("chat", self.chat.clone()))
            .bind(("lease_id", self.token.clone()))
            .await
            .map_err(super::db_err)?;
        let updated: Vec<String> = result.take(0).map_err(super::db_err)?;
        if updated.is_empty() {
            return Err(AppError::Conflict("Session ownership expired".into()));
        }
        Ok(())
    }
    pub(crate) async fn check(&self) -> Result<(), AppError> {
        let mut result=self.db.query("SELECT VALUE token FROM type::record('chat_session_owner',$chat) WHERE token=$lease_id AND expires > time::now()")
            .bind(("chat",self.chat.clone())).bind(("lease_id",self.token.clone())).await.map_err(super::db_err)?;
        let found: Vec<String> = result.take(0).map_err(super::db_err)?;
        if found.is_empty() {
            return Err(AppError::Conflict("Session ownership expired".into()));
        }
        Ok(())
    }
    pub(crate) async fn release(&self) -> Result<(), AppError> {
        let _write = self.writes.lock().await;
        self.db
            .query("DELETE type::record('chat_session_owner',$chat) WHERE token=$lease_id")
            .bind(("chat", self.chat.clone()))
            .bind(("lease_id", self.token.clone()))
            .await
            .map_err(super::db_err)?
            .check()
            .map_err(super::db_err)?;
        Ok(())
    }
}

fn source(error: impl std::error::Error + Send + Sync + 'static) -> SessionHistoryError {
    SessionHistoryError::Source(Box::new(error))
}

fn require_update(mut result: surrealdb::IndexedResults) -> HookResult {
    let rows: Vec<String> = result.take(0)?;
    if rows.len() != 1 {
        return Err("Required chat projection row is missing or belongs to another chat".into());
    }
    Ok(())
}

impl ChatService {
    pub(crate) async fn recoverable_chats(
        &self,
        after: &str,
    ) -> Result<Vec<(String, String)>, AppError> {
        let mut result = self.message_repo.db().query(
            "SELECT meta::id(id) AS chat_id, type::record('chat',meta::id(id)).user_id AS user_id
             FROM chat_session WHERE type::record('chat',meta::id(id)).task_id IS NONE AND (recoverable=true OR recoverable IS NONE) AND meta::id(id) > $after
             ORDER BY chat_id LIMIT 100"
        ).bind(("after",after.to_owned())).await.map_err(super::db_err)?;
        #[derive(SurrealValue)]
        #[surreal(crate = "surrealdb::types")]
        struct Row {
            chat_id: String,
            user_id: String,
        }
        let rows: Vec<Row> = result.take(0).map_err(super::db_err)?;
        Ok(rows.into_iter().map(|r| (r.chat_id, r.user_id)).collect())
    }
    pub(crate) async fn has_chat_session(&self, chat_id: &str) -> Result<bool, AppError> {
        let mut rows = self
            .message_repo
            .db()
            .query("SELECT VALUE meta::id(id) FROM type::record('chat_session',$chat)")
            .bind(("chat", chat_id.to_owned()))
            .await
            .map_err(super::db_err)?;
        let ids: Vec<String> = rows.take(0).map_err(super::db_err)?;
        Ok(!ids.is_empty())
    }

    pub(crate) async fn task_input(
        &self,
        task: &crate::agent::task::models::Task,
        chat_id: &str,
        mut row: Option<Message>,
        prompt: String,
    ) -> Result<frona_harness::session::Input, AppError> {
        let mut chat = self.get_chat(&task.user_id, chat_id).await?;
        let prior = chat.agent_context_state.clone();
        let mut assistant = Message::builder(chat_id, MessageRole::Agent, String::new())
            .agent_id(task.agent_id.clone())
            .status(MessageStatus::Executing)
            .build();
        let source = row.as_mut().unwrap_or(&mut assistant);
        let context = self
            .bind_message_context(&mut chat, source, None, Some(task))
            .await?;
        let signature = source.agent_context_signature.clone();
        let text = match &row {
            Some(message) if message.role == MessageRole::Agent => {
                format!("<task>\n{}\n</task>", message.inference_content())
            }
            Some(message) => message.inference_content().to_owned(),
            None => prompt,
        };
        let mut parts = Vec::new();
        if let Some(context) = &context
            && !context.inference_content().is_empty()
        {
            parts.push(rig_core::message::UserContent::text(
                context.inference_content(),
            ));
        }
        parts.push(rig_core::message::UserContent::text(text));
        let mut input = frona_harness::session::Input::new(parts);
        input.metadata = Some(serde_json::to_value(TaskInput {
            context,
            signature,
            message: row,
            context_state: (chat.agent_context_state != prior).then_some(chat.agent_context_state),
        })?);
        Ok(input)
    }

    /// Freeze the same context, skill expansion and image content as an ordinary inbound.
    pub(crate) async fn session_input(
        &self,
        mut chat: crate::chat::models::Chat,
        request: crate::chat::message::models::SendMessageRequest,
        text_only: bool,
        command: Option<crate::chat::message::models::MessageCommand>,
    ) -> Result<frona_harness::session::Input, AppError> {
        let mut row = Message::builder(&chat.id, MessageRole::User, request.content)
            .metadata(request.metadata.unwrap_or_default())
            .attachments(request.attachments)
            .build();
        let mut registry = crate::chat::command::CommandRegistry::new();
        crate::chat::command::builtin::register_all(&mut registry);
        if let Some(crate::chat::message::models::MessageCommand::Command { name, args }) = &command
            && registry.get(name).is_none()
        {
            chat.agent_id = self
                .agent_service
                .find_by_handle(&chat.user_id, name)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("agent {name}")))?
                .id;
            row.processed_content = Some(args.clone());
        } else {
            row.command = command.clone();
        }
        let prior = chat.agent_context_state.clone();
        self.bind_message_context(&mut chat, &mut row, None, None)
            .await?;
        let rig_core::message::Message::User { content: parts } =
            crate::inference::conversation::build_user_message(
                row.inference_content(),
                &row.attachments,
                &self.user_service,
                &self.storage_service,
            )
            .await
        else {
            return Err(AppError::Internal(
                "Invalid user-side message projection".into(),
            ));
        };
        let mut input = frona_harness::session::Input::new(parts);
        input.metadata = Some(serde_json::to_value(ChatInput {
            text_only,
            content: row.content,
            attachments: row.attachments,
            command,
            message_metadata: row.metadata,
            processed_content: row.processed_content,
            agent_context_signature: row.agent_context_signature,
            agent_id: row.agent_id,
            context_state: (chat.agent_context_state != prior).then_some(chat.agent_context_state),
        })?);
        Ok(input)
    }
}

impl ChatSessionStore {
    pub(crate) async fn acquire(
        &mut self,
        service: &ChatService,
    ) -> Result<SessionLease, AppError> {
        let lease = SessionLease {
            db: self.db.clone(),
            chat: self.chat_id.clone(),
            writes: Default::default(),
            token: uuid::Uuid::now_v7().to_string(),
        };
        let mut result=self.db.query("UPSERT type::record('chat_session_owner',$chat) SET token=$lease_id, expires=time::now() + 45s WHERE expires IS NONE OR expires <= time::now() RETURN VALUE token")
            .bind(("chat",lease.chat.clone())).bind(("lease_id",lease.token.clone())).await.map_err(super::db_err)?;
        let claimed: Vec<String> = result.take(0).map_err(super::db_err)?;
        if claimed.is_empty() {
            return Err(AppError::Conflict(
                "Chat is active on another worker".into(),
            ));
        }
        match Self::read(service, &self.chat_id).await {
            Ok(Some(history)) => self.history = history,
            Ok(None) => (),
            Err(error) => {
                lease.release().await?;
                return Err(AppError::Internal(error.to_string()));
            }
        }
        self.lease = Some(lease.clone());
        Ok(lease)
    }
    pub async fn open(mut reader: ChatHistoryReader<'_>) -> Result<Self, SessionHistoryError> {
        if reader.through_message.is_some() {
            return Err(SessionHistoryError::Invalid(
                "A writable session requires the entire chat".into(),
            ));
        }
        let chat = reader
            .service
            .get_chat(&reader.context.user_id, reader.chat_id)
            .await
            .map_err(source)?;
        if chat.agent_id != reader.context.agent_id {
            return Err(source(AppError::Forbidden(
                "Chat belongs to a different agent".into(),
            )));
        }
        let db = reader.service.message_repo.db().clone();
        let mut result = db
            .query("SELECT VALUE revision FROM type::record('chat_import_revision',$chat)")
            .bind(("chat", chat.id.clone()))
            .await
            .map_err(source)?;
        let import_revision: Option<String> = result.take(0).map_err(source)?;
        let history = reader.load().await?;
        Ok(Self {
            task_chat: chat.task_id.is_some(),
            db,
            import_revision,
            lease: None,
            user_id: chat.user_id,
            chat_id: chat.id,
            agent_id: chat.agent_id,
            history,
        })
    }

    pub(crate) async fn read(
        service: &ChatService,
        chat: &str,
    ) -> Result<Option<SessionHistory>, SessionHistoryError> {
        // A read transaction pins the header and the corresponding event prefix.
        let tx = service
            .message_repo
            .db()
            .clone()
            .begin()
            .await
            .map_err(source)?;
        let mut header = tx
            .query("SELECT archive, cursor, version FROM type::record('chat_session',$chat)")
            .bind(("chat", chat.to_owned()))
            .await
            .map_err(source)?;
        let row: Option<serde_json::Value> = header.take(0).map_err(source)?;
        let Some(row) = row else {
            tx.cancel().await.map_err(source)?;
            return Ok(None);
        };
        if row["version"].as_u64() != Some(1) {
            return Err(SessionHistoryError::Invalid(
                "Unsupported Frona chat session version".into(),
            ));
        }
        let archive: ArchivedTranscript = serde_json::from_str(
            row["archive"]
                .as_str()
                .ok_or_else(|| SessionHistoryError::Invalid("Missing session prefix".into()))?,
        )
        .map_err(source)?;
        let mut history = SessionHistory::empty(super::super::conversation::chat_session_id(chat));
        history.archive = archive;
        let mut stream = tx.query("SELECT payload, sequence FROM chat_session_event WHERE chat_id=$chat ORDER BY sequence")
            .bind(("chat",chat.to_owned())).await.map_err(source)?;
        let entries: Vec<serde_json::Value> = stream.take(0).map_err(source)?;
        tx.cancel().await.map_err(source)?;
        for entry in entries {
            if entry["sequence"].as_u64() != Some(history.next_event_sequence) {
                return Err(SessionHistoryError::Invalid("Missing session event".into()));
            }
            history.apply(
                &serde_json::from_str(
                    entry["payload"].as_str().ok_or_else(|| {
                        SessionHistoryError::Invalid("Missing event payload".into())
                    })?,
                )
                .map_err(source)?,
            )?;
        }
        if row["cursor"].as_u64() != Some(history.next_event_sequence) {
            return Err(SessionHistoryError::Invalid(
                "Incomplete chat session history".into(),
            ));
        }
        history.restore().await?;
        Ok(Some(history))
    }

    async fn append(&mut self, event: HarnessEvent) -> HookResult {
        let id = event.id();
        if id.session != self.history.conversation_id
            || id.sequence != self.history.next_event_sequence
        {
            return Err("Session or cursor changed".into());
        }
        let mut next = self.history.clone();
        next.apply(&event)?;
        let _write = match &self.lease {
            Some(lease) => Some(lease.writes.lock().await),
            None => None,
        };
        let tx = self.db.clone().begin().await?;
        if let Some(lease) = &self.lease {
            // Touch the owner record in the event transaction so takeover and a stale append cannot both commit.
            let mut fenced=tx.query("UPDATE type::record('chat_session_owner',$chat) SET write_cursor=$cursor WHERE token=$lease_id AND expires > time::now() RETURN VALUE token")
             .bind(("chat",lease.chat.clone())).bind(("lease_id",lease.token.clone())).bind(("cursor",id.sequence)).await?;
            let rows: Vec<String> = fenced.take(0)?;
            if rows.is_empty() {
                tx.cancel().await?;
                return Err("Session ownership expired".into());
            }
        } else {
            tx.query("IF record::exists(type::record('chat_session_owner',$chat)) {THROW 'Session has a fenced writer';}")
               .bind(("chat",self.chat_id.clone())).await?.check()?;
        }
        let result = self.write(&tx, &event).await;
        if let Err(err) = result {
            tx.cancel().await?;
            return Err(err);
        }
        let recoverable = next.turns.iter().any(|turn| !turn.state.terminal())
            || next
                .external_requests
                .iter()
                .any(|r| !r.revoked && r.result.is_none());
        tx.query("UPDATE type::record('chat_session',$chat) SET recoverable=$work,user_id=$user")
            .bind(("chat", self.chat_id.clone()))
            .bind(("work", recoverable))
            .bind(("user", self.user_id.clone()))
            .await?
            .check()?;
        tx.commit().await?;
        self.history = next;
        Ok(())
    }

    async fn write(&self, tx: &Transaction<Db>, event: &HarnessEvent) -> HookResult {
        let sequence = event.id().sequence;
        tx.query("IF type::record('chat',$chat).user_id != $user OR type::record('chat',$chat).agent_id != $agent { THROW 'chat owner changed'; }")
            .bind(("chat", self.chat_id.clone()))
            .bind(("user", self.user_id.clone()))
            .bind(("agent",self.agent_id.clone()))
            .await?
            .check()?;
        if sequence == 0 {
            // Touch the same revision record as a racing legacy writer. A
            // completed write changes the token; overlapping writers conflict.
            let mut gate = tx.query("UPSERT type::record('chat_import_revision',$chat) SET adopted=true WHERE revision=$revision RETURN VALUE meta::id(id)")
                .bind(("chat",self.chat_id.clone())).bind(("revision",self.import_revision.clone())).await?;
            let claimed: Vec<String> = gate.take(0)?;
            if claimed.len() != 1 {
                return Err("Legacy chat changed during import; reopen the chat".into());
            }
            tx.query("CREATE type::record('chat_session',$chat) SET version=1, cursor=0, archive=$archive")
                .bind(("chat",self.chat_id.clone())).bind(("archive",serde_json::to_string(&self.history.archive)?)).await?.check()?;
        }
        tx.query("LET $updated = UPDATE type::record('chat_session',$chat) SET cursor=$next WHERE cursor=$seq AND version=1 RETURN VALUE cursor;
            IF array::len($updated) != 1 { THROW 'stale chat session writer'; };
            CREATE chat_session_event SET chat_id=$chat, sequence=$seq, payload=$payload")
            .bind(("chat",self.chat_id.clone())).bind(("seq",sequence)).bind(("next",sequence+1))
            .bind(("payload",serde_json::to_string(event)?)).await?.check()?;
        self.project(tx, event).await
    }

    async fn create_message(&self, tx: &Transaction<Db>, mut row: Message, id: &str) -> HookResult {
        row.id = id.to_owned();
        let _: Option<surrealdb::types::Value> =
            tx.create(("message", row.id.clone())).content(row).await?;
        Ok(())
    }

    async fn project(&self, tx: &Transaction<Db>, event: &HarnessEvent) -> HookResult {
        use frona_harness::harness::hooks::HarnessEvent as E;
        let turn = event
            .turn()
            .and_then(|id| self.history.turns.iter().find(|t| t.id == id));
        let assistant = || {
            turn.and_then(|t| t.assistant_message_id.clone())
                .ok_or("Missing response owner")
        };
        match event {
            E::Input(e) => match &e.data {
                InputEvent::Accepted(t) if self.task_chat => {
                    let input: TaskInput = serde_json::from_value(
                        t.metadata.clone().ok_or("Missing task admission")?,
                    )?;
                    if let Some(state) = input.context_state {
                        require_update(tx.query("UPDATE type::record('chat',$chat) SET agent_context_state=$state WHERE user_id=$user RETURN VALUE meta::id(id)")
                            .bind(("chat",self.chat_id.clone())).bind(("user",self.user_id.clone())).bind(("state",state)).await?)?;
                    }
                    if let Some(context) = input.context {
                        let id = context.id.clone();
                        self.create_message(tx, context, &id).await?;
                    }
                    if let Some(row) = input.message {
                        self.create_message(tx, row, &t.user_message_id).await?;
                    }
                }
                InputEvent::Delivered { .. } if self.task_chat => {}
                InputEvent::Accepted(t) => {
                    let content = t
                        .input
                        .iter()
                        .filter_map(|item| match item {
                            rig_core::message::UserContent::Text(t) => Some(t.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut row =
                        Message::builder(&self.chat_id, MessageRole::User, content).build();
                    if let Some(data) = &t.metadata {
                        let input: ChatInput = serde_json::from_value(data.clone())?;
                        if let Some(state) = input.context_state {
                            require_update(tx.query("UPDATE type::record('chat',$chat) SET agent_context_state=$state WHERE user_id=$user RETURN VALUE meta::id(id)")
                                .bind(("chat",self.chat_id.clone())).bind(("user",self.user_id.clone())).bind(("state",state)).await?)?;
                        }
                        row.agent_id = input.agent_id;
                        row.content = input.content;
                        row.metadata = input.message_metadata;
                        row.attachments = input.attachments;
                        row.command = input.command;
                        row.processed_content = input.processed_content;
                        row.agent_context_signature = input.agent_context_signature;
                    }
                    self.create_message(tx, row, &t.user_message_id).await?;
                    require_update(tx.query("UPDATE type::record('message',$id) SET session_turn=$turn, session_request=$request, session_state='queued' RETURN VALUE meta::id(id)")
                        .bind(("id",t.user_message_id.clone())).bind(("turn",t.id.clone())).bind(("request",t.request_id.clone())).await?)?;
                }
                InputEvent::Delivered {
                    message_id,
                    position,
                } => {
                    require_update(tx.query("UPDATE type::record('message',$id) SET session_position=$pos, session_state='delivered', created_at=time::now() WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                        .bind(("chat",self.chat_id.clone())).bind(("id",message_id.clone())).bind(("pos",*position)).await?)?;
                }
            },
            E::Turn(e) => match &e.data {
                TurnEvent::Started {
                    assistant_message_id,
                    ..
                } => {
                    let mut row =
                        Message::builder(&self.chat_id, MessageRole::Agent, String::new())
                            .agent_id(self.agent_id.clone())
                            .status(MessageStatus::Executing)
                            .build();
                    if self.task_chat {
                        let input: TaskInput = serde_json::from_value(
                            turn.and_then(|t| t.metadata.clone())
                                .ok_or("Missing task admission")?,
                        )?;
                        row.agent_context_signature = input.signature;
                        return self.create_message(tx, row, assistant_message_id).await;
                    }
                    self.create_message(tx, row, assistant_message_id).await?;
                    let user = turn.ok_or("Missing input owner")?;
                    require_update(tx.query("UPDATE type::record('message',$id) SET agent_context_signature=type::record('message',$user).agent_context_signature,agent_id=type::record('message',$user).agent_id ?? agent_id WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                        .bind(("id",assistant_message_id.clone())).bind(("user",user.user_message_id.clone())).bind(("chat",self.chat_id.clone())).await?)?;
                }
                TurnEvent::Handoff { successors } => {
                    let mut prior = turn.ok_or("Missing redirected turn")?;
                    for id in successors {
                        require_update(tx.query("UPDATE type::record('message',$message) SET session_state='redirected', session_successor=$successor WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                            .bind(("message",prior.user_message_id.clone())).bind(("chat",self.chat_id.clone())).bind(("successor",id.clone())).await?)?;
                        if let Some(response) = &prior.assistant_message_id {
                            self.update_response(
                                tx,
                                response,
                                MessageStatus::Completed,
                                None,
                                None,
                            )
                            .await?;
                        }
                        prior = self
                            .history
                            .turns
                            .iter()
                            .find(|t| &t.id == id)
                            .ok_or("Missing successor")?;
                    }
                }
                change => {
                    let (status, answer, error) = match change {
                        TurnEvent::Suspended { .. } => (MessageStatus::Paused, None, None),
                        TurnEvent::Resumed => (MessageStatus::Executing, None, None),
                        TurnEvent::Completed { answer } => {
                            (MessageStatus::Completed, Some(answer.clone()), None)
                        }
                        TurnEvent::Cancelled => (MessageStatus::Cancelled, None, None),
                        TurnEvent::Failed { reason } => (
                            MessageStatus::Failed,
                            None,
                            Some(crate::chat::message::error::MessageError::from(
                                &AppError::Internal(reason.clone()),
                            )),
                        ),
                        TurnEvent::CommandHandled { .. } => return Ok(()),
                        _ => unreachable!(),
                    };
                    if let Some(id) = turn.and_then(|t| t.assistant_message_id.as_ref()) {
                        self.update_response(tx, id, status, answer, error).await?;
                    }
                }
            },
            E::HostReply(e) => {
                let row = Message::builder(&self.chat_id, MessageRole::Agent, e.data.text.clone())
                    .agent_id(self.agent_id.clone())
                    .status(MessageStatus::Completed)
                    .build();
                self.create_message(tx, row, &e.data.message_id).await?;
            }
            E::Response(e) => {
                let owner = turn.ok_or("Missing provider response owner")?;
                let step = u32::try_from(
                    self.history
                        .response_owners
                        .iter()
                        .filter(|id| *id == &owner.id)
                        .count(),
                )?;
                let output = &e.data.output;
                let native = rig_core::message::AssistantMessage::new(output.content.clone())
                    .with_origin(output.origin.clone())
                    .with_stop(output.stop.clone());
                let response_id = assistant()?;
                require_update(tx.query("UPDATE type::record('message',$id) SET provider_turns=object::extend(provider_turns ?? {},$entry) WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                    .bind(("id",response_id.clone())).bind(("chat",self.chat_id.clone())).bind(("entry",serde_json::json!({step.to_string():native}))).await?)?;
                if self.task_chat {
                    let text = frona_harness::inference::provider::extract_text_from_choice(
                        &native.content,
                    )
                    .unwrap_or_default();
                    let reasoning = crate::inference::tool_loop::extract_reasoning(&native.content);
                    require_update(tx.query("UPDATE type::record('message',$id) SET content=$text, reasoning=$reasoning WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                        .bind(("id", response_id.clone())).bind(("chat", self.chat_id.clone())).bind(("text", text)).bind(("reasoning", reasoning)).await?)?;
                }
                for (slot, call) in native.tool_calls().enumerate() {
                    let id = self
                        .history
                        .call_id(frona_harness::harness::report::ActionPosition {
                            conversation: self.history.conversation_id,
                            response: e.data.response,
                            action: slot,
                        });
                    let raw = frona_harness::inference::submission::call_arguments(&call.function);
                    let (arguments, description) = crate::tool::sdk_adapter::project_arguments(
                        call.function.name.as_str(),
                        raw,
                    );
                    let record = crate::inference::tool_call::ToolCall {
                        id: id.clone(),
                        chat_id: self.chat_id.clone(),
                        message_id: response_id.clone(),
                        turn: step,
                        provider_call_id: call.id.wire().into_owned(),
                        provider_item_id: call
                            .native
                            .as_ref()
                            .and_then(|n| n.item["id"].as_str())
                            .map(str::to_owned),
                        signature: call
                            .native
                            .as_ref()
                            .and_then(|n| n.item["thoughtSignature"].as_str())
                            .map(str::to_owned),
                        name: call.function.name.to_string(),
                        arguments,
                        description,
                        result: String::new(),
                        success: false,
                        duration_ms: 0,
                        hitl: None,
                        task_event: None,
                        system_prompt: None,
                        turn_text: None,
                        turn_reasoning: None,
                        created_at: chrono::Utc::now(),
                    };
                    let _: Option<surrealdb::types::Value> =
                        tx.create(("tool_call", id)).content(record).await?;
                }
            }
            E::ToolCall(e) => {
                require_update(tx.query("UPDATE type::record('tool_call',$id) SET session_start=$ordinal WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                    .bind(("chat",self.chat_id.clone())).bind(("id",e.data.call.id.clone())).bind(("ordinal",e.data.ordinal)).await?)?;
            }
            E::ToolResult(e) => {
                self.observe_tool(
                    tx,
                    &e.data.call.id,
                    e.data.resolution.output(),
                    matches!(
                        e.data.resolution,
                        frona_harness::conversation::ActionResolution::Result(_)
                    ),
                    &assistant()?,
                )
                .await?;
            }
            E::Submission(e) => {
                self.observe_tool(
                    tx,
                    &e.data.call.id,
                    &e.data.acknowledgement,
                    true,
                    &assistant()?,
                )
                .await?;
            }
            E::Hitl(e) => self.approval(tx, &e.data).await?,
            E::Compaction(e) => {
                tx.query("UPDATE type::record('chat_session',$chat) SET compaction=$summary")
                    .bind(("chat", self.chat_id.clone()))
                    .bind(("summary", serde_json::to_string(&e.data.view)?))
                    .await?
                    .check()?;
            }
            E::Message(_) | E::Open(_) | E::Stop(_) | E::Finish(_) | E::Checkpoint(_) => {}
        }
        Ok(())
    }

    async fn observe_tool(
        &self,
        tx: &Transaction<Db>,
        call: &str,
        output: &frona_harness::tools::ToolOutput,
        success: bool,
        assistant: &str,
    ) -> HookResult {
        let effects = crate::tool::sdk_adapter::ToolEffects::read(output)?;
        let text = effects
            .as_ref()
            .map(|e| e.text.clone())
            .unwrap_or_else(|| super::history::output_text(output));
        require_update(tx.query("UPDATE type::record('tool_call',$id) SET result=$text, success=$ok WHERE chat_id=$chat AND message_id=$assistant RETURN VALUE meta::id(id)")
            .bind(("id",call.to_owned())).bind(("chat",self.chat_id.clone())).bind(("assistant",assistant.to_owned()))
            .bind(("text",text)).bind(("ok",effects.as_ref().map_or(success,|e|e.success))).await?)?;
        if let Some(effects) = effects {
            require_update(tx.query("UPDATE type::record('tool_call',$id) SET duration_ms=$duration, task_event=$task, system_prompt=$prompt, hitl=hitl ?? $hitl WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                .bind(("id",call.to_owned())).bind(("chat",self.chat_id.clone())).bind(("duration",effects.duration_ms)).bind(("task",effects.task_event)).bind(("prompt",effects.system_prompt)).bind(("hitl",effects.hitl)).await?)?;
            for attachment in effects.attachments {
                require_update(tx.query("UPDATE type::record('message',$id) SET attachments=IF array::any(attachments ?? [], |$a| $a.owner=$att.owner AND $a.path=$att.path) {attachments} ELSE {array::append(attachments ?? [],$att)} WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                    .bind(("att",attachment)).bind(("id",assistant.to_owned())).bind(("chat",self.chat_id.clone())).await?)?;
            }
        }
        Ok(())
    }

    async fn approval(&self, tx: &Transaction<Db>, event: &HitlEvent) -> HookResult {
        use crate::inference::{hitl::Hitl, tool_call::ToolStatus};
        let id = &event.observing_call_id;
        let external = match &event.change {
            HitlChange::Requested { request, .. } => {
                request.get("external_callback") == Some(&serde_json::Value::Bool(true))
            }
            _ => self
                .history
                .external_requests
                .iter()
                .any(|r| r.id == event.request_id && r.request["external_callback"] == true),
        };
        if external {
            // Callback completion is owned by the transport. The journal supplies
            // the pending observation without manufacturing a human approval.
            return Ok(());
        }
        if matches!(&event.change, HitlChange::Resolved { response } if response.get("recorded_result").is_some())
        {
            return Ok(()); // The authorized host already persisted its decision.
        }
        match &event.change {
            HitlChange::Requested { request, .. } => {
                let mut hitl: Hitl = serde_json::from_value(request.clone())?;
                hitl.request_id = Some(event.request_id.clone());
                require_update(tx.query("UPDATE type::record('tool_call',$id) SET hitl=$hitl,session_approval_id=$request,session_approval_origin=$origin WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                    .bind(("id",id.clone())).bind(("hitl",hitl)).bind(("request",event.request_id.clone())).bind(("origin",event.origin_call_id.clone())).bind(("chat",self.chat_id.clone())).await?)
            }
            HitlChange::Observed { .. } => {
                let r = self
                    .history
                    .external_requests
                    .iter()
                    .find(|r| r.id == event.request_id)
                    .ok_or("Missing original approval")?;
                let old = self.history.call_id(r.observation);
                let mut previous = tx.query("UPDATE type::record('tool_call',$id) UNSET hitl,session_approval_id WHERE chat_id=$chat AND session_approval_id=$request RETURN BEFORE")
                    .bind(("id",old)).bind(("chat",self.chat_id.clone())).bind(("request",event.request_id.clone())).await?;
                #[derive(surrealdb::types::SurrealValue)]
                #[surreal(crate="surrealdb::types")]
                struct StoredApproval { hitl: Hitl }
                let rows: Vec<StoredApproval> = previous.take(0)?;
                let hitl = rows.into_iter().next().ok_or("Missing original approval")?.hitl;
                require_update(tx.query("UPDATE type::record('tool_call',$id) SET hitl=$hitl,session_approval_id=$request,session_approval_origin=$origin WHERE chat_id=$chat RETURN VALUE meta::id(id)")
                    .bind(("id",id.clone())).bind(("hitl",hitl)).bind(("request",event.request_id.clone())).bind(("origin",event.origin_call_id.clone())).bind(("chat",self.chat_id.clone())).await?)
            }
            HitlChange::Resolved { .. } | HitlChange::Denied { .. } => {
                let (status, response) = match &event.change {
                    HitlChange::Resolved { response } => {
                        use crate::inference::hitl::{HitlResponse, VaultGrant};
                        let response = serde_json::from_value(response.clone())?;
                        let status = match &response {
                            HitlResponse::Approval(false) | HitlResponse::Vault(VaultGrant::Denied) => ToolStatus::Denied,
                            _ => ToolStatus::Resolved,
                        };
                        (status, response)
                    }
                    _ => (
                        ToolStatus::Denied,
                        crate::inference::hitl::HitlResponse::Approval(false),
                    ),
                };
                require_update(tx.query("UPDATE type::record('tool_call',$id) SET hitl.status=$status,hitl.response=$response WHERE chat_id=$chat AND session_approval_id=$request RETURN VALUE meta::id(id)")
                    .bind(("id",id.clone())).bind(("chat",self.chat_id.clone())).bind(("request",event.request_id.clone())).bind(("status",status)).bind(("response",response)).await?)?;
                Ok(())
            }
            HitlChange::Revoked => {
                require_update(tx.query("UPDATE type::record('tool_call',$id) SET hitl.status=$denied,session_approval_revoked=true WHERE chat_id=$chat AND session_approval_id=$request RETURN VALUE meta::id(id)")
                    .bind(("id",id.clone())).bind(("chat",self.chat_id.clone())).bind(("request",event.request_id.clone())).bind(("denied",ToolStatus::Denied)).await?)?;
                Ok(())
            }
            HitlChange::Finished { .. } => Ok(()),
            HitlChange::Consumed => require_update(tx.query("UPDATE type::record('tool_call',$id) SET session_approval_consumed=true WHERE chat_id=$chat AND session_approval_id=$request RETURN VALUE meta::id(id)")
                .bind(("id",id.clone())).bind(("chat",self.chat_id.clone())).bind(("request",event.request_id.clone())).await?),
        }
    }

    async fn update_response(
        &self,
        tx: &Transaction<Db>,
        id: &str,
        status: MessageStatus,
        answer: Option<String>,
        error: Option<crate::chat::message::error::MessageError>,
    ) -> HookResult {
        require_update(tx.query("UPDATE type::record('message',$id) SET status=$status, content=$answer ?? content, error=$error WHERE chat_id=$chat RETURN VALUE meta::id(id)")
            .bind(("id",id.to_owned())).bind(("chat",self.chat_id.clone())).bind(("status",status)).bind(("answer",answer)).bind(("error",error)).await?)?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl SessionHistoryReader for ChatSessionStore {
    async fn load(&mut self) -> Result<SessionHistory, SessionHistoryError> {
        Ok(self.history.clone())
    }
}

#[async_trait::async_trait]
impl HarnessHook for ChatSessionStore {
    async fn on_open(&mut self, event: &Event<Opened>) -> HookResult {
        self.append(HarnessEvent::Open(event.clone())).await
    }
    async fn on_host_reply(&mut self, event: &Event<HostReply>) -> HookResult {
        self.append(HarnessEvent::HostReply(event.clone())).await
    }
    async fn on_message(&mut self, event: &Event<UserMessage>) -> HookResult {
        self.append(HarnessEvent::Message(event.clone())).await
    }
    async fn on_input(&mut self, event: &Event<InputEvent>) -> HookResult {
        self.append(HarnessEvent::Input(event.clone())).await
    }
    async fn on_turn(&mut self, event: &Event<TurnEvent>) -> HookResult {
        self.append(HarnessEvent::Turn(event.clone())).await
    }
    async fn on_model_response(&mut self, event: &Event<ProviderResponse>) -> HookResult {
        self.append(HarnessEvent::Response(event.clone())).await
    }
    async fn on_tool_call(&mut self, event: &Event<ToolStarted>) -> HookResult {
        self.append(HarnessEvent::ToolCall(event.clone())).await
    }
    async fn on_tool_result(&mut self, event: &Event<ToolObservation>) -> HookResult {
        self.append(HarnessEvent::ToolResult(event.clone())).await
    }
    async fn on_hitl(&mut self, event: &Event<HitlEvent>) -> HookResult {
        self.append(HarnessEvent::Hitl(event.clone())).await
    }
    async fn on_compaction(&mut self, event: &Event<CompactionEvent>) -> HookResult {
        self.append(HarnessEvent::Compaction(event.clone())).await
    }
    async fn on_checkpoint(
        &mut self,
        event: &Event<frona_harness::persistence::HistoryCheckpoint>,
    ) -> HookResult {
        self.append(HarnessEvent::Checkpoint(event.clone())).await
    }
    async fn on_finish(
        &mut self,
        event: &Event<frona_harness::persistence::HistoryCompletion>,
    ) -> HookResult {
        self.append(HarnessEvent::Finish(event.clone())).await
    }
    async fn on_stop(&mut self, event: &Event<Stopped>) -> HookResult {
        self.append(HarnessEvent::Stop(event.clone())).await
    }
    async fn on_submission(&mut self, event: &Event<SubmissionAccepted>) -> HookResult {
        self.append(HarnessEvent::Submission(event.clone())).await
    }
}
