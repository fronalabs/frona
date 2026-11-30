use frona::inference::streaming::ModelGroupStreaming;
mod helpers;

#[tokio::test]
async fn streaming_failure_reports_retries_and_fallback_context() {
    use frona::chat::message::error::{ErrorCategory, MessageError, MessageErrorDetails};
    let primary = Arc::new(MockModelProvider::new(vec![
        MockResponse::Error(InferenceError::RateLimited {
            retry_after_secs: 1,
        }),
        MockResponse::Error(InferenceError::RateLimited {
            retry_after_secs: 1,
        }),
    ]));
    let fallback = Arc::new(MockModelProvider::new(vec![MockResponse::Error(
        InferenceError::from(rig_core::error::ProviderError::from_http_response(
            axum::http::StatusCode::BAD_REQUEST,
            "Model unavailable for this account",
        )),
    )]));
    let mut providers = test_providers("mock", primary.clone());
    Arc::make_mut(&mut providers).insert("subscription".into(), fallback.clone());
    let group = frona_harness::inference::ModelGroup {
        providers,
        ..test_model_group_with_fallback("subscription", "gpt-5.3-codex")
    };
    let (events, _, _) = test_event_sender().await;
    let error = group
        .stream_inference(
            frona_harness::inference::GroupRequest {
                input_token_estimate: None,
                system_prompt: "system",
                history: vec![RigMessage::user("hi")],
                tools: vec![],
                observations: frona_harness::inference::observation::Observations::new(
                    &test_metrics_ctx().scoped(&test_usage_ctx()),
                ),
                overrides: Default::default(),
            },
            &events,
            frona_harness::harness::execution::ExecutionControl::new(
                &frona_harness::harness::budget::DefaultBudget::default(),
            )
            .with_cancellation(&CancellationToken::new()),
            &mut String::new(),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(primary.calls(), 2);
    assert_eq!(fallback.calls(), 1);
    let failure = MessageError::from(&error);
    let MessageErrorDetails::Inference(details) = failure.details else {
        panic!("expected inference failure")
    };
    assert_eq!(details.retry_count, Some(1));
    assert_eq!(details.fallback_count, Some(1));
    assert_eq!(details.provider.as_deref(), Some("subscription"));
    assert_eq!(details.model.as_deref(), Some("gpt-5.3-codex"));
    assert_eq!(details.category, ErrorCategory::InvalidRequest);
    assert_eq!(details.http_status, Some(400));
}

#[tokio::test]
async fn streaming_skips_unavailable_primary_and_uses_fallback_without_catalogs() {
    use frona::inference::streaming::StreamResult;
    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "fallback stream".into(),
    )]));
    let registry = test_providers("fallback", provider.clone());
    let group = test_model_group_with_fallback("fallback", "test-model");
    let (events, _, _) = test_event_sender().await;
    let mut text = String::new();
    let result = frona_harness::inference::ModelGroup {
        providers: registry,
        ..group
    }
    .stream_inference(
        frona_harness::inference::GroupRequest {
            input_token_estimate: None,
            system_prompt: "system",
            history: vec![RigMessage::user("hi")],
            tools: vec![],
            observations: frona_harness::inference::observation::Observations::new(
                &test_metrics_ctx().scoped(&test_usage_ctx()),
            ),
            overrides: Default::default(),
        },
        &events,
        frona_harness::harness::execution::ExecutionControl::new(
            &frona_harness::harness::budget::DefaultBudget::default(),
        )
        .with_cancellation(&CancellationToken::new()),
        &mut text,
    )
    .await
    .unwrap();
    assert!(matches!(result, StreamResult::Contents(_)));
    assert_eq!(text, "fallback stream");
    assert_eq!(provider.calls(), 1);
}

use std::sync::Arc;

use frona::core::error::AppError;
use frona::inference::text_inference;
use frona::inference::tool_loop::{ToolLoopOutcome, run_tool_loop};
use frona::tool::registry::AgentToolRegistry;
use frona_harness::inference::error::InferenceError;
use helpers::*;
use rig_core::completion::Message as RigMessage;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn test_tool_loop_simple_text_response() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "Hello!".into(),
    )]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "You are a test assistant",
        vec![RigMessage::user("hi")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::Completed { text, .. } => {
            assert!(text.contains("Hello!"));
        }
        other => panic!("Expected Completed, got {other:?}"),
    }

    // Allow the dispatcher to process queued events
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let frames = drain_sse_frames(&mut sse_rx).await;
    let saw_text = frames
        .iter()
        .any(|f| f.event == "token" && f.data["content"] == "Hello!");
    assert!(saw_text, "Should emit token event with 'Hello!'");
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn test_tool_loop_single_tool_call() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::ToolCalls(vec![(
            "call-1".into(),
            "search".into(),
            serde_json::json!({"query": "rust"}),
        )]),
        MockResponse::Text("Found results about Rust.".into()),
    ]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockInternalTool::new(
        "search",
        vec!["search results here".into()],
    )));
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("search for rust")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::Completed { text, .. } => {
            assert!(text.contains("Found results about Rust."));
        }
        other => panic!("Expected Completed, got {other:?}"),
    }

    assert_eq!(provider.calls(), 2);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let frames = drain_sse_frames(&mut sse_rx).await;
    let saw_tool_call = frames
        .iter()
        .any(|f| f.event == "tool_call" && f.data["name"] == "search");
    let saw_tool_result = frames.iter().any(|f| {
        f.event == "tool_result" && f.data["name"] == "search" && f.data["success"] == true
    });
    assert!(saw_tool_call, "Should emit tool_call event");
    assert!(saw_tool_result, "Should emit tool_result event");
}

