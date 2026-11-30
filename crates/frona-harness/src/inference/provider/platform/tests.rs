use super::*;

fn handle(value: &str) -> Handle {
    Handle::try_new(value).unwrap()
}

#[test]
fn every_recipe_resolves_registered_identity_and_keeps_frona_adapter_names() {
    let expected = [
        ("github-copilot", "openai"),
        ("azure", "openai"),
        ("amazon-bedrock", "bedrock"),
        ("openai", "openai"),
        ("anthropic", "anthropic"),
        ("kimi-for-coding", "anthropic"),
        ("ollama", "ollama"),
        ("groq", "groq"),
        ("openrouter", "openrouter"),
        ("deepseek", "deepseek"),
        ("google", "gemini"),
        ("cohere", "cohere"),
        ("mistral", "mistral"),
        ("perplexity", "perplexity"),
        ("togetherai", "together"),
        ("xai", "xai"),
        ("hyperbolic", "hyperbolic"),
        ("moonshotai", "moonshot"),
        ("mira", "mira"),
        ("galadriel", "galadriel"),
        ("huggingface", "huggingface"),
    ];
    assert_eq!(
        expected.iter().map(|(brand, _)| *brand).collect::<Vec<_>>(),
        ProviderPlatform::built_in_brands()
    );
    for (brand, adapter) in expected {
        let config = ModelProviderConfig {
            provider: Some(brand.into()),
            ..Default::default()
        };
        let resolved = ProviderPlatform::resolve(&handle("named-account"), &config).unwrap();
        assert_eq!(resolved.handle.as_str(), "named-account");
        assert_eq!(resolved.brand, brand);
        assert_eq!(resolved.request_adapter_name(), adapter, "{brand}");
        if brand == "amazon-bedrock" {
            assert!(resolved.rig_provider.is_none());
        } else {
            let selection = resolved.rig_provider.unwrap();
            let native = selection
                .config("fixture-key")
                .expect("registered configuration");
            assert_eq!(native.id(), Some(selection), "{brand}");
        }
    }
    let custom = ProviderPlatform::resolve(
        &handle("custom-google"),
        &ModelProviderConfig {
            provider: Some("private-gateway".into()),
            adapter: Some(AdapterId::Gemini),
            base_url: Some("https://example.test/gateway".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(custom.request_adapter_name(), "gemini");
    assert_eq!(
        custom.rig_provider.unwrap().vendor(),
        rig_core::providers::gemini::PROVIDER_NAME
    );
}

#[test]
fn resolves_two_named_openai_connections_through_one_recipe() {
    for name in ["openai-prod", "openai-stage"] {
        let resolved = ProviderPlatform::resolve(
            &handle(name),
            &ModelProviderConfig {
                provider: Some("openai".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(resolved.adapter, AdapterId::Openai);
        assert_eq!(
            resolved.rig_provider,
            rig(rig_core::providers::openai::PROVIDER_NAME)
        );
    }
}

#[test]
fn vertex_is_deferred_without_disabling_gemini() {
    for npm in ["@ai-sdk/google-vertex", "@ai-sdk/google-vertex/anthropic"] {
        assert_eq!(ProviderPlatform::adapter_for_npm(npm), None);
    }
    for brand in ["google-vertex", "google-vertex-anthropic"] {
        assert!(!ProviderPlatform::has_recipe(brand));
        assert!(!ProviderPlatform::built_in_brands().contains(&brand));
    }
    assert!(serde_json::from_str::<AdapterId>(r#""vertex""#).is_err());
    assert!(serde_json::from_str::<ApiSurface>(r#""google-vertex-generate-content""#).is_err());
    let gemini =
        ProviderPlatform::resolve(&handle("google"), &ModelProviderConfig::default()).unwrap();
    assert_eq!(gemini.adapter, AdapterId::Gemini);
    assert!(!gemini.protocols.is_empty());
}

#[test]
fn resolves_dynamic_generic_openai_without_catalogs() {
    let resolved = ProviderPlatform::resolve(
        &handle("internal-gateway"),
        &ModelProviderConfig {
            provider: Some("internal".into()),
            adapter: Some(AdapterId::Openai),
            base_url: Some(" https://models.example/v1/chat/completions/ ".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        resolved.rig_provider,
        rig(rig_core::providers::openai::PROVIDER_NAME)
    );
    assert_eq!(
        resolved.effective_base_url.as_deref(),
        Some("https://models.example/v1")
    );
}

#[test]
fn rejects_foreign_fields_unknown_adapters_and_brand_mismatch() {
    let foreign = ProviderPlatform::resolve(
        &handle("deepseek-prod"),
        &ModelProviderConfig {
            provider: Some("deepseek".into()),
            aws_profile: Some("prod".into()),
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(foreign.contains("providers.deepseek-prod.aws_profile"));

    let mismatch = ProviderPlatform::resolve(
        &handle("openai-prod"),
        &ModelProviderConfig {
            provider: Some("openai".into()),
            adapter: Some(AdapterId::Anthropic),
            ..Default::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(mismatch.contains("requires adapter 'openai'"));
}

#[test]
fn kimi_recipe_normalizes_the_anthropic_endpoint() {
    let resolved = ProviderPlatform::resolve(
        &handle("kimi-code"),
        &ModelProviderConfig {
            provider: Some("kimi-for-coding".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(resolved.adapter, AdapterId::Anthropic);
    assert_eq!(
        resolved.effective_base_url.as_deref(),
        Some("https://api.kimi.com/coding")
    );
}
