use crate::inference::{
    Handle,
    config::{AdapterId, InferenceConfig, ModelGroupConfig, ModelProviderConfig},
};
use crate::inference::{
    config::ModelRegistryConfig,
    protocol::parameters::{WireParameters, merge_json},
    provider::{
        InferenceCounter, ModelConfig, ModelProvider,
        platform::{ProviderPlatform, build_provider},
    },
};
use rig_core::completion::{Message, ToolDefinition};
use serde_json::{Value, json};
use std::sync::Arc;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

fn setup(brand: &str, endpoint: &str, settings: Value) -> (Arc<dyn ModelProvider>, ModelConfig) {
    let handle = Handle::try_new("account").unwrap();
    let connection = ModelProviderConfig {
        provider: Some(brand.into()),
        adapter: if brand == "custom-brand" {
            Some(AdapterId::Openai)
        } else {
            None
        },
        api_key: Some("fixture-key".into()),
        base_url: Some(endpoint.into()),
        ..Default::default()
    };
    let mut config = json!({"provider":"account","model":"test-model"});
    merge_json(&mut config, settings);
    let config: ModelGroupConfig = serde_json::from_value(config).unwrap();
    let resolved = ProviderPlatform::resolve(&handle, &connection).unwrap();
    let provider = build_provider(&resolved, &connection, &InferenceCounter::default()).unwrap();
    let groups = ModelRegistryConfig {
        providers: [(handle, connection)].into(),
        models: [("test".into(), config)].into(),
        skip_auto_discover: true,
    }
    .parse_model_groups(&InferenceConfig::default(), Default::default())
    .unwrap();
    (provider.model, groups["test"].main.clone())
}

async fn invoke(
    provider: Arc<dyn ModelProvider>,
    model: &ModelConfig,
    request: crate::inference::ModelRequest,
    tokens: Option<tokio::sync::mpsc::Sender<crate::inference::provider::StreamToken>>,
) -> Result<crate::inference::ModelOutput, crate::inference::InferenceError> {
    use crate::inference::ModelAdapter;
    crate::inference::provider::RigModelAdapter::new(provider, model.clone())
        .generate(request, tokens)
        .await
}

async fn capture(provider: Arc<dyn ModelProvider>, model: &ModelConfig, stream: bool) {
    // A deliberate HTTP error lets every native serializer be exercised without
    // inventing a shared response dialect. The server still captures the body.
    let max_tokens = model.request_settings.max_tokens.or(Some(123));
    let temperature = model.request_settings.temperature.or(Some(0.2));
    let result = if stream {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        invoke(
            provider.clone(),
            model,
            crate::inference::ModelRequest {
                system: ("system").into(),
                messages: vec![Message::user("hello")],
                tools: vec![],
                schema: None,
                max_tokens,
                temperature,
            },
            Some(tx),
        )
        .await
    } else {
        invoke(
            provider.clone(),
            model,
            crate::inference::ModelRequest {
                system: ("system").into(),
                messages: vec![Message::user("hello")],
                tools: vec![],
                schema: None,
                max_tokens,
                temperature,
            },
            None,
        )
        .await
    };
    assert!(result.is_err(), "fixture intentionally returns HTTP 502");
}

#[tokio::test]
async fn openai_defaults_to_responses_with_reasoning_and_tools() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let (provider, model) = setup(
        "openai",
        &server.uri(),
        json!({"model":"gpt-5.6-luna","reasoning_effort":"medium"}),
    );
    for stream in [false, true] {
        let tools = vec![ToolDefinition {
            annotations: Default::default(),
            name: "lookup".try_into().unwrap(),
            description: "Look up a value".into(),
            parameters: json!({"type":"object","properties":{}}),
        }];
        let history = vec![Message::user("hello")];
        let result = if stream {
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            invoke(
                provider.clone(),
                &model,
                crate::inference::ModelRequest {
                    system: ("system").into(),
                    messages: history,
                    tools,
                    schema: None,
                    max_tokens: None,
                    temperature: None,
                },
                Some(tx),
            )
            .await
        } else {
            invoke(
                provider.clone(),
                &model,
                crate::inference::ModelRequest {
                    system: ("system").into(),
                    messages: history,
                    tools,
                    schema: None,
                    max_tokens: None,
                    temperature: None,
                },
                None,
            )
            .await
        };
        assert!(result.is_err(), "fixture intentionally returns HTTP 502");
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.url.path(), "/responses");
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["model"], "gpt-5.6-luna");
        assert_eq!(body["reasoning"]["effort"], "medium");
        assert_eq!(body["tools"][0]["name"], "lookup");
        assert!(body.get("reasoning_effort").is_none());
    }
}

