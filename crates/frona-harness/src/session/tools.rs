//! Admit proposals, run their workers and pair each model-facing observation.
use super::*;

impl Session {
    pub(super) async fn execute(
        &self,
        c: &mut Conversation,
        actions: &[crate::conversation::PendingAction],
        control: &Controls,
        prepared: &PreparedTurn,
    ) -> Result<(), SessionError> {
        let grace = prepared.model.tool_batch_grace();
        let batch = ToolBatchWait::new(actions.len(), grace);
        let mut managed = Vec::new();
        let mut polls = Vec::new();
        for action in actions {
            let name = c.action(action)?.call.function.name.to_string();
            let offered = prepared
                .context
                .tools
                .iter()
                .any(|d| d.name.as_str() == name);
            let authorized = if let Some(host) = &self.inner.host {
                offered
                    && host
                        .authorize(self.id(), &control.turn, c.action(action)?.call)
                        .await?
            } else {
                offered
            };
            if !authorized {
                c.resolve(
                    action,
                    ActionResolution::Rejected(ToolOutput::text(format!(
                        "Unavailable tool {name}"
                    ))),
                )
                .await?;
                batch.completed();
                continue;
            }
            if matches!(name.as_str(), "wait" | "cancel") {
                let args =
                    crate::inference::submission::call_arguments(&c.action(action)?.call.function);
                let Some(id) = args.get("id").and_then(|v| v.as_str()).map(str::to_owned) else {
                    c.resolve(
                        action,
                        ActionResolution::Rejected(ToolOutput::text(format!(
                            "{name} requires an execution ID"
                        ))),
                    )
                    .await?;
                    batch.completed();
                    continue;
                };
                let permit = prepared
                    .budget
                    .admit(crate::harness::budget::BudgetOperation::Tool { name: &name })?;
                c.start(action).await?;
                polls.push((action, c.action_position(action)?, id, name, permit));
                continue;
            }
            if let Some(tool) = prepared.tools.lock().await.shared_instance(&name) {
                managed.push(ManagedToolCall {
                    action,
                    id: self.inner.history.call_id(c.action_position(action)?),
                    tool: Box::new(AuthorizedTool {
                        inner: tool,
                        host: self.inner.host.clone(),
                        session: self.id(),
                        turn: control.turn.clone(),
                        proposal: c.action(action)?.call.clone(),
                        session_owner: Arc::downgrade(&self.inner),
                        position: c.action_position(action)?,
                    }),
                })
            } else {
                c.resolve(
                    action,
                    ActionResolution::Rejected(ToolOutput::text(format!(
                        "Unavailable tool {name}"
                    ))),
                )
                .await?;
                batch.completed();
            }
        }
        let ordinary = async {
            if !managed.is_empty() {
                self.inner
                    .executions
                    .execute_managed_batch(
                        c,
                        managed,
                        ManagedToolControl {
                            budget: prepared.budget.clone(),
                            cancellation: control.stop.clone(),
                            report: None,
                            action: None,
                        },
                        &batch,
                        &control.steer,
                        Some(&control.publication),
                    )
                    .await
                    .map_err(|e| match e {
                        crate::tools::ToolDispatchError::Stop(
                            crate::harness::execution::ExecutionStop::BudgetExhausted(reason),
                        ) => SessionError::Budget(reason),
                        crate::tools::ToolDispatchError::Stop(
                            crate::harness::execution::ExecutionStop::Cancelled(_),
                        ) => SessionError::Cancelled,
                        other => SessionError::Interrupted(other.to_string()),
                    })?;
            }
            Ok::<_, SessionError>(())
        };
        let observations = futures::future::join_all(polls.into_iter().map(
            |(action, position, id, name, permit)| {
                let batch = &batch;
                async move {
                    let result = self
                        .observe_handle(&name, &id, position, control, batch)
                        .await;
                    permit.complete(crate::harness::budget::BudgetCompletion {
                        outcome: if name == "wait"
                            && control.stop.is_cancelled()
                            && matches!(result, Ok(Some(ActionResolution::Failed(_))))
                        {
                            crate::harness::budget::BudgetOutcome::Cancelled
                        } else if matches!(result, Ok(Some(ActionResolution::Result(_)))) {
                            crate::harness::budget::BudgetOutcome::Succeeded
                        } else {
                            crate::harness::budget::BudgetOutcome::Failed
                        },
                        usage: crate::inference::UsageReport::Unavailable,
                    });
                    batch.completed();
                    (action, result)
                }
            },
        ));
        let results = tokio::try_join!(ordinary, async {
            Ok::<_, SessionError>(observations.await)
        });
        let (_, results) = match results {
            Err(SessionError::Cancelled) if control.stop.is_cancelled() => {
                // Dispatch stopped the conversation with open tool slots. The
                // session driver must still pair those slots and finish the turn.
                c.reactivate();
                return Ok(());
            }
            result => result?,
        };
        for (action, result) in results {
            if let Some(result) = result? {
                c.resolve(action, result).await?;
            }
        }
        Ok(())
    }

