//! Process-local ownership of tool invocations that outlive their caller.
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
};

use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use serde_json::Value;
use tokio::sync::{Semaphore, oneshot};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

use super::{Tool, ToolContext, ToolError, ToolResult};
use crate::harness::{
    budget::Budget,
    execution::{ExecutionControl, ExecutionStop},
    report::{ActionPosition, ReportHandle},
};

/// The caller supplies its existing allowance and reporting identity.
#[derive(Clone)]
pub struct ManagedToolControl {
    pub budget: Arc<dyn Budget>,
    pub cancellation: CancellationToken,
    pub report: Option<ReportHandle>,
    pub action: Option<ActionPosition>,
}

/// Model-facing state of an individual execution at a batch wait boundary.
#[derive(Debug, Clone)]
pub enum ToolWait {
    Finished(Arc<ToolResult<crate::tools::ToolOutcome>>),
    Running(String),
}

/// One grace period shared by all observations in a model tool batch.
#[derive(Clone)]
pub struct ToolBatchWait {
    grace: Option<std::time::Duration>,
    first: tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
}

impl ToolBatchWait {
    pub fn new(call_count: usize, grace: std::time::Duration) -> Self {
        Self {
            grace: (call_count > 1).then_some(grace),
            first: tokio::sync::watch::channel(None).0,
        }
    }

    pub fn completed(&self) {
        if self.grace.is_some() {
            self.first.send_if_modified(|first| {
                if first.is_some() {
                    return false;
                }
                *first = Some(tokio::time::Instant::now());
                true
            });
        }
    }

    pub async fn elapsed(&self) {
        let Some(grace) = self.grace else {
            return std::future::pending().await;
        };
        let mut first = self.first.subscribe();
        let instant = first
            .wait_for(Option::is_some)
            .await
            .expect("batch owns sender")
            .expect("first completion");
        tokio::time::sleep(grace.saturating_sub(instant.elapsed())).await;
    }
}

type Completion = Shared<BoxFuture<'static, Arc<ToolResult<crate::tools::ToolOutcome>>>>;

struct Entry {
    cancellation: CancellationToken,
    completion: Completion,
    _worker: Option<AbortOnDropHandle<()>>,
}

struct AdmissionGate {
    begin: oneshot::Receiver<()>,
    admitted: oneshot::Sender<()>,
    launch: oneshot::Receiver<()>,
    batch: ToolBatchWait,
    detach_on_publication: bool,
}

/// Removing a staged entry aborts its worker, including on caller cancellation.
struct StagedBatch<'a> {
    manager: &'a ToolExecutions,
    ids: Vec<String>,
}

impl Drop for StagedBatch<'_> {
    fn drop(&mut self) {
        {
            let mut entries = self
                .manager
                .entries
                .lock()
                .expect("tool executions poisoned");
            for id in &self.ids {
                if let Some(entry) = entries.remove(id) {
                    entry.cancellation.cancel();
                }
            }
        }
    }
}

/// A handle names one invocation for this manager's entire lifetime. The host
/// checks access before lookup. Dropping the manager aborts outstanding workers.
pub struct ToolExecutions {
    entries: Mutex<HashMap<String, Entry>>,
    slots: Arc<Semaphore>,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolExecutionError {
    #[error("execution handle already exists")]
    Duplicate,
    #[error("execution handle unavailable")]
    Unavailable,
}

impl ToolExecutions {
    pub fn new(maximum: NonZeroUsize) -> Self {
        Self {
            entries: Mutex::default(),
            slots: Arc::new(Semaphore::new(maximum.get())),
        }
    }

    /// Accept an owned invocation. The host's handle and provider's call ID
    /// have independent identities. A repeated handle cannot start more work.
    pub fn start(
        &self,
        id: String,
        provider_call_id: String,
        tool: Box<dyn Tool>,
        arguments: Value,
        control: ManagedToolControl,
    ) -> Result<(), ToolExecutionError> {
        let mut entries = self.entries.lock().expect("tool executions poisoned");
        let std::collections::hash_map::Entry::Vacant(entry) = entries.entry(id) else {
            return Err(ToolExecutionError::Duplicate);
        };
        entry.insert(self.worker(provider_call_id, tool, arguments, control, None));
        Ok(())
    }