#[tokio::test]
async fn request_overrides_reach_normal_streaming_and_structured_wire_bodies() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let (provider, model) = setup(
        "openai",
        &server.uri(),
        json!({"api":"completions","max_tokens":8192,"temperature":0.7}),
    );
    let normal = invoke(
        provider.clone(),
        &model,
        crate::inference::ModelRequest {
            system: ("system").into(),
            messages: vec![Message::user("title")],
            tools: vec![],
            schema: None,
            max_tokens: Some(1024),
            temperature: Some(0.0),
        },
        None,
    );
    let structured = invoke(
        provider.clone(),
        &model,
        crate::inference::ModelRequest {
            system: ("system").into(),
            messages: vec![Message::user("title")],
            tools: vec![],
            schema: Some(json!({"type":"object","properties":{"title":{"type":"string"}}})),
            max_tokens: Some(1024),
            temperature: Some(0.0),
        },
        None,
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    let streaming = invoke(
        provider.clone(),
        &model,
        crate::inference::ModelRequest {
            system: ("system").into(),
            messages: vec![Message::user("title")],
            tools: vec![],
            schema: None,
            max_tokens: Some(1024),
            temperature: Some(0.0),
        },
        Some(tx),
    );
    let _ = tokio::join!(normal, structured, streaming);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests {
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["max_completion_tokens"], 1024);
        assert_eq!(body["temperature"], 0.0);
    }
    let _ = invoke(
        provider.clone(),
        &model,
        crate::inference::ModelRequest {
            system: ("system").into(),
            messages: vec![Message::user("later")],
            tools: vec![],
            schema: None,
            max_tokens: None,
            temperature: None,
        },
        None,
    )
    .await;
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests.last().unwrap().body_json().unwrap();
    assert_eq!(body["max_completion_tokens"], 8192);
    assert_eq!(body["temperature"], 0.7);
}

#[tokio::test]
async fn final_http_bodies_all_existing_adapters_normal_and_streaming() {
    for brand in [
        "openai",
        "anthropic",
        "ollama",
        "groq",
        "openrouter",
        "deepseek",
        "google",
        "cohere",
        "mistral",
        "perplexity",
        "togetherai",
        "xai",
        "hyperbolic",
        "moonshotai",
        "mira",
        "galadriel",
        "huggingface",
        "custom-brand",
        "kimi-for-coding",
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let (provider, model) = setup(
            brand,
            &server.uri(),
            json!({"max_tokens":321,"temperature":0.3,"extra_params":{"fixture":{"nullable":null,"array":[1,"x",false]},"literal.dot":true}}),
        );
        for stream in [false, true] {
            capture(provider.clone(), &model, stream).await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            2,
            "{brand}: both native serializers must send"
        );
        for request in requests {
            let body: Value = request.body_json().unwrap();
            assert_eq!(
                body["fixture"],
                json!({"nullable":null,"array":[1,"x",false]}),
                "{brand}: {body}"
            );
            assert_eq!(body["literal.dot"], true, "{brand}");
            let (max, temp) = match brand {
                "openai" => ("/max_output_tokens", "/temperature"),
                "galadriel" | "custom-brand" => ("/max_completion_tokens", "/temperature"),
                "google" => (
                    "/generationConfig/maxOutputTokens",
                    "/generationConfig/temperature",
                ),
                "ollama" => ("/options/num_predict", "/options/temperature"),
                _ => ("/max_tokens", "/temperature"),
            };
            assert_eq!(body.pointer(max), Some(&json!(321)), "{brand}: {body}");
            assert_eq!(body.pointer(temp), Some(&json!(0.3)), "{brand}: {body}");
            if brand == "xai" || brand == "huggingface" {
                assert!(
                    request.url.path().ends_with("/chat/completions"),
                    "{brand}: {}",
                    request.url
                );
                assert!(body["messages"].is_array());
                assert!(body.get("input").is_none());
            }
        }
    }
}