    async fn observe_handle(
        &self,
        name: &str,
        id: &str,
        position: crate::harness::report::ActionPosition,
        control: &Controls,
        batch: &ToolBatchWait,
    ) -> Result<Option<ActionResolution>, SessionError> {
        let missing = || {
            ActionResolution::Failed(ToolOutput::text(format!(
                "ProcessNotRunning({id}): process is not running in this process manager"
            )))
        };
        let exposed = self.inner.history.read(|history| {
            history.records.iter().any(|r| {
                let crate::persistence::HistoryEvent::ActionResolved { resolution, .. } = &r.event
                else {
                    return false;
                };
                resolution
                    .output()
                    .metadata
                    .get("running_execution")
                    .and_then(|v| v.as_str())
                    == Some(id)
            })
        });
        if !exposed {
            return Ok(Some(missing()));
        }
        if name == "wait" {
            let _registration = approval::WaitRegistration::new(control, id, position);
            self.observe_approval(control, id, position).await?;
            if let Some(result) = self.approval_observation(id, position) {
                return Ok(result);
            }
            let outcome = tokio::select! {
                biased;
                result=self.inner.executions.wait(id)=>match result {Ok(s)=>crate::tools::ToolWait::Finished(s),Err(_)=>return Ok(Some(missing()))},
                _=control.stop.cancelled()=>return Ok(Some(ActionResolution::Failed(ToolOutput::text("Wait cancelled")))),
                _=control.steer.cancelled()=>crate::tools::ToolWait::Running(id.to_owned()),
                _=batch.elapsed()=>crate::tools::ToolWait::Running(id.to_owned()),
            };
            if outcome.pending_input() {
                self.observe_approval(control, id, position).await?;
                return self
                    .approval_observation(id, position)
                    .ok_or_else(|| SessionError::Conflict("missing external request".into()));
            }
            return Ok(Some(outcome.resolution().unwrap_or_else(|e| {
                ActionResolution::Failed(ToolOutput::text(e.to_string()))
            })));
        }
        let _driver = self.inner.state.lock().await;
        if let Some(request) = self.inner.history.read(|h| {
            h.external_requests
                .iter()
                .find(|r| h.call_id(r.origin) == id)
                .cloned()
        }) {
            let message = if request.consumed || request.revoked {
                "AlreadyFinished"
            } else {
                self.revoke_requests(id).await?;
                "CancellationRequested"
            };
            return Ok(Some(ActionResolution::Result(ToolOutput::text(message))));
        }
        Ok(Some(match self.inner.executions.cancel(id) {
            Ok(true) => {
                self.revoke_requests(id).await?;
                ActionResolution::Result(ToolOutput::text("CancellationRequested"))
            }
            Ok(false) => ActionResolution::Result(ToolOutput::text("AlreadyFinished")),
            Err(_) => missing(),
        }))
    }

    // A wait can own the pending observation when its original turn has ended.
    // Otherwise the original turn retains its approval and the handle stays exposed.
    fn approval_observation(
        &self,
        id: &str,
        position: crate::harness::report::ActionPosition,
    ) -> Option<Option<ActionResolution>> {
        self.inner.history.read(|h| {
            let request = h
                .external_requests
                .iter()
                .find(|r| h.call_id(r.origin) == id)?;
            Some(if request.revoked {
                Some(ActionResolution::Failed(ToolOutput::text(
                    "Request cancelled",
                )))
            } else if let Some(result) = &request.result {
                Some(result.clone())
            } else if request.observation == position {
                None
            } else {
                Some(
                    crate::tools::ToolWait::Running(id.to_owned())
                        .resolution()
                        .expect("running observation"),
                )
            })
        })
    }
}

struct AuthorizedTool {
    inner: crate::tools::SharedInstance,
    host: Option<Arc<dyn TurnHost>>,
    session_owner: std::sync::Weak<SessionInner>,
    position: crate::harness::report::ActionPosition,
    session: Uuid,
    turn: String,
    proposal: rig_core::completion::message::ToolCall,
}

#[async_trait::async_trait]
impl crate::tools::Tool for AuthorizedTool {
    fn definition(&self) -> &rig_core::completion::request::ToolDefinition {
        self.inner.definition()
    }
    async fn call(
        &mut self,
        arguments: serde_json::Value,
        context: &crate::tools::ToolContext<'_>,
    ) -> crate::tools::ToolResult<crate::tools::ToolOutcome> {
        let mut implementation = self.inner.tool.lock().await;
        let _permit = match &context.slot {
            Some(limit) => Some(limit.acquire().await.expect("private semaphore is open")),
            None => None,
        };
        if let Some(host) = &self.host
            && !host
                .authorize(self.session, &self.turn, &self.proposal)
                .await
                .map_err(crate::tools::ToolError::failed)?
        {
            return Err(crate::tools::ToolError::failed(format!(
                "Permission revoked for {}",
                self.proposal.function.name
            )));
        }
        let outcome = implementation.call(arguments, context).await?;
        drop(implementation);
        drop(_permit);
        if let crate::tools::ToolOutcome::PendingInput { prompt, request } = &outcome {
            let session = Session {
                inner: self
                    .session_owner
                    .upgrade()
                    .ok_or_else(|| crate::tools::ToolError::failed("session closed"))?,
            };
            session
                .request_input(&self.turn, self.position, prompt.clone(), request.clone())
                .await
                .map_err(|e| crate::harness::execution::ExecutionStop::Storage(Box::new(e)))?;
        }
        Ok(outcome)
    }
}
