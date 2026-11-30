//! A decision belongs to its original invocation, including after a steer.
use super::*;
use crate::{
    harness::{
        hooks::{HitlChange, HitlEvent},
        report::ActionPosition,
    },
    tools::ToolError,
};
use serde_json::Value;

pub(super) struct WaitRegistration<'a> {
    controls: &'a Controls,
    position: ActionPosition,
}

impl<'a> WaitRegistration<'a> {
    pub fn new(controls: &'a Controls, id: &str, position: ActionPosition) -> Self {
        controls
            .waits
            .lock()
            .expect("wait registration")
            .push((id.to_owned(), position));
        Self { controls, position }
    }
}

impl Drop for WaitRegistration<'_> {
    fn drop(&mut self) {
        self.controls
            .waits
            .lock()
            .expect("wait registration")
            .retain(|(_, pos)| *pos != self.position);
    }
}

impl Session {
    pub(super) async fn hitl(
        &self,
        turn: &str,
        request_id: &str,
        origin: ActionPosition,
        observation: ActionPosition,
        change: HitlChange,
    ) -> Result<(), SessionError> {
        let data = HitlEvent {
            request_id: request_id.to_owned(),
            origin_call_id: self.inner.history.call_id(origin),
            observing_call_id: self.inner.history.call_id(observation),
            change,
        };
        self.inner
            .hooks
            .emit(self.id(), |id| {
                HarnessEvent::Hitl(Event {
                    id,
                    turn: Some(turn.to_owned()),
                    data,
                })
            })
            .await?;
        self.notify();
        Ok(())
    }