#[tokio::test]
async fn responses_typed_nested_merge_overrides_and_explicit_null_reach_http() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let (provider, model) = setup(
        "openai",
        &server.uri(),
        json!({"api":"responses","reasoning_effort":"high","max_tokens":123,"temperature":0.5,"extra_params":{"reasoning":{"summary":"detailed","effort":"low"},"temperature":null,"include":["reasoning.encrypted_content"]}}),
    );
    let plan = WireParameters::prepare(&model, None, None, false).unwrap();
    assert_eq!(plan.overrides.len(), 2);
    assert!(
        plan.overrides
            .iter()
            .any(|entry| entry.config_path.ends_with(".reasoning_effort")
                && entry.wire_path == ["reasoning", "effort"])
    );
    assert!(
        plan.overrides
            .iter()
            .any(|entry| entry.config_path.ends_with(".temperature")
                && entry.wire_path == ["temperature"])
    );
    for stream in [false, true] {
        capture(provider.clone(), &model, stream).await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: Value = request.body_json().unwrap();
        assert_eq!(
            body["reasoning"],
            json!({"effort":"low","summary":"detailed"})
        );
        assert_eq!(body["temperature"], Value::Null);
        assert!(body.get("temperature").is_some());
        assert_eq!(body["max_output_tokens"], 123);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(body.get("reasoning_effort").is_none());
    }
}

#[tokio::test]
async fn common_parameters_are_rig_inputs_not_post_serialization_overrides() {
    for brand in ["google", "ollama", "openai", "anthropic"] {
        let (_, model) = setup(
            brand,
            "http://localhost",
            json!({"max_tokens":321,"temperature":0.3}),
        );
        let plan = WireParameters::prepare(&model, Some(100), Some(0.1), false).unwrap();
        assert_eq!(plan.request.max_tokens, Some(100));
        assert_eq!(plan.request.temperature, Some(0.1));
        // There is no SDK body here: common fields must not be reconstructed by apply().
        let mut body = json!({});
        plan.apply(&mut body);
        assert_eq!(body, json!({}), "{brand}");
    }
}

#[tokio::test]
async fn ancestor_raw_override_keeps_detailed_diagnostics() {
    let (_, model) = setup(
        "google",
        "http://localhost",
        json!({
            "max_tokens":321,"temperature":0.3,"top_p":0.8,
            "extra_params":{"generationConfig":null}
        }),
    );
    let plan = WireParameters::prepare(&model, None, None, false).unwrap();
    assert_eq!(plan.overrides.len(), 3);
    for entry in &plan.overrides {
        assert_eq!(entry.wire_path[0], "generationConfig");
    }
    let mut body = json!({"generationConfig":{"maxOutputTokens":321,"temperature":0.3,"topP":0.8}});
    plan.apply(&mut body);
    assert_eq!(body, json!({"generationConfig":null}));
}

#[tokio::test]
async fn responses_preserve_native_aliases_and_unrecognized_reasoning_values() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let (provider, model) = setup(
        "openai",
        &server.uri(),
        json!({
            "api":"responses","max_tokens":100,"max_completion_tokens":200,
            "top_p":0.8,"top_logprobs":3,"reasoning_effort":"future-effort"
        }),
    );
    for stream in [false, true] {
        capture(provider.clone(), &model, stream).await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["max_output_tokens"], 200);
        assert_eq!(body["top_p"], 0.8);
        assert_eq!(body["top_logprobs"], 3);
        assert_eq!(body["reasoning"]["effort"], "future-effort");
    }
}

#[test]
fn recursive_merge_replaces_arrays_null_and_scalars() {
    let mut body = json!({"nested":{"a":1,"b":2},"array":[1,2],"object":{"a":1},"null":1});
    merge_json(
        &mut body,
        json!({"nested":{"a":3},"array":[9],"object":false,"null":null}),
    );
    assert_eq!(
        body,
        json!({"nested":{"a":3,"b":2},"array":[9],"object":false,"null":null})
    );
}

