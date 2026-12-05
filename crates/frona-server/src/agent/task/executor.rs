use std::collections::HashMap;
use std::sync::{Arc, Weak};

use chrono::Utc;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

use crate::agent::task::models::{SignalMode, Task, TaskKind, TaskStatus};
use crate::chat::message::models::{Message, MessageEvent, MessageRole, MessageStatus};
use crate::chat::models::CreateChatRequest;
use crate::core::error::AppError;
use crate::core::execution::{ExecutionKind, ExecutionSource, ExecutionSourceKind, NewExecution};
use crate::inference::InferenceResponse;
use crate::inference::conversation::TaskConversationBuilder;
use crate::inference::tool_call::TaskEvent;
use crate::storage::Attachment;

const MAX_TASK_RETRIES: usize = 10;

const QUARANTINED_TASK_TOOLS: &[&str] = &["complete_task", "fail_task", "defer_task"];
const QUARANTINED_CONTINUOUS_SIGNAL_TOOLS: &[&str] =
    &["report_signal", "complete_task", "fail_task"];

pub(crate) fn quarantine_filter(task: &Task) -> Option<crate::tool::registry::ToolFilter> {
    use crate::tool::registry::ToolFilter;
    if !task.quarantined {
        return None;
    }
    if let TaskKind::Signal {
        mode: SignalMode::Continuous,
        ..
    } = task.kind
    {
        return Some(ToolFilter::AllowList(QUARANTINED_CONTINUOUS_SIGNAL_TOOLS));
    }
    Some(ToolFilter::AllowList(QUARANTINED_TASK_TOOLS))
}

/// Currently quarantine-only. The universal task-execution deny lives in
/// `ChatSessionContext::build` so every entry point gets it.
fn tool_filters_for_task(task: &Task) -> Vec<crate::tool::registry::ToolFilter> {
    quarantine_filter(task).into_iter().collect()
}

pub enum TaskLifecycleEvent {
    Completion {
        status: TaskStatus,
        summary: Option<String>,
    },
    /// Non-terminal. Do NOT resume parent.
    Match {
        attempt_index: u32,
        summary: String,
        result: Option<serde_json::Value>,
    },
}

fn source_chat_id_for(task: &Task) -> Option<&str> {
    match &task.kind {
        TaskKind::Delegation { source_chat_id, .. } => Some(source_chat_id.as_str()),
        TaskKind::Direct {
            source_chat_id: Some(source_chat_id),
        } => Some(source_chat_id.as_str()),
        TaskKind::Signal { source_chat_id, .. } => Some(source_chat_id.as_str()),
        TaskKind::CronRun {
            source_chat_id: Some(source_chat_id),
            ..
        } => Some(source_chat_id.as_str()),
        _ => None,
    }
}

fn source_chat_id_and_resume(task: &Task) -> Option<(&str, bool)> {
    match &task.kind {
        TaskKind::Delegation {
            source_chat_id,
            resume_parent,
            ..
        } => Some((source_chat_id.as_str(), *resume_parent)),
        TaskKind::Direct {
            source_chat_id: Some(source_chat_id),
        } => Some((source_chat_id.as_str(), false)),
        TaskKind::Signal {
            source_chat_id,
            resume_parent,
            ..
        } => Some((source_chat_id.as_str(), *resume_parent)),
        // CronRun resolves its resume flag against the template (async), so
        // resume_parent_if_requested handles it; skip this sync path.
        TaskKind::CronRun { .. } => None,
        _ => None,
    }
}

/// Returns `(content, schema)` to persist on the completion message, or
/// `None` to silently skip delivery (parsed value is null / empty obj/arr).
/// `schema` is `Some` only when `content` is JSON — that's the signal for
/// renderers (LLM, adapters, UI) to re-render. `Failed` and no-schema cases
/// pass `summary` through as plain prose.
fn build_completion_body(
    task: &Task,
    status: &TaskStatus,
    summary: Option<&str>,
) -> Option<(String, Option<serde_json::Value>)> {
    let legacy = || summary.unwrap_or("").to_string();
    if !matches!(status, TaskStatus::Completed) {
        return Some((legacy(), None));
    }
    let Some(schema) = task.effective_result_schema() else {
        return Some((legacy(), None));
    };
    let summary_str = summary.unwrap_or("");
    let spec = match crate::agent::task::schema::ResultSpec::new(schema.clone()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(task_id = %task.id, error = %e, "task.result_schema is invalid; using raw summary");
            return Some((legacy(), None));
        }
    };
    let value = match spec.parse(summary_str) {
        Ok(v) => v,
        Err(_) => return Some((legacy(), None)),
    };
    if value.is_null() {
        return None;
    }
    if let Some(obj) = value.as_object()
        && obj.is_empty()
    {
        return None;
    }
    if let Some(arr) = value.as_array()
        && arr.is_empty()
    {
        return None;
    }
    let json = serde_json::to_string(&value).unwrap_or_default();
    Some((json, Some(schema)))
}

