mod chat_updates;
mod factory;
mod managed_chat;
pub use factory::{AgentHarness, ChatRunOptions};

use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::agent::service::AgentService;
use crate::agent::task::service::TaskService;
use crate::auth::UserService;
use crate::chat::broadcast::BroadcastService;
use crate::chat::command::{CommandContext, CommandOutcome, CommandRegistry};
use crate::chat::message::models::{Message, MessageCommand, MessageRole};
use crate::chat::service::ChatService;
use crate::chat::session::ChatSessionContext;
use crate::core::config::Config;
use crate::core::error::AppError;
use crate::core::execution::{
    ExecutionKind, ExecutionRegistry, ExecutionSource, ExecutionSourceKind, NewExecution,
};
use crate::core::state::ActiveSessions;
use crate::inference::conversation::{ConversationBuilder, DefaultConversationBuilder};
use crate::inference::hitl::{HitlOutcome, HitlResponse, ResolveOutcome};
use crate::inference::request::{InferenceContext, InferenceRequest, InferenceResponse};
use crate::{
    inference::tool_call::ToolStatus,
    memory::service::MemoryService,
    policy::service::PolicyService,
    storage::StorageService,
    tool::{manager::ToolManager, mcp::McpServerService, registry::ToolFilter},
};
use frona_text::prompt::PromptLoader;

struct CommandPromptOverride {
    request_id: String,
    rendered_prompt: String,
}

pub struct AgentLoopOutcome {
    /// What inference produced (Completed text, Cancelled, ExternalToolPending,
    /// or Handled when a command short-circuited the turn).
    pub inference: InferenceResponse,
    /// The in-flight agent message that the reply gets written into. Already
    /// reflects any mutations a command handler made (e.g. `agent_id` swap
    /// from `SwitchAgentCommand`). Callers pass this into the terminal-write
    /// APIs (`complete_agent_message`, `cancel_agent_message`, etc.) instead
    /// of fetching by id, so the handler's mutations land in a single write.
    pub response: Message,
}

/// Field typing mirrors AppState: bare types for services that derive `Clone`
/// internally (their fields are already `Arc`-wrapped), explicit `Arc<T>` for
/// services holding non-Clone state (`OnceLock`, `RwLock`, large config).
pub struct Harness {
    sessions: managed_chat::ChatSessions,
    pub(crate) chat_service: ChatService,
    pub(crate) user_service: UserService,
    pub(crate) storage_service: StorageService,
    pub(crate) agent_service: AgentService,
    pub(crate) memory_service: Arc<dyn MemoryService>,
    pub(crate) task_service: TaskService,
    pub(crate) mcp_service: Arc<McpServerService>,
    pub(crate) tool_manager: Arc<ToolManager>,
    pub(crate) policy_service: PolicyService,
    pub(crate) broadcast_service: BroadcastService,
    pub(crate) active_sessions: ActiveSessions,
    pub(crate) execution_registry: ExecutionRegistry,
    pub(crate) shutdown_token: CancellationToken,
    pub(crate) prompts: PromptLoader,
    pub(crate) config: Arc<Config>,
    pub(crate) commands: Arc<CommandRegistry>,
    pub(crate) usage_service: crate::inference::usage::UsageService,
}