#[tokio::test]
async fn test_tool_loop_multi_turn() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::ToolCalls(vec![(
            "c1".into(),
            "step_one".into(),
            serde_json::json!({}),
        )]),
        MockResponse::ToolCalls(vec![(
            "c2".into(),
            "step_two".into(),
            serde_json::json!({}),
        )]),
        MockResponse::Text("All done.".into()),
    ]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockInternalTool::new(
        "step_one",
        vec!["step one done".into()],
    )));
    tool_registry.register(Arc::new(MockInternalTool::new(
        "step_two",
        vec!["step two done".into()],
    )));
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("do steps")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    assert!(matches!(outcome, ToolLoopOutcome::Completed { .. }));
    assert_eq!(provider.calls(), 3);
}

#[tokio::test]
async fn test_tool_loop_external_tool_returns_pending() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::ToolCalls(vec![
        (
            "c1".into(),
            "ext_tool".into(),
            serde_json::json!({"action": "run"}),
        ),
    ])]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockExternalTool::new("ext_tool")));
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("run external")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::ExternalToolPending { tool_calls, .. } => {
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "ext_tool");
        }
        other => panic!("Expected ExternalToolPending, got {other:?}"),
    }
}

#[tokio::test]
async fn test_tool_loop_mixed_internal_external() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::ToolCalls(vec![
        ("c1".into(), "internal".into(), serde_json::json!({})),
        ("c2".into(), "external".into(), serde_json::json!({})),
    ])]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockInternalTool::new(
        "internal",
        vec!["internal done".into()],
    )));
    tool_registry.register(Arc::new(MockExternalTool::new("external")));
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("do both")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::ExternalToolPending { tool_calls, .. } => {
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "external");
        }
        other => panic!("Expected ExternalToolPending, got {other:?}"),
    }
}

#[tokio::test]
async fn test_tool_loop_multiple_external_tools_in_same_turn() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::ToolCalls(vec![
        ("c1".into(), "ext1".into(), serde_json::json!({})),
        ("c2".into(), "ext2".into(), serde_json::json!({})),
        ("c3".into(), "ext3".into(), serde_json::json!({})),
    ])]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockExternalTool::new("ext1")));
    tool_registry.register(Arc::new(MockExternalTool::new("ext2")));
    tool_registry.register(Arc::new(MockExternalTool::new("ext3")));
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("do all three")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::ExternalToolPending { tool_calls, .. } => {
            assert_eq!(tool_calls.len(), 3);
            assert_eq!(tool_calls[0].name, "ext1");
            assert_eq!(tool_calls[1].name, "ext2");
            assert_eq!(tool_calls[2].name, "ext3");
        }
        other => panic!("Expected ExternalToolPending with 3 tools, got {other:?}"),
    }
}

#[tokio::test]
async fn test_tool_loop_mixed_internal_and_multiple_external() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::ToolCalls(vec![
        ("c1".into(), "internal".into(), serde_json::json!({})),
        ("c2".into(), "ext1".into(), serde_json::json!({})),
        ("c3".into(), "ext2".into(), serde_json::json!({})),
    ])]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockInternalTool::new(
        "internal",
        vec!["internal result".into()],
    )));
    tool_registry.register(Arc::new(MockExternalTool::new("ext1")));
    tool_registry.register(Arc::new(MockExternalTool::new("ext2")));
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("mixed")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::ExternalToolPending { tool_calls, .. } => {
            assert_eq!(tool_calls.len(), 2);
            assert_eq!(tool_calls[0].name, "ext1");
            assert_eq!(tool_calls[1].name, "ext2");
        }
        other => panic!("Expected ExternalToolPending with 2 external tools, got {other:?}"),
    }
}

#[tokio::test]
async fn test_tool_loop_cancellation_before_inference() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "should not see this".into(),
    )]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hello")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    assert!(matches!(outcome, ToolLoopOutcome::Cancelled(_)));
    assert_eq!(provider.calls(), 0);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_tool_loop_rate_limit_retry() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::Error(InferenceError::RateLimited {
            retry_after_secs: 5,
        }),
        MockResponse::Text("Success after retry!".into()),
    ]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    // SurrealDB schema initialization uses timeout-based retries internally;
    // initialize it with the clock running, then pause again for retry timing.
    tokio::time::resume();
    let chat_service = test_chat_service_for_turn("test-msg").await;
    tokio::time::pause();

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hello")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::Completed { text, .. } => {
            assert!(text.contains("Success after retry!"));
        }
        other => panic!("Expected Completed, got {other:?}"),
    }

    assert_eq!(provider.calls(), 2);

    // With start_paused, we need to advance time for the dispatcher to run
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let frames = drain_sse_frames(&mut sse_rx).await;
    let saw_retry = frames.iter().any(|f| f.event == "retry");
    assert!(saw_retry, "Should emit retry event");
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_tool_loop_rate_limit_exhausted() {
    init_metrics();

    let responses: Vec<MockResponse> = (0..3)
        .map(|_| {
            MockResponse::Error(InferenceError::RateLimited {
                retry_after_secs: 5,
            })
        })
        .collect();
    let provider = Arc::new(MockModelProvider::new(responses));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    // SurrealDB schema initialization uses timeout-based retries internally;
    // initialize it with the clock running, then pause again for retry timing.
    tokio::time::resume();
    let chat_service = test_chat_service_for_turn("test-msg").await;
    tokio::time::pause();

    let result = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hello")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await;

    assert!(result.is_err());
    match result.unwrap_err() {
        AppError::Inference(error) => {
            let InferenceError::AllFallbacksFailed(errors) = *error else {
                panic!("Expected exhausted rate limit attempts, got {error:?}");
            };
            assert_eq!(errors.len(), 1);
            assert!(
                errors.iter().all(InferenceError::is_rate_limited),
                "Got: {errors:?}"
            );
        }
        other => panic!("Expected AppError::Inference, got {other:?}"),
    }
}

