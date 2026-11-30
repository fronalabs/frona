//! Individual and bounded batch dispatch shared by execution drivers.

use futures::{StreamExt, stream::FuturesUnordered};
use std::{collections::VecDeque, num::NonZeroUsize};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{
    conversation::{
        ActionResolution, ActionStatus, Conversation, ConversationError, ConversationStatus,
        PendingAction, ResponseActions,
    },
    harness::execution::{ExecutionControl, ExecutionStop},
    tools::{
        RecoveryError, ToolCallHook, ToolContext, ToolDecision, ToolDispatchError, ToolError,
        ToolOutput, ToolRegistry,
    },
};

/// Execute one proposed ordinary tool. Each call receives fresh admission.
/// Unknown/unoffered tools receive paired rejection without invocation.
pub async fn execute_tool(
    conversation: &mut Conversation,
    handle: &PendingAction,
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
) -> Result<ActionResolution, ToolDispatchError> {
    dispatch_tool(conversation, handle, tools, execution, &mut [], false).await
}

/// Execute a response batch with bounded concurrency. Mutable instances are
/// serialized individually; distinct tools overlap. Returned results retain
/// proposal order, while history records each completion as it arrives.
pub async fn execute_tools(
    conversation: &mut Conversation,
    actions: &[PendingAction],
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
    maximum: NonZeroUsize,
) -> Result<Vec<ActionResolution>, ToolDispatchError> {
    execute_tools_with_hooks(conversation, actions, tools, execution, maximum, &mut []).await
}

pub(crate) async fn execute_tools_with_hooks(
    conversation: &mut Conversation,
    actions: &[PendingAction],
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
    maximum: NonZeroUsize,
    hooks: &mut [&mut dyn ToolCallHook],
) -> Result<Vec<ActionResolution>, ToolDispatchError> {
    let tools = tools.locked();
    let calls = actions
        .iter()
        .map(|action| {
            let name = &conversation.action(action)?.call.function.name;
            Ok((action, tools.get(name.as_str())))
        })
        .collect::<Result<Vec<_>, ToolDispatchError>>()?;
    dispatch_batch(conversation, calls, execution, maximum, hooks).await
}

