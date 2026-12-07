use axum::Json;
use axum::extract::{Path, State};

use crate::chat::broadcast::BroadcastEventKind;
use crate::chat::message::models::{MessageCommand, MessageResponse, SendMessageRequest};
use crate::chat::slash::{self, ParsedInvocation};
use crate::core::error::AppError;
use crate::credential::presign::presign_response;
use crate::inference::tool_loop::{InferenceEvent, InferenceEventKind};

use super::super::super::error::ApiError;
use super::super::super::middleware::auth::AuthUser;
use crate::core::state::AppState;

use crate::core::follow_ups::FollowUp;

pub(crate) async fn active_turn(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.chat_service.get_chat(&auth.user_id, &chat_id).await?;
    if let Some(history) =
        crate::chat::service::session_store::ChatSessionStore::read(&state.chat_service, &chat_id)
            .await
            .map_err(|error| AppError::Internal(error.to_string()))?
    {
        let pending: Vec<_> = history
            .turns
            .iter()
            .filter(|turn| turn.state == frona_harness::session::TurnState::Queued)
            .map(|turn| {
                let input = turn.metadata.as_ref();
                serde_json::json!({ "input": {
                    "request_id": turn.request_id,
                    "target": turn.expected_turn,
                    "delivery": match turn.delivery {
                        frona_harness::session::DeliveryMode::Queue => "queue",
                        frona_harness::session::DeliveryMode::Steer => "steer",
                    },
                    "content": input.and_then(|v| v.get("content")),
                    "attachments": input.and_then(|v| v.get("attachments")),
                }})
            })
            .collect();
        let turns: Vec<_> = history
            .turns
            .iter()
            .map(|turn| {
                serde_json::json!({
                    "id": turn.id,
                    "content": turn.metadata.as_ref().and_then(|m| m.get("content")),
                    "state": turn.state,
                    "request_id": turn.request_id,
                    "user_message_id": turn.user_message_id,
                    "assistant_message_id": turn.assistant_message_id,
                })
            })
            .collect();
        let active = history
            .turns
            .iter()
            .find(|turn| turn.state == frona_harness::session::TurnState::Active)
            .or_else(|| {
                history.turns.iter().rev().find(|turn| {
                    matches!(
                        turn.state,
                        frona_harness::session::TurnState::Suspended { .. }
                    )
                })
            });
        return Ok(Json(serde_json::json!({
            "session_id": history.conversation_id,
            "cursor": history.next_event_sequence,
            "active_turn": active.map(|turn| &turn.id),
            "pending": pending,
            "turns": turns,
        })));
    }
    let mailbox = state.active_sessions.follow_ups.mailbox(&chat_id);
    let admission = mailbox.lock().await;
    let pending = state
        .chat_service
        .pending_follow_ups(Some(&chat_id))
        .await?;
    Ok(Json(
        serde_json::json!({"active_turn":admission.active,"pending":pending}),
    ))
}

