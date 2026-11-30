use frona_harness as sdk;

/// Double a value using an annotated function through the renamed SDK.
#[sdk::tools::tool]
async fn doubled(
    value: i64,
    _context: sdk::tools::ToolContext<'_>,
) -> Result<i64, sdk::tools::ToolError> {
    Ok(value * 2)
}

#[tokio::test]
async fn annotated_function_uses_the_renamed_dependency() {
    assert_eq!(
        doubled(3, sdk::tools::ToolContext::default())
            .await
            .unwrap(),
        6
    );
    let mut registry = sdk::tools::ToolRegistry::default();
    registry.register(doubled).unwrap();
    let definition = registry.definitions().next().unwrap();
    assert_eq!(definition.name, "doubled");
    assert_eq!(
        definition.parameters["properties"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
}

#[derive(frona_derive::ParameterMetadata)]
#[parameter(crate = "sdk")]
#[allow(dead_code)]
struct Settings {
    temperature: Option<f64>,
}

#[test]
fn parameter_metadata_uses_the_renamed_dependency() {
    use sdk::inference::protocol::parameters::{ParameterMetadata, WireDialect};

    let bindings = Settings::parameter_bindings(WireDialect::OpenAiChat);
    assert_eq!(bindings.len(), 1);
}
