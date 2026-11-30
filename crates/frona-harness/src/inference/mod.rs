pub mod config;
pub mod context;
pub mod error;
mod metrics;
pub mod observation;
pub mod protocol;
pub mod provider;
pub mod retry;
pub mod submission;
pub mod trace;
pub use error::InferenceError;
pub use provider::group::{GroupRequest, ModelGroup, ModelResponse, RequestOverrides};
pub use provider::{ModelConfig, ModelRef};
pub use rig_core::completion::request::Usage;

mod handle;
pub(crate) mod model;
mod retry_config;
pub use handle::{Handle, InvalidHandle};
pub use model::{
    Capabilities, Capability, Model, ModelAdapter, ModelBuilder, ModelError, ModelOutput,
    ModelRequest, TypedOutput, UsageReport,
};

/// Initialize the TLS provider for built-in clients. Safe to call more than once.
pub fn initialize_tls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}
