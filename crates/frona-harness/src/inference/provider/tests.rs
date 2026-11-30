use super::*;
use crate::inference::config::{AnthropicParams, GeminiParams, OpenAICompatParams, OpenAiApi};
use crate::inference::protocol::parameters::WireParameters;
use rig_core::completion::message::{ToolCall, ToolFunction};

#[test]
fn model_reference_preserves_exact_configured_name() {
    let reference: ModelRef = serde_json::from_str("\" Primary \"").unwrap();
    assert_eq!(reference.as_str(), " Primary ");
    assert_ne!(reference, ModelRef::PRIMARY);
    assert_eq!(serde_json::to_string(&reference).unwrap(), "\" Primary \"");
}

#[test]
fn known_model_references_are_borrowed_and_round_trip() {
    for (reference, name) in [
        (ModelRef::PRIMARY, "primary"),
        (ModelRef::TITLE, "title"),
        (ModelRef::MEMORY, "memory"),
    ] {
        assert!(matches!(reference.0, std::borrow::Cow::Borrowed(_)));
        assert_eq!(reference.as_str(), name);
        let json = serde_json::to_string(&reference).unwrap();
        let restored: ModelRef = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, reference);
        assert_eq!(restored, ModelRef(name.to_owned().into()));
    }
}

fn openai_model(api: OpenAiApi, params: OpenAICompatParams) -> ModelConfig {
    ModelConfig {
        request_settings: Default::default(),
        catalog_provider: String::new(),
        provider_handle: Handle::const_validated("openai"),
        model_id: "test-model".to_string(),
        provider: ProviderModel::OpenAI {
            api: Some(api),
            params,
        },
    }
}

#[test]
fn typed_provider_params_do_not_serialize_absent_fields() {
    let mut model = openai_model(OpenAiApi::ChatCompletions, Default::default());
    model.provider = ProviderModel::Anthropic {
        params: AnthropicParams::default(),
    };
    let plan = WireParameters::prepare(&model, None, None, false).unwrap();
    // Automatic caching is a request default, not a configured sampler field.
    assert_eq!(
        serde_json::to_value(AnthropicParams::default()).unwrap(),
        serde_json::json!({})
    );
    assert_eq!(plan.request.additional_params, None);
    assert_eq!(
        plan.request.options.cache,
        Some(rig_core::completion::CacheRetention::Short)
    );
    model.provider = ProviderModel::Gemini {
        params: GeminiParams::default(),
    };
    let plan = WireParameters::prepare(&model, None, None, false).unwrap();
    assert_eq!(plan.request.additional_params, None);
    model.provider = ProviderModel::Gemini {
        params: GeminiParams {
            top_p: Some(0.5),
            ..Default::default()
        },
    };
    let plan = WireParameters::prepare(&model, None, None, false).unwrap();
    assert_eq!(plan.request.additional_params, None);
    assert_eq!(plan.request.options.top_p, Some(0.5));
}

#[test]
fn supported_native_options_survive_check_and_foreign_extensions_restore_raw_fields() {
    use rig_core::{completion::GenerationOptions, providers::openai};
    let model = openai_model(
        OpenAiApi::ChatCompletions,
        OpenAICompatParams {
            top_p: Some(0.75),
            seed: Some(7),
            stop: Some(vec!["done".into()]),
            logprobs: Some(false),
            ..Default::default()
        },
    );
    let native = openai::OpenAIConfig::new("fixture-key")
        .client()
        .chat("private-model")
        .erase();
    let mut plan = WireParameters::prepare(&model, None, None, false).unwrap();
    let mut request = plan.request.clone();
    plan.configure_native(&mut request, &native, false);
    assert_eq!(
        request.options,
        GenerationOptions::default()
            .top_p(0.75)
            .seed(7)
            .stop(["done"])
    );
    assert!(
        request
            .provider_options
            .contains::<openai::extension::OpenAiExt>()
    );
    assert_eq!(request.additional_params, None);

    // A typed OpenAI extension must never silently disappear on another
    // vendor's otherwise compatible wire.
    let foreign = openai::OpenAIConfig::with_key(&openai::wire::GROQ, "fixture-key")
        .client()
        .chat("private-model")
        .erase();
    let mut plan = WireParameters::prepare(&model, None, None, false).unwrap();
    let mut request = plan.request.clone();
    plan.configure_native(&mut request, &foreign, false);
    assert!(request.options.is_default());
    assert!(request.provider_options.is_empty());
    assert_eq!(
        request.additional_params,
        Some(serde_json::json!({
            "top_p": 0.75, "seed": 7, "stop": ["done"], "logprobs": false,
        }))
    );
}

#[test]
fn provider_integer_narrowing_is_checked_before_sdk_conversion() {
    let mut model = openai_model(OpenAiApi::ChatCompletions, Default::default());
    model.provider = ProviderModel::Gemini {
        params: GeminiParams {
            top_k: Some(u64::MAX),
            ..Default::default()
        },
    };
    let error = WireParameters::prepare_named(&model, None, None, false, "models.primary")
        .err()
        .unwrap();
    assert!(error.to_string().contains("models.primary.top_k"));
    model.provider = ProviderModel::Bedrock {
        params: Default::default(),
    };
    let error =
        WireParameters::prepare_named(&model, Some(u64::MAX), None, false, "models.primary")
            .err()
            .unwrap();
    assert!(error.to_string().contains("models.primary.max_tokens"));
}