#[tokio::test]
async fn reserved_fields_and_structured_ancestors_reject_before_http() {
    let server = MockServer::start().await;
    for (brand, protocol, extras) in [
        (
            "openai",
            "completions",
            vec![
                json!({"model":null}),
                json!({"messages":[]}),
                json!({"tools":[]}),
                json!({"stream":false}),
                json!({"stream_options":null}),
            ],
        ),
        (
            "openai",
            "responses",
            vec![
                json!({"input":[]}),
                json!({"instructions":"bad"}),
                json!({"previous_response_id":"bad"}),
            ],
        ),
        (
            "google",
            "google-generate-content",
            vec![json!({"contents":[]}), json!({"systemInstruction":null})],
        ),
    ] {
        let (provider, model) = setup(brand, &server.uri(), json!({"api":protocol}));
        for extra in extras {
            let mut model = model.clone();
            model.request_settings.extra_params = extra.as_object().unwrap().clone();
            let err = invoke(
                provider.clone(),
                &model,
                crate::inference::ModelRequest {
                    system: ("sys").into(),
                    messages: vec![Message::user("hi")],
                    tools: vec![],
                    schema: None,
                    max_tokens: None,
                    temperature: None,
                },
                None,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("extra_params.") && err.contains("reserved"),
                "{err}"
            );
        }
    }
    for (brand, settings, extra) in [
        ("openai", json!({"api":"responses"}), json!({"text":null})),
        ("openai", json!({}), json!({"tool_choice":"none"})),
        ("google", json!({}), json!({"generationConfig":[]})),
        ("ollama", json!({}), json!({"format":{}})),
    ] {
        let (provider, mut model) = setup(brand, &server.uri(), settings);
        model.request_settings.extra_params = extra.as_object().unwrap().clone();
        let err = invoke(
            provider.clone(),
            &model,
            crate::inference::ModelRequest {
                system: ("sys").into(),
                messages: vec![Message::user("hi")],
                tools: vec![],
                schema: Some(json!({"type":"object"})),
                max_tokens: None,
                temperature: None,
            },
            None,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("reserved"), "{err}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn native_typed_settings_survive_rig_serialization() {
    for (brand, settings, expected) in [
        (
            "google",
            json!({"top_p":0.8,"thinking_config":{"thinking_budget":100,"include_thoughts":true},"extra_params":{"generationConfig":{"thinkingConfig":{"fixture":true}}}}),
            json!({"topP":0.8,"thinkingConfig":{"thinkingBudget":100,"includeThoughts":true,"fixture":true}}),
        ),
        (
            "ollama",
            json!({"think":true,"num_ctx":8000,"top_k":3,"extra_params":{"options":{"top_k":4,"stop":["END"]}}}),
            json!({"num_ctx":8000,"top_k":4,"stop":["END"]}),
        ),
        (
            "anthropic",
            json!({"thinking":{"type":"enabled","budget_tokens":100},"extra_params":{"thinking":{"budget_tokens":200}}}),
            json!({"type":"enabled","budget_tokens":200}),
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let (provider, model) = setup(brand, &server.uri(), settings);
        for stream in [false, true] {
            capture(provider.clone(), &model, stream).await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests {
            let body: Value = request.body_json().unwrap();
            let native = match brand {
                "google" => &body["generationConfig"],
                "ollama" => &body["options"],
                _ => &body["thinking"],
            };
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&native[key], value, "{brand}: {body}");
            }
            if brand == "google" {
                assert!(body.get("thinking_config").is_none());
            }
            if brand == "ollama" {
                assert_eq!(body["think"], true);
                assert!(body.get("num_ctx").is_none());
            }
        }
    }
}

#[test]
fn unsupported_settings_report_configuration_paths() {
    let registry = ModelRegistryConfig {
        providers: [(
            Handle::const_validated("account"),
            ModelProviderConfig {
                provider: Some("openai".into()),
                ..Default::default()
            },
        )]
        .into(),
        models: [(
            "test".into(),
            serde_json::from_value(
                json!({"provider":"account","model":"test","api":"responses","seed":42}),
            )
            .unwrap(),
        )]
        .into(),
        skip_auto_discover: true,
    };
    let error = registry
        .parse_model_groups(&InferenceConfig::default(), Default::default())
        .unwrap_err()
        .to_string();
    assert!(error.contains("models.test.seed"), "{error}");
    for settings in [
        json!({"thinking":{"type":"enabled","budget_toknes":42}}),
        json!({"thinking_config":{"thinking_budget":42,"include_thougths":true}}),
    ] {
        let mut config = json!({"provider":"account","model":"test"});
        merge_json(&mut config, settings);
        assert!(serde_json::from_value::<ModelGroupConfig>(config).is_err());
    }
}

#[tokio::test]
async fn structured_and_tool_calls_keep_envelope_and_custom_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"id":"test","object":"chat.completion","created":1,"model":"test-model","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call1","type":"function","function":{"name":"submit","arguments":"{\"ok\":true}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}))).mount(&server).await;
    let (provider, model) = setup(
        "openai",
        &server.uri(),
        json!({"api":"completions","extra_params":{"service_tier":"priority"}}),
    );
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"]});
    let result = invoke(
        provider.clone(),
        &model,
        crate::inference::ModelRequest {
            system: ("sys").into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            schema: Some(schema.clone()),
            max_tokens: None,
            temperature: None,
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.structured, Some(json!({"ok":true})));
    let tools = vec![ToolDefinition {
        annotations: Default::default(),
        name: "lookup".try_into().unwrap(),
        description: "Lookup".into(),
        parameters: schema.clone(),
    }];
    invoke(
        provider.clone(),
        &model,
        crate::inference::ModelRequest {
            system: ("sys").into(),
            messages: vec![Message::user("hi")],
            tools,
            schema: None,
            max_tokens: None,
            temperature: None,
        },
        None,
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    let structured: Value = requests[0].body_json().unwrap();
    assert_eq!(structured["tools"][0]["function"]["parameters"], schema);
    assert_eq!(structured["tools"][0]["function"]["name"], "submit");
    assert_eq!(structured["tool_choice"], "required");
    let normal: Value = requests[1].body_json().unwrap();
    assert_eq!(normal["tools"][0]["function"]["name"], "lookup");
    for body in [structured, normal] {
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["model"], "test-model");
    }
}

#[tokio::test]
async fn fallback_requests_use_their_own_settings() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let handle = Handle::const_validated("account");
    let config=ModelRegistryConfig {
        providers:[(handle,ModelProviderConfig {provider:Some("openai".into()),api_key:Some("fixture".into()),base_url:Some(server.uri()),..Default::default()})].into(),
        models:[("test".into(),serde_json::from_value(json!({"provider":"account","model":"primary","max_tokens":111,"extra_params":{"fixture":"primary"},"retry":{"max_retries":0},"fallbacks":[{"provider":"account","model":"fallback","max_tokens":222,"extra_params":{"fixture":"fallback"}}]})).unwrap())].into(),
        skip_auto_discover:true,
    };
    let prepared = config
        .providers
        .iter()
        .map(|(handle, config)| {
            let resolved =
                crate::inference::provider::platform::ProviderPlatform::resolve(handle, config)
                    .unwrap();
            (
                handle.to_string(),
                crate::inference::provider::platform::build_provider(
                    &resolved,
                    config,
                    &crate::inference::provider::InferenceCounter::default(),
                )
                .unwrap()
                .model,
            )
        })
        .collect();
    let mut groups = config
        .parse_model_groups(&InferenceConfig::default(), Arc::new(prepared))
        .unwrap();
    let group = groups.remove("test").unwrap();
    let result = group
        .inference(crate::inference::GroupRequest {
            input_token_estimate: None,
            system_prompt: "sys",
            history: vec![Message::user("hi")],
            tools: vec![],
            observations: Default::default(),
            overrides: Default::default(),
        })
        .await;
    assert!(result.is_err());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for (request, expected, max) in [
        (&requests[0], "primary", 111),
        (&requests[1], "fallback", 222),
    ] {
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["model"], expected);
        assert_eq!(body["fixture"], expected);
        assert_eq!(body["max_output_tokens"], max);
    }
}

#[tokio::test]
async fn concurrent_calls_on_cached_client_do_not_leak_custom_parameters() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502).set_delay(std::time::Duration::from_millis(10)))
        .mount(&server)
        .await;
    let (provider, one) = setup(
        "openai",
        &server.uri(),
        json!({"extra_params":{"fixture":"one"}}),
    );
    let mut two = one.clone();
    two.model_id = "second".into();
    two.request_settings.extra_params = json!({"fixture":"two"}).as_object().unwrap().clone();
    tokio::join!(
        capture(provider.clone(), &one, false),
        capture(provider.clone(), &two, true)
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: Value = request.body_json().unwrap();
        assert_eq!(
            body["fixture"],
            if body["model"] == "second" {
                "two"
            } else {
                "one"
            }
        );
    }
}
// Local token construction is never authentication proof. The approved OAuth
// proof comes from the backend-owned token exchange, not Rig's authorize().
#[tokio::test]
async fn chatgpt_construction_with_supplied_token_is_not_live_validation() {
    use crate::inference::provider::CredentialValidationError;
    use rig_core::providers::chatgpt;

    let server = wiremock::MockServer::start().await;
    let token_dir = tempfile::tempdir().unwrap();
    let client = rig_core::providers::openai::OpenAIConfig::with_key(
        &chatgpt::DIALECT,
        "deliberately-invalid-token",
    )
    .with_base_url(server.uri())
    .connect(crate::inference::protocol::http::WireClient::default());
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(std::fs::read_dir(token_dir.path()).unwrap().count(), 0);

    let connection = crate::inference::provider::ProviderConnection {
        model: Arc::new(crate::inference::provider::RigProvider::new(
            move |id: &str| client.completion(id).erase(),
            crate::inference::provider::InferenceCounter::default(),
        )),
        admin: crate::inference::provider::ProviderAdmin::default(),
    };
    assert!(matches!(
        connection.admin.validate_credentials().await,
        Err(CredentialValidationError::Unsupported)
    ));
    assert!(connection.admin.list_models().await.is_err());
}
#[test]
fn derived_metadata_tracks_names_nesting_and_protocol_exceptions() {
    use super::parameters::{ParameterMetadata, WireDialect};

    #[allow(dead_code)]
    #[derive(serde::Serialize, frona_derive::ParameterMetadata)]
    #[parameter(crate = "crate")]
    #[serde(rename_all = "camelCase")]
    struct Nested {
        new_setting: u64,
        #[serde(rename = "type")]
        kind: String,
    }

    #[allow(dead_code)]
    #[derive(frona_derive::ParameterMetadata)]
    #[parameter(crate = "crate")]
    #[parameter(prefix = "options")]
    struct Settings {
        ordinary: u64,
        #[parameter(nested, path = "thinking")]
        child: Option<Nested>,
        #[parameter(root, responses = "reasoning.effort")]
        effort: String,
        #[parameter(responses = false)]
        legacy: bool,
        #[parameter(skip)]
        local_only: String,
    }

    let paths = |dialect| {
        Settings::parameter_bindings(dialect)
            .into_iter()
            .map(|binding| (binding.config_path, binding.wire_path.join(".")))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        paths(WireDialect::Responses),
        [
            ("ordinary", "options.ordinary"),
            ("child.newSetting", "options.thinking.newSetting"),
            ("child.type", "options.thinking.type"),
            ("effort", "reasoning.effort"),
        ]
        .map(|(config, wire)| (config.to_owned(), wire.to_owned()))
    );
    assert_eq!(
        paths(WireDialect::LegacyChat).last(),
        Some(&("legacy".to_owned(), "options.legacy".to_owned()))
    );
}

