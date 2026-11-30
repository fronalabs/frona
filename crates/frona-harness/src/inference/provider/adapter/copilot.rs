pub const ENDPOINT: &str = "https://api.githubcopilot.com";
pub fn protocol(model: &str) -> crate::inference::config::ApiSurface {
    if model.to_ascii_lowercase().contains("codex") {
        crate::inference::config::ApiSurface::Responses
    } else {
        crate::inference::config::ApiSurface::Completions
    }
}
