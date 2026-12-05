//! Own the conversation while a single model turn is active.
use super::*;
use crate::turn::{StepError, model_step};

impl Session {
    async fn deliver(&self, c: &mut Conversation, input: &SavedTurn) -> Result<(), SessionError> {
        c.bind_hooks(self.inner.hooks.clone(), Some(input.id.clone()));
        if input.transcript_position.is_some() {
            return Ok(());
        }
        let position = c.messages().len();
        c.reactivate();
        c.push_user(input.input.clone()).await?;
        self.inner
            .hooks
            .emit(self.id(), |id| {
                HarnessEvent::Input(Event {
                    id,
                    turn: Some(input.id.clone()),
                    data: InputEvent::Delivered {
                        message_id: input.user_message_id.clone(),
                        position,
                    },
                })
            })
            .await?;
        Ok(())
    }

    pub(super) async fn drive(
        &self,
        c: &mut Conversation,
        mut current: SavedTurn,
        mut control: Controls,
    ) -> Result<(), SessionError> {
        'turns: loop {
            if self.inner.shutdown.is_cancelled() {
                return Err(SessionError::Interrupted("session shutting down".into()));
            }
            self.deliver(c, &current).await?;
            let prepared = match self.prepare(&current).await {
                Ok(PreparedInput::Model(prepared)) => prepared,
                result => {
                    match result {
                        Ok(PreparedInput::Reply { text, command }) => {
                            c.push_host_reply(crate::harness::hooks::HostReply {
                                message_id: Uuid::now_v7().to_string(),
                                position: c.messages().len(),
                                text,
                                command,
                            })
                            .await?;
                            self.notify();
                        }
                        Ok(PreparedInput::CommandHandled { command }) => {
                            self.change(&current.id, TurnEvent::CommandHandled { command })
                                .await?;
                        }
                        Ok(PreparedInput::Model(_)) => unreachable!(),
                        Err(error) => {
                            if current.state == TurnState::Active {
                                // An unavailable binding must not dispose an unresolved effect.
                                return Err(error);
                            }
                            self.change(
                                &current.id,
                                TurnEvent::Failed {
                                    reason: error.to_string(),
                                },
                            )
                            .await?;
                        }
                    }
                    let mut state = self.inner.state.lock().await;
                    let Some(next) = self.next_queued() else {
                        state.active = None;
                        state.conversation = Some(std::mem::take(c));
                        return Ok(());
                    };
                    current = next;
                    control = Controls::new(current.id.clone());
                    state.active = Some(control.clone());
                    continue 'turns;
                }
            };
            let mut answer = None;
            let suspended = matches!(current.state, TurnState::Suspended { .. });
            if suspended || current.state == TurnState::Active {
                c.reactivate();
                self.settle_approvals(
                    c,
                    control.steer.is_cancelled() && !control.stop.is_cancelled(),
                )
                .await?;
                let mut pending = Vec::new();
                for action in c.pending_actions()?.actions {
                    if self.external_action(c.action_position(&action)?).is_some() {
                        continue;
                    }
                    if c.action(&action)?.status == crate::conversation::ActionStatus::Started {
                        c.resolve(
                            &action,
                            ActionResolution::Failed(ToolOutput::text(
                                "Execution was interrupted after dispatch. Its outcome is unknown.",
                            )),
                        )
                        .await?;
                    } else {
                        pending.push(action);
                    }
                }
                if !pending.is_empty() {
                    self.execute(c, &pending, &control, &prepared).await?;
                } else if self
                    .inner
                    .history
                    .read(|h| h.response_owners.last() == Some(&current.id))
                    && c.responses().last().is_some_and(|r| r.actions().is_empty())
                {
                    answer = c.final_text();
                }
                if suspended {
                    let mut state = self.inner.state.lock().await;
                    self.settle_approvals(
                        c,
                        control.steer.is_cancelled() && !control.stop.is_cancelled(),
                    )
                    .await?;
                    if self.ready_to_resume(&current.id) {
                        self.change(&current.id, TurnEvent::Resumed).await?;
                    } else if !control.steer.is_cancelled()
                        && !control.stop.is_cancelled()
                        && let Some(next) = self.next_queued()
                    {
                        current = next;
                        control = Controls::new(current.id.clone());
                        state.active = Some(control.clone());
                        continue 'turns;
                    } else if !control.steer.is_cancelled() && !control.stop.is_cancelled() {
                        state.active = None;
                        state.conversation = Some(std::mem::take(c));
                        return Ok(());
                    }
                }
            } else {
                self.change(
                    &current.id,
                    TurnEvent::Started {
                        assistant_message_id: current.response_id(self.id()),
                        context: prepared.context.clone(),
                    },
                )
                .await?;
            }
            current.state = TurnState::Active;
            let mut failure = None;
            loop {
                if self.inner.shutdown.is_cancelled() {
                    return Err(SessionError::Interrupted("session shutting down".into()));
                }
                if answer.is_none() && !control.steer.is_cancelled() && !control.stop.is_cancelled()
                {
                    let (request, step) = self.inner.history.read(|history| {
                        let step = history
                            .response_owners
                            .iter()
                            .filter(|owner| *owner == &current.id)
                            .count();
                        (
                            history.request_for_turn(&current.id, &prepared.context, c),
                            step,
                        )
                    });
                    let mut request = request?;
                    if let Some(host) = &self.inner.host {
                        host.project_request(&mut request);
                    }
                    let final_text = prepared.tool_round_limit.is_some_and(|limit| step >= limit);
                    if final_text {
                        request.tools.clear();
                        request
                            .system
                            .push_str("\nAnswer the user with the results available so far.");
                    }
                    let step = step.to_string();
                    let attribution = [
                        ("turn_id", current.id.as_str()),
                        ("turn_index", step.as_str()),
                    ];
                    let execution = ExecutionControl::new(prepared.budget.as_ref())
                        .with_cancellation(&control.stop);
                    match model_step(
                        c,
                        &prepared.model,
                        request,
                        execution,
                        self.inner
                            .progress
                            .publisher()
                            .with_listener(prepared.on_progress.clone()),
                        prepared
                            .observer
                            .as_deref()
                            .map(crate::inference::observation::Observations::new)
                            .unwrap_or_default()
                            .with_attribution(&attribution),
                    )
                    .await
                    {
                        Ok(step) => {
                            if step.actions.is_empty() {
                                answer = c.final_text();
                                if answer.is_none() {
                                    failure = Some("model response contains no final text".into())
                                }
                            } else if final_text {
                                self.seal_pending(c, "No tools were offered for this response")
                                    .await?;
                                failure = Some(
                                    "Model proposed tools during the final text response".into(),
                                );
                            } else if let Err(e) =
                                self.execute(c, &step.actions, &control, &prepared).await
                            {
                                match e {
                                    SessionError::Cancelled if control.stop.is_cancelled() => {}
                                    SessionError::Budget(ref reason) => {
                                        c.reactivate();
                                        for action in c.pending_actions()?.actions {
                                            if self
                                                .external_action(c.action_position(&action)?)
                                                .is_none()
                                            {
                                                c.resolve(
                                                    &action,
                                                    ActionResolution::Failed(ToolOutput::text(
                                                        reason.to_string(),
                                                    )),
                                                )
                                                .await?;
                                            }
                                        }
                                        failure = Some(reason.to_string());
                                    }
                                    other => return Err(other),
                                }
                            }
                        }
                        Err(StepError::Record(error)) => return Err(error.into()),
                        Err(StepError::Model(error)) if !control.stop.is_cancelled() => {
                            failure = Some(error.to_string());
                        }
                        Err(_) => {}
                    }
                }
                let mut state = self.inner.state.lock().await;
                let steers = self.inner.history.read(|h| {
                    h.turns
                        .iter()
                        .filter(|t| {
                            t.state == TurnState::Queued && t.delivery == DeliveryMode::Steer
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                });
                self.settle_approvals(c, !steers.is_empty() && !control.stop.is_cancelled())
                    .await?;
                if control.stop.is_cancelled() {
                    // Any partially started calls have unknown outcomes. Pair all
                    // slots before another user input can enter the model transcript.
                    c.reactivate();
                    for action in c.pending_actions()?.actions {
                        let id = self.inner.history.call_id(c.action_position(&action)?);
                        self.revoke_requests(&id).await?;
                    }
                    self.seal_pending(c, "Turn cancelled").await?;
                    self.change(&current.id, TurnEvent::Cancelled).await?;
                } else if !steers.is_empty() {
                    let mut successors = Vec::new();
                    for input in &steers {
                        self.deliver(c, input).await?;
                        successors.push(input.id.clone());
                    }
                    let previous = successors.last().expect("nonempty steer group").clone();
                    let suspended = self.inner.history.read(|h| {
                        h.turns
                            .iter()
                            .find(|t| t.id == current.id)
                            .is_some_and(|t| matches!(t.state, TurnState::Suspended { .. }))
                    });
                    if !suspended {
                        self.change(&current.id, TurnEvent::Handoff { successors })
                            .await?;
                    } else if let Some((first, tail)) = successors.split_first()
                        && !tail.is_empty()
                    {
                        self.change(
                            first,
                            TurnEvent::Handoff {
                                successors: tail.to_vec(),
                            },
                        )
                        .await?;
                    }
                    current = self
                        .inner
                        .history
                        .read(|h| h.turns.iter().find(|t| t.id == previous).unwrap().clone());
                    control = Controls::new(current.id.clone());
                    state.active = Some(control.clone());
                    continue 'turns;
                } else if self.inner.history.read(|h| {
                    h.turns.iter().any(|t| {
                        t.id == current.id && matches!(t.state, TurnState::Suspended { .. })
                    })
                }) {
                    if self.ready_to_resume(&current.id) {
                        self.change(&current.id, TurnEvent::Resumed).await?;
                        continue;
                    }
                    state.active = None;
                    state.conversation = Some(std::mem::take(c));
                    return Ok(());
                } else if let Some(reason) = failure.take() {
                    self.change(&current.id, TurnEvent::Failed { reason })
                        .await?;
                } else if let Some(text) = answer.take() {
                    self.change(&current.id, TurnEvent::Completed { answer: text })
                        .await?;
                } else {
                    continue;
                }
                if let Some(next) = self.next_queued() {
                    current = next;
                    control = Controls::new(current.id.clone());
                    state.active = Some(control.clone());
                    continue 'turns;
                } else {
                    state.active = None;
                    state.conversation = Some(std::mem::take(c));
                    return Ok(());
                }
            }
        }
    }

    fn external_action(
        &self,
        position: crate::harness::report::ActionPosition,
    ) -> Option<crate::session::SavedExternalRequest> {
        self.inner.history.read(|h| {
            h.external_requests
                .iter()
                .find(|r| r.observation == position)
                .cloned()
        })
    }

    pub(super) async fn settle_approvals(
        &self,
        c: &mut Conversation,
        steer: bool,
    ) -> Result<(), SessionError> {
        if c.pending_count() == 0 {
            return Ok(());
        }
        for action in c.pending_actions()?.actions {
            let Some(request) = self.external_action(c.action_position(&action)?) else {
                continue;
            };
            let resolution = if let Some(result) = request.result {
                result
            } else if request.revoked {
                ActionResolution::Failed(ToolOutput::text("Request cancelled"))
            } else if steer {
                crate::tools::ToolWait::Running(self.inner.history.call_id(request.origin))
                    .resolution()
                    .expect("running observation")
            } else {
                continue;
            };
            c.bind_hooks(self.inner.hooks.clone(), Some(request.turn_id));
            c.resolve(&action, resolution).await?;
        }
        Ok(())
    }

    pub(super) async fn seal_pending(
        &self,
        c: &mut Conversation,
        reason: &str,
    ) -> Result<(), SessionError> {
        c.reactivate();
        for action in c.pending_actions()?.actions {
            c.resolve(&action, ActionResolution::Failed(ToolOutput::text(reason)))
                .await?;
        }
        Ok(())
    }
}
