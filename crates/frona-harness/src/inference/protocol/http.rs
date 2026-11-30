use crate::inference::protocol::parameters::WireParameters;
use bytes::Bytes;
use rig_core::http_client::{
    self, HttpClientExt, LazyBody, MultipartForm, Request, Response, StreamingResponse,
};

tokio::task_local! { static PARAMETERS: WireParameters; }

pub async fn scope<F: Future>(parameters: WireParameters, future: F) -> F::Output {
    PARAMETERS.scope(parameters, future).await
}

/// SDK transports call this after serialization and before request signing.
pub(crate) fn apply_current(body: &mut serde_json::Value) {
    let _ = PARAMETERS.try_with(|parameters| parameters.apply(body));
}

/// Applies the native JSON merge after Rig has serialized the provider request.
/// Parameters belong to the current async call, never to the cached client.
#[derive(Debug, Clone, Default)]
pub struct WireClient {
    inner: reqwest::Client,
}

impl WireClient {
    pub fn without_redirects() -> Result<Self, reqwest::Error> {
        Ok(Self {
            inner: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }
}

fn log_transport_error(operation: &str, error: &http_client::Error) {
    let error = match error {
        http_client::Error::Transient(error) | http_client::Error::Permanent(error) => error,
        _ => return,
    };
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error.as_ref());
    let mut causes = Vec::new();
    while let Some(error) = source {
        if causes.len() == 8 {
            break;
        }
        causes.push(transport_cause(error));
        // io::Error::source delegates to the wrapped error's source, skipping
        // the wrapped error itself (which may contain the TLS failure).
        source = error
            .downcast_ref::<std::io::Error>()
            .and_then(|error| error.get_ref().map(|inner| inner as &dyn std::error::Error))
            .or_else(|| error.source());
    }
    tracing::warn!(
        operation,
        ?causes,
        truncated = source.is_some(),
        "Provider HTTP transport failed"
    );
}

fn transport_cause(error: &(dyn std::error::Error + 'static)) -> String {
    // Never format errors themselves: even nested errors can include URL paths,
    // query credentials, DNS names, or arbitrary text supplied by a connector.
    if let Some(error) = error.downcast_ref::<reqwest::Error>() {
        format!(
            "reqwest(timeout={}, connect={}, dns={})",
            error.is_timeout(),
            error.is_connect(),
            error.is_dns()
        )
    } else if let Some(error) = error.downcast_ref::<hyper_util::client::legacy::Error>() {
        format!("http client(connect={})", error.is_connect())
    } else if let Some(error) = error.downcast_ref::<hyper::Error>() {
        format!(
            "http(timeout={}, incomplete={}, parse={})",
            error.is_timeout(),
            error.is_incomplete_message(),
            error.is_parse()
        )
    } else if let Some(error) = error.downcast_ref::<std::io::Error>() {
        format!("io(kind={:?}, os={:?})", error.kind(), error.raw_os_error())
    } else if let Some(error) = error.downcast_ref::<rustls::Error>() {
        match error {
            rustls::Error::InvalidCertificate(_) => "tls: invalid certificate",
            rustls::Error::NoCertificatesPresented => "tls: missing certificate",
            rustls::Error::InvalidMessage(_) => "tls: invalid message",
            rustls::Error::PeerIncompatible(_) => "tls: incompatible peer",
            rustls::Error::PeerMisbehaved(_) => "tls: misbehaving peer",
            rustls::Error::AlertReceived(_) => "tls: peer alert",
            _ => "tls",
        }
        .into()
    } else {
        "opaque cause".into()
    }
}

fn rewrite(
    request: Request<Bytes>,
) -> Result<Request<Bytes>, Box<dyn std::error::Error + Send + Sync>> {
    let Ok(parameters) = PARAMETERS.try_with(Clone::clone) else {
        return Ok(request);
    };
    if request.method() != http_client::Method::POST {
        return Ok(request);
    }
    let (mut parts, bytes) = request.into_parts();
    let mut body: serde_json::Value = serde_json::from_slice(&bytes)?;
    if !body.is_object() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "provider request must be a JSON object",
        )
        .into());
    }
    parameters.apply(&mut body);
    let bytes = serde_json::to_vec(&body)?;
    parts.headers.remove("content-length");
    Ok(Request::from_parts(parts, Bytes::from(bytes)))
}

impl HttpClientExt for WireClient {
    fn send(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let request = rewrite(request);
        let inner = rig_reqwest::ReqwestClient::from(self.inner.clone());
        async move {
            inner
                .send(request.map_err(http_client::Error::Permanent)?)
                .await
                .inspect_err(|error| log_transport_error("send", error))
        }
    }

    fn send_multipart(
        &self,
        request: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody>>> + Send + 'static {
        let inner = rig_reqwest::ReqwestClient::from(self.inner.clone());
        async move { inner.send_multipart(request).await }
    }

    fn send_streaming(
        &self,
        request: Request<Bytes>,
    ) -> impl Future<Output = http_client::Result<StreamingResponse>> + Send {
        let request = rewrite(request);
        async move {
            rig_reqwest::ReqwestClient::from(self.inner.clone())
                .send_streaming(request.map_err(http_client::Error::Permanent)?)
                .await
                .inspect_err(|error| log_transport_error("send_streaming", error))
        }
    }
}

#[cfg(test)]
mod tests;