impl Harness {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chat_service: ChatService,
        user_service: UserService,
        storage_service: StorageService,
        agent_service: AgentService,
        memory_service: Arc<dyn MemoryService>,
        task_service: TaskService,
        mcp_service: Arc<McpServerService>,
        tool_manager: Arc<ToolManager>,
        policy_service: PolicyService,
        broadcast_service: BroadcastService,
        active_sessions: ActiveSessions,
        execution_registry: ExecutionRegistry,
        shutdown_token: CancellationToken,
        prompts: PromptLoader,
        config: Arc<Config>,
        usage_service: crate::inference::usage::UsageService,
    ) -> Self {
        let mut registry = CommandRegistry::new();
        crate::chat::command::builtin::register_all(&mut registry);
        let commands = Arc::new(registry);

        Self {
            sessions: Default::default(),
            chat_service,
            user_service,
            storage_service,
            agent_service,
            memory_service,
            task_service,
            mcp_service,
            tool_manager,
            policy_service,
            broadcast_service,
            active_sessions,
            execution_registry,
            shutdown_token,
            prompts,
            config,
            commands,
            usage_service,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        cancel_token: CancellationToken,
        builder: Box<dyn ConversationBuilder>,
        tool_filters: &[ToolFilter],
        command_context_registry: Option<Arc<CommandRegistry>>,
    ) {
        self.run_turn_controlled(
            user_id,
            chat_id,
            message_id,
            cancel_token,
            builder,
            tool_filters,
            command_context_registry,
            Default::default(),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_turn_controlled(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        cancel_token: CancellationToken,
        builder: Box<dyn ConversationBuilder>,
        tool_filters: &[ToolFilter],
        command_context_registry: Option<Arc<CommandRegistry>>,
        controls: crate::inference::RuntimeControls,
    ) -> bool {
        let chat = self.chat_service.find_chat(chat_id).await.ok().flatten();
        let agent_name = match chat.as_ref() {
            Some(chat) => self
                .agent_service
                .find_by_id(&chat.agent_id)
                .await
                .ok()
                .flatten()
                .map(|agent| agent.name),
            None => None,
        };
        let title = chat
            .and_then(|chat| chat.title)
            .unwrap_or_else(|| "Assistant response".to_string());
        let execution = NewExecution {
            title,
            agent_name,
            kind: ExecutionKind::Inference,
            action: Some("Generating response".to_string()),
            source: Some(ExecutionSource {
                kind: ExecutionSourceKind::Chat,
                id: Some(chat_id.to_string()),
            }),
            related_chat_ids: vec![chat_id.to_string()],
            can_cancel: true,
        };
        self.run_turn_with_execution(
            user_id,
            chat_id,
            message_id,
            cancel_token,
            builder,
            tool_filters,
            command_context_registry,
            execution,
            controls,
        )
        .await
    }

    /// Runtime-owned execution including final canonical persistence. The report
    /// remains observable through the supplied controls after this method ends.
    /// The inner loop is heap-pinned so task callers do not embed its full state.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn_with_execution(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        cancel_token: CancellationToken,
        builder: Box<dyn ConversationBuilder>,
        tool_filters: &[ToolFilter],
        command_context_registry: Option<Arc<CommandRegistry>>,
        execution: NewExecution,
        controls: crate::inference::RuntimeControls,
    ) -> bool {
        let _execution = self.execution_registry.start(user_id, execution);
        let report = controls.report();
        report.record_run(async {
        let outcome = Box::pin(self
            .run_loop_inner(
                user_id,
                chat_id,
                message_id,
                cancel_token.clone(),
                builder,
                tool_filters,
                command_context_registry,
                controls.clone(),
            ))
            .await;
        let state = crate::inference::controls::outcome(
            outcome.as_ref().map(|outcome| &outcome.inference),
        );
        let paused = matches!(&outcome, Ok(AgentLoopOutcome { inference: InferenceResponse::ExternalToolPending { .. }, .. }));
        let state = match self.finalize(message_id, user_id, outcome).await {
            Ok(()) => {
                if matches!(state, frona_harness::harness::report::RunOutcome::Completed) && cancel_token.is_cancelled()
                {
                    frona_harness::harness::report::RunOutcome::Incomplete {
                        kind: frona_harness::harness::report::FailureKind::Cancelled,
                        message: "cancelled during final response persistence".into(),
                    }
                } else {
                    state
                }
            }
            Err(error) => {
                tracing::warn!(message_id, error = %error, "required response persistence failed");
                frona_harness::harness::report::RunOutcome::Incomplete {
                    kind: frona_harness::harness::report::FailureKind::Storage,
                    message: error.to_string(),
                }
            }
        };
        (paused, state)
        }).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_loop(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        cancel_token: CancellationToken,
        builder: Box<dyn ConversationBuilder>,
        tool_filters: &[ToolFilter],
        command_context_registry: Option<Arc<CommandRegistry>>,
        controls: crate::inference::RuntimeControls,
    ) -> Result<AgentLoopOutcome, AppError> {
        let report = controls.report();
        report
            .record_run(async {
                let result = Box::pin(self.run_loop_inner(
                    user_id,
                    chat_id,
                    message_id,
                    cancel_token,
                    builder,
                    tool_filters,
                    command_context_registry,
                    controls,
                ))
                .await;
                let state = crate::inference::controls::outcome(
                    result.as_ref().map(|outcome| &outcome.inference),
                );
                (result, state)
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_loop_inner(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        cancel_token: CancellationToken,
        builder: Box<dyn ConversationBuilder>,
        tool_filters: &[ToolFilter],
        command_context_registry: Option<Arc<CommandRegistry>>,
        controls: crate::inference::RuntimeControls,
    ) -> Result<AgentLoopOutcome, AppError> {
        let mut chat = self
            .chat_service
            .find_chat(chat_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Chat not found".into()))?;

        // `message_id` is the AGENT response placeholder. The user message is
        // separate. Signal/system-only chats may have no user-role message at
        // all - then there's nothing to dispatch and we go straight to inference.
        let request = self
            .chat_service
            .get_stored_messages(chat_id)
            .await?
            .into_iter()
            .take_while(|m| m.id != message_id)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .find(|m| matches!(m.role, MessageRole::User));

        let mut response = self.chat_service.get_message(user_id, message_id).await?;
        if cancel_token.is_cancelled() {
            return Ok(AgentLoopOutcome {
                inference: InferenceResponse::Cancelled(response.content.clone()),
                response,
            });
        }

        if let Some(tool_calls) = self
            .chat_service
            .restore_external_wait(&mut response)
            .await?
        {
            let system_prompt = tool_calls
                .last()
                .and_then(|call| call.system_prompt.clone());
            return Ok(AgentLoopOutcome {
                inference: InferenceResponse::ExternalToolPending {
                    turn_text: response.content.clone(),
                    tool_calls,
                    system_prompt,
                },
                response,
            });
        }

        let mut chat_for_turn = chat.clone();
        if let Some(request) = &request
            && let Some(MessageCommand::Command { name, .. }) = &request.command
            && self.commands.get(name).is_none()
            && command_context_registry
                .as_ref()
                .and_then(|r| r.get(name))
                .is_none()
            && let Some(target) = self.agent_service.find_by_handle(user_id, name).await?
        {
            chat_for_turn.agent_id = target.id;
        }
        let mut session = ChatSessionContext::build(
            self,
            user_id,
            chat_for_turn,
            Some(message_id),
            cancel_token.clone(),
            builder.into(),
            tool_filters,
            controls.clone(),
        )
        .await?;

        if cancel_token.is_cancelled() {
            return Ok(AgentLoopOutcome {
                inference: InferenceResponse::Cancelled(response.content.clone()),
                response,
            });
        }

        let mut prompt_override: Option<CommandPromptOverride> = None;
        if let Some(mut request) = request
            && matches!(request.role, MessageRole::User)
            && let Some(MessageCommand::Command { name, args }) = request.command.clone()
        {
            let user = self
                .user_service
                .find_by_id(user_id)
                .await?
                .ok_or_else(|| AppError::NotFound(format!("user {user_id}")))?;

            // A per-turn agent switch must be visible to the canonical tool
            // ownership check before the first effect, not only at finalization.
            let response_agent = response.agent_id.clone();
            let chat_snapshot = chat.clone();
            let request_snapshot = request.clone();

            let mut cmd_ctx = CommandContext {
                harness: self,
                session: &mut session,
                user: &user,
                chat: &mut chat,
                request: &mut request,
                response: &mut response,
            };

            let outcome = if let Some(processed) = cmd_ctx
                .request
                .processed_content
                .as_deref()
                .filter(|text| !text.is_empty())
            {
                Ok(CommandOutcome::Prompt(processed.to_owned()))
            } else {
                let cmd = match command_context_registry.as_ref().and_then(|r| r.get(&name)) {
                    Some(c) => Some(c),
                    None => self.commands.resolve(&name, self, &user).await,
                };
                let cmd = cmd.ok_or_else(|| {
                    AppError::NotFound(format!("command '{name}' not registered for this chat"))
                })?;

                cmd.run(&args, &mut cmd_ctx).await
            };

            if chat != chat_snapshot {
                self.chat_service
                    .save_chat(&chat)
                    .await
                    .map_err(crate::inference::controls::required_write_error)?;
            }
            if request != request_snapshot {
                self.chat_service
                    .save_updated_message(&request)
                    .await
                    .map_err(crate::inference::controls::required_write_error)?;
            }

            if response.agent_id != response_agent {
                self.chat_service
                    .save_updated_message(&response)
                    .await
                    .map_err(crate::inference::controls::required_write_error)?;
            }
            match outcome {
                Ok(CommandOutcome::Prompt(rendered)) => {
                    request = self
                        .chat_service
                        .finalize_command_prompt(
                            &request,
                            &rendered,
                            &session.agent_context_scope(),
                        )
                        .await?;
                    response.agent_context_signature = request.agent_context_signature.clone();
                    prompt_override = Some(CommandPromptOverride {
                        request_id: request.id.clone(),
                        rendered_prompt: request.inference_content().to_owned(),
                    });
                }
                Ok(CommandOutcome::Message(text)) => {
                    response.content = text;
                    self.chat_service
                        .complete_agent_message(response.clone())
                        .await
                        .map_err(crate::inference::controls::required_write_error)?;
                    return Ok(AgentLoopOutcome {
                        inference: InferenceResponse::Handled,
                        response,
                    });
                }
                Ok(CommandOutcome::End) => {
                    // A silent command such as /clear may delete its own placeholder.
                    match self
                        .chat_service
                        .cancel_agent_message(response.clone())
                        .await
                    {
                        Ok(_) => {}
                        Err(AppError::NotFound(_)) => {
                            self.chat_service.broadcast_chat_cancelled(&chat)
                        }
                        Err(error) => {
                            return Err(crate::inference::controls::required_write_error(error));
                        }
                    }
                    return Ok(AgentLoopOutcome {
                        inference: InferenceResponse::Handled,
                        response,
                    });
                }
                Err(AppError::Inference(error)) if error.is_terminal() => {
                    return Err(AppError::Inference(error));
                }
                Err(e) => {
                    response.content = format!("Command failed: {e}");
                    self.chat_service
                        .complete_agent_message(response.clone())
                        .await
                        .map_err(crate::inference::controls::required_write_error)?;
                    return Ok(AgentLoopOutcome {
                        inference: InferenceResponse::Handled,
                        response,
                    });
                }
            }
        }

        let ChatSessionContext {
            system_prompt,
            model_group,
            mut rig_history,
            model_history,
            input_token_estimate,

            tool_registry,
            tool_ctx,
            ..
        } = session;

        // Replace the invoking row, not an injected task/heartbeat continuation.
        // Commands may insert context, so match the mapped request if offsets moved.
        if let Some(CommandPromptOverride {
            request_id,
            rendered_prompt,
        }) = prompt_override
        {
            let row = model_history
                .row_ids
                .iter()
                .position(|id| id == &request_id)
                .ok_or_else(|| {
                    AppError::Conflict("Command request is missing from model history".into())
                })?;
            let original_index = model_history
                .row_range(row)
                .rev()
                .find(|&i| {
                    matches!(
                        model_history.history[i],
                        rig_core::completion::Message::User { .. }
                    )
                })
                .ok_or_else(|| {
                    AppError::Conflict("Command request has no model-facing user message".into())
                })?;
            let index = if rig_history == model_history.history {
                original_index
            } else {
                let original = &model_history.history[original_index];
                let mut matches = rig_history
                    .iter()
                    .enumerate()
                    .filter(|(_, message)| *message == original);
                let index = matches.next().map(|(i, _)| i);
                if matches.next().is_some() {
                    return Err(AppError::Conflict(
                        "Command request is ambiguous after history changes".into(),
                    ));
                }
                index.ok_or_else(|| {
                    AppError::Conflict("Command request was removed from model history".into())
                })?
            };
            rig_history[index] = rig_core::completion::Message::user(rendered_prompt);
        }

        // Validate after channel prompts and command overrides have made their
        // final changes, before inference can trim the active request.
        crate::chat::compactor::validate_initial_context(
            &rig_history,
            &system_prompt,
            &model_group,
            &crate::inference::tool_loop::chat_tool_definitions(
                &tool_registry,
                &self.chat_service,
                &tool_ctx,
            )?,
            input_token_estimate,
        )?;
        let mut inference = crate::inference::inference_in_scope(
            InferenceRequest {
                input_token_estimate,
                model_group,
                system_prompt,
                history: rig_history,
                tool_registry,
                ctx: tool_ctx,
                cancel_token,
                chat_service: self.chat_service.clone(),
                message_id: message_id.to_string(),
                usage_service: self.usage_service.clone(),
            },
            &controls,
        )
        .await?;

        if let InferenceResponse::Cancelled(text) = &mut inference
            && text.is_empty()
        {
            *text = response.content.clone();
        }
        Ok(AgentLoopOutcome {
            inference,
            response,
        })
    }

    pub async fn resume(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
    ) -> Result<(), AppError> {
        let cancel_token = self.active_sessions.register(chat_id).await;
        self.resume_with_cancel(user_id, chat_id, message_id, cancel_token)
            .await
    }

    pub async fn resume_with_cancel(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        cancel_token: CancellationToken,
    ) -> Result<(), AppError> {
        let mailbox = self.active_sessions.follow_ups.mailbox(chat_id);
        let mut admission = mailbox.lock().await;
        if self
            .active_sessions
            .generation(chat_id, &cancel_token)
            .await
            .is_none()
        {
            return Ok(());
        }
        admission.start(message_id.to_owned());
        drop(admission);
        self.drive_chat(user_id, chat_id, message_id, cancel_token, mailbox)
            .await
    }

    pub(crate) async fn drive_chat(
        &self,
        user_id: &str,
        chat_id: &str,
        message_id: &str,
        mut cancel: CancellationToken,
        mailbox: Arc<tokio::sync::Mutex<crate::core::follow_ups::Mailbox>>,
    ) -> Result<(), AppError> {
        let Some(owner) = self.active_sessions.generation(chat_id, &cancel).await else {
            return Ok(());
        };
        let mut generation = Some(owner);
        let mut current = message_id.to_owned();
        let result = async {
            loop {
                let controls = {
                    let admission = mailbox.lock().await;
                    if self.active_sessions.generation(chat_id, &cancel).await != generation
                        || admission.active.as_deref() != Some(&current)
                    {
                        break;
                    }
                    if let Some(next) = self
                        .chat_service
                        .pending_follow_ups(Some(chat_id))
                        .await?
                        .first()
                    {
                        admission.signal(next.input.delivery);
                    }
                    admission.controls.clone()
                };
                let paused = self
                    .run_turn_controlled(
                        user_id,
                        chat_id,
                        &current,
                        cancel.clone(),
                        Box::new(DefaultConversationBuilder {
                            user_service: self.user_service.clone(),
                            storage_service: self.storage_service.clone(),
                            agent_service: self.agent_service.clone(),
                        }),
                        &[],
                        None,
                        controls,
                    )
                    .await;
                let mut admission = mailbox.lock().await;
                if admission.active.as_deref() != Some(&current)
                    || self.active_sessions.generation(chat_id, &cancel).await != generation
                {
                    break;
                }
                if paused {
                    admission.active = None;
                    break;
                }
                let Some(next) = self
                    .chat_service
                    .pending_follow_ups(Some(chat_id))
                    .await?
                    .into_iter()
                    .next()
                else {
                    admission.active = None;
                    break;
                };
                let delivery = next.input.delivery;
                let response = self.chat_service.activate_follow_up(&next).await?;
                admission.active = Some(response.id.clone());
                admission.controls = match delivery {
                    crate::core::follow_ups::Delivery::Steer => admission.controls.continuation(),
                    crate::core::follow_ups::Delivery::Queue => Default::default(),
                };
                if cancel.is_cancelled() || delivery == crate::core::follow_ups::Delivery::Queue {
                    self.active_sessions
                        .remove_generation(chat_id, generation)
                        .await;
                    cancel = self.active_sessions.register(chat_id).await;
                    generation = self.active_sessions.generation(chat_id, &cancel).await;
                }
                current = response.id;
            }
            Ok(())
        }
        .await;
        self.active_sessions
            .remove_generation(chat_id, generation)
            .await;
        result
    }

    /// Does NOT spawn a resume - the caller dispatches via
    /// `state.task_executor.resume_or_notify(...)` when `should_resume`.
    pub async fn resolve_and_resume(
        &self,
        tool_call_id: &str,
        response: HitlResponse,
    ) -> Result<ResolveOutcome, AppError> {
        let te = self
            .chat_service
            .get_tool_call(tool_call_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("tool_call {tool_call_id}")))?;

        let hitl = te
            .hitl
            .as_ref()
            .ok_or_else(|| AppError::Validation(format!("tool_call {tool_call_id} has no HITL")))?;

        if matches!(hitl.status, ToolStatus::Resolved | ToolStatus::Denied) {
            return Ok(ResolveOutcome::AlreadyResolved);
        }

        let chat = self
            .chat_service
            .find_chat(&te.chat_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("chat {}", te.chat_id)))?;
        // A wait row owns the approval and resume position. The source row
        // identifies the registered tool that understands the approval payload.
        let callback_name = self.chat_service.callback_name(&te).await?;
        let tool = self
            .tool_manager
            .find_user_tool_for_resume(&chat.user_id, &callback_name)
            .await
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "no tool registered to handle resume for '{}'",
                    te.name
                ))
            })?;

        let user = self
            .user_service
            .find_by_id(&chat.user_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("user {}", chat.user_id)))?;
        let agent = self
            .agent_service
            .find_by_id(&chat.agent_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("agent {}", chat.agent_id)))?;
        let event_tx = self.broadcast_service.create_event_sender(
            &user.id,
            &te.chat_id,
            chat.space_id.clone(),
        );
        let ctx = InferenceContext::new(
            user.clone(),
            agent,
            chat.clone(),
            event_tx,
            self.shutdown_token.clone(),
            CancellationToken::new(),
        );

        let request = hitl.request.clone();
        let outcome = tool
            .on_resume(&callback_name, &request, response.clone(), &ctx)
            .await?;

        let resolved_message = match outcome {
            HitlOutcome::Resolved(text) => {
                self.chat_service
                    .resolve_tool_call_with_hitl_response(tool_call_id, Some(text), Some(response))
                    .await?
            }
            HitlOutcome::Denied(text) => {
                self.chat_service
                    .deny_tool_call_with_hitl_response(tool_call_id, Some(text), Some(response))
                    .await?
            }
        };

        let message_response = match resolved_message {
            crate::chat::service::ToolResolveResult::Changed(m)
            | crate::chat::service::ToolResolveResult::AlreadyResolved(m) => m,
        };

        self.broadcast_service
            .send(crate::chat::broadcast::BroadcastEvent {
                user_id: user.id.clone(),
                chat_id: Some(te.chat_id.clone()),
                space_id: chat.space_id.clone(),
                kind: crate::chat::broadcast::BroadcastEventKind::Inference(
                    crate::inference::tool_loop::InferenceEventKind::Resume {
                        message: message_response,
                    },
                ),
            });

        let did_flip = self
            .chat_service
            .mark_message_executing(&te.message_id)
            .await
            .unwrap_or(false);

        Ok(ResolveOutcome::Resolved {
            should_resume: did_flip,
            user_id: user.id.clone(),
            chat_id: te.chat_id.clone(),
            message_id: te.message_id.clone(),
            task_id: chat.task_id.clone(),
        })
    }

    pub async fn resume_all(self: &Arc<Self>) {
        // Caller-owned runs have no automatic Rust continuation. Finalize their
        // interrupted records before resuming ordinary chats, never widen tools.
        if let Err(error) = self.chat_service.interrupt_application_runs().await {
            tracing::error!(%error, "Failed to finalize interrupted application runs");
        }
        let weak = Arc::downgrade(self);
        let shutdown = self.shutdown_token.clone();
        tokio::spawn(async move {
            loop {
                let Some(owner) = weak.upgrade() else {
                    break;
                };
                let mut after = String::new();
                loop {
                    let rows = match owner.chat_service.recoverable_chats(&after).await {
                        Ok(rows) if !rows.is_empty() => rows,
                        Ok(_) => break,
                        Err(error) => {
                            tracing::error!(%error, "Failed to discover recoverable chats");
                            break;
                        }
                    };
                    for (chat, user) in rows {
                        after.clone_from(&chat);
                        match owner.open_chat_session(&user, &chat).await {
                            Ok(_) | Err(AppError::Conflict(_)) => (),
                            Err(error) => tracing::warn!(%chat, %error, "Chat recovery failed"),
                        }
                    }
                }
                drop(owner);
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => (),
                }
            }
        });
        let mut executing: Vec<Message> = self.chat_service.find_executing_chat_messages().await;
        match self.chat_service.pending_follow_ups(None).await {
            Ok(pending) => {
                for queued in pending {
                    if self
                        .chat_service
                        .has_chat_session(&queued.chat_id)
                        .await
                        .unwrap_or(true)
                        || executing.iter().any(|m| m.chat_id == queued.chat_id)
                    {
                        continue;
                    }
                    match self
                        .chat_service
                        .find_paused_message_for_chat(&queued.chat_id)
                        .await
                    {
                        Ok(None) => match self.chat_service.activate_follow_up(&queued).await {
                            Ok(response) => executing.push(response),
                            Err(error) => {
                                tracing::error!(%error,"Failed to recover queued follow-up")
                            }
                        },
                        Ok(Some(_)) => (),
                        Err(error) => tracing::error!(%error,"Failed to inspect paused follow-up"),
                    }
                }
            }
            Err(error) => tracing::error!(%error,"Failed to load queued follow-ups"),
        }
        if executing.is_empty() {
            return;
        }
        tracing::info!(
            count = executing.len(),
            "Resuming interrupted chats from previous run"
        );
        for msg in executing {
            if self
                .chat_service
                .has_chat_session(&msg.chat_id)
                .await
                .unwrap_or(true)
            {
                continue;
            }
            let this = Arc::clone(self);
            let chat_id = msg.chat_id.clone();
            let msg_id = msg.id.clone();
            tokio::spawn(async move {
                let user_id = match this.chat_service.find_chat(&chat_id).await {
                    Ok(Some(chat)) => chat.user_id,
                    _ => {
                        tracing::error!(chat_id = %chat_id, "Failed to find chat for resume");
                        return;
                    }
                };
                if let Err(e) = this.resume(&user_id, &chat_id, &msg_id).await {
                    tracing::error!(error = %e, chat_id = %chat_id, "Failed to resume chat");
                }
            });
        }
    }

    pub(super) async fn finalize(
        &self,
        message_id: &str,
        user_id: &str,
        outcome: Result<AgentLoopOutcome, AppError>,
    ) -> Result<(), AppError> {
        match outcome {
            Ok(AgentLoopOutcome {
                inference,
                mut response,
            }) => match inference {
                InferenceResponse::Completed {
                    text,
                    attachments,
                    reasoning,
                    ..
                } => {
                    response.content = text;
                    response.attachments = attachments;
                    response.reasoning = reasoning;
                    self.chat_service.complete_agent_message(response).await?;
                }
                InferenceResponse::Shutdown {
                    text,
                    attachments,
                    reasoning,
                } => {
                    response.content = text;
                    response.attachments = attachments;
                    response.reasoning = reasoning;
                    self.chat_service.save_updated_message(&response).await?;
                }
                InferenceResponse::Incomplete {
                    reason,
                    text,
                    attachments,
                    reasoning,
                } => {
                    response.content = text;
                    response.attachments = attachments;
                    response.reasoning = reasoning;
                    let error = AppError::Inference(Box::new(
                        frona_harness::inference::InferenceError::Stop(reason),
                    ));
                    self.chat_service
                        .fail_agent_message(response, (&error).into())
                        .await?;
                }
                InferenceResponse::Cancelled(text) => {
                    response.content = text;
                    self.chat_service.cancel_agent_message(response).await?;
                }
                InferenceResponse::ExternalToolPending { tool_calls, .. } => {
                    if response.status != Some(crate::chat::message::models::MessageStatus::Paused)
                    {
                        self.chat_service
                            .pause_agent_message(
                                response,
                                crate::inference::tool_loop::PauseReason::Hitl,
                                tool_calls,
                            )
                            .await?;
                    }
                }
                InferenceResponse::Handled => {
                    // Command dispatch already wrote/cancelled the response.
                }
            },
            Err(e) => {
                tracing::warn!(message_id, error = %e, "agent loop failed");
                if let Ok(msg) = self.chat_service.get_message(user_id, message_id).await {
                    self.chat_service
                        .fail_agent_message(msg, (&e).into())
                        .await?;
                }
            }
        }
        Ok(())
    }
}