#[test]
fn common_metadata_preserves_protocol_paths_and_excludes_local_config() {
    use super::parameters::{ParameterMetadata, WireDialect};
    use crate::inference::config::CommonModelFields;

    for (dialect, max_tokens, temperature) in [
        (
            WireDialect::Bedrock,
            "inferenceConfig.maxTokens",
            "inferenceConfig.temperature",
        ),
        (
            WireDialect::OpenAiChat,
            "max_completion_tokens",
            "temperature",
        ),
        (WireDialect::Responses, "max_output_tokens", "temperature"),
        (
            WireDialect::Gemini,
            "generationConfig.maxOutputTokens",
            "generationConfig.temperature",
        ),
        (
            WireDialect::Ollama,
            "options.num_predict",
            "options.temperature",
        ),
        (WireDialect::LegacyChat, "max_tokens", "temperature"),
        (WireDialect::Anthropic, "max_tokens", "temperature"),
        (WireDialect::Cohere, "max_tokens", "temperature"),
        (WireDialect::HuggingFace, "max_tokens", "temperature"),
    ] {
        let bindings = CommonModelFields::parameter_bindings(dialect);
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].config_path, "max_tokens");
        assert_eq!(bindings[0].wire_path.join("."), max_tokens);
        assert_eq!(bindings[1].config_path, "temperature");
        assert_eq!(bindings[1].wire_path.join("."), temperature);
    }
}

#[tokio::test]
async fn anthropic_activates_automatic_cache_in_both_native_request_paths() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    let (provider, model) = setup("anthropic", &server.uri(), json!({}));
    for stream in [false, true] {
        capture(provider.clone(), &model, stream).await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
    }
}

#[tokio::test]
async fn external_rig_transport_rejects_final_wire_extras_before_sending() {
    let server = MockServer::start().await;
    let client = rig_core::providers::openai::OpenAIConfig::new("fixture")
        .with_base_url(server.uri())
        .client();
    let provider = Arc::new(crate::inference::provider::RigProvider::new(
        move |id| client.chat(id).erase(),
        InferenceCounter::default(),
    ));
    let (_, mut model) = setup("openai", &server.uri(), json!({"api":"completions"}));
    model
        .request_settings
        .extra_params
        .insert("custom_wire_field".into(), json!(true));
    let error = invoke(
        provider,
        &model,
        crate::inference::ModelRequest::new("hello"),
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("extra_params"));
    assert!(server.received_requests().await.unwrap().is_empty());
}