pub(crate) async fn follow_up(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(req): Json<FollowUp>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let chat = state.chat_service.get_chat(&auth.user_id, &chat_id).await?;
    // Complete admission if the client disconnects after the database write.
    tokio::spawn(async move {
        if state
            .chat_service
            .follow_up_receipt(req.request_id)
            .await?
            .is_some()
        {
            return admit_follow_up(&state, &chat_id, req).await;
        }
        if chat.task_id.is_none()
            && state
                .harness
                .managed_chat_session(&auth.user_id, &chat_id)
                .await?
                .is_some()
        {
            if req.content.trim().is_empty() && req.attachments.is_empty() {
                return Err(AppError::Validation(
                    "A follow-up needs content or attachments".into(),
                )
                .into());
            }
            let delivery = match req.delivery {
                crate::core::follow_ups::Delivery::Steer => {
                    frona_harness::session::DeliveryMode::Steer
                }
                crate::core::follow_ups::Delivery::Queue => {
                    frona_harness::session::DeliveryMode::Queue
                }
            };
            let command =
                parse_command(&state, &auth.user_id, &chat.agent_id, &req.content).await?;
            let input = SendMessageRequest {
                content: req.content,
                attachments: req.attachments,
                metadata: None,
            };
            let turn = state
                .harness
                .submit_chat_input(
                    chat,
                    req.request_id.to_string(),
                    Some((req.target.clone(), delivery)),
                    input,
                    false,
                    command,
                )
                .await?;
            return Ok(Json(serde_json::json!({
                "id": req.request_id,
                "target": req.target,
                "delivery": req.delivery,
                "turn_id": turn.id,
                "delivered": turn.transcript_position.is_some(),
            })));
        }
        admit_follow_up(&state, &chat_id, req).await
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?
}

async fn admit_follow_up(
    state: &AppState,
    chat_id: &str,
    req: FollowUp,
) -> Result<Json<serde_json::Value>, ApiError> {
    let mailbox = state.active_sessions.follow_ups.mailbox(chat_id);
    let admission = mailbox.lock().await;
    let delivered = if let Some(saved) =
        state.chat_service.follow_up_receipt(req.request_id).await?
    {
        if saved.chat_id != chat_id || saved.input != req {
            return Err(AppError::Conflict("Follow-up request ID already used".into()).into());
        }
        saved.delivered
    } else {
        if admission.active.as_ref() != Some(&req.target) {
            return Err(AppError::Conflict("The target turn has finished".into()).into());
        }
        if req.content.trim().is_empty() && req.attachments.is_empty() {
            return Err(
                AppError::Validation("A follow-up needs content or attachments".into()).into(),
            );
        }
        state.chat_service.accept_follow_up(chat_id, &req).await?;
        false
    };
    if !delivered {
        admission.signal(req.delivery);
    }
    Ok(Json(
        serde_json::json!({"id":req.request_id,"target":req.target,"delivery":req.delivery,"delivered":delivered}),
    ))
}

pub(crate) async fn stream_message(
    auth: AuthUser,
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<SendMessageRequest>,
) -> Result<Json<MessageResponse>, ApiError> {
    let chat = state
        .chat_service
        .get_chat(&auth.user_id, &chat_id)
        .await
        .map_err(ApiError::from)?;

    if state.harness.ordinary_session_chat(&chat).await? {
        let command = parse_command(&state, &auth.user_id, &chat.agent_id, &req.content).await?;
        let saved = state
            .harness
            .submit_chat_input(
                chat,
                super::request_id(&headers)?,
                None,
                req,
                false,
                command,
            )
            .await?;
        let mut response = state
            .chat_service
            .get_message(&auth.user_id, &saved.user_message_id)
            .await?
            .into();
        presign_response(
            &state.presign_service,
            &mut response,
            &auth.user_id,
            &auth.handle,
        )
        .await;
        return Ok(Json(response));
    }
    let mailbox = state.active_sessions.follow_ups.mailbox(&chat_id);
    let mut admission = mailbox.lock().await;
    let pending_tool = state
        .chat_service
        .find_pending_tool_call(&chat_id)
        .await
        .map_err(ApiError::from)?;

    let user_content = req.content;
    let agent_id = chat.agent_id.clone();
    let needs_title = chat.title.is_none();

    if let Some(pending_te) = pending_tool {
        // HITL-resolve path — `/slash` here would be ambiguous (is it a
        // command or a tool response?). Treat as plain text and don't parse.
        let mut user_response = state
            .chat_service
            .create_stream_user_message(&auth.user_id, &chat_id, &user_content, vec![], None)
            .await
            .map_err(ApiError::from)?;

        presign_response(
            &state.presign_service,
            &mut user_response,
            &auth.user_id,
            &auth.handle,
        )
        .await;

        let resolve_result = state
            .chat_service
            .resolve_tool_call(&pending_te.id, Some(user_content))
            .await
            .map_err(ApiError::from)?;

        let resolved_msg = resolve_result.into_message();
        let agent_msg_id = resolved_msg.id.clone();

        let did_flip = state
            .chat_service
            .mark_message_executing(&agent_msg_id)
            .await
            .map_err(ApiError::from)?;

        let event_sender = state.broadcast_service.create_event_sender(
            &auth.user_id,
            &chat_id,
            chat.space_id.clone(),
        );
        event_sender.send(InferenceEvent {
            kind: InferenceEventKind::Resume {
                message: resolved_msg,
            },
        });

        if did_flip {
            let harness = state.harness.clone();
            let user_id = auth.user_id.clone();
            if let Some(task_id) = chat.task_id {
                let executor = state.task_executor.clone();
                tokio::spawn(async move {
                    let _ = executor.resume_task_by_id(&task_id).await;
                });
            } else {
                let cancel_token = state.active_sessions.register(&chat_id).await;
                tokio::spawn(async move {
                    let _ = harness
                        .resume_with_cancel(&user_id, &chat_id, &agent_msg_id, cancel_token)
                        .await;
                });
            }
        }

        Ok(Json(user_response))
    } else {
        if admission.active.is_some()
            || state.active_sessions.is_registered(&chat_id)
            || state
                .chat_service
                .find_executing_message_for_chat(&chat_id)
                .await?
                .is_some()
            || state
                .chat_service
                .find_paused_message_for_chat(&chat_id)
                .await?
                .is_some()
        {
            return Err(
                AppError::Conflict("Choose steer or queue for the active turn".into()).into(),
            );
        }
        let parsed_command = parse_command(&state, &auth.user_id, &agent_id, &user_content).await?;

        let mut user_response = state
            .chat_service
            .create_stream_user_message(
                &auth.user_id,
                &chat_id,
                &user_content,
                req.attachments,
                parsed_command,
            )
            .await
            .map_err(ApiError::from)?;

        presign_response(
            &state.presign_service,
            &mut user_response,
            &auth.user_id,
            &auth.handle,
        )
        .await;

        let agent_msg = state
            .chat_service
            .create_executing_agent_message(&chat_id, &agent_id)
            .await
            .map_err(ApiError::from)?;
        let agent_msg_id = agent_msg.id.clone();

        if needs_title {
            let svc = state.chat_service.clone();
            let cid = chat_id.clone();
            let aid = agent_id.clone();
            let content = user_content.clone();
            let event_sender = state.broadcast_service.create_event_sender(
                &auth.user_id,
                &chat_id,
                chat.space_id.clone(),
            );
            tokio::spawn(async move {
                match svc.generate_title(&cid, &aid, &content).await {
                    Ok(title) => {
                        event_sender.send_kind(BroadcastEventKind::Title { title });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "Title generation failed");
                    }
                }
            });
        }

        let harness = state.harness.clone();
        let user_id = auth.user_id.clone();
        let chat_id_clone = chat_id.clone();
        let cancel_token = state.active_sessions.register(&chat_id).await;
        admission.start(agent_msg_id.clone());
        drop(admission);
        tokio::spawn(async move {
            if let Err(error) = harness
                .drive_chat(
                    &user_id,
                    &chat_id_clone,
                    &agent_msg_id,
                    cancel_token,
                    mailbox,
                )
                .await
            {
                tracing::error!(%error,chat_id=%chat_id_clone,"Chat worker failed");
            }
        });

        Ok(Json(user_response))
    }
}

async fn parse_command(
    state: &AppState,
    user_id: &str,
    agent_id: &str,
    content: &str,
) -> Result<Option<MessageCommand>, ApiError> {
    match slash::parse(content) {
        None => Ok(None),
        Some(ParsedInvocation::Slash { name, rest }) => Ok(Some(
            resolve_slash_invocation(state, user_id, agent_id, name, rest).await?,
        )),
        Some(ParsedInvocation::At { name, rest }) => Ok(Some(
            resolve_at_invocation(state, user_id, name, rest).await?,
        )),
    }
}

/// Precedence: static commands > skills > agent handles. 400 on miss.
async fn resolve_slash_invocation(
    state: &AppState,
    user_id: &str,
    chat_agent_id: &str,
    name: String,
    rest: String,
) -> Result<MessageCommand, ApiError> {
    if state.harness.commands.get(&name).is_some() {
        return Ok(MessageCommand::Command { name, args: rest });
    }

    let agent = state
        .agent_service
        .find_by_id(chat_agent_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::from(AppError::NotFound(format!("agent {chat_agent_id}"))))?;
    let user_handle = match state
        .user_service
        .find_by_id(user_id)
        .await
        .map_err(ApiError::from)?
    {
        Some(u) => u.handle,
        None => {
            return Err(ApiError::from(AppError::NotFound(format!(
                "user {user_id}"
            ))));
        }
    };
    let skills = state
        .skill_service
        .list(&user_handle, &agent.handle, agent.skills.as_deref())
        .await;
    if skills.iter().any(|s| s.name == name) {
        return Ok(MessageCommand::Skill { name, prompt: rest });
    }

    if state
        .agent_service
        .find_by_handle(user_id, &name)
        .await
        .map_err(ApiError::from)?
        .is_some()
    {
        return Ok(MessageCommand::Command { name, args: rest });
    }

    Err(ApiError::from(AppError::Validation(format!(
        "unknown command '/{name}'"
    ))))
}

async fn resolve_at_invocation(
    state: &AppState,
    user_id: &str,
    name: String,
    rest: String,
) -> Result<MessageCommand, ApiError> {
    if state
        .agent_service
        .find_by_handle(user_id, &name)
        .await
        .map_err(ApiError::from)?
        .is_some()
    {
        return Ok(MessageCommand::Command { name, args: rest });
    }
    Err(ApiError::from(AppError::Validation(format!(
        "no such agent '@{name}'"
    ))))
}