fn build_message_event(task: &Task, event: TaskLifecycleEvent) -> Option<(String, MessageEvent)> {
    match event {
        TaskLifecycleEvent::Completion { status, summary } => {
            let (content, schema) = build_completion_body(task, &status, summary.as_deref())?;
            let evt = MessageEvent::TaskCompletion {
                task_id: task.id.clone(),
                chat_id: task.chat_id.clone(),
                status,
                summary: if content.is_empty() {
                    None
                } else {
                    Some(content.clone())
                },
                schema,
            };
            Some((content, evt))
        }
        TaskLifecycleEvent::Match {
            attempt_index,
            summary,
            result,
        } => {
            let content = summary.clone();
            let evt = MessageEvent::TaskMatch {
                task_id: task.id.clone(),
                chat_id: task.chat_id.clone(),
                attempt_index,
                summary,
                result,
            };
            Some((content, evt))
        }
    }
}

pub async fn deliver_event_to_source(
    chat_service: &crate::chat::service::ChatService,
    task: &Task,
    event: TaskLifecycleEvent,
    attachments: Vec<Attachment>,
) {
    let Some(source_chat_id) = source_chat_id_for(task) else {
        return;
    };

    let Some((content, message_event)) = build_message_event(task, event) else {
        tracing::debug!(task_id = %task.id, "schema rendered to silent — skipping source-chat delivery");
        return;
    };

    if let Err(e) = chat_service
        .save_task_lifecycle_message(
            &task.user_id,
            task.space_id.as_deref(),
            source_chat_id,
            &task.agent_id,
            content,
            message_event,
            attachments,
        )
        .await
    {
        tracing::warn!(error = %e, task_id = %task.id, "Failed to deliver task result to source chat");
    }
}

pub struct TaskExecutor {
    harness: Arc<crate::agent::harness::Harness>,
    active_tasks: Arc<Mutex<HashMap<String, CancellationToken>>>,
    max_concurrent_tasks: usize,
    execution_locks: Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

/// Removes the `active_tasks` entry on drop so a panic in `execute_task`
/// doesn't leak the slot. The actual `remove` runs in a `tokio::spawn` because
/// `Mutex` is async.
struct ActiveGuard {
    map: Arc<Mutex<HashMap<String, CancellationToken>>>,
    key: String,
    execution_lock: Option<OwnedMutexGuard<()>>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let map = self.map.clone();
        let key = std::mem::take(&mut self.key);
        let execution_lock = self.execution_lock.take();
        tokio::spawn(async move {
            map.lock().await.remove(&key);
            // Release the execution lock only after the old slot is gone.
            drop(execution_lock);
        });
    }
}

impl TaskExecutor {
    pub fn new(harness: Arc<crate::agent::harness::Harness>) -> Self {
        let max = harness.config.server.max_concurrent_tasks;
        Self::with_max_concurrent_tasks(max, harness)
    }

    pub fn with_max_concurrent_tasks(
        max_concurrent_tasks: usize,
        harness: Arc<crate::agent::harness::Harness>,
    ) -> Self {
        Self {
            harness,
            active_tasks: Arc::new(Mutex::new(HashMap::new())),
            max_concurrent_tasks,
            execution_locks: Mutex::new(HashMap::new()),
        }
    }

    pub async fn resume_all(self: &Arc<Self>) {
        // Crash-orphan sweep MUST run before spawning resumable tasks: otherwise
        // the freshly-spawned InProgress CronRuns would themselves be matched
        // by the orphan query and flipped to Failed mid-turn, yanking
        // `complete_task` out of the agent's registry on the next session build.
        if let Err(error) = self.resume_in_flight_crons().await {
            tracing::error!(%error, "Failed to recover cron runs");
            return;
        }

        let tasks = match self.harness.task_service.find_resumable().await {
            Ok(tasks) => tasks,
            Err(e) => {
                tracing::error!(error = %e, "Failed to query resumable tasks");
                return;
            }
        };

        if tasks.is_empty() {
            return;
        }

        tracing::info!(count = tasks.len(), "Resuming tasks from previous run");

        for task in tasks {
            if task.status == TaskStatus::Cancelled {
                continue;
            }

            let executor = Arc::clone(self);
            tokio::spawn(async move {
                if let Err(e) = executor.run_task(task).await {
                    tracing::warn!(error = %e, "Task failed during resume");
                }
            });
        }
    }