#[tokio::test]
async fn test_tool_loop_tool_call_failure() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::ToolCalls(vec![(
            "c1".into(),
            "bad_tool".into(),
            serde_json::json!({}),
        )]),
        MockResponse::Text("Recovered from tool error.".into()),
    ]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockFailingTool::new("bad_tool")));
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("use bad tool")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    assert!(matches!(outcome, ToolLoopOutcome::Completed { .. }));
    assert_eq!(provider.calls(), 2);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let frames = drain_sse_frames(&mut sse_rx).await;
    let saw_error_result = frames.iter().any(|f| {
        f.event == "tool_result" && f.data["name"] == "bad_tool" && f.data["success"] == false
    });
    assert!(
        saw_error_result,
        "Should emit tool_result event for bad_tool with success=false"
    );
}

#[tokio::test]
async fn test_tool_loop_provider_error() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::Error(
        InferenceError::InferenceFailed("Something broke".into()),
    )]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let result = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hello")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await;

    assert!(result.is_err());
    match result.unwrap_err() {
        AppError::Inference(msg) => {
            assert!(msg.to_string().contains("Something broke"), "Got: {msg}");
        }
        other => panic!("Expected AppError::Inference, got {other:?}"),
    }
}

#[tokio::test]
async fn test_fallback_main_succeeds() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "main success".into(),
    )]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let metrics = test_metrics_ctx();

    let result = text_inference(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hi")],
        &metrics,
        &test_usage_ctx(),
    )
    .await
    .unwrap();

    assert_eq!(result, "main success");
    assert_eq!(provider.calls(), 1);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_fallback_main_fails_fallback_succeeds() {
    init_metrics();

    let main_provider = Arc::new(MockModelProvider::new(vec![MockResponse::Error(
        InferenceError::InferenceFailed("main down".into()),
    )]));
    let fallback_provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "fallback success".into(),
    )]));

    let mut providers = std::collections::HashMap::new();
    providers.insert(
        "mock".to_string(),
        main_provider.clone() as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    providers.insert(
        "fallback".to_string(),
        fallback_provider.clone() as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    let registry = Arc::new(providers);

    let model_group = test_model_group_with_fallback("fallback", "fallback-model");
    let metrics = test_metrics_ctx();

    let result = text_inference(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hi")],
        &metrics,
        &test_usage_ctx(),
    )
    .await
    .unwrap();

    assert_eq!(result, "fallback success");
    assert_eq!(main_provider.calls(), 1);
    assert_eq!(fallback_provider.calls(), 1);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_fallback_all_fail() {
    init_metrics();

    let main_provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::Error(InferenceError::InferenceFailed("main err".into())),
        MockResponse::Error(InferenceError::InferenceFailed("main err retry".into())),
    ]));
    let fallback_provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::Error(InferenceError::InferenceFailed("fallback err".into())),
        MockResponse::Error(InferenceError::InferenceFailed("fallback err retry".into())),
    ]));

    let mut providers = std::collections::HashMap::new();
    providers.insert(
        "mock".to_string(),
        main_provider as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    providers.insert(
        "fallback".to_string(),
        fallback_provider as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    let registry = Arc::new(providers);

    let model_group = test_model_group_with_fallback("fallback", "fallback-model");
    let metrics = test_metrics_ctx();

    let result = text_inference(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hi")],
        &metrics,
        &test_usage_ctx(),
    )
    .await;

    assert!(result.is_err());
    match result.unwrap_err() {
        InferenceError::AllFallbacksFailed(errors) => {
            assert_eq!(errors.len(), 2);
        }
        other => panic!("Expected AllFallbacksFailed, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_fallback_retryable_error_retried() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::Error(InferenceError::InferenceFailed("timeout".into())),
        MockResponse::Text("retry succeeded".into()),
    ]));
    let registry = test_providers("mock", provider.clone());
    let model_group = test_model_group();
    let metrics = test_metrics_ctx();

    let result = text_inference(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hi")],
        &metrics,
        &test_usage_ctx(),
    )
    .await
    .unwrap();

    assert_eq!(result, "retry succeeded");
    assert_eq!(provider.calls(), 2);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_fallback_non_retryable_skips_retry() {
    init_metrics();

    let main_provider = Arc::new(MockModelProvider::new(vec![MockResponse::Error(
        InferenceError::ProviderNotConfigured("missing".into()),
    )]));
    let fallback_provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "fallback ok".into(),
    )]));

    let mut providers = std::collections::HashMap::new();
    providers.insert(
        "mock".to_string(),
        main_provider.clone() as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    providers.insert(
        "fallback".to_string(),
        fallback_provider.clone() as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    let registry = Arc::new(providers);

    let model_group = test_model_group_with_fallback("fallback", "fallback-model");
    let metrics = test_metrics_ctx();

    let result = text_inference(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hi")],
        &metrics,
        &test_usage_ctx(),
    )
    .await
    .unwrap();

    assert_eq!(result, "fallback ok");
    assert_eq!(main_provider.calls(), 1);
    assert_eq!(fallback_provider.calls(), 1);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn test_fallback_multiple_fallbacks_order() {
    init_metrics();

    let main_provider = Arc::new(MockModelProvider::new(vec![MockResponse::Error(
        InferenceError::InferenceFailed("main err".into()),
    )]));
    let fb1_provider = Arc::new(MockModelProvider::new(vec![MockResponse::Error(
        InferenceError::InferenceFailed("fb1 err".into()),
    )]));
    let fb2_provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "fb2 ok".into(),
    )]));

    let mut providers = std::collections::HashMap::new();
    providers.insert(
        "mock".to_string(),
        main_provider as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    providers.insert(
        "fb1".to_string(),
        fb1_provider as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    providers.insert(
        "fb2".to_string(),
        fb2_provider as Arc<dyn frona_harness::inference::provider::ModelProvider>,
    );
    let registry = Arc::new(providers);

    let mut model_group = test_model_group();
    model_group.fallbacks = vec![
        frona_harness::inference::ModelConfig {
            request_settings: Default::default(),
            catalog_provider: String::new(),
            provider_handle: frona::core::Handle::const_validated("fb1").into(),
            provider: "fb1".into(),
            model_id: "fb1-model".into(),
        },
        frona_harness::inference::ModelConfig {
            request_settings: Default::default(),
            catalog_provider: String::new(),
            provider_handle: frona::core::Handle::const_validated("fb2").into(),
            provider: "fb2".into(),
            model_id: "fb2-model".into(),
        },
    ];
    let metrics = test_metrics_ctx();

    let result = text_inference(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hi")],
        &metrics,
        &test_usage_ctx(),
    )
    .await
    .unwrap();

    assert_eq!(result, "fb2 ok");
}

/// A mock provider that sends tokens one-by-one with a delay between each,
/// simulating realistic LLM streaming behavior.
#[derive(Clone)]
struct StreamingMockProvider {
    tokens: Vec<String>,
    delay_between: std::time::Duration,
    call_count: Arc<std::sync::Mutex<usize>>,
}

impl StreamingMockProvider {
    fn new(tokens: Vec<&str>, delay: std::time::Duration) -> Self {
        Self {
            tokens: tokens.into_iter().map(String::from).collect(),
            delay_between: delay,
            call_count: Arc::new(std::sync::Mutex::new(0)),
        }
    }
}

#[async_trait::async_trait]
impl frona_harness::inference::provider::ModelProvider for StreamingMockProvider {
    async fn resolve(
        &self,
        model: &frona_harness::inference::ModelConfig,
    ) -> Result<frona_harness::inference::provider::ResolvedModel, InferenceError> {
        use futures::StreamExt;
        use rig_core::test_utils::{MockFrame, MockStreamEvent};
        let script = self.clone();
        Ok(frona_harness::inference::provider::ResolvedModel::new(
            helpers::rig::model(model.model_id.clone(), move |_, mode| {
                assert!(matches!(mode, rig_core::wire::Mode::Streaming));
                *script.call_count.lock().unwrap() += 1;
                let delay = script.delay_between;
                let tokens = futures::stream::iter(script.tokens.clone().into_iter().enumerate())
                    .then(move |(index, token)| async move {
                        if index != 0 {
                            tokio::time::sleep(delay).await;
                        }
                        Ok(MockFrame::Event(MockStreamEvent::text(token)))
                    });
                let final_frame = futures::stream::once(async {
                    Ok(MockFrame::Event(MockStreamEvent::final_response(
                        Default::default(),
                    )))
                });
                rig_core::driver::Opening::ready(rig_core::driver::Opened::new(
                    tokens.chain(final_frame),
                ))
            }),
        ))
    }
}

#[tokio::test]
async fn test_streaming_tokens_arrive_individually() {
    init_metrics();

    let tokens: Vec<&str> = vec![
        // Pass the adapter's initial tool-call detection buffer in the first
        // chunk, then verify every subsequent token reaches SSE incrementally.
        "This opening sentence is deliberately longer than sixty-four characters. Hello",
        " ",
        "world",
        ",",
        " ",
        "this",
        " ",
        "is",
        " ",
        "a",
        " ",
        "streaming",
        " ",
        "test",
        " ",
        "with",
        " ",
        "many",
        " ",
        "tokens",
    ];
    let provider = Arc::new(StreamingMockProvider::new(
        tokens.clone(),
        std::time::Duration::from_millis(10),
    ));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let handle = tokio::spawn(async move {
        run_tool_loop(
            &frona_harness::inference::ModelGroup {
                providers: registry.clone(),
                ..(model_group).clone()
            },
            "system",
            vec![RigMessage::user("hi")],
            &tool_registry,
            event_sender,
            cancel,
            &ctx,
            &metrics,
            &chat_service,
            "test-msg",
            None,
        )
        .await
    });

    // Collect token events with timestamps by polling the SSE receiver.
    // The dispatcher forwards pre-serialized SSE frames; we parse them back.
    let mut received: Vec<(String, std::time::Instant)> = Vec::new();
    let start = std::time::Instant::now();
    let deadline = start + std::time::Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(deadline.into(), sse_rx.recv()).await {
            Ok(Some(Ok(event))) => {
                if let Some(frame) = parse_sse_frame(event).await
                    && frame.event == "token"
                    && let Some(content) = frame.data["content"].as_str()
                {
                    received.push((content.to_string(), std::time::Instant::now()));
                }
            }
            Ok(Some(Err(_))) => continue,
            Ok(None) => break, // channel closed
            Err(_) => break,   // timeout
        }
    }

    let _ = handle.await;

    assert!(
        received.len() >= tokens.len(),
        "Expected at least {} text events, got {} — tokens are being batched",
        tokens.len(),
        received.len(),
    );

    // With 10ms delay per token, 20 tokens should take ~200ms.
    // If they all arrive within <50ms, something is batching them.
    let total_elapsed = received.last().unwrap().1.duration_since(start);
    assert!(
        total_elapsed.as_millis() >= 100,
        "All {} tokens arrived in {:?} — likely batched, expected spread over ~200ms",
        received.len(),
        total_elapsed,
    );

    // Check that consecutive tokens have reasonable gaps (not all arriving at once)
    let mut burst_count = 0;
    for window in received.windows(2) {
        let gap = window[1].1.duration_since(window[0].1);
        if gap.as_millis() < 2 {
            burst_count += 1;
        }
    }
    let burst_pct = (burst_count as f64 / (received.len() - 1) as f64) * 100.0;
    println!(
        "Streaming stats: {} tokens, {:.0}% arrived in bursts (<2ms gap), total time: {:?}",
        received.len(),
        burst_pct,
        total_elapsed,
    );

    assert!(
        burst_pct < 30.0,
        "{burst_pct:.0}% of tokens arrived in bursts — channel pipeline is batching"
    );
}