    fn worker(
        &self,
        provider_call_id: String,
        mut tool: Box<dyn Tool>,
        arguments: Value,
        control: ManagedToolControl,
        gate: Option<AdmissionGate>,
    ) -> Entry {
        let slots = Arc::clone(&self.slots);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let batch = gate.as_ref().map(|gate| gate.batch.clone());
        // Session batches explicitly cancel private workers on scope exit.
        // A published worker survives Stop and remains reachable by its handle.
        let session_managed = gate.as_ref().is_some_and(|g| g.detach_on_publication);
        let cancellation = if session_managed {
            CancellationToken::new()
        } else {
            control.cancellation.child_token()
        };
        let worker_token = cancellation.clone();
        let worker = tokio::spawn(async move {
            let result = async {
                let gate = match gate {
                    Some(gate) => {
                        gate.begin
                            .await
                            .map_err(|_| ExecutionStop::Stopped("batch abandoned".into()))?;
                        Some((gate.admitted, gate.launch))
                    }
                    None => None,
                };
                let mut execution =
                    ExecutionControl::new(control.budget.as_ref()).with_cancellation(&worker_token);
                if let Some(report) = &control.report {
                    execution = execution.with_report(report);
                }
                if let Some(action) = control.action {
                    execution = execution.with_action(action);
                }
                let mut context = ToolContext::for_execution(provider_call_id, execution);
                let name = tool.definition().name.to_string();
                execution
                    .tool_attempt(&name, || async {
                        if let Some((admitted, launch)) = gate {
                            let _ = admitted.send(());
                            launch
                                .await
                                .map_err(|_| ExecutionStop::Stopped("batch abandoned".into()))?;
                        }
                        let _permit = if session_managed {
                            context.slot = Some(slots.clone());
                            None
                        } else {
                            Some(
                                slots
                                    .clone()
                                    .acquire_owned()
                                    .await
                                    .expect("private semaphore is open"),
                            )
                        };
                        tool.call(arguments, &context).await
                    })
                    .await
            }
            .await;
            let _ = tx.send(Arc::new(result));
            if let Some(batch) = batch {
                batch.completed();
            }
        });
        let completion = async move {
            rx.await.unwrap_or_else(|_| {
                Arc::new(Err(ToolError::Stop(ExecutionStop::Stopped(
                    "tool execution worker stopped".into(),
                ))))
            })
        }
        .boxed()
        .shared();
        Entry {
            cancellation,
            completion,
            _worker: Some(AbortOnDropHandle::new(worker)),
        }
    }

    pub(crate) async fn acquire_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.slots
            .acquire()
            .await
            .expect("private semaphore is open")
    }

    pub(crate) fn has_handles(&self) -> bool {
        !self
            .entries
            .lock()
            .expect("tool executions poisoned")
            .is_empty()
    }

    pub(crate) fn discard(&self) {
        for (_, entry) in self
            .entries
            .lock()
            .expect("tool executions poisoned")
            .drain()
        {
            entry.cancellation.cancel();
        }
    }

    /// Signal only this invocation. False means its result was already available.
    pub fn cancel(&self, id: &str) -> Result<bool, ToolExecutionError> {
        let entries = self.entries.lock().expect("tool executions poisoned");
        let entry = entries.get(id).ok_or(ToolExecutionError::Unavailable)?;
        if entry.completion.clone().now_or_never().is_some() {
            return Ok(false);
        }
        entry.cancellation.cancel();
        Ok(true)
    }

    /// Release a completed result once the host knows its handle was never exposed.
    pub fn forget_completed(&self, id: &str) -> bool {
        let mut entries = self.entries.lock().expect("tool executions poisoned");
        if entries
            .get(id)
            .is_some_and(|entry| entry.completion.clone().now_or_never().is_some())
        {
            entries.remove(id);
            return true;
        }
        false
    }

    /// Observe a batch at one delivery boundary. All executions are already
    /// owned by the manager, including workers waiting for a concurrency slot.
    /// Resolve in the order supplied by the model even if completion races a steer.
    pub async fn wait_batch(
        &self,
        ids: &[String],
        batch_grace: std::time::Duration,
        steer: &CancellationToken,
    ) -> Result<Vec<ToolWait>, ToolExecutionError> {
        let batch = ToolBatchWait::new(ids.len(), batch_grace);
        self.observe_batch(ids, &batch, steer).await
    }

    async fn observe_batch(
        &self,
        ids: &[String],
        batch: &ToolBatchWait,
        steer: &CancellationToken,
    ) -> Result<Vec<ToolWait>, ToolExecutionError> {
        let completions = {
            let entries = self.entries.lock().expect("tool executions poisoned");
            ids.iter()
                .map(|id| {
                    entries
                        .get(id)
                        .map(|entry| entry.completion.clone())
                        .ok_or(ToolExecutionError::Unavailable)
                })
                .collect::<Result<Vec<_>, _>>()?
        };
        let all = futures::future::join_all(completions.iter().map(|completion| async {
            let result = completion.clone().await;
            batch.completed();
            ToolWait::Finished(result)
        }));
        tokio::select! {
            biased;
            results = all => return Ok(results),
            _ = steer.cancelled() => {}
            _ = batch.elapsed() => {}
        }
        Ok(ids
            .iter()
            .zip(completions)
            .map(|(id, completion)| match completion.now_or_never() {
                Some(result) => ToolWait::Finished(result),
                None => ToolWait::Running(id.clone()),
            })
            .collect())
    }