    /// Marks crash-interrupted CronRuns Failed instead of restarting them.
    /// The next scheduled tick fires fresh if the cron's concurrency allows.
    async fn resume_in_flight_crons(&self) -> Result<(), AppError> {
        let orphans = self.harness.task_service.find_orphaned_cron_runs().await?;
        for run in orphans {
            self.harness
                .task_service
                .mark_failed(
                    &run.id,
                    "Server restarted while CronRun was in flight".to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    pub async fn run_task_by_id(&self, task_id: &str) -> Result<(), AppError> {
        let task = self
            .harness
            .task_service
            .find_by_id(task_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("task {task_id}")))?;
        self.run_task(task).await
    }

    async fn execution_lock(&self, task_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.execution_locks.lock().await;
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(task_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(task_id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// An approval can arrive while the paused invocation is still releasing
    /// its slot. Wait for that invocation instead of dropping the resume.
    pub async fn resume_task_by_id(&self, task_id: &str) -> Result<(), AppError> {
        let execution_lock = self.execution_lock(task_id).await.lock_owned().await;
        let task = self
            .harness
            .task_service
            .find_by_id(task_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("task {task_id}")))?;
        self.run_task_locked(task, execution_lock).await
    }

    pub async fn active_count(&self) -> usize {
        self.active_tasks.lock().await.len()
    }

    pub async fn run_task(&self, task: Task) -> Result<(), AppError> {
        let Ok(execution_lock) = self.execution_lock(&task.id).await.try_lock_owned() else {
            tracing::info!(task_id = %task.id, "Task already running; skipping duplicate run");
            return Ok(());
        };
        self.run_task_locked(task, execution_lock).await
    }

    async fn run_task_locked(
        &self,
        task: Task,
        execution_lock: OwnedMutexGuard<()>,
    ) -> Result<(), AppError> {
        if self.harness.shutdown_token.is_cancelled() {
            tracing::info!(task_id = %task.id, "Rejecting task during shutdown");
            return Ok(());
        }

        let agent = self
            .harness
            .agent_service
            .find_by_id(&task.agent_id)
            .await
            .ok()
            .flatten();
        let agent_max = agent
            .as_ref()
            .and_then(|agent| agent.max_concurrent_tasks)
            .unwrap_or(3) as usize;
        let agent_name = agent.map(|agent| agent.name);
        let key = format!("{}:{}", task.agent_id, task.id);
        let cancel_token = CancellationToken::new();

        {
            let mut active = self.active_tasks.lock().await;

            if active.contains_key(&key) {
                tracing::info!(task_id = %task.id, "Task already running; skipping duplicate run");
                return Ok(());
            }

            if active.len() >= self.max_concurrent_tasks {
                tracing::info!(
                    task_id = %task.id,
                    active = active.len(),
                    limit = self.max_concurrent_tasks,
                    "Global concurrency limit reached, task stays Pending"
                );
                return Ok(());
            }

            let agent_active_count = active
                .keys()
                .filter(|k| k.starts_with(&format!("{}:", task.agent_id)))
                .count();

            if agent_active_count >= agent_max {
                tracing::info!(
                    task_id = %task.id,
                    agent_id = %task.agent_id,
                    active = agent_active_count,
                    limit = agent_max,
                    "Per-agent concurrency limit reached, task stays Pending"
                );
                return Ok(());
            }

            active.insert(key.clone(), cancel_token.clone());
        }

        let _guard = ActiveGuard {
            map: self.active_tasks.clone(),
            key,
            execution_lock: Some(execution_lock),
        };
        let (kind, source) = match &task.kind {
            TaskKind::CronRun { source_cron_id, .. } => (
                ExecutionKind::Scheduled,
                ExecutionSource {
                    kind: ExecutionSourceKind::Schedule,
                    id: Some(source_cron_id.clone()),
                },
            ),
            _ => (
                ExecutionKind::Task,
                ExecutionSource {
                    kind: ExecutionSourceKind::Task,
                    id: Some(task.id.clone()),
                },
            ),
        };
        let _execution = self.harness.execution_registry.start(
            &task.user_id,
            NewExecution {
                title: task.title.clone(),
                agent_name,
                kind,
                action: Some("Running task".to_string()),
                source: Some(source),
                related_chat_ids: task
                    .kind
                    .source_chat_id()
                    .map(|chat_id| vec![chat_id.to_string()])
                    .unwrap_or_default(),
                // Cancelling the source schedule would also disable future runs.
                can_cancel: !matches!(&task.kind, TaskKind::CronRun { .. }),
            },
        );
        // Recovery can await tasks directly. Keep the execution state off the
        // recovery caller's future while model observers perform database work.
        Box::pin(self.execute_task(task, cancel_token)).await
    }

    pub async fn cancel_task(&self, task_id: &str) -> bool {
        let Ok(Some(task)) = self.harness.task_service.find_by_id(task_id).await else {
            return false;
        };
        if matches!(task.status, TaskStatus::Completed | TaskStatus::Failed) {
            return false;
        }
        let newly_cancelled = match self
            .harness
            .task_service
            .cancel(&task.user_id, task_id)
            .await
        {
            Ok(_) => task.status != TaskStatus::Cancelled,
            Err(e) => {
                tracing::warn!(error = %e, task_id = %task_id, "Failed to persist task cancellation");
                false
            }
        };

        let mut signalled = {
            let active = self.active_tasks.lock().await;
            let mut hit = false;
            for (key, token) in active.iter() {
                if key.ends_with(&format!(":{}", task_id)) {
                    token.cancel();
                    hit = true;
                    break;
                }
            }
            hit
        };

        // Cron templates aren't in active_tasks themselves; only their CronRun
        // children are. Each cancelled run's tokio::spawn cleans itself up.
        if matches!(task.kind, TaskKind::Cron { .. })
            && let Ok(cron_runs) = self.harness.task_service.find_runs_by_cron(task_id).await
        {
            let active = self.active_tasks.lock().await;
            for run in cron_runs {
                let suffix = format!(":{}", run.id);
                for (key, token) in active.iter() {
                    if key.ends_with(&suffix) {
                        token.cancel();
                        signalled = true;
                        break;
                    }
                }
            }
        }

        signalled || newly_cancelled
    }

    pub async fn register_cancellation(
        &self,
        agent_id: &str,
        task_id: &str,
        token: CancellationToken,
    ) {
        let key = format!("{}:{}", agent_id, task_id);
        self.active_tasks.lock().await.insert(key, token);
    }

    pub async fn unregister_cancellation(&self, agent_id: &str, task_id: &str) {
        let key = format!("{}:{}", agent_id, task_id);
        self.active_tasks.lock().await.remove(&key);
    }

    async fn execute_task(
        &self,
        mut task: Task,
        cancel_token: CancellationToken,
    ) -> Result<(), AppError> {
        let task_id = task.id.clone();

        let current_status = self
            .harness
            .task_service
            .find_by_id(&task_id)
            .await?
            .map(|t| t.status);

        if matches!(
            current_status,
            Some(TaskStatus::Completed | TaskStatus::Failed)
        ) {
            tracing::info!(task_id = %task_id, "Task already terminal, skipping");
            return Ok(());
        }
        if matches!(current_status, Some(TaskStatus::Cancelled)) || cancel_token.is_cancelled() {
            self.handle_cancelled(&task).await?;
            return Ok(());
        }

        let chat_id = self.ensure_task_chat(&mut task).await?;

        task = self
            .harness
            .task_service
            .mark_in_progress(&task_id, Some(&chat_id))
            .await?;

        self.save_initial_message_if_needed(&task, &chat_id).await?;

        let budget = Arc::new(frona_harness::harness::budget::DefaultBudget::default());
        for turn in 0..MAX_TASK_RETRIES {
            if cancel_token.is_cancelled() {
                self.handle_cancelled(&task).await?;
                return Ok(());
            }
            let response = match self
                .harness
                .chat_service
                .find_paused_message_for_chat(&chat_id)
                .await?
            {
                Some(message) => Some(message),
                None => {
                    self.harness
                        .chat_service
                        .find_executing_message_for_chat(&chat_id)
                        .await?
                }
            };
            if let Some(mut response) = response
                && self
                    .harness
                    .chat_service
                    .restore_external_wait(&mut response)
                    .await?
                    .is_some()
            {
                return Ok(());
            }
            // Check for unprocessed lifecycle events (crash recovery)
            if let Some(action) = self.find_lifecycle_event(&chat_id).await {
                self.handle_lifecycle_action(&task, &chat_id, action)
                    .await?;
                return Ok(());
            }

            let continuation_prompt = if turn > 0 {
                self.harness.prompts.read("TASK_CONTINUATION.md")
            } else {
                None
            };

            let agent_msg_id = match self
                .harness
                .chat_service
                .find_executing_message_for_chat(&chat_id)
                .await
            {
                Ok(Some(msg)) => msg.id,
                _ => {
                    let msg = self
                        .harness
                        .chat_service
                        .save_task_message(
                            &task,
                            Message::builder(&chat_id, MessageRole::Agent, String::new())
                                .agent_id(task.agent_id.clone())
                                .status(MessageStatus::Executing)
                                .build(),
                        )
                        .await?;
                    msg.id
                }
            };

            let builder = Box::new(TaskConversationBuilder {
                user_service: self.harness.user_service.clone(),
                storage_service: self.harness.storage_service.clone(),
                agent_service: self.harness.agent_service.clone(),
                continuation_prompt: continuation_prompt.clone(),
            });
            let filters = tool_filters_for_task(&task);
            // Embedded tool-history queries run on their caller's stack. Poll
            // the model loop separately from the task recovery call chain.
            let harness = self.harness.clone();
            let user = task.user_id.clone();
            let chat = chat_id.clone();
            let message = agent_msg_id.clone();
            let cancel = cancel_token.clone();
            let controls = crate::inference::RuntimeControls::new(budget.clone());
            let worker = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                harness
                    .run_loop(
                        &user, &chat, &message, cancel, builder, &filters, None, controls,
                    )
                    .await
            }));
            let result = worker
                .await
                .map_err(|e| AppError::Internal(format!("Task model loop interrupted: {e}")))?;

            match result {
                Ok(crate::agent::harness::AgentLoopOutcome {
                    inference,
                    mut response,
                }) => match inference {
                    InferenceResponse::Completed {
                        text,
                        attachments,
                        lifecycle_event,
                        reasoning,
                        ..
                    } => {
                        response.content = text;
                        response.attachments = attachments;
                        response.reasoning = reasoning;
                        self.harness
                            .chat_service
                            .complete_agent_message(response)
                            .await?;

                        if cancel_token.is_cancelled() {
                            self.handle_cancelled(&task).await?;
                            return Ok(());
                        }
                        if let Some(event) = lifecycle_event {
                            let action = self.lifecycle_action_from_event(event);
                            self.handle_lifecycle_action(&task, &chat_id, action)
                                .await?;
                            return Ok(());
                        }

                        if let Some(action) = self.find_lifecycle_event(&chat_id).await {
                            self.handle_lifecycle_action(&task, &chat_id, action)
                                .await?;
                            return Ok(());
                        }
                        continue;
                    }
                    InferenceResponse::ExternalToolPending { tool_calls, .. } => {
                        if response.status != Some(MessageStatus::Paused) {
                            self.harness
                                .chat_service
                                .pause_agent_message(
                                    response,
                                    crate::inference::tool_loop::PauseReason::Hitl,
                                    tool_calls,
                                )
                                .await?;
                        }
                        // Exit cleanly. The HITL-resolve handler will respawn
                        // this task via `run_task` once the human resolves.
                        return Ok(());
                    }
                    InferenceResponse::Shutdown {
                        text,
                        attachments,
                        reasoning,
                    } => {
                        response.content = text;
                        response.attachments = attachments;
                        response.reasoning = reasoning;
                        self.harness
                            .chat_service
                            .save_updated_message(&response)
                            .await?;
                        return Ok(());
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
                        self.harness
                            .chat_service
                            .fail_agent_message(response, (&error).into())
                            .await?;
                        self.handle_error(&task, &error).await?;
                        return Ok(());
                    }
                    InferenceResponse::Cancelled(text) => {
                        response.content = text;
                        self.harness
                            .chat_service
                            .cancel_agent_message(response)
                            .await?;
                        self.handle_cancelled(&task).await?;
                        return Ok(());
                    }
                    InferenceResponse::Handled => {
                        // Command dispatch already finalized the response.
                        // Treat as a no-op turn end — let the task continue or wrap up.
                        return Ok(());
                    }
                },
                Err(e) => {
                    if let Ok(msg) = self
                        .harness
                        .chat_service
                        .get_message(&task.user_id, &agent_msg_id)
                        .await
                    {
                        self.harness
                            .chat_service
                            .fail_agent_message(msg, (&e).into())
                            .await?;
                    }
                    self.handle_error(&task, &e).await?;
                    return Ok(());
                }
            }
        }

        let error = AppError::Inference(Box::new(frona_harness::inference::InferenceError::Stop(
            frona_harness::harness::execution::ExecutionStop::Stopped(
                "maximum task continuation turns reached without a lifecycle result".into(),
            ),
        )));
        self.handle_error(&task, &error).await
    }

    async fn find_lifecycle_event(&self, chat_id: &str) -> Option<LifecycleAction> {
        let messages = match self.harness.chat_service.get_stored_messages(chat_id).await {
            Ok(m) => m,
            Err(e) => {
                tracing::error!(chat_id, error = %e, "find_lifecycle_event: failed to load stored messages");
                return None;
            }
        };

        let deliverables = {
            let tool_calls = match self.harness.chat_service.get_tool_calls(chat_id).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(chat_id, error = %e, "find_lifecycle_event: failed to load tool calls");
                    return None;
                }
            };
            tool_calls
                .into_iter()
                .rev()
                .find_map(|te| match te.task_event {
                    Some(TaskEvent::Completion { deliverables, .. })
                        if !deliverables.is_empty() =>
                    {
                        Some(deliverables)
                    }
                    _ => None,
                })
                .unwrap_or_default()
        };