#[tokio::test]
async fn test_tool_loop_reasoning_in_completed_outcome() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::TextWithReasoning(
            "The answer is 42.".into(),
            "Let me think step by step...".into(),
        ),
    ]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("what is the meaning of life?")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::Completed {
            text, reasoning, ..
        } => {
            assert!(text.contains("The answer is 42."));
            let r = reasoning.expect("reasoning should be present");
            assert_eq!(r.content, "Let me think step by step...");
        }
        other => panic!("Expected Completed, got {other:?}"),
    }

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let frames = drain_sse_frames(&mut sse_rx).await;

    let saw_reasoning = frames
        .iter()
        .any(|f| f.event == "reasoning" && f.data["content"] == "Let me think step by step...");
    assert!(saw_reasoning, "Should emit reasoning SSE event");

    let saw_text = frames
        .iter()
        .any(|f| f.event == "token" && f.data["content"] == "The answer is 42.");
    assert!(saw_text, "Should emit token SSE event");
}

#[tokio::test]
async fn test_tool_loop_reasoning_with_tool_calls() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::ToolCalls(vec![(
            "c1".into(),
            "search".into(),
            serde_json::json!({"query": "test"}),
        )]),
        MockResponse::TextWithReasoning(
            "Found it.".into(),
            "Based on the search results...".into(),
        ),
    ]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockInternalTool::new(
        "search",
        vec!["search results".into()],
    )));
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("search for something")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::Completed {
            text, reasoning, ..
        } => {
            assert!(text.contains("Found it."));
            let r = reasoning.expect("reasoning should be present from last turn");
            assert_eq!(r.content, "Based on the search results...");
        }
        other => panic!("Expected Completed, got {other:?}"),
    }

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let frames = drain_sse_frames(&mut sse_rx).await;

    let saw_reasoning = frames.iter().any(|f| f.event == "reasoning");
    assert!(
        saw_reasoning,
        "Should emit reasoning SSE event after tool call"
    );
}

