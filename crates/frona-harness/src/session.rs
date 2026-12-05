//! Reusable, session-bound hooks, history and execution resources.
pub(crate) mod history;
pub use history::{
    ArchivedToolCall, ArchivedTranscript, CallBinding, DeliveryMode, PreparedContext,
    SavedExternalRequest, SavedTurn, SessionHistory, SessionHistoryError, TurnState,
};
mod approval;
mod driver;
mod host;
mod tools;
use crate::{
    conversation::Conversation,
    harness::hooks::{HarnessHook, HookFailure, Hooks},
    inference::Model,
    persistence::SessionHistoryReader,
    tools::ToolRegistry,
};
pub use host::{PreparedInput, PreparedTurn, TurnHost, TurnPreparation};
use std::sync::Arc;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    ToolRegistration(#[from] crate::tools::ToolRegistrationError),
    #[error(transparent)]
    History(#[from] SessionHistoryError),
    #[error(transparent)]
    Hook(#[from] HookFailure),
    #[error(transparent)]
    Conversation(#[from] crate::conversation::ConversationError),
    #[error(transparent)]
    Budget(#[from] crate::harness::budget::BudgetRefusal),
    #[error("session execution cancelled")]
    Cancelled,
    #[error("session execution interrupted: {0}")]
    Interrupted(String),
    #[error("a session hook cannot wait for or modify its own session")]
    ReentrantHook,
    #[error("turn conflict: {0}")]
    Conflict(String),
    #[error("external input denied: {0}")]
    Denied(String),
    #[error("turn not found: {0}")]
    UnknownTurn(String),
}
pub struct SessionBuilder {
    shutdown: CancellationToken,
    tool_concurrency: std::num::NonZeroUsize,
    model: Model<'static>,
    host: Option<Arc<dyn TurnHost>>,
    hooks: Vec<Box<dyn HarnessHook>>,
    tools: ToolRegistry<'static>,
    registration_error: Option<crate::tools::ToolRegistrationError>,
}
impl SessionBuilder {
    pub(crate) fn new(model: Model<'static>) -> Self {
        Self {
            shutdown: CancellationToken::new(),
            tool_concurrency: model.tool_concurrency(),
            model,
            host: None,
            hooks: Vec::new(),
            tools: ToolRegistry::default(),
            registration_error: None,
        }
    }

    /// Finish recording the current step before yielding the active turn for recovery.
    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    pub fn host(mut self, host: impl TurnHost + 'static) -> Self {
        self.host = Some(Arc::new(host));
        self
    }
    pub fn hook(mut self, hook: impl HarnessHook + 'static) -> Self {
        self.hooks.push(Box::new(hook));
        self
    }
    /// Append hooks in registration order.
    pub fn hooks(mut self, hooks: Vec<Box<dyn HarnessHook>>) -> Self {
        self.hooks.extend(hooks);
        self
    }
    pub fn max_concurrent_tool_calls(mut self, limit: std::num::NonZeroUsize) -> Self {
        self.tool_concurrency = limit;
        self
    }
    /// Append a tool. Registration errors surface when the session is started or opened.
    pub fn tool<M>(mut self, tool: impl crate::tools::IntoTool<M, Tool: 'static>) -> Self {
        if self.registration_error.is_none() {
            self.registration_error = self.tools.register(tool).err();
        }
        self
    }
    /// Append a registry, rejecting duplicate tool names.
    pub fn tools(mut self, tools: ToolRegistry<'static>) -> Self {
        if self.registration_error.is_none() {
            self.registration_error = self.tools.extend(tools).err();
        }
        self
    }
    pub async fn start(self) -> Result<Session, SessionError> {
        let session = self.build(SessionHistory::empty(Uuid::now_v7())).await?;
        session
            .inner
            .state
            .lock()
            .await
            .conversation
            .as_mut()
            .expect("fresh session")
            .ensure_history()
            .await?;
        Ok(session)
    }
    /// Load history without attaching the reader as a hook. Call [`Session::resume`] to run pending work.
    pub async fn open_from(
        self,
        mut reader: impl SessionHistoryReader,
    ) -> Result<Session, SessionError> {
        self.build(reader.load().await?).await
    }
    /// Load history and attach the adapter for subsequent writes. Call [`Session::resume`] to run pending work.
    pub async fn open<S: SessionHistoryReader + HarnessHook + 'static>(
        mut self,
        mut adapter: S,
    ) -> Result<Session, SessionError> {
        let history = adapter.load().await?;
        self.hooks.insert(0, Box::new(adapter));
        self.build(history).await
    }
    async fn build(self, history: SessionHistory) -> Result<Session, SessionError> {
        if let Some(error) = self.registration_error {
            return Err(error.into());
        }
        let id = history.conversation_id;
        let mut conversation = history
            .restore()
            .await?
            .map(|r| r.conversation)
            .unwrap_or_else(|| Conversation::empty_with_id(id));
        let recover = history.turns.iter().any(|t| {
            matches!(
                t.state,
                crate::session::TurnState::Active
                    | crate::session::TurnState::Queued
                    | crate::session::TurnState::Suspended { .. }
            )
        }) || conversation.pending_count() > 0
            || history
                .external_requests
                .iter()
                .any(|r| r.decision.is_some() && r.result.is_none() && !r.revoked);
        let history = history::SessionSnapshot::new(history);
        let hooks = Hooks::for_session(self.hooks, history.clone());
        conversation.bind_hooks(hooks.clone(), None);
        let limit = self.tool_concurrency;
        let progress = crate::harness::progress::ProgressOwner::default();
        let conversation = conversation.with_progress(progress.publisher());
        Ok(Session {
            inner: Arc::new(SessionInner {
                id,
                progress,
                shutdown: self.shutdown,
                closed: CancellationToken::new(),
                host: self.host,
                model: self.model,
                tools: Arc::new(Mutex::new(self.tools)),
                executions: crate::tools::ToolExecutions::new(limit),
                history,
                hooks,
                state: Mutex::new(DriverState {
                    conversation: Some(conversation),
                    active: None,
                    failure: None,
                    recover,
                }),
                changed: watch::channel(0).0,
            }),
        })
    }
}

#[derive(Clone)]
pub struct Session {
    inner: Arc<SessionInner>,
}
struct SessionInner {
    shutdown: CancellationToken,
    closed: CancellationToken,
    progress: crate::harness::progress::ProgressOwner,
    host: Option<Arc<dyn TurnHost>>,
    id: Uuid,
    model: Model<'static>,
    tools: Arc<Mutex<ToolRegistry<'static>>>,
    executions: crate::tools::ToolExecutions,
    history: history::SessionSnapshot,
    hooks: Hooks,
    state: Mutex<DriverState>,
    changed: watch::Sender<u64>,
}
struct DriverState {
    conversation: Option<Conversation>,
    active: Option<Controls>,
    failure: Option<String>,
    recover: bool,
}
#[derive(Clone)]
struct Controls {
    waits: Arc<std::sync::Mutex<Vec<(String, crate::harness::report::ActionPosition)>>>,
    turn: String,
    publication: Arc<Mutex<()>>,
    steer: CancellationToken,
    stop: CancellationToken,
}

impl Session {
    fn check_hook(&self) -> Result<(), SessionError> {
        if self.inner.closed.is_cancelled() {
            return Err(SessionError::Interrupted("session disposed".into()));
        }
        if crate::harness::hooks::inside_session_hook(self.id()) {
            Err(SessionError::ReentrantHook)
        } else {
            Ok(())
        }
    }
    /// Atomically retire an idle driver, preserving exposed handles and pending inputs.
    pub async fn dispose_if_idle(&self) -> bool {
        if crate::harness::hooks::inside_session_hook(self.id()) {
            return false;
        }
        let state = self.inner.state.lock().await;
        if state.active.is_some()
            || (state.failure.is_none()
                && !self.inner.hooks.failed().await
                && (self.inner.executions.has_handles()
                    || self.inner.history.read(|h| {
                        h.turns.iter().any(|t| !t.state.terminal())
                            || h.external_requests
                                .iter()
                                .any(|r| r.consumed && r.result.is_none() && !r.revoked)
                    })))
        {
            return false;
        }
        self.inner.closed.cancel();
        drop(state);
        self.dispose().await.is_ok()
    }
    /// Wait for a step already in flight to finish recording before disposing.
    /// The shutdown token prevents a new step during the grace period.
    pub async fn shutdown(&self, grace: std::time::Duration) -> Result<(), SessionError> {
        if crate::harness::hooks::inside_session_hook(self.id()) {
            return Err(SessionError::ReentrantHook);
        }
        self.inner.shutdown.cancel();
        let mut changed = self.inner.changed.subscribe();
        let _ = tokio::time::timeout(grace, async {
            while self.inner.state.lock().await.active.is_some() {
                if changed.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        self.dispose().await
    }

    /// Release process-local work when the host relinquishes this session.
    /// Durable history retains unfinished effects for explicit recovery.
    pub async fn dispose(&self) -> Result<(), SessionError> {
        if crate::harness::hooks::inside_session_hook(self.id()) {
            return Err(SessionError::ReentrantHook);
        }
        let mut watch = self.inner.changed.subscribe();
        self.inner.closed.cancel();
        loop {
            let mut state = self.inner.state.lock().await;
            state.failure = Some("session disposed".into());
            if let Some(active) = &state.active {
                active.stop.cancel();
            } else {
                self.inner.executions.discard();
                self.inner.progress.close();
                self.notify();
                return Ok(());
            }
            drop(state);
            watch
                .changed()
                .await
                .map_err(|_| SessionError::Interrupted("session disposed".into()))?;
        }
    }
    pub fn id(&self) -> Uuid {
        self.inner.id
    }
    pub fn subscribe_progress(&self) -> crate::harness::progress::ProgressReceiver {
        self.subscribe_progress_with_capacity(
            crate::harness::progress::ProgressOwner::DEFAULT_CAPACITY,
        )
    }
    pub fn subscribe_progress_with_capacity(
        &self,
        capacity: std::num::NonZeroUsize,
    ) -> crate::harness::progress::ProgressReceiver {
        self.inner.progress.subscribe(capacity)
    }

    /// Low-level feed of committed session events, starting at the supplied sequence.
    /// Use [`Turn::wait`] for replies and requests for human input.
    pub fn events(&self, next_event_sequence: u64) -> crate::harness::hooks::SessionEvents {
        self.inner
            .hooks
            .subscribe(self.id(), next_event_sequence, self.inner.closed.clone())
    }
    pub async fn history(&self) -> SessionHistory {
        self.inner.history.read(Clone::clone)
    }
}

use crate::{
    conversation::ActionResolution,
    harness::{
        budget::{Budget, DefaultBudget},
        execution::ExecutionControl,
        hooks::{Event, HarnessEvent, InputEvent, TurnEvent},
    },
    tools::{ManagedToolCall, ManagedToolControl, ToolBatchWait, ToolOutput},
};
use rig_core::completion::message::UserContent;

#[derive(Debug, Clone)]
pub struct Input {
    pub request_id: String,
    pub parts: Vec<UserContent>,
    /// Host-owned input metadata passed to storage and turn preparation.
    pub metadata: Option<serde_json::Value>,
    pub expected_turn: Option<String>,
}
impl Input {
    pub fn new(parts: Vec<UserContent>) -> Self {
        Self {
            request_id: Uuid::now_v7().to_string(),
            parts,
            metadata: None,
            expected_turn: None,
        }
    }
    pub fn request_id(mut self, id: impl Into<String>) -> Self {
        self.request_id = id.into();
        self
    }
}
impl From<&str> for Input {
    fn from(s: &str) -> Self {
        Self::new(vec![UserContent::text(s)])
    }
}
impl From<String> for Input {
    fn from(s: String) -> Self {
        Self::new(vec![UserContent::text(s)])
    }
}

/// A human-input request the host can answer with [`Session::resolve`] or [`Session::deny`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingInput {
    pub id: String,
    pub prompt: String,
    /// The application-defined JSON supplied by the tool.
    pub request: serde_json::Value,
}

/// What the host can act on after waiting for a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnResult {
    NeedsInput { requests: Vec<PendingInput> },
    Redirected { to: String },
    Completed { answer: String },
    CommandHandled { command: String },
    Cancelled,
    Failed { reason: String },
}

#[derive(Clone)]
pub struct Turn {
    session: Session,
    id: String,
}
impl Turn {
    /// Request cancellation of this turn.
    pub async fn cancel(&self) -> Result<(), SessionError> {
        self.session.cancel_turn(&self.id).await
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub async fn status(&self) -> Result<TurnState, SessionError> {
        self.session
            .inner
            .history
            .read(|history| {
                history
                    .turns
                    .iter()
                    .find(|t| t.id == self.id)
                    .map(|t| t.state.clone())
            })
            .ok_or_else(|| SessionError::UnknownTurn(self.id.clone()))
    }
    /// Wait for outstanding human input or a terminal result. Each call reads
    /// committed history, including decisions delivered by another caller.
    pub async fn wait(&self) -> Result<TurnResult, SessionError> {
        self.wait_for(|state, history| {
            Some(match state {
                TurnState::Queued | TurnState::Active => return None,
                TurnState::Suspended { .. } => {
                    let requests: Vec<_> = history
                        .external_requests
                        .iter()
                        .filter(|r| r.turn_id == self.id && r.decision.is_none() && !r.revoked)
                        .map(|r| PendingInput {
                            id: r.id.clone(),
                            prompt: r.prompt.clone(),
                            request: r.request.clone(),
                        })
                        .collect();
                    if requests.is_empty() {
                        return None;
                    }
                    TurnResult::NeedsInput { requests }
                }
                TurnState::Redirected { to } => TurnResult::Redirected { to: to.clone() },
                TurnState::Completed { answer } => TurnResult::Completed {
                    answer: answer.clone(),
                },
                TurnState::CommandHandled { command } => TurnResult::CommandHandled {
                    command: command.clone(),
                },
                TurnState::Cancelled => TurnResult::Cancelled,
                TurnState::Failed { reason } => TurnResult::Failed {
                    reason: reason.clone(),
                },
            })
        })
        .await
    }

    /// Wait through any requests for human input until the turn reaches a terminal state.
    pub async fn wait_until_finished(&self) -> Result<TurnState, SessionError> {
        self.wait_for(|state, _| state.terminal().then(|| state.clone()))
            .await
    }

    async fn wait_for<T>(
        &self,
        ready: impl Fn(&TurnState, &SessionHistory) -> Option<T>,
    ) -> Result<T, SessionError> {
        let mut changed = self.session.inner.changed.subscribe();
        loop {
            if crate::harness::hooks::inside_session_hook(self.session.id()) {
                return Err(SessionError::ReentrantHook);
            }
            // An external request and the corresponding turn pause publish under
            // this lock. Return only after both storage and host hooks finish.
            let driver = self.session.inner.state.lock().await;
            let result = self.session.inner.history.read(|history| {
                let turn = history
                    .turns
                    .iter()
                    .find(|t| t.id == self.id)
                    .ok_or_else(|| SessionError::UnknownTurn(self.id.clone()))?;
                Ok::<_, SessionError>(ready(&turn.state, history))
            })?;
            if let Some(result) = result {
                return Ok(result);
            }
            self.session.check_hook()?;
            if let Some(reason) = &driver.failure {
                return Err(SessionError::Interrupted(reason.clone()));
            }
            drop(driver);
            changed
                .changed()
                .await
                .map_err(|_| SessionError::Interrupted("session closed".into()))?;
        }
    }
}
impl TurnState {
    pub fn terminal(&self) -> bool {
        matches!(
            self,
            Self::Redirected { .. }
                | Self::Completed { .. }
                | Self::CommandHandled { .. }
                | Self::Cancelled
                | Self::Failed { .. }
        )
    }
}

impl Session {
    /// The turn currently driving the model, or the most recent parked turn
    /// when the session is waiting for external input.
    pub async fn current_turn_id(&self) -> Option<String> {
        let driver = self.inner.state.lock().await;
        self.current_turn(&driver)
    }

    fn current_turn(&self, driver: &DriverState) -> Option<String> {
        driver.active.as_ref().map(|a| a.turn.clone()).or_else(|| {
            self.inner.history.read(|h| {
                h.turns
                    .iter()
                    .rev()
                    .find(|t| matches!(t.state, TurnState::Active | TurnState::Suspended { .. }))
                    .map(|t| t.id.clone())
            })
        })
    }

    pub async fn turn(&self, id: impl Into<String>) -> Result<Turn, SessionError> {
        let turn = Turn {
            session: self.clone(),
            id: id.into(),
        };
        turn.status().await?;
        Ok(turn)
    }
    pub async fn send(&self, input: impl Into<Input>) -> Result<Turn, SessionError> {
        self.accept(input.into(), None).await
    }
    /// Send input and wait for human input or a terminal result, as in [`Turn::wait`].
    /// Use [`Session::send`] when you need the handle to cancel or wait again.
    pub async fn send_and_wait(&self, input: impl Into<Input>) -> Result<TurnResult, SessionError> {
        self.send(input).await?.wait().await
    }

    pub async fn steer(&self, input: impl Into<Input>) -> Result<Turn, SessionError> {
        self.send_with_mode(input, DeliveryMode::Steer).await
    }
    pub async fn queue(&self, input: impl Into<Input>) -> Result<Turn, SessionError> {
        self.send_with_mode(input, DeliveryMode::Queue).await
    }
    pub async fn send_with_mode(
        &self,
        input: impl Into<Input>,
        delivery: DeliveryMode,
    ) -> Result<Turn, SessionError> {
        self.accept(input.into(), Some(delivery)).await
    }
    async fn accept(&self, input: Input, mode: Option<DeliveryMode>) -> Result<Turn, SessionError> {
        self.check_hook()?;
        if input.parts.is_empty()
            || input
                .parts
                .iter()
                .any(|p| matches!(p, UserContent::ToolResult(_)))
        {
            return Err(SessionError::Conflict(
                "user input requires authored content".into(),
            ));
        }
        let mut driver = self.inner.state.lock().await;
        self.check_hook()?;
        if let Some(failed) = &driver.failure {
            return Err(SessionError::Interrupted(failed.clone()));
        }
        let prior = self.inner.history.read(|h| {
            h.turns
                .iter()
                .find(|t| t.request_id == input.request_id)
                .cloned()
        });
        if let Some(prior) = prior {
            if prior.input != input.parts
                || prior.metadata != input.metadata
                || prior.expected_turn != input.expected_turn
                || mode.is_some_and(|m| m != prior.delivery)
            {
                return Err(SessionError::Conflict(
                    "request ID reused with different input".into(),
                ));
            }
            return Ok(Turn {
                session: self.clone(),
                id: prior.id,
            });
        }
        let active = self.current_turn(&driver);
        if input
            .expected_turn
            .as_ref()
            .is_some_and(|t| Some(t.as_str()) != active.as_deref())
        {
            return Err(SessionError::Conflict("target turn has changed".into()));
        }
        let delivery = mode.unwrap_or(if active.is_some() {
            DeliveryMode::Steer
        } else {
            DeliveryMode::Queue
        });
        let id = Uuid::now_v7().to_string();
        let turn = SavedTurn {
            id: id.clone(),
            request_id: input.request_id,
            user_message_id: Uuid::now_v7().to_string(),
            input: input.parts,
            metadata: input.metadata,
            delivery,
            expected_turn: input.expected_turn,
            transcript_position: None,
            assistant_message_id: None,
            context: None,
            state: TurnState::Queued,
        };
        self.inner
            .hooks
            .emit(self.id(), |event_id| {
                HarnessEvent::Input(Event {
                    id: event_id,
                    turn: Some(id.clone()),
                    data: InputEvent::Accepted(Box::new(turn)),
                })
            })
            .await?;
        if let Some(active) = &driver.active {
            if delivery == DeliveryMode::Steer {
                active.steer.cancel()
            }
        } else if !driver.recover
            && (delivery == DeliveryMode::Steer || self.next_queued().is_some())
        {
            self.launch(&mut driver)?;
        }
        self.notify();
        Ok(Turn {
            session: self.clone(),
            id,
        })
    }

    fn next_queued(&self) -> Option<SavedTurn> {
        self.inner.history.read(|history| {
            let last_delivered = history
                .turns
                .iter()
                .filter(|t| t.transcript_position.is_some())
                .max_by_key(|t| t.transcript_position);
            let parked =
                last_delivered.is_some_and(|t| matches!(t.state, TurnState::Suspended { .. }));
            history
                .turns
                .iter()
                .find(|t| match t.state {
                    TurnState::Queued => !parked || t.delivery == DeliveryMode::Steer,
                    TurnState::Suspended { .. } => history
                        .external_requests
                        .iter()
                        .filter(|r| r.turn_id == t.id)
                        .all(|r| r.result.is_some() || r.revoked),
                    _ => false,
                })
                .cloned()
        })
    }
    /// Resume admitted inputs explicitly. A journaled start without an observation
    /// is an unknown external effect. Its tool is never invoked again automatically.
    pub async fn resume(&self) -> Result<(), SessionError> {
        self.check_hook()?;
        let mut driver = self.inner.state.lock().await;
        self.check_hook()?;
        if !driver.recover {
            return Ok(());
        }
        let parked = self.inner.history.read(|h| {
            h.external_requests
                .iter()
                .filter(|r| !r.revoked && r.result.is_none())
                .cloned()
                .collect::<Vec<_>>()
        });
        for request in parked.iter().filter(|r| r.consumed) {
            // The callback crossed its durable dispatch boundary before shutdown.
            let recorded = driver
                .conversation
                .as_ref()
                .and_then(|c| {
                    c.responses()
                        .get(request.observation.response)?
                        .actions()
                        .get(request.observation.action)?
                        .resolution()
                })
                .filter(|result| result.output().metadata.get("running_execution").is_none())
                .cloned();
            let result = recorded.unwrap_or_else(|| {
                ActionResolution::Failed(ToolOutput::text(
                    "Execution was interrupted after dispatch. Its outcome is unknown.",
                ))
            });
            self.hitl(
                &request.turn_id,
                &request.id,
                request.origin,
                request.observation,
                crate::harness::hooks::HitlChange::Finished { result },
            )
            .await?;
        }
        driver.recover = false;
        self.launch(&mut driver)?;
        drop(driver);
        // A decision may already be durable when the process stops before
        // consuming it. Redelivery and explicit recovery share the same claim.
        for request in parked {
            if let Some(decision) = request.decision {
                if request.denied {
                    let reason = decision["denied"].as_str().unwrap_or("denied").to_owned();
                    self.deny(&request.id, reason).await?;
                } else {
                    self.resolve(&request.id, decision).await?;
                }
            }
        }
        Ok(())
    }

    fn launch(&self, driver: &mut DriverState) -> Result<(), SessionError> {
        let pending = driver
            .conversation
            .as_ref()
            .is_some_and(|c| c.pending_count() > 0);
        let next = self.inner.history.read(|h| {
            if pending {
                h.response_owners
                    .last()
                    .and_then(|owner| {
                        h.turns.iter().find(|t| {
                            t.id == *owner
                                && (t.state == TurnState::Active
                                    || matches!(t.state, TurnState::Suspended { .. }))
                        })
                    })
                    .cloned()
            } else {
                h.turns
                    .iter()
                    .find(|t| t.state == TurnState::Active)
                    .cloned()
            }
        });
        if pending && next.is_none() {
            return Err(SessionError::Conflict(
                "unowned interrupted actions require manual recovery".into(),
            ));
        }
        let next = next.or_else(|| self.next_queued());
        let Some(next) = next else { return Ok(()) };
        let mut conversation = driver.conversation.take().ok_or_else(|| {
            SessionError::Interrupted("conversation already owned by worker".into())
        })?;
        let controls = Controls::new(next.id.clone());
        if self.inner.history.read(|h| {
            h.turns.iter().any(|t| {
                t.id != next.id && t.state == TurnState::Queued && t.delivery == DeliveryMode::Steer
            })
        }) {
            controls.steer.cancel();
        }
        driver.active = Some(controls.clone());
        let session = self.clone();
        tokio::spawn(async move {
            use futures::FutureExt;
            let result = tokio::select! {
                biased;
                _ = session.inner.closed.cancelled() => Err(SessionError::Interrupted("session disposed".into())),
                result = std::panic::AssertUnwindSafe(session.drive(&mut conversation,next,controls)).catch_unwind() =>
                    result.unwrap_or_else(|_| Err(SessionError::Interrupted("session worker panicked".into()))),
            };
            let mut state = session.inner.state.lock().await;
            // A clean idle handoff puts the conversation back before releasing its lock.
            if let Err(err) = result {
                state.failure = Some(err.to_string());
                state.active = None;
                state.conversation = Some(conversation);
            }
            session.notify();
        });
        Ok(())
    }

    fn notify(&self) {
        self.inner
            .changed
            .send_modify(|sequence| *sequence = sequence.wrapping_add(1));
    }
    async fn change(&self, turn: &str, change: TurnEvent) -> Result<(), SessionError> {
        self.inner
            .hooks
            .emit(self.id(), |id| {
                HarnessEvent::Turn(Event {
                    id,
                    turn: Some(turn.to_owned()),
                    data: change,
                })
            })
            .await?;
        self.notify();
        Ok(())
    }

    /// Request cancellation of an active or suspended turn by ID.
    pub async fn cancel_turn(&self, id: &str) -> Result<(), SessionError> {
        self.check_hook()?;
        let mut state = self.inner.state.lock().await;
        if let Some(active) = &state.active
            && active.turn == id
        {
            let _publishing = active.publication.lock().await;
            active.stop.cancel();
            return Ok(());
        }
        if self.inner.history.read(|h| {
            h.turns
                .iter()
                .any(|t| t.id == id && matches!(t.state, TurnState::Suspended { .. }))
        }) {
            // A steered-away call already exposed its execution handle. Only
            // cancel the unpublished proposals still owned by this turn.
            if self
                .inner
                .history
                .read(|h| h.response_owners.last().is_some_and(|owner| owner == id))
                && let Some(c) = &mut state.conversation
            {
                c.bind_hooks(self.inner.hooks.clone(), Some(id.to_owned()));
                c.reactivate();
                for action in c.pending_actions()?.actions {
                    self.revoke_requests(&self.inner.history.call_id(c.action_position(&action)?))
                        .await?;
                }
                self.seal_pending(c, "Turn cancelled").await?;
            }
            self.change(id, TurnEvent::Cancelled).await?;
            if state.active.is_none() && !state.recover {
                self.launch(&mut state)?;
            }
            return Ok(());
        }
        Err(SessionError::Conflict(
            "target turn is no longer active".into(),
        ))
    }
}

impl Controls {
    fn new(turn: String) -> Self {
        Self {
            turn,
            publication: Arc::default(),
            waits: Arc::default(),
            steer: CancellationToken::new(),
            stop: CancellationToken::new(),
        }
    }
}
