//! HTTP transport shared by adapters whose native listing is not exposed by Rig.
//! Endpoints, pagination, and response types belong to the individual adapters.

use reqwest::{
    Client, RequestBuilder,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde::de::DeserializeOwned;

use crate::inference::{error::InferenceError, provider::CredentialValidationError};

/// Bounded read-only probes never follow redirects to another account endpoint.
pub fn http_client() -> Result<rig_reqwest::ReqwestClient, InferenceError> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map(rig_reqwest::ReqwestClient::from)
        .map_err(|_| InferenceError::ConfigError("Cannot build model discovery client".into()))
}

pub fn client(token: &str) -> Result<Client, InferenceError> {
    let mut headers = HeaderMap::new();
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| InferenceError::ConfigError("Invalid model discovery credential".into()))?;
    value.set_sensitive(true);
    headers.insert(AUTHORIZATION, value);
    Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| InferenceError::ConfigError("Cannot build model discovery client".into()))
}

pub async fn get<T: DeserializeOwned>(
    request: RequestBuilder,
) -> Result<T, CredentialValidationError> {
    let response = request
        .send()
        .await
        .map_err(|_| failed("Model discovery request failed"))?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return Err(CredentialValidationError::AuthenticationRejected),
        status => return Err(failed(format!("Model discovery returned HTTP {status}"))),
    }
    // Upstream bodies and URLs can contain credentials. Keep diagnostics local.
    response
        .json()
        .await
        .map_err(|_| failed("Invalid model discovery response"))
}

pub fn failed(message: impl Into<String>) -> CredentialValidationError {
    CredentialValidationError::Failed(message.into())
}

#[cfg(test)]
pub mod tests;
