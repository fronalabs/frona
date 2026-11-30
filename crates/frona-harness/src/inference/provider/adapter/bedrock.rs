//! Bedrock owns AWS identity resolution and signs the final Converse JSON.
//! Catalogs never participate in this transport.

use aws_config::BehaviorVersion;
use aws_sdk_bedrockruntime::{
    Client,
    config::{Region, Token},
};
use aws_smithy_runtime_api::{
    box_error::BoxError,
    client::{
        auth::{
            AuthSchemeId, AuthSchemeOption, AuthSchemeOptionsFuture,
            http::HTTP_BEARER_AUTH_SCHEME_ID,
        },
        interceptors::{Intercept, context::BeforeTransmitInterceptorContextMut},
        runtime_components::RuntimeComponents,
    },
};
use aws_smithy_types::{body::SdkBody, config_bag::ConfigBag};
use tokio::sync::OnceCell;

use crate::inference::config::ModelProviderConfig;
use crate::inference::{
    error::InferenceError,
    provider::{
        CredentialValidation, CredentialValidationError, InferenceCounter, ModelConfig,
        ModelListError, ModelProvider, ProviderModelList, ProviderModelListSource, ResolvedModel,
        RigProvider,
    },
};

/// Select exactly one authentication scheme. An unavailable explicit key must
/// never fall through to the deployment's IAM identity, or vice versa.
#[derive(Debug)]
struct SelectedAuth(bool);

impl aws_sdk_bedrock::config::auth::ResolveAuthScheme for SelectedAuth {
    fn resolve_auth_scheme<'a>(
        &'a self,
        _params: &'a aws_sdk_bedrock::config::auth::Params,
        _cfg: &'a ConfigBag,
        _runtime: &'a RuntimeComponents,
    ) -> AuthSchemeOptionsFuture<'a> {
        let id = if self.0 {
            HTTP_BEARER_AUTH_SCHEME_ID
        } else {
            AuthSchemeId::new("sigv4")
        };
        AuthSchemeOptionsFuture::ready(Ok(vec![
            AuthSchemeOption::builder()
                .scheme_id(id)
                .build()
                .expect("scheme ID is set"),
        ]))
    }
}

impl aws_sdk_bedrockruntime::config::auth::ResolveAuthScheme for SelectedAuth {
    fn resolve_auth_scheme<'a>(
        &'a self,
        _params: &'a aws_sdk_bedrockruntime::config::auth::Params,
        _cfg: &'a ConfigBag,
        _runtime: &'a RuntimeComponents,
    ) -> AuthSchemeOptionsFuture<'a> {
        let id = if self.0 {
            HTTP_BEARER_AUTH_SCHEME_ID
        } else {
            AuthSchemeId::new("sigv4")
        };
        AuthSchemeOptionsFuture::ready(Ok(vec![
            AuthSchemeOption::builder()
                .scheme_id(id)
                .build()
                .expect("scheme ID is set"),
        ]))
    }
}

#[derive(Debug)]
struct ConverseParameters;

/// Apply raw overrides and preserve numeric precision and empty lists before
/// AWS signs the final request body.
impl Intercept for ConverseParameters {
    fn name(&self) -> &'static str {
        "FronaConverseParameters"
    }

    fn modify_before_signing(
        &self,
        context: &mut BeforeTransmitInterceptorContextMut<'_>,
        _runtime: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let request = context.request_mut();
        let path = request.uri();
        if !path.ends_with("/converse") && !path.ends_with("/converse-stream") {
            return Ok(());
        }
        let bytes = request
            .body()
            .bytes()
            .ok_or("Converse request body is not buffered")?;
        let mut body: serde_json::Value = serde_json::from_slice(bytes)?;
        crate::inference::protocol::http::apply_current(&mut body);
        *request.body_mut() = SdkBody::from(serde_json::to_vec(&body)?);
        request.headers_mut().remove("content-length");
        Ok(())
    }
}

struct Connection {
    sdk: Client,
    discovery: aws_sdk_bedrock::Client,
    provider: RigProvider,
}

fn configure_loader(
    config: &ModelProviderConfig,
    mut loader: aws_config::ConfigLoader,
) -> aws_config::ConfigLoader {
    if let Some(profile) = &config.aws_profile {
        loader = loader.profile_name(profile);
    }
    if let Some(region) = &config.aws_region {
        loader = loader.region(Region::new(region.clone()));
    }
    if let Some(key) = config.api_key.as_ref().filter(|key| !key.is_empty()) {
        loader = loader
            .no_credentials()
            .token_provider(Token::new(key, None));
    }
    loader
}

pub(crate) struct BedrockProvider {
    config: ModelProviderConfig,
    counter: InferenceCounter,
    connection: OnceCell<Connection>,
}

impl BedrockProvider {
    pub fn new(config: ModelProviderConfig, counter: InferenceCounter) -> Self {
        Self {
            config,
            counter,
            connection: OnceCell::new(),
        }
    }