#[test]
fn openai_chat_request_uses_chat_parameter_shape() {
    let model = openai_model(
        OpenAiApi::ChatCompletions,
        OpenAICompatParams {
            max_completion_tokens: Some(123),
            reasoning_effort: Some("high".to_string()),
            ..Default::default()
        },
    );
    let mut plan = WireParameters::prepare(&model, Some(456), None, false).unwrap();
    let native = rig_core::providers::openai::OpenAIConfig::new("fixture-key")
        .client()
        .chat("test-model")
        .erase();
    let mut params = plan.request.clone();
    plan.configure_native(&mut params, &native, true);
    assert_eq!(params.max_tokens, None);
    assert_eq!(
        params.options.reasoning,
        Some(rig_core::completion::Reasoning::Effort(
            rig_core::completion::Effort::High
        ))
    );
    assert_eq!(
        params.additional_params,
        Some(serde_json::json!({"max_completion_tokens": 123}))
    );
}

#[test]
fn openai_responses_request_uses_responses_parameter_shape() {
    let model = openai_model(
        OpenAiApi::Responses,
        OpenAICompatParams {
            max_completion_tokens: Some(123),
            reasoning_effort: Some("high".to_string()),
            top_logprobs: Some(5),
            ..Default::default()
        },
    );
    let plan = WireParameters::prepare(&model, Some(456), None, false).unwrap();
    let params = &plan.request;
    assert_eq!(params.max_tokens, Some(123));
    assert_eq!(params.additional_params, None);
    assert_eq!(
        params.options.reasoning,
        Some(rig_core::completion::Reasoning::Effort(
            rig_core::completion::Effort::High
        ))
    );
    assert_eq!(
        serde_json::to_value(
            params
                .provider_options
                .get::<rig_core::providers::openai::extension::OpenAiExt>()
                .unwrap()
        )
        .unwrap(),
        serde_json::json!({"openai.responses": {"top_logprobs": 5}}),
    );
}

#[test]
fn openai_responses_rejects_unsupported_parameters() {
    let model = openai_model(
        OpenAiApi::Responses,
        OpenAICompatParams {
            stop: Some(vec!["done".to_string()]),
            ..Default::default()
        },
    );
    let error = match WireParameters::prepare(&model, None, None, false) {
        Ok(_) => panic!("unsupported parameter was accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("stop"));
}

#[test]
fn test_is_word_boundary_start_of_string() {
    assert!(is_word_boundary("hello", 0));
    assert!(is_word_boundary("", 0));
}

#[test]
fn test_is_word_boundary_after_space() {
    assert!(is_word_boundary("a b", 2));
    assert!(is_word_boundary(" x", 1));
    assert!(is_word_boundary("\tx", 1));
}

#[test]
fn test_is_word_boundary_after_alphanumeric() {
    assert!(!is_word_boundary("ab", 1));
    assert!(!is_word_boundary("a1b", 2));
    assert!(!is_word_boundary("9x", 1));
}

#[test]
fn test_is_word_boundary_after_underscore() {
    assert!(!is_word_boundary("a_b", 2));
    assert!(!is_word_boundary("_x", 1));
}

#[test]
fn test_is_word_boundary_after_punctuation() {
    assert!(is_word_boundary("a.b", 2));
    assert!(is_word_boundary("a\nb", 2));
    assert!(is_word_boundary("a,b", 2));
    assert!(is_word_boundary("a:b", 2));
}

#[test]
fn test_extract_tool_calls_simple() {
    let text = r#"mytool {"key": "value"}"#;
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_name, "mytool");
    assert_eq!(results[0].arguments, serde_json::json!({"key": "value"}));
    assert_eq!(results[0].start, 0);
    assert_eq!(results[0].end, text.len());
}

/// A brace inside a string value is not a structural brace. The depth counter does not
/// know that, so it closes early, `from_str` fails on the fragment, and `Err(_) =>
/// continue` drops the whole tool call - silently, which reads downstream as the model
/// having ignored the tool.
#[test]
fn extract_tolerates_a_brace_inside_a_string_value() {
    let text = r#"mytool {"note": "use } carefully", "key": "value"}"#;
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert_eq!(
        results.len(),
        1,
        "the call must not be dropped: {results:?}"
    );
    assert_eq!(
        results[0].arguments,
        serde_json::json!({"note": "use } carefully", "key": "value"})
    );
}

/// The same for an escaped quote, which can hide a brace from any scanner that does not
/// track escapes either.
#[test]
fn extract_tolerates_an_escaped_quote_before_a_brace() {
    let text = r#"mytool {"q": "a \" then }", "k": 1}"#;
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert_eq!(
        results.len(),
        1,
        "the call must not be dropped: {results:?}"
    );
}

/// Repair must not become invention. The pass coerces rather than fails, so these are
/// the cases where a successful parse still has to be rejected.
#[test]
fn repair_does_not_invent_a_call_from_unusable_text() {
    // Salvages nothing but an empty object - accepting it would fabricate a call.
    assert!(parse_lenient_json("{invalid json here}").is_none());
    // Coerced to a JSON string; tool arguments are always an object.
    assert!(parse_lenient_json("I cannot classify this entity.").is_none());
    // A genuinely argument-less call is still fine.
    assert_eq!(parse_lenient_json("{}"), Some(serde_json::json!({})));
}

/// The repair only runs when strict parsing fails, so a well-formed payload can never
/// be reinterpreted by it.
#[test]
fn valid_json_is_parsed_strictly_and_unchanged() {
    let raw = r#"{"a":1,"b":[{"c":"x"}]}"#;
    assert_eq!(
        parse_lenient_json(raw),
        Some(serde_json::json!({"a":1,"b":[{"c":"x"}]}))
    );
}

/// The failure modes a model emitting prose tool calls actually produces.
#[test]
fn repair_recovers_the_shapes_models_write() {
    for raw in [
        r#"{"key": "value",}"#, // trailing comma
        r#"{key: "value"}"#,    // unquoted key
        r#"{'key': 'value'}"#,  // single quotes
        r#"{"key": "value""#,   // truncated
    ] {
        let got = parse_lenient_json(raw);
        assert_eq!(got, Some(serde_json::json!({"key": "value"})), "raw: {raw}");
    }
}

#[test]
fn test_extract_tool_calls_multiple() {
    let text = r#"tool_a {"a": 1} some text tool_b {"b": 2}"#;
    let results = try_extract_tool_calls_from_text(text, &["tool_a", "tool_b"]);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].tool_name, "tool_a");
    assert_eq!(results[1].tool_name, "tool_b");
}