    /// Dropping a wait leaves the execution and its concurrency slot intact.
    pub async fn wait(
        &self,
        id: &str,
    ) -> Result<Arc<ToolResult<crate::tools::ToolOutcome>>, ToolExecutionError> {
        let completion = self
            .entries
            .lock()
            .expect("tool executions poisoned")
            .get(id)
            .ok_or(ToolExecutionError::Unavailable)?
            .completion
            .clone();
        Ok(completion.await)
    }
}

/// Bind one owned host invocation to its validated model proposal.
pub struct ManagedToolCall<'a> {
    pub action: &'a crate::conversation::PendingAction,
    pub id: String,
    pub tool: Box<dyn Tool>,
}

impl ToolWait {
    pub(crate) fn pending_input(&self) -> bool {
        matches!(self, Self::Finished(result) if matches!(result.as_ref(), Ok(crate::tools::ToolOutcome::PendingInput { .. })))
    }

    /// Produce ordinary immutable provider feedback for this observation.
    pub fn resolution(&self) -> Result<crate::conversation::ActionResolution, ExecutionStop> {
        use crate::conversation::ActionResolution::{Failed, Result};
        match self {
            Self::Running(id) => Ok(Result(
                super::ToolOutput::text(
                    serde_json::json!({"status":"running","execution_id":id}).to_string(),
                )
                .with_metadata(serde_json::json!({"running_execution":id})),
            )),
            Self::Finished(outcome) => match outcome.as_ref() {
                Ok(crate::tools::ToolOutcome::Finished(output)) => Ok(Result(output.clone())),
                Ok(crate::tools::ToolOutcome::PendingInput { .. }) => Err(ExecutionStop::Stopped(
                    "external input requires a harness session".into(),
                )),
                Err(ToolError::Feedback(output)) => Ok(Failed(output.clone())),
                Err(ToolError::Failed(error)) => {
                    Ok(Failed(super::ToolOutput::text(error.to_string())))
                }
                Err(ToolError::Stop(stop)) => Err(match stop {
                    ExecutionStop::Cancelled(message) => ExecutionStop::Cancelled(message.clone()),
                    ExecutionStop::BudgetExhausted(reason) => {
                        ExecutionStop::BudgetExhausted(reason.clone())
                    }
                    ExecutionStop::Stopped(message) => ExecutionStop::Stopped(message.clone()),
                    ExecutionStop::Storage(error) => {
                        ExecutionStop::Storage(error.to_string().into())
                    }
                }),
            },
        }
    }
}

impl ToolExecutions {
    /// Record intent before execution, then pair each observation with the original
    /// proposal. The host supplies authorized tool instances and opaque execution IDs.
    pub async fn execute_managed_tools(
        &self,
        conversation: &mut crate::conversation::Conversation,
        calls: Vec<ManagedToolCall<'_>>,
        control: ManagedToolControl,
        batch_grace: std::time::Duration,
        steer: &CancellationToken,
    ) -> Result<Vec<crate::conversation::ActionResolution>, crate::tools::ToolDispatchError> {
        let batch = ToolBatchWait::new(calls.len(), batch_grace);
        self.execute_managed_tools_in_batch(conversation, calls, control, &batch, steer)
            .await
    }

    /// Share the first completion with host-provided tool calls in the same response.
    pub async fn execute_managed_tools_in_batch(
        &self,
        conversation: &mut crate::conversation::Conversation,
        calls: Vec<ManagedToolCall<'_>>,
        control: ManagedToolControl,
        batch: &ToolBatchWait,
        steer: &CancellationToken,
    ) -> Result<Vec<crate::conversation::ActionResolution>, crate::tools::ToolDispatchError> {
        self.execute_managed_batch(conversation, calls, control, batch, steer, None)
            .await
    }