#[tokio::test]
async fn test_tool_loop_no_reasoning_when_absent() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::Text(
        "Plain text.".into(),
    )]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let tool_registry = AgentToolRegistry::empty();
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("hello")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::Completed { reasoning, .. } => {
            assert!(reasoning.is_none(), "No reasoning expected for plain text");
        }
        other => panic!("Expected Completed, got {other:?}"),
    }

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let frames = drain_sse_frames(&mut sse_rx).await;
    let saw_reasoning = frames.iter().any(|f| f.event == "reasoning");
    assert!(
        !saw_reasoning,
        "Should not emit reasoning event for plain text"
    );
}

#[tokio::test]
async fn test_tool_result_sse_includes_summary() {
    init_metrics();

    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::ToolCalls(vec![("c1".into(), "lookup".into(), serde_json::json!({}))]),
        MockResponse::Text("Done.".into()),
    ]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockInternalTool::new(
        "lookup",
        vec!["detailed result data here".into()],
    )));
    let (event_sender, mut sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let _outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("lookup something")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let frames = drain_sse_frames(&mut sse_rx).await;

    let tool_result_frame = frames
        .iter()
        .find(|f| f.event == "tool_result" && f.data["name"] == "lookup")
        .expect("Should emit tool_result event");

    assert!(
        tool_result_frame.data.get("summary").is_some(),
        "tool_result SSE should include summary field"
    );
    assert_eq!(
        tool_result_frame.data["summary"].as_str().unwrap(),
        "detailed result data here"
    );
}