#[test]
fn test_extract_tool_calls_nested_json() {
    let text = r#"mytool {"outer": {"inner": [1, 2]}}"#;
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].arguments,
        serde_json::json!({"outer": {"inner": [1, 2]}})
    );
}

#[test]
fn test_extract_tool_calls_no_match() {
    let text = "just some regular text without any tool calls";
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert!(results.is_empty());
}

#[test]
fn test_extract_tool_calls_invalid_json() {
    let text = r#"mytool {invalid json here}"#;
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert!(results.is_empty());
}

#[test]
fn test_extract_tool_calls_no_json_after_name() {
    let text = "mytool has no json";
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert!(results.is_empty());
}

#[test]
fn test_extract_tool_calls_non_word_boundary() {
    let text = r#"notatool_mytool {"key": "value"}"#;
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert!(results.is_empty());
}

#[test]
fn test_extract_tool_calls_whitespace_gap() {
    let text = "mytool  \t  {\"key\": \"value\"}";
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_name, "mytool");
}

#[test]
fn test_extract_tool_calls_non_whitespace_gap() {
    let text = r#"mytool::: {"key": "value"}"#;
    let results = try_extract_tool_calls_from_text(text, &["mytool"]);
    assert!(results.is_empty());
}

#[test]
fn test_recover_tool_calls_modifies_text() {
    let mut text = r#"Here is the result: search_web {"query": "rust"}"#.to_string();
    let mut contents: Vec<AssistantContent> = vec![];
    let tool_names = vec!["search_web".to_string()];

    recover_tool_calls_from_text(&mut text, &mut contents, &tool_names, "test-model");

    assert_eq!(text, "Here is the result:");
    assert_eq!(contents.len(), 1);
    match &contents[0] {
        AssistantContent::ToolCall(tc) => {
            assert_eq!(tc.function.name, "search_web");
            assert_eq!(
                tc.function.arguments_value(),
                serde_json::json!({"query": "rust"})
            );
        }
        _ => panic!("Expected ToolCall content"),
    }
}

#[test]
fn test_extract_text_from_choice_text_only() {
    let contents = vec![AssistantContent::text("hello world")];
    let result = extract_text_from_choice(&contents).unwrap();
    assert_eq!(result, "hello world");
}

#[test]
fn test_extract_text_from_choice_mixed() {
    let contents = vec![
        AssistantContent::text("part1"),
        AssistantContent::ToolCall(ToolCall::new(
            rig_core::completion::message::CallId::from_wire("id1"),
            ToolFunction::new("tool".try_into().unwrap(), serde_json::json!({})),
        )),
        AssistantContent::text("part2"),
    ];
    let result = extract_text_from_choice(&contents).unwrap();
    assert_eq!(result, "part1part2");
}

#[test]
fn test_extract_text_from_choice_no_text() {
    let contents = vec![AssistantContent::ToolCall(ToolCall::new(
        rig_core::completion::message::CallId::from_wire("id1"),
        ToolFunction::new("tool".try_into().unwrap(), serde_json::json!({})),
    ))];
    let result = extract_text_from_choice(&contents);
    assert!(result.is_err());
}
