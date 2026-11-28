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
use crate::{ActionPosition, Budget, ExecutionControl, ExecutionStop, ReportHandle};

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
    Finished(Arc<ToolResult>),
    Running(String),
}

type Completion = Shared<BoxFuture<'static, Arc<ToolResult>>>;

struct Entry {
    completion: Completion,
    _worker: AbortOnDropHandle<()>,
}

struct AdmissionGate {
    begin: oneshot::Receiver<()>,
    admitted: oneshot::Sender<()>,
    launch: oneshot::Receiver<()>,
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
                entries.remove(id);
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
                let mut execution = ExecutionControl::new(control.budget.as_ref())
                    .with_cancellation(&control.cancellation);
                if let Some(report) = &control.report {
                    execution = execution.with_report(report);
                }
                if let Some(action) = control.action {
                    execution = execution.with_action(action);
                }
                let context = ToolContext::for_execution(provider_call_id, execution);
                let name = tool.definition().name.to_string();
                execution
                    .tool_attempt(&name, || async {
                        if let Some((admitted, launch)) = gate {
                            let _ = admitted.send(());
                            launch
                                .await
                                .map_err(|_| ExecutionStop::Stopped("batch abandoned".into()))?;
                        }
                        let _slot = slots
                            .acquire()
                            .await
                            .expect("private semaphore is never closed");
                        tool.call(arguments, &context).await
                    })
                    .await
            }
            .await;
            let _ = tx.send(Arc::new(result));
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
            completion,
            _worker: AbortOnDropHandle::new(worker),
        }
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
        max_wait: std::time::Duration,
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
        tokio::select! {
            biased;
            finished = futures::future::join_all(completions.iter().cloned()) => {
                return Ok(finished.into_iter().map(ToolWait::Finished).collect());
            }
            _ = steer.cancelled() => {}
            _ = tokio::time::sleep(max_wait) => {}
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
    pub async fn wait(&self, id: &str) -> Result<Arc<ToolResult>, ToolExecutionError> {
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
    pub action: &'a crate::PendingAction,
    pub id: String,
    pub tool: Box<dyn Tool>,
}

impl ToolWait {
    /// Produce ordinary immutable provider feedback for this observation.
    pub fn resolution(&self) -> Result<crate::ActionResolution, ExecutionStop> {
        use crate::ActionResolution::{Failed, Result};
        match self {
            Self::Running(id) => Ok(Result(
                super::ToolOutput::text(
                    serde_json::json!({"status":"running","execution_id":id}).to_string(),
                )
                .with_metadata(serde_json::json!({"running_execution":id})),
            )),
            Self::Finished(outcome) => match outcome.as_ref() {
                Ok(output) => Ok(Result(output.clone())),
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

impl crate::Conversation {
    /// Record intent before execution, then pair each observation with the original
    /// proposal. The host supplies authorized tool instances and opaque execution IDs.
    pub async fn execute_managed_tools(
        &mut self,
        manager: &ToolExecutions,
        calls: Vec<ManagedToolCall<'_>>,
        control: ManagedToolControl,
        max_wait: std::time::Duration,
        steer: &CancellationToken,
    ) -> Result<Vec<crate::ActionResolution>, crate::ToolDispatchError> {
        use crate::ToolDispatchError;
        let mut staged = StagedBatch {
            manager,
            ids: Vec::new(),
        };
        let mut actions = Vec::new();
        let mut positions = std::collections::HashSet::new();
        let mut ids = std::collections::HashSet::new();
        let mut gates = Vec::new();
        {
            let mut entries = manager.entries.lock().expect("tool executions poisoned");
            for call in &calls {
                let proposal = self.tool_proposal(call.action)?;
                self.next_invocation(call.action, false)?;
                let position = self.action_position(call.action)?;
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
                let proposal = self.tool_proposal(call.action)?;
                let mut call_control = control.clone();
                call_control.action = Some(self.action_position(call.action)?);
                let (admit, begin) = oneshot::channel();
                let (admitted, ready) = oneshot::channel();
                let (launch, start) = oneshot::channel();
                let entry = manager.worker(
                    proposal.call.id.to_string(),
                    call.tool,
                    crate::inference::submission::call_arguments(&proposal.call.function),
                    call_control,
                    Some(AdmissionGate {
                        begin,
                        admitted,
                        launch: start,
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
                        let outcome = manager
                            .wait(id)
                            .await
                            .map_err(|e| ToolDispatchError::ToolHook(e.to_string()))?;
                        match ToolWait::Finished(outcome).resolution() {
                            Ok(result) => self.resolve(action, result).await?,
                            Err(stop) => return Err(self.stop_execution(stop).await),
                        };
                    }
                }
                return Err(self.stop_execution(stop).await);
            }
            if control.cancellation.is_cancelled() {
                return Err(self
                    .stop_execution(ExecutionStop::Cancelled("execution cancelled".into()))
                    .await);
            }
            self.start(actions[index]).await?;
            let _ = launch.send(());
        }
        let ids = staged.ids.clone();
        let results = tokio::select! {
            biased;
            _ = control.cancellation.cancelled() => return Err(self.stop_execution(ExecutionStop::Cancelled("execution cancelled".into())).await),
            results = manager.wait_batch(&staged.ids, max_wait, steer) => results.map_err(|e| ToolDispatchError::ToolHook(e.to_string()))?,
        };
        let mut resolutions = Vec::with_capacity(actions.len());
        for ((action, id), result) in actions.into_iter().zip(&ids).zip(results) {
            let resolution = match result.resolution() {
                Ok(resolution) => resolution,
                Err(stop) => return Err(self.stop_execution(stop).await),
            };
            self.resolve(action, resolution.clone()).await?;
            if matches!(result, ToolWait::Running(_)) {
                staged.ids.retain(|pending| pending != id);
            }
            resolutions.push(resolution);
        }
        Ok(resolutions)
    }
}