#[tokio::test]
async fn test_tool_loop_deduplicates_attachments_before_lifecycle_return() {
    init_metrics();

    let attachment = frona::storage::Attachment {
        filename: "report.md".to_string(),
        content_type: "text/markdown".to_string(),
        size_bytes: 1234,
        owner: "agent:test".to_string(),
        path: "report.md".to_string(),
        url: None,
    };

    // The completion event takes the early lifecycle return that used to skip
    // bottom-of-loop attachment deduplication.
    let provider = Arc::new(MockModelProvider::new(vec![MockResponse::ToolCalls(vec![
        ("c1".into(), "produce_file".into(), serde_json::json!({})),
        ("c2".into(), "complete_task".into(), serde_json::json!({})),
    ])]));
    let registry = test_providers("mock", provider);
    let model_group = test_model_group();
    let mut tool_registry = AgentToolRegistry::empty();
    tool_registry.register(Arc::new(MockAttachmentTool::new(
        "produce_file",
        attachment.clone(),
    )));
    tool_registry.register(Arc::new(
        MockAttachmentTool::new("complete_task", attachment.clone()).with_task_event(
            frona::inference::tool_call::TaskEvent::Completion {
                task_id: "task-1".into(),
                chat_id: Some("chat-1".into()),
                status: frona::agent::task::models::TaskStatus::Completed,
                summary: Some("done".into()),
                deliverables: vec![attachment],
            },
        ),
    ));
    let (event_sender, _sse_rx, _broadcast) = test_event_sender().await;
    let cancel = CancellationToken::new();
    let ctx = mock_context();
    let metrics = test_metrics_ctx();
    let chat_service = test_chat_service_for_turn("test-msg").await;

    let outcome = run_tool_loop(
        &frona_harness::inference::ModelGroup {
            providers: registry.clone(),
            ..(model_group).clone()
        },
        "system",
        vec![RigMessage::user("produce and complete")],
        &tool_registry,
        event_sender,
        cancel,
        &ctx,
        &metrics,
        &chat_service,
        "test-msg",
        None,
    )
    .await
    .unwrap();

    match outcome {
        ToolLoopOutcome::Completed { attachments, .. } => {
            assert_eq!(
                attachments.len(),
                1,
                "Same attachment from two tools should be deduplicated, got {} attachments",
                attachments.len()
            );
            assert_eq!(attachments[0].path, "report.md");
        }
        other => panic!("Expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn tool_instructions_leave_system_stable_and_replay_the_exact_live_tail() {
    use frona::inference::conversation::{
        ConversationBuilder, ConversationContext, DefaultConversationBuilder,
    };
    use frona::tool::{AgentTool, InferenceContext, ToolDefinition, ToolOutput};
    struct Instructions(&'static str);
    #[async_trait::async_trait]
    impl AgentTool for Instructions {
        fn name(&self) -> &str {
            self.0
        }
        fn definitions(&self) -> Vec<ToolDefinition> {
            vec![ToolDefinition {
                id: self.0.into(),
                provider_id: String::new(),
                description: self.0.into(),
                parameters: serde_json::json!({"type":"object"}),
            }]
        }
        async fn execute(
            &self,
            _: &str,
            _: serde_json::Value,
            _: &InferenceContext,
        ) -> Result<ToolOutput, AppError> {
            Ok(ToolOutput::text("result")
                .with_system_prompt(format!("instructions for {}", self.0)))
        }
    }
    let db = surrealdb::Surreal::new::<surrealdb::engine::local::Mem>(())
        .await
        .unwrap();
    frona::db::init::setup_schema(&db).await.unwrap();
    let fixture = helpers::app_state::build(&db).await;
    let state = &fixture.state;
    let provider = Arc::new(MockModelProvider::new(vec![
        MockResponse::Content(
            [("a", "first"), ("b", "second")]
                .into_iter()
                .map(|(id, name)| {
                    rig_core::completion::AssistantContent::ToolCall(
                        rig_core::completion::message::ToolCall::from_wire(
                            id,
                            rig_core::completion::message::ToolFunction::new(
                                name.try_into().unwrap(),
                                serde_json::json!({}),
                            ),
                        ),
                    )
                })
                .collect(),
        ),
        MockResponse::Text("done".into()),
    ]));
    let mut tools = AgentToolRegistry::empty();
    tools.register(Arc::new(Instructions("first")));
    tools.register(Arc::new(Instructions("second")));
    let (events, _, _) = test_event_sender().await;
    let ctx = mock_context();
    let group = frona_harness::inference::ModelGroup {
        providers: test_providers("mock", provider.clone()),
        ..test_model_group()
    };
    seed_tool_turn(&db, &ctx, "response").await;
    run_tool_loop(
        &group,
        "standing system",
        vec![RigMessage::user("input")],
        &tools,
        events,
        CancellationToken::new(),
        &ctx,
        &state.usage_service,
        &state.chat_service,
        "response",
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        provider.system_prompts(),
        vec!["standing system", "standing system"]
    );
    let calls = state
        .chat_service
        .get_tool_calls_by_message("response")
        .await
        .unwrap();
    let message = state
        .chat_service
        .find_message("response")
        .await
        .unwrap()
        .unwrap();
    let replay = DefaultConversationBuilder {
        user_service: state.user_service.clone(),
        agent_service: state.agent_service.clone(),
        storage_service: state.storage_service.clone(),
    }
    .build(
        &[message],
        &calls,
        &ConversationContext {
            agent_id: "test-agent".into(),
            user_id: "test-user".into(),
            model_config: group.main.clone(),
        },
        None,
    )
    .await;
    let live = provider.histories()[1].clone();
    let mut replay_request = vec![RigMessage::user("input")];
    replay_request.extend(replay.history.clone());
    helpers::provider::invoke(
        provider.clone(),
        &group.main,
        frona_harness::inference::ModelRequest {
            system: "standing system".into(),
            messages: replay_request,
            tools: provider.tool_histories()[1].clone(),
            schema: None,
            max_tokens: None,
            temperature: None,
        },
        None,
    )
    .await
    .unwrap();
    // Compare both requests at the same native boundary, including the stored
    // assistant origin, stop reason, tool IDs, and ordered instruction content.
    assert_eq!(provider.last_history(), live);
    assert_eq!(
        replay.history[2],
        RigMessage::user("instructions for first")
    );
    assert_eq!(
        replay.history[3],
        RigMessage::user("instructions for second")
    );
}

#[tokio::test]
async fn persistent_calls_share_admission_and_report_each_proposal() {
    use frona::inference::InferenceRequest;
    use frona::inference::RuntimeControls;
    use frona::inference::inference;
    use frona_harness::harness::budget::BudgetLimits;
    use frona_harness::harness::budget::DefaultBudget;
    use frona_harness::harness::execution::ExecutionStop;
    use frona_harness::harness::report::FailureKind;
    use frona_harness::harness::report::RunOutcome;
    for (model_limit, tool_limit, token_limit, expected_models, expected_tools) in [
        (Some(0), None, None, 0, 0),
        (None, Some(1), None, 1, 1),
        (None, None, Some(1), 1, 0),
    ] {
        let provider = Arc::new(MockModelProvider::new(vec![MockResponse::ToolCalls(vec![
            ("same-id".into(), "search".into(), serde_json::json!({})),
            ("same-id".into(), "search".into(), serde_json::json!({})),
        ])]));
        let model_group = frona_harness::inference::ModelGroup {
            providers: test_providers("mock", provider.clone()),
            ..test_model_group()
        };
        let budget = Arc::new(DefaultBudget::new(BudgetLimits {
            model_attempts: model_limit,
            tool_calls: tool_limit,
            tokens: token_limit,
            ..BudgetLimits::unlimited()
        }));
        let controls = RuntimeControls::new(budget.clone());
        let report = controls.report();
        let mut tools = AgentToolRegistry::empty();
        tools.register(Arc::new(MockInternalTool::new(
            "search",
            vec!["first".into(), "second".into()],
        )));
        let service = test_chat_service_for_turn("test-msg").await;
        let outcome = inference(
            InferenceRequest {
                input_token_estimate: None,
                model_group,
                system_prompt: "system".into(),
                history: vec![RigMessage::user("search")],
                tool_registry: tools,
                ctx: mock_context(),
                cancel_token: CancellationToken::new(),
                chat_service: service.clone(),
                message_id: "test-msg".into(),
                usage_service: test_metrics_ctx(),
            },
            &controls,
        )
        .await
        .unwrap();
        assert!(
            matches!(
                outcome,
                ToolLoopOutcome::Incomplete {
                    reason: ExecutionStop::BudgetExhausted(_),
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(provider.calls(), expected_models);
        assert_eq!(
            service
                .get_tool_calls_by_message("test-msg")
                .await
                .unwrap()
                .len(),
            expected_tools
        );
        assert_eq!(budget.snapshot().tool_calls, expected_tools as u64);
        let report = report.snapshot();
        assert!(matches!(
            report.outcome,
            Some(RunOutcome::Incomplete {
                kind: FailureKind::Budget,
                ..
            })
        ));
        assert_eq!(report.attempts.len(), expected_models);
        assert_eq!(
            report.actions.iter().filter(|a| a.started).count(),
            expected_tools
        );
        if expected_models != 0 {
            assert_eq!(report.actions.len(), 2);
            assert_ne!(report.actions[0].position, report.actions[1].position);
        }
    }
}

#[tokio::test]
async fn persistent_turn_cap_is_incomplete_but_does_not_disable_no_tool_requests() {
    for (with_tools, turns, expected_calls) in [(true, 0, 0), (true, 1, 1), (false, 0, 1)] {
        let response = if with_tools {
            MockResponse::ToolCalls(vec![("c".into(), "search".into(), serde_json::json!({}))])
        } else {
            MockResponse::Text("done".into())
        };
        let provider = Arc::new(MockModelProvider::new(vec![response]));
        let mut group = test_model_group();
        group.providers = test_providers("mock", provider.clone());
        group.inference.max_tool_turns = turns;
        let mut tools = AgentToolRegistry::empty();
        if with_tools {
            tools.register(Arc::new(MockInternalTool::new(
                "search",
                vec!["result".into()],
            )));
        }
        let ctx = mock_context();
        let outcome = run_tool_loop(
            &group,
            "system",
            vec![RigMessage::user("input")],
            &tools,
            ctx.event_tx.clone(),
            CancellationToken::new(),
            &ctx,
            &test_metrics_ctx(),
            &test_chat_service_for_turn("test-msg").await,
            "test-msg",
            None,
        )
        .await
        .unwrap();
        assert_eq!(provider.calls(), expected_calls);
        if with_tools {
            assert!(
                matches!(outcome, ToolLoopOutcome::Incomplete { .. }),
                "{outcome:?}"
            );
        } else {
            assert!(matches!(outcome, ToolLoopOutcome::Completed { text, .. } if text == "done"));
        }
    }
}

#[tokio::test]
async fn unexpected_submit_is_paired_without_acceptance_or_tool_allowance() {
    use frona::inference::InferenceRequest;
    use frona::inference::RuntimeControls;
    use frona::inference::inference;
    use frona_harness::conversation::ActionKind;
    use frona_harness::harness::budget::BudgetLimits;
    use frona_harness::harness::budget::DefaultBudget;
    use frona_harness::harness::report::ActionOutcome;
    for mixed in [false, true] {
        let mut calls = vec![(
            "submit-id".into(),
            "submit".into(),
            serde_json::json!({"untrusted":"answer"}),
        )];
        if mixed {
            calls.push(("ordinary-id".into(), "search".into(), serde_json::json!({})));
        }
        let provider = Arc::new(MockModelProvider::new(vec![
            MockResponse::ToolCalls(calls),
            MockResponse::Text("repaired text".into()),
        ]));
        let mut tools = AgentToolRegistry::empty();
        if mixed {
            tools.register(Arc::new(MockInternalTool::new(
                "search",
                vec!["result".into()],
            )));
        }
        let budget = Arc::new(DefaultBudget::new(BudgetLimits {
            tool_calls: Some(u64::from(mixed)),
            ..BudgetLimits::unlimited()
        }));
        let controls = RuntimeControls::new(budget.clone());
        let report = controls.report();
        let service = test_chat_service_for_turn("test-msg").await;
        let result = inference(
            InferenceRequest {
                input_token_estimate: None,
                model_group: frona_harness::inference::ModelGroup {
                    providers: test_providers("mock", provider.clone()),
                    ..test_model_group()
                },
                system_prompt: "system".into(),
                history: vec![RigMessage::user("input")],
                tool_registry: tools,
                ctx: mock_context(),
                cancel_token: CancellationToken::new(),
                chat_service: service.clone(),
                message_id: "test-msg".into(),
                usage_service: test_metrics_ctx(),
            },
            &controls,
        )
        .await
        .unwrap();
        assert!(
            matches!(result, ToolLoopOutcome::Completed { text, .. } if text == "repaired text")
        );
        assert_eq!(provider.calls(), 2);
        assert_eq!(budget.snapshot().tool_calls, u64::from(mixed));
        let records = service.get_tool_calls_by_message("test-msg").await.unwrap();
        assert_eq!(records.len(), 1 + usize::from(mixed));
        let rejected = records.iter().find(|call| call.name == "submit").unwrap();
        assert!(!rejected.success);
        assert!(rejected.result.contains("not offered"));
        let report = report.snapshot();
        let action = report
            .actions
            .iter()
            .find(|action| action.kind == ActionKind::Submission)
            .unwrap();
        assert_eq!(action.outcome, Some(ActionOutcome::Rejected));
        assert!(!action.started);
        assert!(
            serde_json::to_string(&provider.histories()[1])
                .unwrap()
                .contains("not offered")
        );
    }
}

#[tokio::test]
async fn wait_in_a_later_turn_observes_the_original_execution_id() {
    poll_build(false).await;
}

#[tokio::test]
async fn approval_from_a_finished_turn_belongs_to_the_poll() {
    poll_build(true).await;
}

async fn poll_build(approval: bool) {
    use frona::tool::{AgentTool, InferenceContext, ToolDefinition, ToolOutput};
    struct Build(tokio::sync::Notify, bool);
    #[async_trait::async_trait]
    impl AgentTool for Build {
        fn name(&self) -> &str {
            if self.1 { "ask_user_question" } else { "build" }
        }
        fn definitions(&self) -> Vec<ToolDefinition> {
            MockInternalTool::new(self.name(), vec![]).definitions()
        }
        async fn execute(
            &self,
            _: &str,
            _: serde_json::Value,
            _: &InferenceContext,
        ) -> Result<ToolOutput, AppError> {
            self.0.notified().await;
            if self.1 {
                return Ok(
                    ToolOutput::text("Deploy?").with_hitl(frona::inference::Hitl {
                        request_id: None,
                        prompt: "Deploy?".into(),
                        url: String::new(),
                        request: frona::inference::HitlRequest::Question {
                            options: vec!["yes".into()],
                        },
                        status: frona::inference::tool_call::ToolStatus::Pending,
                        response: None,
                        delivery: None,
                    }),
                );
            }
            Ok(
                ToolOutput::text("compiler finished").with_attachment(frona::storage::Attachment {
                    owner: "agent".into(),
                    path: "build.log".into(),
                    filename: "build.log".into(),
                    content_type: "text/plain".into(),
                    size_bytes: 1,
                    url: None,
                }),
            )
        }
    }
    let build = Arc::new(Build(tokio::sync::Notify::new(), approval));
    let mut tools = AgentToolRegistry::empty();
    tools.register(build.clone());
    let ctx = mock_context();
    let db = surrealdb::Surreal::new::<surrealdb::engine::local::Mem>(())
        .await
        .unwrap();
    frona::db::init::setup_schema(&db).await.unwrap();
    let fixture = helpers::app_state::build(&db).await;
    seed_tool_turn(&db, &ctx, "first").await;
    let service = fixture.state.chat_service.clone();
    let usage = test_metrics_ctx();
    let mut id = String::new();
    for phase in 0..if approval { 4 } else { 3 } {
        let message_id = if phase == 0 {
            "first".to_owned()
        } else {
            service
                .create_executing_agent_message(&ctx.chat.as_ref().unwrap().id, &ctx.agent.id)
                .await
                .unwrap()
                .id
        };
        let (name, args) = if phase == 0 {
            (build.name(), serde_json::json!({}))
        } else {
            ("wait", serde_json::json!({"id": id}))
        };
        let provider = Arc::new(MockModelProvider::new(vec![
            MockResponse::ToolCalls(vec![(format!("call-{phase}"), name.into(), args)]),
            MockResponse::Text("done".into()),
        ]));
        let mut group = test_model_group();
        group.providers = test_providers("mock", provider.clone());
        if phase == 2 {
            build.0.notify_one();
        }
        let controls = frona::inference::RuntimeControls::default();
        if phase < 2 {
            controls.steering_token().cancel();
        }
        if phase == 1 {
            tools = AgentToolRegistry::empty();
        }
        let outcome = frona::inference::tool_loop::run_tool_loop_controlled(
            &group,
            "system",
            vec![RigMessage::user("observe")],
            &tools,
            ctx.event_tx.clone(),
            &ctx,
            &usage,
            &service,
            &message_id,
            None,
            &controls,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let message = service
            .get_message(&ctx.user.id, &message_id)
            .await
            .unwrap();
        if approval && phase == 2 {
            let ToolLoopOutcome::ExternalToolPending { tool_calls, .. } = outcome else {
                panic!("expected approval")
            };
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].message_id, message_id);
            assert_ne!(tool_calls[0].id, id);
            assert_eq!(provider.calls(), 1);
            service
                .pause_agent_message(
                    message,
                    frona::inference::tool_loop::PauseReason::Hitl,
                    tool_calls.clone(),
                )
                .await
                .unwrap();
            let resolved = fixture
                .state
                .harness
                .resolve_and_resume(
                    &tool_calls[0].id,
                    frona::inference::HitlResponse::Choice("deployed".into()),
                )
                .await
                .unwrap();
            assert!(
                matches!(resolved,frona::inference::ResolveOutcome::Resolved {message_id: resumed,should_resume:true,..} if resumed == message_id)
            );
            continue;
        }
        // Compare the tool suffix actually sent to the model with the projection
        // of this same segment read from the database.
        use frona::inference::conversation::{
            ConversationBuilder, ConversationContext, DefaultConversationBuilder,
        };
        let restored_calls = service
            .get_tool_calls_by_message(&message_id)
            .await
            .unwrap();
        let restored = DefaultConversationBuilder {
            user_service: fixture.state.user_service.clone(),
            storage_service: fixture.state.storage_service.clone(),
            agent_service: fixture.state.agent_service.clone(),
        }
        .build(
            std::slice::from_ref(&message),
            &restored_calls,
            &ConversationContext {
                user_id: ctx.user.id.clone(),
                agent_id: ctx.agent.id.clone(),
                model_config: group.main.clone(),
            },
            None,
        )
        .await;
        let sent = provider.last_history();
        assert_eq!(&sent[sent.len() - 2..], restored.history.as_slice());
        service.complete_agent_message(message).await.unwrap();
        assert_eq!(provider.calls(), 2);
        let calls = service
            .get_tool_calls_by_message(&message_id)
            .await
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].provider_call_id, format!("call-{phase}"));
        if phase == 0 {
            id = calls[0].id.clone();
        } else {
            assert_ne!(calls[0].id, id);
        }
        if phase == 3 {
            assert_eq!(calls[0].result, "deployed");
            assert!(calls[0].hitl.is_none());
        } else if phase == 2 {
            assert_eq!(calls[0].result, "compiler finished");
            let original = service.get_message(&ctx.user.id, "first").await.unwrap();
            assert_eq!(original.attachments.len(), 1);
            assert_eq!(original.attachments[0].path, "build.log");
            assert!(
                service
                    .get_message(&ctx.user.id, &message_id)
                    .await
                    .unwrap()
                    .attachments
                    .is_empty()
            );
        } else {
            let result: serde_json::Value = serde_json::from_str(&calls[0].result).unwrap();
            assert_eq!(
                result,
                serde_json::json!({"status":"running","execution_id":id})
            );
        }
    }
    assert!(
        service
            .get_tool_call(&id)
            .await
            .unwrap()
            .unwrap()
            .result
            .contains("running")
    );
}