        for msg in messages.iter().rev() {
            if msg.role != MessageRole::System {
                continue;
            }
            match &msg.event {
                Some(MessageEvent::TaskCompletion {
                    status, summary, ..
                }) => {
                    return Some(LifecycleAction::Complete {
                        status: status.clone(),
                        summary: summary.clone(),
                        attachments: deliverables,
                    });
                }
                Some(MessageEvent::TaskDeferred {
                    delay_minutes,
                    reason,
                    ..
                }) => {
                    return Some(LifecycleAction::Defer {
                        delay_minutes: *delay_minutes,
                        reason: reason.clone(),
                    });
                }
                _ => continue,
            }
        }
        None
    }

    fn lifecycle_action_from_event(&self, event: TaskEvent) -> LifecycleAction {
        match event {
            TaskEvent::Completion {
                status,
                summary,
                deliverables,
                ..
            } => LifecycleAction::Complete {
                status,
                summary,
                attachments: deliverables,
            },
            TaskEvent::Deferred {
                delay_minutes,
                reason,
                ..
            } => LifecycleAction::Defer {
                delay_minutes,
                reason,
            },
        }
    }

    async fn handle_lifecycle_action(
        &self,
        task: &Task,
        _chat_id: &str,
        action: LifecycleAction,
    ) -> Result<(), AppError> {
        match action {
            LifecycleAction::Complete {
                status: TaskStatus::Completed,
                summary,
                attachments,
            } => {
                self.harness
                    .task_service
                    .mark_completed(&task.id, summary.clone())
                    .await?;
                deliver_event_to_source(
                    &self.harness.chat_service,
                    task,
                    TaskLifecycleEvent::Completion {
                        status: TaskStatus::Completed,
                        summary: summary.clone(),
                    },
                    attachments,
                )
                .await;
                self.resume_parent_if_requested(task).await;
            }
            LifecycleAction::Complete {
                status: TaskStatus::Failed,
                summary,
                attachments,
            } => {
                let error_msg = summary.clone().unwrap_or_default();
                self.harness
                    .task_service
                    .mark_failed(&task.id, error_msg)
                    .await?;
                deliver_event_to_source(
                    &self.harness.chat_service,
                    task,
                    TaskLifecycleEvent::Completion {
                        status: TaskStatus::Failed,
                        summary,
                    },
                    attachments,
                )
                .await;
                self.resume_parent_if_requested(task).await;
            }
            LifecycleAction::Complete { .. } => {}
            LifecycleAction::Defer {
                delay_minutes,
                reason,
            } => {
                let run_at = Utc::now() + chrono::Duration::minutes(delay_minutes as i64);
                self.harness
                    .task_service
                    .mark_deferred(&task.id, run_at, &reason)
                    .await?;
            }
        }
        Ok(())
    }

    /// Lifecycle events emitted by the turn (`complete_task` / `fail_task`)
    /// resume the parent via `deliver_to_source`.
    pub async fn run_with_injected_message(
        &self,
        task: &Task,
        system_message: String,
    ) -> Result<(), AppError> {
        let mut task_for_chat = task.clone();
        let was_unset = task_for_chat.chat_id.is_none();
        let chat_id = self.ensure_task_chat(&mut task_for_chat).await?;
        if was_unset {
            // ensure_task_chat populated chat_id on the local clone; persist
            // it so subsequent calls reuse C₂ instead of creating a new chat.
            self.harness.task_service.save(&task_for_chat).await?;
        }

        self.harness
            .chat_service
            .save_task_message(
                &task_for_chat,
                Message::builder(&chat_id, MessageRole::System, system_message).build(),
            )
            .await?;

        let agent_msg = self
            .harness
            .chat_service
            .save_task_message(
                &task_for_chat,
                Message::builder(&chat_id, MessageRole::Agent, String::new())
                    .agent_id(task_for_chat.agent_id.clone())
                    .status(MessageStatus::Executing)
                    .build(),
            )
            .await?;
        let agent_msg_id = agent_msg.id.clone();
        let cancel_token = CancellationToken::new();

        let builder = Box::new(TaskConversationBuilder {
            user_service: self.harness.user_service.clone(),
            storage_service: self.harness.storage_service.clone(),
            agent_service: self.harness.agent_service.clone(),
            continuation_prompt: None,
        });
        let filters = tool_filters_for_task(task);
        let outcome = self
            .harness
            .run_loop(
                &task.user_id,
                &chat_id,
                &agent_msg_id,
                cancel_token,
                builder,
                &filters,
                None,
                Default::default(),
            )
            .await;

        // Signal tasks complete via tool call, not System MessageEvent.
        let lifecycle_event;
        match outcome {
            Ok(crate::agent::harness::AgentLoopOutcome {
                inference,
                mut response,
            }) => match inference {
                InferenceResponse::Completed {
                    text,
                    attachments,
                    reasoning,
                    lifecycle_event: lc,
                } => {
                    response.content = text;
                    response.attachments = attachments;
                    response.reasoning = reasoning;
                    self.harness
                        .chat_service
                        .complete_agent_message(response)
                        .await?;
                    lifecycle_event = lc;
                }
                InferenceResponse::Shutdown {
                    text,
                    attachments,
                    reasoning,
                } => {
                    response.content = text;
                    response.attachments = attachments;
                    response.reasoning = reasoning;
                    self.harness
                        .chat_service
                        .save_updated_message(&response)
                        .await?;
                    return Ok(());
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
                    self.harness
                        .chat_service
                        .fail_agent_message(response, (&error).into())
                        .await?;
                    return Err(error);
                }
                InferenceResponse::Cancelled(text) => {
                    response.content = text.clone();
                    self.harness
                        .chat_service
                        .cancel_agent_message(response)
                        .await?;
                    return Err(AppError::Inference(Box::new(
                        frona_harness::inference::InferenceError::Cancelled(text),
                    )));
                }
                InferenceResponse::ExternalToolPending { tool_calls, .. } => {
                    if response.status != Some(MessageStatus::Paused) {
                        self.harness
                            .chat_service
                            .pause_agent_message(
                                response,
                                crate::inference::tool_loop::PauseReason::Hitl,
                                tool_calls,
                            )
                            .await?;
                    }
                    return Ok(());
                }
                InferenceResponse::Handled => return Ok(()),
            },
            Err(e) => {
                if let Ok(msg) = self
                    .harness
                    .chat_service
                    .get_message(&task.user_id, &agent_msg_id)
                    .await
                {
                    let _ = self
                        .harness
                        .chat_service
                        .fail_agent_message(msg, (&e).into())
                        .await;
                }
                tracing::warn!(
                    task_id = %task.id,
                    error = %e,
                    "Agent failed during injected-message run"
                );
                return Err(e);
            }
        }

        let action = if let Some(event) = lifecycle_event {
            Some(self.lifecycle_action_from_event(event))
        } else {
            self.find_lifecycle_event(&chat_id).await
        };

        if let Some(action) = action
            && let Err(e) = self.handle_lifecycle_action(task, &chat_id, action).await
        {
            tracing::warn!(
                task_id = %task.id,
                error = %e,
                "Failed to apply lifecycle action after injected-message run"
            );
        }

        Ok(())
    }

    pub async fn ensure_task_chat(&self, task: &mut Task) -> Result<String, AppError> {
        if let Some(ref cid) = task.chat_id {
            return Ok(cid.clone());
        }

        let chat = self
            .harness
            .chat_service
            .create_chat(
                &task.user_id,
                CreateChatRequest {
                    space_id: task.space_id.clone(),
                    task_id: Some(task.id.clone()),
                    agent_id: task.agent_id.clone(),
                    title: Some(format!("Task: {}", task.title)),
                    metadata: None,
                },
            )
            .await?;
        task.chat_id = Some(chat.id.clone());
        Ok(chat.id)
    }

    pub async fn save_initial_message_if_needed(
        &self,
        task: &Task,
        chat_id: &str,
    ) -> Result<(), AppError> {
        let stored_messages = self
            .harness
            .chat_service
            .get_stored_messages(chat_id)
            .await?;
        if !stored_messages.is_empty() {
            return Ok(());
        }

        let source_agent_id = match &task.kind {
            TaskKind::Delegation {
                source_agent_id, ..
            } => source_agent_id.as_str(),
            _ => &task.agent_id,
        };
        self.harness
            .chat_service
            .save_task_message(
                task,
                Message::builder(chat_id, MessageRole::Agent, task.description.clone())
                    .agent_id(source_agent_id.to_owned())
                    .build(),
            )
            .await?;
        Ok(())
    }

    pub async fn handle_cancelled(&self, task: &Task) -> Result<(), AppError> {
        self.harness
            .task_service
            .cancel(&task.user_id, &task.id)
            .await?;
        // Approval can make the paused response Executing before its task starts.
        // A Stop in that gap must settle the response without discarding its text.
        if let Some(chat_id) = &task.chat_id
            && let Some(message) = self
                .harness
                .chat_service
                .find_executing_message_for_chat(chat_id)
                .await?
        {
            self.harness
                .chat_service
                .cancel_agent_message(message)
                .await?;
        }
        Ok(())
    }

    pub async fn handle_error(&self, task: &Task, error: &AppError) -> Result<(), AppError> {
        let error_msg = format!("Task execution error: {}", error);
        tracing::error!(error = %error, task_id = %task.id, "Task execution failed");
        self.harness
            .task_service
            .mark_failed(&task.id, error_msg)
            .await?;
        deliver_event_to_source(
            &self.harness.chat_service,
            task,
            TaskLifecycleEvent::Completion {
                status: TaskStatus::Failed,
                summary: Some(error.to_string()),
            },
            vec![],
        )
        .await;
        self.resume_parent_if_requested(task).await;
        Ok(())
    }

    /// Terminal-only. Match would spawn concurrent loops.
    pub async fn resume_parent_if_requested(&self, task: &Task) {
        if let TaskKind::CronRun {
            source_cron_id,
            source_chat_id: Some(chat_id),
            ..
        } = &task.kind
        {
            let template = match self.harness.task_service.find_by_id(source_cron_id).await {
                Ok(Some(t)) => t,
                _ => return,
            };
            let process_result = matches!(
                template.kind,
                TaskKind::Cron {
                    process_result: true,
                    ..
                }
            );
            if !process_result {
                return;
            }
            self.check_and_resume_parent(chat_id.as_str(), &task.user_id)
                .await;
            return;
        }

        let Some((source_chat_id, true)) = source_chat_id_and_resume(task) else {
            return;
        };
        self.check_and_resume_parent(source_chat_id, &task.user_id)
            .await;
    }

    async fn check_and_resume_parent(&self, source_chat_id: &str, user_id: &str) {
        // The flag opt-in is enforced by the caller, so user chats and task
        // chats are both eligible — that's the difference from the prior gate.

        let siblings = match self
            .harness
            .task_service
            .find_by_source_chat_id(source_chat_id)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to query sibling tasks");
                return;
            }
        };

        let all_done = siblings.iter().all(|t| {
            matches!(
                t.status,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
            )
        });

        if !all_done {
            tracing::debug!(
                source_chat_id = %source_chat_id,
                remaining = siblings.iter().filter(|t| matches!(t.status, TaskStatus::Pending | TaskStatus::InProgress)).count(),
                "Not all sibling tasks done yet"
            );
            return;
        }

        tracing::info!(
            source_chat_id = %source_chat_id,
            "All child tasks complete, resuming parent"
        );

        let chat = match self.harness.chat_service.find_chat(source_chat_id).await {
            Ok(Some(chat)) => chat,
            Ok(None) => {
                tracing::warn!(chat_id = %source_chat_id, "Source chat not found; cannot resume");
                return;
            }
            Err(e) => {
                tracing::error!(error = %e, chat_id = %source_chat_id, "Failed to lookup source chat");
                return;
            }
        };

        if let Some(parent_task_id) = chat.task_id.as_ref() {
            // Box::pin breaks the async recursion cycle (run_task_by_id →
            // execute_task → handle_lifecycle_action → ... → run_task_by_id).
            if let Err(e) = Box::pin(self.run_task_by_id(parent_task_id)).await {
                tracing::error!(error = %e, chat_id = %source_chat_id, "Failed to run parent task for resume");
            }
            return;
        }

        let existing = match self
            .harness
            .chat_service
            .find_executing_message_for_chat(source_chat_id)
            .await
        {
            Ok(msg) => msg,
            Err(e) => {
                tracing::error!(error = %e, chat_id = %source_chat_id, "Failed to find executing message");
                return;
            }
        };
        let message_id = if let Some(msg) = existing {
            msg.id
        } else {
            // User chats settle their assistant turn before tasks complete;
            // mint a fresh executing message so the loop has a write target.
            match self
                .harness
                .chat_service
                .create_executing_agent_message(source_chat_id, &chat.agent_id)
                .await
            {
                Ok(msg) => msg.id,
                Err(e) => {
                    tracing::error!(error = %e, chat_id = %source_chat_id, "Failed to create executing message for resume");
                    return;
                }
            }
        };
        if let Err(e) = self
            .harness
            .resume(user_id, source_chat_id, &message_id)
            .await
        {
            tracing::error!(error = %e, chat_id = %source_chat_id, "Failed to resume user chat");
        }
    }
}

