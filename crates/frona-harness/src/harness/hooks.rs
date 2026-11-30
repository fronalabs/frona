//! Ordered, awaited notifications of harness activity. Each hook is session-bound.
use crate::{
    conversation::{ActionResolution, CompactedView},
    harness::report::{ActionPosition, FailureKind},
    inference::ModelOutput,
    persistence::{HistoryCheckpoint, HistoryCompletion, HistoryMode, SubmissionCompletion},
    session::SavedTurn,
    tools::ToolOutput,
};
use rig_core::completion::{
    message::{ToolCall, UserContent},
    request::ToolDefinition,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Sequence within the session's event stream, independent of provider transcript order.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct EventId {
    pub session: Uuid,
    pub sequence: u64,
}

/// Each callback receives one payload, including identity for retry and attribution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event<T> {
    pub id: EventId,
    pub turn: Option<String>,
    pub data: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Opened {
    pub initial: Option<Vec<UserContent>>,
    pub instructions: String,
    pub mode: HistoryMode,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserMessage {
    pub position: usize,
    pub content: Vec<UserContent>,
}
/// An application-authored assistant reply, optionally acknowledging a host command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostReply {
    pub message_id: String,
    pub position: usize,
    pub text: String,
    pub command: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderResponse {
    pub response: usize,
    pub message: usize,
    pub origin: Option<String>,
    pub offered_tools: Vec<ToolDefinition>,
    pub output: ModelOutput,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallIdentity {
    pub message_position: usize,
    pub id: String,
    pub position: ActionPosition,
    pub proposal: ToolCall,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolStarted {
    pub call: CallIdentity,
    pub ordinal: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolObservation {
    pub call: CallIdentity,
    pub resolution: ActionResolution,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmissionAccepted {
    pub call: CallIdentity,
    #[serde(with = "crate::persistence::record::tool_output")]
    pub acknowledgement: ToolOutput,
    pub kind: SubmissionCompletion,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionEvent {
    pub view: CompactedView,
    pub summarizer: String,
    pub output: ModelOutput,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stopped {
    pub category: FailureKind,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputEvent {
    Accepted(Box<SavedTurn>),
    Delivered { message_id: String, position: usize },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TurnEvent {
    CommandHandled {
        command: String,
    },
    Started {
        assistant_message_id: String,
        context: crate::session::PreparedContext,
    },
    Suspended {
        request_id: String,
    },
    Resumed,
    Handoff {
        successors: Vec<String>,
    },
    Completed {
        answer: String,
    },
    Cancelled,
    Failed {
        reason: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HitlEvent {
    pub request_id: String,
    pub origin_call_id: String,
    pub observing_call_id: String,
    pub change: HitlChange,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HitlChange {
    Requested {
        #[serde(default)]
        prompt: String,
        origin: ActionPosition,
        observation: ActionPosition,
        request: serde_json::Value,
    },
    Resolved {
        response: serde_json::Value,
    },
    Denied {
        reason: String,
    },
    Observed {
        observation: ActionPosition,
    },
    Revoked,
    Consumed,
    Finished {
        result: crate::conversation::ActionResolution,
    },
}

pub type HookError = Box<dyn std::error::Error + Send + Sync>;
pub type HookResult = Result<(), HookError>;

// The journal variants and their corresponding optional callbacks are one
// exhaustive list. Adding an event gives storage and selective hooks the same payload.
macro_rules! events {
    ($($kind:ident($ty:ty) => $method:ident),+ $(,)?) => {
        #[derive(Clone,Debug,Serialize,Deserialize)]
        pub enum HarnessEvent { $( $kind(Event<$ty>), )+ }
        #[async_trait::async_trait]
        pub trait HarnessHook: Send+Sync {
            fn name(&self)->&str { std::any::type_name::<Self>() }
            $(async fn $method(&mut self,_event:&Event<$ty>)->HookResult { Ok(()) })+
        }
        impl HarnessEvent {
            pub fn id(&self)->EventId {match self {$(Self::$kind(e)=>e.id,)+}}
            pub fn turn(&self)->Option<&str> {match self {$(Self::$kind(e)=>e.turn.as_deref(),)+}}
            pub fn kind(&self)->&'static str {match self {$(Self::$kind(_)=>stringify!($kind),)+}}
            pub async fn notify(&self,hook:&mut dyn HarnessHook)->HookResult {
                match self {$(Self::$kind(e)=>hook.$method(e).await,)+}
            }
        }
    };
}
events! {
    Open(Opened)=>on_open,
    Input(InputEvent)=>on_input,
    Turn(TurnEvent)=>on_turn,
    Message(UserMessage)=>on_message,
    HostReply(HostReply)=>on_host_reply,
    Response(ProviderResponse)=>on_model_response,
    ToolCall(ToolStarted)=>on_tool_call,
    ToolResult(ToolObservation)=>on_tool_result,
    Hitl(HitlEvent)=>on_hitl,
    Submission(SubmissionAccepted)=>on_submission,
    Compaction(CompactionEvent)=>on_compaction,
    Checkpoint(HistoryCheckpoint)=>on_checkpoint,
    Finish(HistoryCompletion)=>on_finish,
    Stop(Stopped)=>on_stop,
}

#[derive(Debug, thiserror::Error)]
#[error("hook {index} ({name}) failed on {kind} at {id:?} for turn {turn:?}: {source}")]
pub struct HookFailure {
    pub index: usize,
    pub name: String,
    pub kind: &'static str,
    pub id: EventId,
    pub turn: Option<String>,
    #[source]
    pub source: HookError,
}

/// A single ordered dispatch lane shared by session admission and protocol events.
#[derive(Clone, Default)]
pub(crate) struct Hooks {
    lane: std::sync::Arc<tokio::sync::Mutex<HookList>>,
    snapshot: Option<crate::session::history::SessionSnapshot>,
    published: Option<tokio::sync::watch::Sender<u64>>,
}

#[derive(Default)]
struct HookList {
    recent: std::collections::VecDeque<HarnessEvent>,
    failure: Option<String>,
    sequence: u64,
    hooks: Vec<Box<dyn HarnessHook>>,
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Hooks")
    }
}

tokio::task_local! { static ACTIVE_HOOK: Vec<Uuid>; }

pub(crate) fn inside_session_hook(id: Uuid) -> bool {
    ACTIVE_HOOK
        .try_with(|active| active.contains(&id))
        .unwrap_or(false)
}

impl Hooks {
    pub(crate) fn new(hooks: Vec<Box<dyn HarnessHook>>, sequence: u64) -> Self {
        Self {
            lane: std::sync::Arc::new(tokio::sync::Mutex::new(HookList {
                sequence,
                recent: Default::default(),
                hooks,
                failure: None,
            })),
            snapshot: None,
            published: None,
        }
    }
    pub(crate) fn for_session(
        hooks: Vec<Box<dyn HarnessHook>>,
        history: crate::session::history::SessionSnapshot,
    ) -> Self {
        let sequence = history.read(|history| history.next_event_sequence);
        let mut dispatcher = Self::new(hooks, sequence);
        dispatcher.published = Some(tokio::sync::watch::channel(sequence).0);
        dispatcher.snapshot = Some(history);
        dispatcher
    }
    pub(crate) fn call_id(&self, position: ActionPosition) -> String {
        self.snapshot
            .as_ref()
            .map(|s| s.call_id(position))
            .unwrap_or_else(|| {
                format!(
                    "{}-{}-{}",
                    position.conversation, position.response, position.action
                )
            })
    }
    pub(crate) async fn failed(&self) -> bool {
        self.lane.lock().await.failure.is_some()
    }

    pub(crate) fn subscribe(
        &self,
        session_id: Uuid,
        cursor: u64,
        closed: tokio_util::sync::CancellationToken,
    ) -> SessionEvents {
        SessionEvents {
            hooks: self.clone(),
            session_id,
            next: cursor,
            closed,
            changed: self
                .published
                .as_ref()
                .expect("session event feed")
                .subscribe(),
        }
    }
    pub(crate) async fn emit(
        &self,
        session: Uuid,
        event: impl FnOnce(EventId) -> HarnessEvent,
    ) -> Result<(), HookFailure> {
        let mut list = self.lane.lock().await;
        let id = EventId {
            session,
            sequence: list.sequence,
        };
        let event = event(id);
        if let Some(cause) = &list.failure {
            return Err(HookFailure {
                index: 0,
                name: "session".into(),
                kind: event.kind(),
                id,
                turn: event.turn().map(str::to_owned),
                source: cause.clone().into(),
            });
        }
        list.failure = Some(format!(
            "interrupted dispatch of {} at sequence {}",
            event.kind(),
            id.sequence
        ));
        for (index, hook) in list.hooks.iter_mut().enumerate() {
            let mut path = ACTIVE_HOOK.try_with(Clone::clone).unwrap_or_default();
            path.push(session);
            if let Err(source) = ACTIVE_HOOK.scope(path, event.notify(hook.as_mut())).await {
                return Err(HookFailure {
                    index,
                    name: hook.name().to_string(),
                    kind: event.kind(),
                    id,
                    turn: event.turn().map(str::to_owned),
                    source,
                });
            }
        }
        if let Some(state) = &self.snapshot {
            state.apply(&event).map_err(|e| HookFailure {
                index: usize::MAX,
                name: "session history".into(),
                kind: event.kind(),
                id,
                turn: event.turn().map(str::to_owned),
                source: e.into(),
            })?;
        }
        list.failure = None;
        list.sequence += 1;
        if let Some(published) = &self.published {
            if list.recent.len() == 256 {
                list.recent.pop_front();
            }
            list.recent.push_back(event);
            published.send_replace(list.sequence);
        }
        Ok(())
    }
}

/// Ordered committed changes after a snapshot. Read a fresh snapshot when a
/// retained cursor has expired. Slow readers never delay storage or execution.
pub struct SessionEvents {
    session_id: Uuid,
    closed: tokio_util::sync::CancellationToken,
    hooks: Hooks,
    next: u64,
    changed: tokio::sync::watch::Receiver<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum CursorError {
    #[error("session disposed")]
    Closed,
    #[error("a session hook cannot wait for its own event feed")]
    ReentrantHook,
    #[error("session cursor {0} expired; reload the transcript")]
    Expired(u64),
    #[error("session cursor {0} is ahead of the transcript")]
    Future(u64),
}

impl SessionEvents {
    pub async fn next(&mut self) -> Result<HarnessEvent, CursorError> {
        if inside_session_hook(self.session_id) {
            return Err(CursorError::ReentrantHook);
        }
        loop {
            {
                let lane = self.hooks.lane.lock().await;
                let behind = lane
                    .sequence
                    .checked_sub(self.next)
                    .ok_or(CursorError::Future(self.next))?;
                if behind > lane.recent.len() as u64 {
                    return Err(CursorError::Expired(self.next));
                }
                if behind > 0 {
                    let event = lane.recent[lane.recent.len() - behind as usize].clone();
                    self.next += 1;
                    return Ok(event);
                }
            }
            tokio::select! {
                _ = self.closed.cancelled() => return Err(CursorError::Closed),
                value = self.changed.changed() => { value.map_err(|_| CursorError::Closed)?; }
            }
        }
    }
}

impl HarnessEvent {
    pub(crate) fn protocol(
        record: &crate::persistence::HistoryRecord,
        responses: &[crate::conversation::ResponseRecord],
        turn: Option<&str>,
        id: EventId,
        hooks: &Hooks,
    ) -> Self {
        use crate::persistence::HistoryEvent as H;
        let call = |position: ActionPosition| CallIdentity {
            id: hooks.call_id(position),
            position,
            message_position: responses[position.response].message_position(),
            proposal: responses[position.response].actions()[position.action]
                .call()
                .clone(),
        };
        macro_rules! event {
            ($variant:ident,$data:expr) => {
                Self::$variant(Event {
                    id,
                    turn: turn.map(str::to_owned),
                    data: $data,
                })
            };
        }
        match &record.event {
            H::Opened {
                initial,
                instructions,
                mode,
            } => event!(
                Open,
                Opened {
                    initial: initial.clone(),
                    instructions: instructions.clone(),
                    mode: mode.clone()
                }
            ),
            H::HostReply(reply) => event!(HostReply, reply.clone()),
            H::User { message, content } => event!(
                Message,
                UserMessage {
                    position: *message,
                    content: content.clone()
                }
            ),
            H::Response {
                response,
                message,
                origin,
                offered_tools,
                output,
            } => event!(
                Response,
                ProviderResponse {
                    response: *response,
                    message: *message,
                    origin: origin.clone(),
                    offered_tools: offered_tools.clone(),
                    output: output.clone()
                }
            ),
            H::ToolStarted { action, ordinal } => event!(
                ToolCall,
                ToolStarted {
                    call: call(*action),
                    ordinal: *ordinal
                }
            ),
            H::ActionResolved { action, resolution } => event!(
                ToolResult,
                ToolObservation {
                    call: call(*action),
                    resolution: resolution.clone()
                }
            ),
            H::SubmissionCompleted {
                action,
                acknowledgement,
                kind,
            } => event!(
                Submission,
                SubmissionAccepted {
                    call: call(*action),
                    acknowledgement: acknowledgement.clone(),
                    kind: *kind
                }
            ),
            H::Compacted {
                view,
                summarizer,
                output,
            } => event!(
                Compaction,
                CompactionEvent {
                    view: view.clone(),
                    summarizer: summarizer.clone(),
                    output: output.clone()
                }
            ),
            H::Checkpoint { checkpoint } => event!(Checkpoint, checkpoint.clone()),
            H::Finished { kind } => event!(Finish, *kind),
            H::Stopped { category, message } => event!(
                Stop,
                Stopped {
                    category: *category,
                    message: message.clone()
                }
            ),
        }
    }
}