/// Execute call-local tool instances under the same batch scheduler. This is
/// useful for hosts whose tools carry per-invocation persistence state.
/// Each instance's definition must match its proposed tool name.
pub async fn execute_tool_instances(
    conversation: &mut Conversation,
    calls: &mut [(&PendingAction, Box<dyn crate::tools::Tool + '_>)],
    execution: ExecutionControl<'_>,
    maximum: NonZeroUsize,
) -> Result<Vec<ActionResolution>, ToolDispatchError> {
    for (action, tool) in calls.iter() {
        if conversation.action(action)?.call.function.name != tool.definition().name {
            return Err(ToolDispatchError::ToolHook(
                "tool instance does not match proposal".into(),
            ));
        }
    }
    let tools: Vec<_> = calls
        .iter_mut()
        .map(|(action, tool)| (*action, Mutex::new(tool.as_mut())))
        .collect();
    dispatch_batch(
        conversation,
        tools
            .iter()
            .map(|(action, tool)| (*action, Some(tool)))
            .collect(),
        execution,
        maximum,
        &mut [],
    )
    .await
}

async fn dispatch_batch<'tool>(
    conversation: &mut Conversation,
    calls: Vec<(
        &PendingAction,
        Option<&Mutex<&mut (dyn crate::tools::Tool + 'tool)>>,
    )>,
    execution: ExecutionControl<'_>,
    maximum: NonZeroUsize,
    hooks: &mut [&mut dyn ToolCallHook],
) -> Result<Vec<ActionResolution>, ToolDispatchError> {
    let mut results = vec![None; calls.len()];
    let conversation = Mutex::new(conversation);
    let hooks = Mutex::new(hooks);
    let mut pending: VecDeque<_> = calls.into_iter().enumerate().collect();
    let admission = CancellationToken::new();
    let mut running = FuturesUnordered::new();
    let mut failure = None;
    loop {
        while failure.is_none() && running.len() < maximum.get() {
            // Reserve an available instance before enqueueing its future.
            // Calls waiting for that instance do not occupy running slots.
            let next =
                pending
                    .iter()
                    .enumerate()
                    .find_map(|(position, (_, (_, tool)))| match *tool {
                        Some(tool) => tool.try_lock().ok().map(|guard| (position, Some(guard))),
                        None => Some((position, None)),
                    });
            let Some((position, mut tool)) = next else {
                break;
            };
            let (index, (action, _)) = pending.remove(position).unwrap();
            let conversation = &conversation;
            let hooks = &hooks;
            let admission = &admission;
            running.push(async move {
                let result = dispatch_tool_inner(
                    conversation,
                    action,
                    tool.as_mut()
                        .map(|tool| &mut ***tool as &mut (dyn crate::tools::Tool + 'tool)),
                    execution,
                    hooks,
                    admission,
                    false,
                )
                .await;
                (index, result)
            });
        }
        let Some((index, result)) = running.next().await else {
            break;
        };
        match result {
            Ok(result) => results[index] = result,
            Err(error) => {
                // Budget refusal does not revoke already admitted calls.
                // Other terminal failures abandon in-flight work, retaining
                // Started records and settling permits through their guards.
                let drain = matches!(
                    error,
                    ToolDispatchError::Stop(ExecutionStop::BudgetExhausted(_))
                );
                admission.cancel();
                if failure.is_none() || !drain {
                    failure = Some(error);
                }
                if !drain {
                    break;
                }
            }
        }
    }
    drop(running);
    let conversation = conversation.into_inner();
    finish_dispatch(
        conversation,
        match failure {
            Some(error) => Err(error),
            None => Ok(results.into_iter().map(Option::unwrap).collect()),
        },
    )
    .await
}

/// Explicitly retry interrupted ordinary calls, in proposal order, using
/// freshly supplied tools and shared controls. Tools must be safe to repeat:
/// a prior attempt may already have completed an external effect.
///
/// Resolved/rejected calls never rerun. Unstarted proposals and submissions
/// are returned for caller decisions. This neither invokes a model nor
/// restores inspector state or budget consumption. A supplied report must
/// belong to a new execution scope; old report/progress bindings are detached.
pub async fn recover_tools(
    conversation: &mut Conversation,
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
) -> Result<ResponseActions, ToolDispatchError> {
    recover_tools_with_hooks(conversation, tools, execution, &mut []).await
}

/// Recovery with restored application policy. Reject/Stop preserves an
/// interrupted action and stops recovery; it cannot undo a prior effect and
/// therefore never writes rejection feedback for an interrupted call.
pub async fn recover_tools_with_hook(
    conversation: &mut Conversation,
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
    hook: &mut dyn ToolCallHook,
) -> Result<ResponseActions, ToolDispatchError> {
    recover_tools_with_hooks(conversation, tools, execution, &mut [hook]).await
}

/// Retry interrupted actions with each hook in registration order.
pub async fn recover_tools_with_hooks(
    conversation: &mut Conversation,
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
    hooks: &mut [&mut dyn ToolCallHook],
) -> Result<ResponseActions, ToolDispatchError> {
    // These checks must precede reactivation, observer rebinding, or writes.
    if let Some(failure) = conversation.history_failure() {
        return Err(ExecutionStop::Storage(Box::new(failure.clone())).into());
    }
    conversation.require_storage_ready()?;
    if conversation.pending_write().is_some() {
        return Err(ConversationError::PendingWrite.into());
    }
    if conversation.status() == ConversationStatus::Finished {
        return Err(RecoveryError::AlreadyCompleted.into());
    }
    if execution
        .report_handle()
        .is_some_and(|r| r.snapshot().outcome.is_some())
    {
        return Err(RecoveryError::FinalizedReport.into());
    }
    conversation.activate_recovery(execution.report_handle());
    check_dispatch_cancellation(conversation, execution).await?;
    let pending = conversation.pending_actions()?;
    // Preflight all interrupted dependencies before any retry can have an effect.
    for action in &pending.actions {
        if conversation.action(action)?.status == ActionStatus::Started
            && let Err(error) = require_recovery_tool(conversation, action, tools)
        {
            return Err(conversation.stop_dispatch_error(error).await);
        }
    }
    for action in &pending.actions {
        if conversation.action(action)?.status != ActionStatus::Started {
            continue;
        }
        dispatch_tool(conversation, action, tools, execution, hooks, true).await?;
    }
    conversation.pending_actions().map_err(Into::into)
}

fn require_recovery_tool(
    conversation: &Conversation,
    handle: &PendingAction,
    tools: &mut ToolRegistry<'_>,
) -> Result<(), ToolDispatchError> {
    conversation.next_invocation(handle, true)?;
    let view = conversation.action(handle)?;
    let name = &view.call.function.name;
    if !view
        .offered_tools
        .iter()
        .any(|definition| definition.name == *name)
    {
        return Err(RecoveryError::UnofferedTool {
            name: name.to_string(),
        }
        .into());
    }
    if tools.get_mut(name).is_none() {
        return Err(RecoveryError::MissingTool {
            name: name.to_string(),
        }
        .into());
    }
    Ok(())
}

pub(crate) async fn execute_tool_with_hooks(
    conversation: &mut Conversation,
    handle: &PendingAction,
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
    hooks: &mut [&mut dyn ToolCallHook],
) -> Result<ActionResolution, ToolDispatchError> {
    dispatch_tool(conversation, handle, tools, execution, hooks, false).await
}

async fn dispatch_tool(
    conversation: &mut Conversation,
    handle: &PendingAction,
    tools: &mut ToolRegistry<'_>,
    execution: ExecutionControl<'_>,
    hooks: &mut [&mut dyn ToolCallHook],
    recovery: bool,
) -> Result<ActionResolution, ToolDispatchError> {
    let conversation = Mutex::new(conversation);
    let hooks = Mutex::new(hooks);
    let tool = tools.get_mut(
        &conversation
            .lock()
            .await
            .action(handle)?
            .call
            .function
            .name
            .clone(),
    );
    let result = dispatch_tool_inner(
        &conversation,
        handle,
        tool,
        execution,
        &hooks,
        &CancellationToken::new(),
        recovery,
    )
    .await
    .map(|result| result.expect("single-call admission stays open"));
    let conversation = conversation.into_inner();
    finish_dispatch(conversation, result).await
}

async fn finish_dispatch<T>(
    conversation: &mut Conversation,
    result: Result<T, ToolDispatchError>,
) -> Result<T, ToolDispatchError> {
    match result {
        Err(error @ (ToolDispatchError::Stop(_) | ToolDispatchError::ToolHook(_))) => {
            Err(conversation.stop_dispatch_error(error).await)
        }
        result => result,
    }
}

async fn dispatch_tool_inner<'tool>(
    conversation: &Mutex<&mut Conversation>,
    handle: &PendingAction,
    tool: Option<&mut (dyn crate::tools::Tool + 'tool)>,
    execution: ExecutionControl<'_>,
    hooks: &Mutex<&mut [&mut dyn ToolCallHook]>,
    admission: &CancellationToken,
    recovery: bool,
) -> Result<Option<ActionResolution>, ToolDispatchError> {
    if admission.is_cancelled() {
        return Ok(None);
    }
    let mut state = conversation.lock().await;
    state.require_storage_ready()?;
    if recovery {
        state.next_invocation(handle, true)?;
    } else {
        state.require_tool_proposal(handle)?;
    }
    execution.check_cancellation().map_err(|error| {
        ToolDispatchError::Stop(
            error
                .into_execution_stop()
                .expect("cancellation is terminal"),
        )
    })?;
    let view = state.action(handle)?;
    let call = view.call.clone();
    let name = call.function.name.clone();
    if !view
        .offered_tools
        .iter()
        .any(|definition| definition.name == name)
    {
        return state
            .reject_tool(
                handle,
                ToolOutput::text(format!("Tool '{name}' was not offered for this request.")),
            )
            .await
            .map(Some);
    }
    let Some(tool) = tool else {
        return state
            .reject_tool(
                handle,
                ToolOutput::text(format!("Tool '{name}' is not registered.")),
            )
            .await
            .map(Some);
    };
    drop(state);
    {
        for hook in hooks.lock().await.iter_mut() {
            let decision = tokio::select! {
                biased;
                _ = admission.cancelled() => return Ok(None),
                _ = execution.cancelled() => Err(ToolDispatchError::Stop(
                    ExecutionStop::Cancelled("execution cancelled during tool hook".into())
                )),
                result = hook.decide(&call) => result.map_err(|e| ToolDispatchError::ToolHook(e.to_string())),
            };
            // Synchronously ready policy may cancel while returning Reject.
            execution.check_cancellation().map_err(|error| {
                ToolDispatchError::Stop(
                    error
                        .into_execution_stop()
                        .expect("cancellation is terminal"),
                )
            })?;
            match decision {
                Ok(ToolDecision::Execute) => {}
                Ok(ToolDecision::Reject(feedback)) if !recovery => {
                    return conversation
                        .lock()
                        .await
                        .reject_tool(handle, ToolOutput::text(feedback))
                        .await
                        .map(Some);
                }
                Ok(ToolDecision::Reject(reason) | ToolDecision::Stop(reason)) => {
                    return Err(ExecutionStop::Stopped(reason).into());
                }
                Err(error) => return Err(error),
            }
        }
    }
    if admission.is_cancelled() {
        return Ok(None);
    }
    // Admission occurs only after policy. Both initial and recovery attempts
    // use this one dispatch boundary, including nested controls and storage.
    let execution = execution.with_action(conversation.lock().await.action_position(handle)?);
    let context = ToolContext::for_execution(call.id.to_string(), execution);
    let result = execution
        .with_cancellation(&context.cancellation)
        .tool_attempt(&name, || async {
            conversation
                .lock()
                .await
                .start_invocation(handle, recovery)
                .await
                .map_err(|error| match error {
                    ConversationError::Storage(failure) => {
                        ToolError::Stop(ExecutionStop::Storage(Box::new((*failure).clone())))
                    }
                    error => ToolError::failed(error),
                })?;
            execution.check_cancellation()?;
            tool.call(
                crate::inference::submission::call_arguments(&call.function),
                &context,
            )
            .await?
            .into_finished()
        })
        .await;
    let mut state = conversation.lock().await;
    if let Some(failure) = state.history_failure() {
        return Err(ExecutionStop::Storage(Box::new(failure.clone())).into());
    }
    let resolution = match result {
        Ok(output) => ActionResolution::Result(output),
        Err(ToolError::Feedback(output)) => ActionResolution::Failed(output),
        Err(ToolError::Failed(error)) => {
            ActionResolution::Failed(ToolOutput::text(error.to_string()))
        }
        Err(ToolError::Stop(stop)) => return Err(stop.into()),
    };
    state.resolve(handle, resolution.clone()).await?;
    execution.check_cancellation().map_err(|error| {
        ToolDispatchError::Stop(
            error
                .into_execution_stop()
                .expect("cancellation is terminal"),
        )
    })?;
    drop(state);
    for hook in hooks.lock().await.iter_mut() {
        tokio::select! {
            biased;
            _ = execution.cancelled() => return Err(ExecutionStop::Cancelled("execution cancelled during result hook".into()).into()),
            result = hook.after(&call, &resolution) => result?,
        }
        execution.check_cancellation().map_err(|error| {
            ToolDispatchError::Stop(
                error
                    .into_execution_stop()
                    .expect("cancellation is terminal"),
            )
        })?;
    }
    Ok(Some(resolution))
}

async fn check_dispatch_cancellation(
    conversation: &mut Conversation,
    execution: ExecutionControl<'_>,
) -> Result<(), ToolDispatchError> {
    if let Err(error) = execution.check_cancellation() {
        return Err(conversation
            .stop_dispatch_error(
                error
                    .into_execution_stop()
                    .expect("cancellation is terminal")
                    .into(),
            )
            .await);
    }
    Ok(())
}