    pub(crate) async fn execute_managed_batch(
        &self,
        conversation: &mut crate::conversation::Conversation,
        calls: Vec<ManagedToolCall<'_>>,
        control: ManagedToolControl,
        batch: &ToolBatchWait,
        steer: &CancellationToken,
        publication: Option<&tokio::sync::Mutex<()>>,
    ) -> Result<Vec<crate::conversation::ActionResolution>, crate::tools::ToolDispatchError> {
        use crate::tools::ToolDispatchError;
        let mut staged = StagedBatch {
            manager: self,
            ids: Vec::new(),
        };
        let mut actions = Vec::new();
        let mut positions = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        let mut gates = Vec::new();
        {
            let mut entries = self.entries.lock().expect("tool executions poisoned");
            for call in &calls {
                let proposal = conversation.tool_proposal(call.action)?;
                conversation.next_invocation(call.action, false)?;
                let position = conversation.action_position(call.action)?;
                let name = &proposal.call.function.name;
                if !positions.insert((position.response, position.action))
                    || !ids.insert(&call.id)
                    || entries.contains_key(&call.id)
                {
                    return Err(ToolDispatchError::ToolHook(
                        "duplicate execution or action".into(),
                    ));
                }
                if &call.tool.definition().name != name
                    || !proposal.offered_tools.iter().any(|d| &d.name == name)
                {
                    return Err(ToolDispatchError::ToolHook(format!(
                        "unoffered or mismatched managed tool: {name}"
                    )));
                }
            }
            for call in calls {
                let proposal = conversation.tool_proposal(call.action)?;
                let mut call_control = control.clone();
                call_control.action = Some(conversation.action_position(call.action)?);
                let (admit, begin) = oneshot::channel();
                let (admitted, ready) = oneshot::channel();
                let (launch, start) = oneshot::channel();
                let entry = self.worker(
                    proposal.call.id.to_string(),
                    call.tool,
                    crate::inference::submission::call_arguments(&proposal.call.function),
                    call_control,
                    Some(AdmissionGate {
                        begin,
                        admitted,
                        launch: start,
                        batch: batch.clone(),
                        detach_on_publication: publication.is_some(),
                    }),
                );
                gates.push((admit, ready, launch, entry.completion.clone()));
                actions.push(call.action);
                staged.ids.push(call.id.clone());
                entries.insert(call.id, entry);
            }
        }
        // Admit in proposal order. A refusal prevents subsequent work and leaves
        // earlier calls entitled to complete under their existing budget permits.
        for (index, (admit, ready, launch, completion)) in gates.into_iter().enumerate() {
            let _ = admit.send(());
            if ready.await.is_err() {
                let stop = ToolWait::Finished(completion.await)
                    .resolution()
                    .expect_err("worker stopped before admission");
                if matches!(stop, ExecutionStop::BudgetExhausted(_)) {
                    for (action, id) in actions.iter().zip(&staged.ids).take(index) {
                        let outcome = tokio::select! {
                            result = self.wait(id) => result.map_err(|e| ToolDispatchError::ToolHook(e.to_string()))?,
                            _ = control.cancellation.cancelled() => return Err(conversation.stop_execution(ExecutionStop::Cancelled("execution cancelled".into())).await),
                        };
                        let outcome = ToolWait::Finished(outcome);
                        if publication.is_some() && outcome.pending_input() {
                            continue;
                        }
                        match outcome.resolution() {
                            Ok(result) => conversation.resolve(action, result).await?,
                            Err(stop) => return Err(conversation.stop_execution(stop).await),
                        };
                    }
                }
                return Err(conversation.stop_execution(stop).await);
            }
            if control.cancellation.is_cancelled() {
                return Err(conversation
                    .stop_execution(ExecutionStop::Cancelled("execution cancelled".into()))
                    .await);
            }
            conversation.start(actions[index]).await?;
            let _ = launch.send(());
        }
        let ids = staged.ids.clone();
        let results = tokio::select! {
            biased;
            _ = control.cancellation.cancelled() => return Err(conversation.stop_execution(ExecutionStop::Cancelled("execution cancelled".into())).await),
            results = self.observe_batch(&staged.ids, batch, steer) => results.map_err(|e| ToolDispatchError::ToolHook(e.to_string()))?,
        };
        let _publishing = if let Some(lane) = publication {
            Some(lane.lock().await)
        } else {
            None
        };
        if control.cancellation.is_cancelled() {
            return Err(conversation
                .stop_execution(ExecutionStop::Cancelled("execution cancelled".into()))
                .await);
        }
        let mut resolutions = Vec::with_capacity(actions.len());
        for ((action, id), result) in actions.into_iter().zip(&ids).zip(results) {
            if publication.is_some() && result.pending_input() {
                continue;
            }
            let resolution = match result.resolution() {
                Ok(resolution) => resolution,
                Err(stop) => return Err(conversation.stop_execution(stop).await),
            };
            conversation.resolve(action, resolution.clone()).await?;
            if matches!(result, ToolWait::Running(_)) {
                staged.ids.retain(|pending| pending != id);
            }
            resolutions.push(resolution);
        }
        Ok(resolutions)
    }
}