    async fn connection(&self) -> Result<&Connection, InferenceError> {
        self.connection.get_or_try_init(|| async {
            let key = self.config.api_key.as_ref().filter(|key| !key.is_empty());
            let loader = configure_loader(&self.config, aws_config::defaults(BehaviorVersion::latest()));
            let shared = loader.load().await;
            if shared.region().is_none() {
                return Err(InferenceError::ConfigError("Bedrock requires aws_region or a region from the selected AWS profile/environment".into()));
            }
            let mut builder = aws_sdk_bedrockruntime::config::Builder::from(&shared)
                .auth_scheme_resolver(SelectedAuth(key.is_some()))
                .retry_config(aws_sdk_bedrockruntime::config::retry::RetryConfig::disabled())
                .interceptor(ConverseParameters);
            if let Some(endpoint) = &self.config.base_url { builder = builder.endpoint_url(endpoint); }
            if let Some(key) = key { builder = builder.bearer_token(Token::new(key, None)); }
            let sdk = Client::from_conf(builder.build());
            let mut discovery = aws_sdk_bedrock::config::Builder::from(&shared)
                .auth_scheme_resolver(SelectedAuth(key.is_some()))
                .retry_config(aws_sdk_bedrock::config::retry::RetryConfig::disabled());
            if let Some(endpoint) = &self.config.base_url {
                discovery = discovery.endpoint_url(endpoint);
            }
            if let Some(key) = key { discovery = discovery.bearer_token(Token::new(key, None)); }
            let discovery = aws_sdk_bedrock::Client::from_conf(discovery.build());
            let client = rig_bedrock::client::BedrockRuntime::from(sdk.clone());
            let provider = RigProvider::new(move |id: &str| client.completion(id).erase(), self.counter.clone()).with_wire_transport();
            Ok(Connection { sdk, discovery, provider })
        }).await
    }

    #[cfg(test)]
    fn from_sdk(sdk: Client, counter: InferenceCounter) -> Self {
        // Inference fixtures never call discovery; listing fixtures replace this client.
        let discovery = aws_sdk_bedrock::Client::from_conf(
            aws_sdk_bedrock::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(Region::new("eu-west-1"))
                .endpoint_url("http://127.0.0.1:9")
                .build(),
        );
        let client = rig_bedrock::client::BedrockRuntime::from(sdk.clone());
        let provider = RigProvider::new(
            move |id: &str| client.completion(id).erase(),
            counter.clone(),
        )
        .with_wire_transport();
        Self {
            config: ModelProviderConfig::default(),
            counter,
            connection: OnceCell::from(Connection {
                sdk,
                discovery,
                provider,
            }),
        }
    }
}

impl BedrockProvider {
    pub async fn list_models(&self) -> Result<ProviderModelList, ModelListError> {
        use aws_sdk_bedrock::types::{InferenceType, ModelModality};
        use rig_core::model::{ModelInfo, ModelList};
        let connection = self
            .connection()
            .await
            .map_err(|_| ModelListError("AWS region/identity resolution failed".into()))?;
        let response = connection
            .discovery
            .list_foundation_models()
            .by_output_modality(ModelModality::Text)
            .by_inference_type(InferenceType::OnDemand)
            .send()
            .await
            .map_err(|error| discovery_error(error.raw_response().map(|r| r.status().as_u16())))?;
        let mut models: Vec<ModelInfo> = response
            .model_summaries()
            .iter()
            .map(|entry| {
                let mut model = ModelInfo::from_id(entry.model_id());
                model.name = entry.model_name().map(str::to_owned);
                model
            })
            .collect();
        // Cross-region and application inference profiles are callable model IDs too.
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let page = connection
                .discovery
                .list_inference_profiles()
                .set_next_token(cursor)
                .send()
                .await
                .map_err(|error| {
                    discovery_error(error.raw_response().map(|r| r.status().as_u16()))
                })?;
            models.extend(
                page.inference_profile_summaries()
                    .iter()
                    .filter(|entry| entry.status().as_str() == "ACTIVE")
                    .map(|entry| {
                        ModelInfo::new(entry.inference_profile_id(), entry.inference_profile_name())
                    }),
            );
            match page.next_token().filter(|token| !token.is_empty()) {
                Some(next) if seen.len() < 100 && seen.insert(next.to_owned()) => {
                    cursor = Some(next.to_owned())
                }
                Some(_) => return Err(ModelListError("Invalid Bedrock model pagination".into())),
                None => break,
            }
        }
        Ok(ProviderModelList::Listed {
            source: ProviderModelListSource::Account,
            models: ModelList::new(models),
        })
    }

    pub async fn validate_credentials(
        &self,
    ) -> Result<CredentialValidation, CredentialValidationError> {
        let connection = self.connection().await.map_err(|_| {
            CredentialValidationError::Failed("AWS region/identity resolution failed".into())
        })?;
        // Read-only, authenticated, regional runtime operation. This requires
        // bedrock:ListAsyncInvokes; it is not evidence of model entitlement.
        match connection
            .sdk
            .list_async_invokes()
            .max_results(1)
            .send()
            .await
        {
            Ok(_) => Ok(CredentialValidation { models: None }),
            Err(error) => match error
                .raw_response()
                .map(|response| response.status().as_u16())
            {
                Some(401 | 403) => Err(CredentialValidationError::AuthenticationRejected),
                Some(status) => Err(CredentialValidationError::Failed(format!(
                    "Bedrock returned HTTP {status}"
                ))),
                None => Err(CredentialValidationError::Failed(
                    "AWS credentials are unavailable or the regional request failed".into(),
                )),
            },
        }
    }
}

#[async_trait::async_trait]
impl ModelProvider for BedrockProvider {
    async fn resolve(&self, model: &ModelConfig) -> Result<ResolvedModel, InferenceError> {
        self.connection().await?.provider.resolve(model).await
    }
}

fn discovery_error(status: Option<u16>) -> ModelListError {
    ModelListError(match status {
        Some(status) => format!("Bedrock model discovery returned HTTP {status}"),
        None => "Bedrock model discovery failed for the selected AWS identity and region".into(),
    })
}

#[cfg(test)]
mod tests;