    pub(super) async fn request_input(
        &self,
        turn: &str,
        origin: ActionPosition,
        prompt: String,
        details: Value,
    ) -> Result<(), SessionError> {
        let id = Uuid::now_v7().to_string();
        {
            let driver = self.inner.state.lock().await;

            let execution = self.inner.history.call_id(origin);
            let waiter = driver.active.as_ref().and_then(|active| {
                active
                    .waits
                    .lock()
                    .expect("wait registration")
                    .iter()
                    .find(|(id, _)| id == &execution)
                    .map(|(_, p)| (active.turn.as_str(), *p))
            });
            let (turn, observation) = waiter.unwrap_or((turn, origin));
            self.hitl(
                turn,
                &id,
                origin,
                observation,
                HitlChange::Requested {
                    prompt,
                    origin,
                    observation,
                    request: details,
                },
            )
            .await?;
            if driver.active.as_ref().is_some_and(|c| c.turn == turn) {
                self.change(
                    turn,
                    TurnEvent::Suspended {
                        request_id: id.clone(),
                    },
                )
                .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn observe_approval(
        &self,
        control: &Controls,
        id: &str,
        position: ActionPosition,
    ) -> Result<(), SessionError> {
        let _driver = self.inner.state.lock().await;
        let pending = self.inner.history.read(|h| {
            h.external_requests
                .iter()
                .filter(|r| {
                    !r.consumed
                        && !r.revoked
                        && r.decision.is_none()
                        && h.call_id(r.origin) == id
                        && h.turns
                            .iter()
                            .any(|t| t.id == r.turn_id && t.state.terminal())
                })
                .cloned()
                .collect::<Vec<_>>()
        });
        for request in pending {
            self.hitl(
                &control.turn,
                &request.id,
                request.origin,
                position,
                HitlChange::Observed {
                    observation: position,
                },
            )
            .await?;
            self.change(
                &control.turn,
                TurnEvent::Suspended {
                    request_id: request.id,
                },
            )
            .await?;
        }
        Ok(())
    }

    pub(super) fn ready_to_resume(&self, turn: &str) -> bool {
        self.inner.history.read(|h| {
            h.turns
                .iter()
                .any(|t| t.id == turn && matches!(t.state, TurnState::Suspended { .. }))
                && h.external_requests
                    .iter()
                    .filter(|r| r.turn_id == turn)
                    .all(|r| r.result.is_some() || r.revoked)
        })
    }

    pub(super) async fn revoke_requests(&self, execution_id: &str) -> Result<(), SessionError> {
        let requests = self.inner.history.read(|h| {
            h.external_requests
                .iter()
                .filter(|r| !r.consumed && !r.revoked && h.call_id(r.origin) == execution_id)
                .cloned()
                .collect::<Vec<_>>()
        });
        for r in requests {
            self.hitl(
                &r.turn_id,
                &r.id,
                r.origin,
                r.observation,
                HitlChange::Revoked,
            )
            .await?;
        }
        Ok(())
    }

    /// Deliver an authorized decision once. Repeated identical decisions return
    /// the original acknowledgement even after the owning turn has completed.
    pub async fn resolve(&self, id: &str, response: Value) -> Result<(), SessionError> {
        self.decide(id, response.clone(), HitlChange::Resolved { response })
            .await
    }

    pub async fn deny(&self, id: &str, reason: String) -> Result<(), SessionError> {
        self.decide(
            id,
            serde_json::json!({"denied":reason}),
            HitlChange::Denied { reason },
        )
        .await
    }

    async fn decide(
        &self,
        id: &str,
        response: Value,
        change: HitlChange,
    ) -> Result<(), SessionError> {
        self.check_hook()?;
        let driver = self.inner.state.lock().await;

        let r = self
            .inner
            .history
            .read(|h| h.external_requests.iter().find(|r| r.id == id).cloned())
            .ok_or_else(|| SessionError::Conflict("unknown external request".into()))?;
        if r.revoked {
            return Err(SessionError::Conflict(
                "external request was revoked".into(),
            ));
        }
        if r.decision.as_ref().is_some_and(|prior| {
            prior != &response || r.denied != matches!(change, HitlChange::Denied { .. })
        }) {
            return Err(SessionError::Conflict(
                "different decision already recorded".into(),
            ));
        }
        if r.consumed {
            return Ok(());
        }
        // The recorded decision is authoritative even while execution is offline.
        if r.decision.is_none() {
            self.hitl(&r.turn_id, id, r.origin, r.observation, change.clone())
                .await?;
        }
        if driver.recover {
            return Ok(());
        }
        let denied = matches!(change, HitlChange::Denied { .. });
        let binding = if denied {
            None
        } else {
            let owner = self
                .inner
                .history
                .read(|h| {
                    let id = h
                        .response_owners
                        .get(r.origin.response.checked_sub(h.imported_responses)?)?;
                    h.turns.iter().find(|t| &t.id == id).cloned()
                })
                .ok_or_else(|| SessionError::UnknownTurn(r.turn_id.clone()))?;
            let PreparedInput::Model(prepared) = self.prepare(&owner).await? else {
                return Err(SessionError::Conflict(
                    "approval requires a model turn binding".into(),
                ));
            };
            let proposal = self
                .inner
                .history
                .read(|h| {
                    h.records.iter().find_map(|record| match &record.event {
                        crate::persistence::HistoryEvent::Response {
                            response, output, ..
                        } if *response == r.origin.response => output
                            .content
                            .iter()
                            .filter_map(|item| match item {
                                rig_core::completion::AssistantContent::ToolCall(call) => {
                                    Some(call)
                                }
                                _ => None,
                            })
                            .nth(r.origin.action)
                            .cloned(),
                        _ => None,
                    })
                })
                .ok_or_else(|| {
                    SessionError::Conflict("original approval proposal missing".into())
                })?;
            let tool = prepared
                .tools
                .lock()
                .await
                .shared_instance(&proposal.function.name)
                .ok_or_else(|| {
                    SessionError::Conflict(format!(
                        "continuation unavailable for {}",
                        proposal.function.name
                    ))
                })?;
            Some((prepared, owner, proposal, tool))
        };
        self.hitl(
            &r.turn_id,
            id,
            r.origin,
            r.observation,
            HitlChange::Consumed,
        )
        .await?;
        drop(driver);
        // A dropped HTTP request must not strand a callback after its durable claim.
        let session = self.clone();
        tokio::spawn(async move {
            let result = if let Some((prepared, owner, proposal, tool)) = binding {
                let callback = async {
                    if let Some(host) = &session.inner.host
                        && !host
                            .authorize(session.id(), &owner.id, &proposal)
                            .await
                            .map_err(ToolError::failed)?
                    {
                        return Err(ToolError::failed("permission revoked before resuming tool"));
                    }
                    let mut tool = tool.tool.lock().await;
                    let _permit = session.inner.executions.acquire_slot().await;
                    let execution = ExecutionControl::new(prepared.budget.as_ref())
                        .with_action(r.origin)
                        .with_cancellation(&session.inner.closed);
                    let context =
                        crate::tools::ToolContext::for_execution(proposal.id.to_string(), execution);
                    // This continues the already admitted tool call.
                    tool.on_resume(r.request.clone(), response, &context).await
                };
                let output = tokio::select! {
                    biased;
                    _ = session.inner.closed.cancelled() => return Err(SessionError::Interrupted("session disposed".into())),
                    output = callback => output,
                };
                match output {
                    Ok(output) => ActionResolution::Result(output),
                    Err(ToolError::Feedback(output)) => ActionResolution::Failed(output),
                    Err(error) => ActionResolution::Failed(ToolOutput::text(error.to_string())),
                }
            } else {
                ActionResolution::Failed(ToolOutput::text(
                    response["denied"].as_str().unwrap_or("denied"),
                ))
            };
            let mut driver = session.inner.state.lock().await;
            session.check_hook()?;
            session
                .hitl(
                    &r.turn_id,
                    &r.id,
                    r.origin,
                    r.observation,
                    HitlChange::Finished { result },
                )
                .await?;
            if let Some(c) = driver.conversation.as_mut() {
                session.settle_approvals(c, false).await?;
            }
            if driver.active.is_none() && session.next_queued().is_some() {
                session.launch(&mut driver)?;
            }
            Ok(())
        })
        .await
        .map_err(|err| SessionError::Interrupted(err.to_string()))?
    }
}