enum LifecycleAction {
    Complete {
        status: TaskStatus,
        summary: Option<String>,
        attachments: Vec<Attachment>,
    },
    Defer {
        delay_minutes: u32,
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn signal_task(quarantined: bool, mode: SignalMode) -> Task {
        Task {
            id: "t".into(),
            user_id: "u".into(),
            agent_id: "a".into(),
            space_id: None,
            chat_id: Some("task-chat".into()),
            title: "x".into(),
            description: "y".into(),
            status: TaskStatus::Pending,
            kind: TaskKind::Signal {
                source_chat_id: "src".into(),
                resume_parent: true,
                mode,
                expected_categories: vec!["t".into()],
                expected_channels: vec![],
                expected_contacts: vec![],
                expires_at: None,
                max_evaluations: 50,
                evaluation_count: 0,
            },
            run_at: None,
            result_summary: None,
            error_message: None,
            quarantined,
            result_schema: None,
            result_description: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn direct_task(quarantined: bool) -> Task {
        Task {
            id: "t".into(),
            user_id: "u".into(),
            agent_id: "a".into(),
            space_id: None,
            chat_id: None,
            title: "x".into(),
            description: "y".into(),
            status: TaskStatus::Pending,
            kind: TaskKind::Direct {
                source_chat_id: None,
            },
            run_at: None,
            result_summary: None,
            error_message: None,
            quarantined,
            result_schema: None,
            result_description: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn quarantine_filter_returns_none_when_not_quarantined() {
        assert!(quarantine_filter(&direct_task(false)).is_none());
        assert!(quarantine_filter(&signal_task(false, SignalMode::Once)).is_none());
        assert!(quarantine_filter(&signal_task(false, SignalMode::Continuous)).is_none());
    }

    #[test]
    fn quarantine_filter_default_for_once_signal_and_other_kinds() {
        use crate::tool::registry::ToolFilter;
        assert_eq!(
            quarantine_filter(&direct_task(true)),
            Some(ToolFilter::AllowList(QUARANTINED_TASK_TOOLS))
        );
        assert_eq!(
            quarantine_filter(&signal_task(true, SignalMode::Once)),
            Some(ToolFilter::AllowList(QUARANTINED_TASK_TOOLS))
        );
    }

    #[test]
    fn quarantine_filter_continuous_signal_swaps_in_report_signal() {
        use crate::tool::registry::ToolFilter;
        let filter = quarantine_filter(&signal_task(true, SignalMode::Continuous))
            .expect("continuous quarantined task gets a filter");
        let tools = match filter {
            ToolFilter::AllowList(t) => t,
            _ => panic!("expected AllowList"),
        };
        assert_eq!(tools, QUARANTINED_CONTINUOUS_SIGNAL_TOOLS);
        assert!(tools.contains(&"report_signal"));
        assert!(tools.contains(&"complete_task"));
        assert!(tools.contains(&"fail_task"));
        assert!(!tools.contains(&"defer_task"));
    }
}
