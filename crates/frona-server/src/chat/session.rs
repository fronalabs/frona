use std::sync::Arc;

use rig_core::completion::Message as RigMessage;
pub use tokio_util::sync::CancellationToken;

use crate::agent::harness::Harness;
use crate::chat::broadcast::EventSender;
use crate::chat::models::Chat;
use crate::chat::service::AgentConfig;
use crate::core::error::AppError;
use crate::inference::conversation::{
    ConversationBuilder, ConversationContext, ModelConversationHistory, resolve_attachment_path,
};
use crate::tool::InferenceContext;
use crate::tool::registry::{AgentToolRegistry, ToolFilter};
use frona_harness::inference::ModelGroup;

pub struct ChatSessionContext {
    pub(crate) controls: crate::inference::RuntimeControls,
    pub chat: Chat,
    pub agent_config: AgentConfig,
    pub system_prompt: String,
    pub model_group: ModelGroup,
    pub rig_history: Vec<RigMessage>,
    pub(crate) model_history: ModelConversationHistory,
    pub(crate) input_token_estimate: Option<frona_harness::inference::context::InputTokenEstimate>,
    pub(crate) builder: Arc<dyn ConversationBuilder>,
    pub(crate) tool_filters: Vec<ToolFilter>,

    pub tool_registry: AgentToolRegistry,
    pub tool_ctx: InferenceContext,
    pub cancel_token: CancellationToken,
}

impl ChatSessionContext {
    pub fn agent_context_scope(&self) -> crate::agent::context::AgentContextScope<'_> {
        self.tool_ctx.agent_context_scope()
    }

    /// Build with the turn's shared controls. A response ID lets agent switches
    /// reuse the already-initialized turn; `None` prepares a fresh response.
    #[allow(clippy::too_many_arguments)]
    pub async fn build(
        harness: &Harness,
        user_id: &str,
        chat: Chat,
        response_id: Option<&str>,
        cancel_token: CancellationToken,
        builder: Arc<dyn ConversationBuilder>,
        tool_filters: &[ToolFilter],
        controls: crate::inference::RuntimeControls,
    ) -> Result<Self, AppError> {
        let event_sender: EventSender =
            harness
                .broadcast_service
                .create_event_sender(user_id, &chat.id, chat.space_id.clone());
        let agent_config = harness
            .chat_service
            .resolve_agent_config(&chat.agent_id)
            .await?;

        let agent = harness
            .agent_service
            .find_by_id(&chat.agent_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Agent not found".into()))?;

        let user = harness
            .user_service
            .find_by_id(user_id)
            .await?
            .ok_or_else(|| AppError::NotFound("User not found".into()))?;

        let task = harness.chat_task(&chat).await?;
        let mut tool_registry = harness
            .chat_tools(user_id, &agent, &chat, task.as_ref())
            .await;

        let model_group = harness
            .chat_service
            .model_providers()
            .resolve_with_fallback(
                &frona_harness::inference::ModelRef(agent_config.model_group.clone().into()),
                &frona_harness::inference::ModelRef::PRIMARY,
            )?;

        let task_prompt = task
            .as_ref()
            .filter(|task| has_task_tools(task))
            .and_then(|_| harness.prompts.read("TASK.md"));

        let model_config = model_group.main.clone();
        let conv_ctx = ConversationContext {
            agent_id: chat.agent_id.clone(),
            model_config,
            user_id: user_id.to_string(),
        };

        let mut conversation = super::conversation::PersistentConversation::load(
            &harness.chat_service,
            &chat.id,
            response_id,
            builder.as_ref(),
            &conv_ctx,
        )
        .await?;

        let mut file_paths = Vec::new();
        for msg in conversation.stored_messages() {
            for att in &msg.attachments {
                let resolved =
                    resolve_attachment_path(att, &harness.user_service, &harness.storage_service)
                        .await;
                if !file_paths.contains(&resolved) {
                    file_paths.push(resolved);
                }
            }
        }

        let extra = builder.system_prompt();
        let extra = extra
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let additional_instructions: Vec<&str> =
            task_prompt.as_deref().into_iter().chain(extra).collect();
        let system_prompt = harness
            .chat_service
            .build_system_prompt(&agent_config, &user, &agent, &additional_instructions)
            .await?;

        let mut tool_ctx = InferenceContext::new(
            user,
            agent,
            chat.clone(),
            event_sender,
            harness.shutdown_token.clone(),
            cancel_token.clone(),
        );
        tool_ctx.file_paths = file_paths;
        tool_ctx.task = task;

        for filter in tool_filters {
            tool_registry.apply_filter(filter);
        }
        let tools = crate::inference::tool_loop::chat_tool_definitions(
            &tool_registry,
            &harness.chat_service,
            &tool_ctx,
        )?;
        let request = conversation
            .prepare(
                harness.chat_service.compactor(),
                super::conversation::PersistentRequest {
                    agent_context: tool_ctx.agent_context_scope(),
                    system_prompt: &system_prompt,
                    model_group: &model_group,
                    tools: &tools,
                },
                controls.execution(&cancel_token),
            )
            .await?;
        let input_token_estimate = conversation.input_token_estimate();
        let rig_history = request.messages;
        let model_history = conversation.into_model_history();

        Ok(Self {
            controls,
            chat,
            agent_config,
            system_prompt,
            model_group,
            rig_history,
            model_history,
            input_token_estimate,
            builder,
            tool_filters: tool_filters.to_vec(),

            tool_registry,
            tool_ctx,
            cancel_token,
        })
    }
}

fn has_task_tools(task: &crate::agent::task::models::Task) -> bool {
    use crate::agent::task::models::{TaskKind, TaskStatus};
    !matches!(task.kind, TaskKind::Cron { .. })
        && matches!(task.status, TaskStatus::Pending | TaskStatus::InProgress)
}

impl Harness {
    pub(crate) async fn chat_task(
        &self,
        chat: &Chat,
    ) -> Result<Option<crate::agent::task::models::Task>, AppError> {
        let Some(id) = &chat.task_id else {
            return Ok(None);
        };
        self.task_service
            .find_by_id(id)
            .await?
            .map(Some)
            .ok_or_else(|| AppError::NotFound("Task".into()))
    }

    /// Use the same scoped tools when preparing a turn and when rechecking a live invocation.
    pub(crate) async fn chat_tools(
        &self,
        user: &str,
        agent: &crate::agent::models::Agent,
        chat: &Chat,
        task: Option<&crate::agent::task::models::Task>,
    ) -> AgentToolRegistry {
        let active = task.filter(|task| has_task_tools(task));
        let task_ctx = active.map(|task| crate::tool::manager::TaskToolContext {
            task: task.clone(),
            storage_service: self.storage_service.clone(),
            prompts: self.prompts.clone(),
            chat_service: self.chat_service.clone(),
            task_service: self.task_service.clone(),
        });
        let mut tools = self
            .tool_manager
            .build_agent_registry(user, agent, &self.policy_service, task_ctx)
            .await;
        if agent.heartbeat_chat_id.as_deref() != Some(&chat.id) {
            tools.deny(&["send_message"]);
        }
        self.mcp_service
            .register_agent_tool(&mut tools, &self.prompts);
        if active.is_some() {
            tools.deny(&["create_recurring_task"]);
        }
        if let Some(filter) = task.and_then(crate::agent::task::executor::quarantine_filter) {
            tools.apply_filter(&filter);
        }
        tools
    }
}
