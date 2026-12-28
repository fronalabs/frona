use std::env;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use backon::{ExponentialBuilder, Retryable};
use serde::Deserialize;
use serde_json::Value;

use crate::core::error::AppError;
use crate::tool::{InferenceContext, ToolOutput};
use frona_derive::agent_tool;
use frona_text::prompt::PromptLoader;

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[async_trait]
pub trait SearchProvider: Send + Sync {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError>;
}

pub struct TavilyProvider {
    client: reqwest::Client,
    api_key: String,
}

impl TavilyProvider {
    pub fn new(client: reqwest::Client, api_key: String) -> Self {
        Self { client, api_key }
    }
}

#[derive(Deserialize)]
struct TavilyResponse {
    results: Vec<TavilyResult>,
}

#[derive(Deserialize)]
struct TavilyResult {
    title: String,
    url: String,
    content: String,
}

#[async_trait]
impl SearchProvider for TavilyProvider {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let body = serde_json::json!({
            "query": query,
            "max_results": max_results,
        });

        let resp = self
            .client
            .post("https://api.tavily.com/search")
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| AppError::Tool(format!("Tavily request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AppError::Http {
                status: status.as_u16(),
                message: text,
            });
        }

        let data: TavilyResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Tool(format!("Tavily parse error: {e}")))?;

        Ok(data
            .results
            .into_iter()
            .map(|r| SearchResult {
                title: r.title,
                url: r.url,
                snippet: r.content,
            })
            .collect())
    }
}

pub const KEENABLE_APP_TITLE: &str = "Frona";

/// Keenable web search. Without an API key it uses Keenable's key-free public endpoint.
pub struct KeenableProvider {
    client: reqwest::Client,
    api_key: Option<String>,
}

impl KeenableProvider {
    pub fn new(client: reqwest::Client, api_key: Option<String>) -> Self {
        let api_key = api_key.filter(|k| !k.trim().is_empty());
        Self { client, api_key }
    }

    fn request(&self, query: &str, max_results: usize) -> reqwest::RequestBuilder {
        let body = serde_json::json!({
            "query": query,
            "max_results": max_results,
        });
        let req = match &self.api_key {
            Some(key) => self
                .client
                .post("https://api.keenable.ai/v1/search")
                .header("X-API-Key", key),
            None => self
                .client
                .post("https://api.keenable.ai/v1/search/public")
                .header("X-Keenable-Title", KEENABLE_APP_TITLE),
        };
        req.json(&body)
    }
}

#[derive(Deserialize)]
struct KeenableResponse {
    #[serde(default)]
    results: Vec<KeenableResult>,
}

#[derive(Deserialize)]
struct KeenableResult {
    #[serde(default)]
    title: String,
    url: String,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

impl From<KeenableResult> for SearchResult {
    fn from(r: KeenableResult) -> Self {
        let snippet = [r.snippet, r.description]
            .into_iter()
            .flatten()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default();
        SearchResult {
            title: r.title,
            url: r.url,
            snippet,
        }
    }
}

#[async_trait]
impl SearchProvider for KeenableProvider {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let resp = self
            .request(query, max_results)
            .send()
            .await
            .map_err(|e| AppError::Tool(format!("Keenable request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AppError::Http {
                status: status.as_u16(),
                message: text,
            });
        }

        let data: KeenableResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Tool(format!("Keenable parse error: {e}")))?;

        Ok(data
            .results
            .into_iter()
            .take(max_results)
            .map(SearchResult::from)
            .collect())
    }
}

pub const YOUCOM_USER_AGENT: &str = "youdotcom-integration/fronalabs-frona";

/// The most results the key-free You.com endpoint returns per query.
const YOUCOM_MAX_RESULTS: usize = 50;

/// You.com web search. Without an API key it uses You.com's key-free endpoint
/// (about 100 searches a day).
pub struct YouComProvider {
    client: reqwest::Client,
    api_key: Option<String>,
}

impl YouComProvider {
    pub fn new(client: reqwest::Client, api_key: Option<String>) -> Self {
        let api_key = api_key.filter(|k| !k.trim().is_empty());
        Self { client, api_key }
    }

    fn request(&self, query: &str, max_results: usize) -> reqwest::RequestBuilder {
        let req = match &self.api_key {
            Some(key) => self
                .client
                .post("https://ydc-index.io/v1/search")
                .header("X-API-Key", key.trim())
                .json(&serde_json::json!({
                    "query": query,
                    "count": max_results,
                })),
            None => self
                .client
                .get("https://api.you.com/v1/agents/search")
                .query(&[
                    ("query", query),
                    ("count", &max_results.min(YOUCOM_MAX_RESULTS).to_string()),
                ]),
        };
        req.header("User-Agent", YOUCOM_USER_AGENT)
    }
}

#[derive(Deserialize)]
struct YouComResponse {
    #[serde(default)]
    results: YouComResults,
}

#[derive(Deserialize, Default)]
struct YouComResults {
    #[serde(default)]
    web: Vec<YouComResult>,
}

#[derive(Deserialize)]
struct YouComResult {
    #[serde(default)]
    title: String,
    url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    snippets: Vec<String>,
}

impl From<YouComResult> for SearchResult {
    fn from(r: YouComResult) -> Self {
        let joined = r.snippets.join(" ");
        let snippet = [Some(joined), r.description]
            .into_iter()
            .flatten()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default();
        SearchResult {
            title: r.title,
            url: r.url,
            snippet,
        }
    }
}

#[async_trait]
impl SearchProvider for YouComProvider {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let resp = self
            .request(query, max_results)
            .send()
            .await
            .map_err(|e| AppError::Tool(format!("You.com request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AppError::Http {
                status: status.as_u16(),
                message: text,
            });
        }

        let data: YouComResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Tool(format!("You.com parse error: {e}")))?;

        Ok(data
            .results
            .web
            .into_iter()
            .take(max_results)
            .map(SearchResult::from)
            .collect())
    }
}

pub const FIRECRAWL_ORIGIN: &str = "frona";

/// Firecrawl web search. Requires an API key.
pub struct FirecrawlProvider {
    client: reqwest::Client,
    api_key: String,
}

impl FirecrawlProvider {
    pub fn new(client: reqwest::Client, api_key: String) -> Self {
        Self { client, api_key }
    }

    fn request(&self, query: &str, max_results: usize) -> reqwest::RequestBuilder {
        self.client
            .post("https://api.firecrawl.dev/v2/search")
            .bearer_auth(self.api_key.trim())
            .json(&serde_json::json!({
                "query": query,
                "limit": max_results,
                "origin": FIRECRAWL_ORIGIN,
            }))
    }
}

#[derive(Deserialize)]
struct FirecrawlResponse {
    #[serde(default)]
    data: FirecrawlData,
}

#[derive(Deserialize, Default)]
struct FirecrawlData {
    #[serde(default)]
    web: Vec<FirecrawlResult>,
}

#[derive(Deserialize)]
struct FirecrawlResult {
    #[serde(default)]
    title: Option<String>,
    url: String,
    #[serde(default)]
    description: Option<String>,
}

impl From<FirecrawlResult> for SearchResult {
    fn from(r: FirecrawlResult) -> Self {
        SearchResult {
            title: r.title.unwrap_or_default(),
            url: r.url,
            snippet: r.description.unwrap_or_default(),
        }
    }
}

#[async_trait]
impl SearchProvider for FirecrawlProvider {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let resp = self
            .request(query, max_results)
            .send()
            .await
            .map_err(|e| AppError::Tool(format!("Firecrawl request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AppError::Http {
                status: status.as_u16(),
                message: text,
            });
        }

        let data: FirecrawlResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Tool(format!("Firecrawl parse error: {e}")))?;

        Ok(data
            .data
            .web
            .into_iter()
            .take(max_results)
            .map(SearchResult::from)
            .collect())
    }
}

/// The `error` text SearchApi sends when Google has nothing for the query.
const SEARCHAPI_NO_RESULTS: &str = "Google didn't return any results.";

/// SearchApi Google search. Requires an API key.
pub struct SearchApiProvider {
    client: reqwest::Client,
    api_key: String,
}

impl SearchApiProvider {
    pub fn new(client: reqwest::Client, api_key: String) -> Self {
        Self { client, api_key }
    }

    fn request(&self, query: &str) -> Result<reqwest::RequestBuilder, AppError> {
        let api_key = self.api_key.trim();
        if api_key.is_empty() || !api_key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(AppError::Tool(
                "SEARCHAPI_API_KEY is empty or has characters an HTTP header cannot carry".into(),
            ));
        }
        Ok(self
            .client
            .get("https://www.searchapi.io/api/v1/search")
            .bearer_auth(api_key)
            .query(&[("engine", "google"), ("q", query)]))
    }
}

#[derive(Deserialize)]
struct SearchApiResponse {
    #[serde(default)]
    search_metadata: Option<SearchApiMetadata>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    organic_results: Option<Vec<SearchApiResult>>,
}

#[derive(Deserialize)]
struct SearchApiMetadata {
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct SearchApiResult {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    link: Option<String>,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    domain: Option<String>,
}

impl SearchApiResponse {
    fn into_results(self, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let status = self.search_metadata.and_then(|m| m.status);
        if status.as_deref() != Some("Success") {
            return Err(AppError::Tool(
                "SearchApi did not complete the search".into(),
            ));
        }
        match self.error {
            Some(error) if error.as_str() == Some(SEARCHAPI_NO_RESULTS) => return Ok(Vec::new()),
            Some(_) => return Err(AppError::Tool("SearchApi reported a failed search".into())),
            None => {}
        }
        // A finished search without organic results has no list at all.
        let rows = self.organic_results.unwrap_or_default();
        let had_rows = !rows.is_empty();
        let mut results: Vec<SearchResult> = rows
            .into_iter()
            .filter_map(SearchApiResult::into_result)
            .collect();
        if had_rows && results.is_empty() {
            return Err(AppError::Tool(
                "SearchApi returned results without links".into(),
            ));
        }
        results.truncate(max_results);
        Ok(results)
    }
}

impl SearchApiResult {
    fn into_result(self) -> Option<SearchResult> {
        let url = self.link.filter(|link| !link.trim().is_empty())?;
        let mut title = self.title.unwrap_or_default();
        // A Google redirect hides the publisher, so name the site in the title.
        if let Some(site) = self.domain.filter(|site| !site.trim().is_empty())
            && is_google_redirect(&url)
        {
            title = format!("{title} ({site})");
        }
        Some(SearchResult {
            title,
            url,
            snippet: self.snippet.unwrap_or_default(),
        })
    }
}

fn is_google_redirect(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| {
        matches!(u.host_str(), Some("google.com" | "www.google.com"))
            && matches!(u.path(), "/goto" | "/url")
    })
}

#[async_trait]
impl SearchProvider for SearchApiProvider {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let resp = self
            .request(query)?
            .send()
            .await
            .map_err(|e| AppError::Tool(format!("SearchApi request failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(AppError::Http {
                status: resp.status().as_u16(),
                message: "SearchApi request failed".into(),
            });
        }

        let data: SearchApiResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Tool(format!("SearchApi parse error: {e}")))?;

        data.into_results(max_results)
    }
}

pub struct BraveProvider {
    client: reqwest::Client,
    api_key: String,
}

impl BraveProvider {
    pub fn new(client: reqwest::Client, api_key: String) -> Self {
        Self { client, api_key }
    }
}

#[derive(Deserialize)]
struct BraveResponse {
    web: Option<BraveWebResults>,
}

#[derive(Deserialize)]
struct BraveWebResults {
    results: Vec<BraveResult>,
}

#[derive(Deserialize)]
struct BraveResult {
    title: String,
    url: String,
    description: String,
}

#[async_trait]
impl SearchProvider for BraveProvider {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let resp = self
            .client
            .get("https://api.search.brave.com/res/v1/web/search")
            .header("X-Subscription-Token", &self.api_key)
            .query(&[("q", query), ("count", &max_results.to_string())])
            .send()
            .await
            .map_err(|e| AppError::Tool(format!("Brave request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AppError::Http {
                status: status.as_u16(),
                message: text,
            });
        }

        let data: BraveResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Tool(format!("Brave parse error: {e}")))?;

        let results = data
            .web
            .map(|w| w.results)
            .unwrap_or_default()
            .into_iter()
            .map(|r| SearchResult {
                title: r.title,
                url: r.url,
                snippet: r.description,
            })
            .collect();

        Ok(results)
    }
}

pub struct SearxngProvider {
    client: reqwest::Client,
    base_url: String,
}

impl SearxngProvider {
    pub fn new(client: reqwest::Client, base_url: String) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }
}

#[derive(Deserialize)]
struct SearxngResponse {
    results: Vec<SearxngResult>,
}

#[derive(Deserialize)]
struct SearxngResult {
    title: String,
    url: String,
    content: Option<String>,
}

#[async_trait]
impl SearchProvider for SearxngProvider {
    async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        let url = format!("{}/search", self.base_url);

        let resp = self
            .client
            .get(&url)
            .query(&[("q", query), ("format", "json"), ("pageno", "1")])
            .send()
            .await
            .map_err(|e| AppError::Tool(format!("SearXNG request failed: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(AppError::Http {
                status: status.as_u16(),
                message: text,
            });
        }

        let data: SearxngResponse = resp
            .json()
            .await
            .map_err(|e| AppError::Tool(format!("SearXNG parse error: {e}")))?;

        let results = data
            .results
            .into_iter()
            .take(max_results)
            .map(|r| SearchResult {
                title: r.title,
                url: r.url,
                snippet: r.content.unwrap_or_default(),
            })
            .collect();

        Ok(results)
    }
}

pub struct WebSearchTool {
    provider: Option<Arc<dyn SearchProvider>>,
    prompts: PromptLoader,
}

impl WebSearchTool {
    pub fn new(provider: Option<Arc<dyn SearchProvider>>, prompts: PromptLoader) -> Self {
        Self { provider, prompts }
    }
}

fn format_results(results: &[SearchResult]) -> String {
    if results.is_empty() {
        return "No results found.".to_string();
    }

    results
        .iter()
        .enumerate()
        .map(|(i, r)| format!("{}. {}\n   {}\n   {}", i + 1, r.title, r.url, r.snippet))
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[agent_tool]
impl WebSearchTool {
    async fn execute(
        &self,
        _tool_name: &str,
        arguments: Value,
        _ctx: &InferenceContext,
    ) -> Result<ToolOutput, AppError> {
        let provider = self.provider.as_ref().ok_or_else(|| {
            AppError::Tool(
                "No search provider configured. Set one of the following environment variables:\n\
                 - TAVILY_API_KEY (for Tavily search)\n\
                 - BRAVE_API_KEY (for Brave search)\n\
                 - KEENABLE_API_KEY (for Keenable search; or set FRONA_SEARCH_PROVIDER=keenable to use it key-free)\n\
                 - YDC_API_KEY (for You.com search; or set FRONA_SEARCH_PROVIDER=youcom to use it key-free)\n\
                 - FIRECRAWL_API_KEY (for Firecrawl search)\n\
                 - SEARCHAPI_API_KEY (for SearchApi search)\n\
                 - FRONA_SEARCH_SEARXNG_BASE_URL (for SearXNG, e.g. http://localhost:3400)\n\
                 You can also set FRONA_SEARCH_PROVIDER explicitly to: tavily, brave, keenable, youcom, firecrawl, searchapi, or searxng"
                    .into(),
            )
        })?;

        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::Validation("Missing required parameter: query".into()))?;

        let max_results = arguments
            .get("max_results")
            .and_then(|v| v.as_u64())
            .map(|v| v.min(20) as usize)
            .unwrap_or(5);

        let results = (|| async { provider.search(query, max_results).await })
            .retry(
                ExponentialBuilder::default()
                    .with_max_times(3)
                    .with_min_delay(Duration::from_millis(500))
                    .with_max_delay(Duration::from_secs(30)),
            )
            .sleep(tokio::time::sleep)
            .when(|e| e.is_retryable())
            .notify(|e, dur| {
                tracing::warn!(error = %e, delay = ?dur, "Retrying search request");
            })
            .await?;
        Ok(ToolOutput::text(format_results(&results)))
    }
}

pub fn create_search_provider(
    http: reqwest::Client,
    settings: &crate::core::config::SearchConfig,
) -> Option<Arc<dyn SearchProvider>> {
    if let Some(provider_name) = settings.provider.as_deref() {
        return match provider_name.to_lowercase().as_str() {
            "tavily" => {
                let api_key = env::var("TAVILY_API_KEY").ok()?;
                Some(Arc::new(TavilyProvider::new(http, api_key)))
            }
            "brave" => {
                let api_key = env::var("BRAVE_API_KEY").ok()?;
                Some(Arc::new(BraveProvider::new(http, api_key)))
            }
            "keenable" => {
                let api_key = env::var("KEENABLE_API_KEY").ok();
                Some(Arc::new(KeenableProvider::new(http, api_key)))
            }
            "youcom" => {
                let api_key = env::var("YDC_API_KEY").ok();
                Some(Arc::new(YouComProvider::new(http, api_key)))
            }
            "firecrawl" => {
                let api_key = env::var("FIRECRAWL_API_KEY").ok()?;
                Some(Arc::new(FirecrawlProvider::new(http, api_key)))
            }
            "searchapi" => {
                let api_key = env::var("SEARCHAPI_API_KEY").ok()?;
                Some(Arc::new(SearchApiProvider::new(http, api_key)))
            }
            "searxng" => {
                let base_url = settings.searxng_base_url.clone()?;
                Some(Arc::new(SearxngProvider::new(http, base_url)))
            }
            other => {
                tracing::warn!(provider = %other, "Unknown search provider");
                None
            }
        };
    }

    if let Ok(api_key) = env::var("TAVILY_API_KEY") {
        return Some(Arc::new(TavilyProvider::new(http, api_key)));
    }
    if let Ok(api_key) = env::var("BRAVE_API_KEY") {
        return Some(Arc::new(BraveProvider::new(http, api_key)));
    }
    if let Ok(api_key) = env::var("KEENABLE_API_KEY") {
        return Some(Arc::new(KeenableProvider::new(http, Some(api_key))));
    }
    if let Ok(api_key) = env::var("YDC_API_KEY") {
        return Some(Arc::new(YouComProvider::new(http, Some(api_key))));
    }
    if let Ok(api_key) = env::var("FIRECRAWL_API_KEY") {
        return Some(Arc::new(FirecrawlProvider::new(http, api_key)));
    }
    if let Some(base_url) = settings.searxng_base_url.clone() {
        return Some(Arc::new(SearxngProvider::new(http, base_url)));
    }
    if let Ok(api_key) = env::var("SEARCHAPI_API_KEY") {
        return Some(Arc::new(SearchApiProvider::new(http, api_key)));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::AgentTool;

    struct MockProvider {
        results: Vec<SearchResult>,
    }

    #[async_trait]
    impl SearchProvider for MockProvider {
        async fn search(
            &self,
            _query: &str,
            max_results: usize,
        ) -> Result<Vec<SearchResult>, AppError> {
            Ok(self.results.iter().take(max_results).cloned().collect())
        }
    }

    fn sample_results() -> Vec<SearchResult> {
        vec![
            SearchResult {
                title: "Rust Programming".to_string(),
                url: "https://rust-lang.org".to_string(),
                snippet: "A systems programming language".to_string(),
            },
            SearchResult {
                title: "Rust Book".to_string(),
                url: "https://doc.rust-lang.org/book/".to_string(),
                snippet: "The official Rust programming book".to_string(),
            },
        ]
    }

    fn mock_context() -> InferenceContext {
        let broadcast = crate::chat::broadcast::BroadcastService::new();
        let event_sender = broadcast.create_event_sender("u", "c", None);
        InferenceContext::new(
            crate::auth::User {
                id: "u".into(),
                handle: crate::handle!("uu"),
                email: "e".into(),
                name: "n".into(),
                password_hash: String::new(),
                timezone: None,
                groups: Vec::new(),
                deactivated_at: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
            crate::agent::models::Agent {
                id: "a".into(),
                user_id: "test-user".into(),
                handle: crate::handle!("aa"),
                name: "a".into(),
                description: String::new(),
                model_group: "p".into(),
                enabled: true,
                skills: None,
                sandbox_limits: None,
                max_concurrent_tasks: None,
                avatar: None,
                identity: Default::default(),
                prompt: None,
                heartbeat_interval: None,
                next_heartbeat_at: None,
                heartbeat_chat_id: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
            crate::chat::models::Chat {
                agent_context_state: Default::default(),
                id: "c".into(),
                user_id: "u".into(),
                space_id: None,
                task_id: None,
                agent_id: "a".into(),
                title: None,
                archived_at: None,
                channel_id: None,
                channel_external_id: None,
                metadata: Default::default(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
            event_sender,
            tokio_util::sync::CancellationToken::new(),
            tokio_util::sync::CancellationToken::new(),
        )
    }

    #[test]
    fn test_format_results_empty() {
        assert_eq!(format_results(&[]), "No results found.");
    }

    #[test]
    fn test_format_results() {
        let results = sample_results();
        let output = format_results(&results);
        assert!(output.contains("1. Rust Programming"));
        assert!(output.contains("https://rust-lang.org"));
        assert!(output.contains("2. Rust Book"));
    }

    #[tokio::test]
    async fn test_web_search_tool_execute() {
        let provider = Arc::new(MockProvider {
            results: sample_results(),
        });
        let tool = WebSearchTool::new(Some(provider), PromptLoader::new("/nonexistent"));
        let ctx = mock_context();

        let args = serde_json::json!({ "query": "rust" });
        let output = tool.execute("web_search", args, &ctx).await.unwrap();
        let text = output.text_content();
        assert!(text.contains("Rust Programming"));
        assert!(text.contains("Rust Book"));
    }

    #[tokio::test]
    async fn test_web_search_tool_max_results() {
        let provider = Arc::new(MockProvider {
            results: sample_results(),
        });
        let tool = WebSearchTool::new(Some(provider), PromptLoader::new("/nonexistent"));
        let ctx = mock_context();

        let args = serde_json::json!({ "query": "rust", "max_results": 1 });
        let output = tool.execute("web_search", args, &ctx).await.unwrap();
        let text = output.text_content();
        assert!(text.contains("Rust Programming"));
        assert!(!text.contains("Rust Book"));
    }

    #[tokio::test]
    async fn test_web_search_tool_missing_query() {
        let provider = Arc::new(MockProvider { results: vec![] });
        let tool = WebSearchTool::new(Some(provider), PromptLoader::new("/nonexistent"));
        let ctx = mock_context();

        let args = serde_json::json!({});
        let result = tool.execute("web_search", args, &ctx).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_web_search_tool_max_results_capped() {
        let provider = Arc::new(MockProvider {
            results: sample_results(),
        });
        let tool = WebSearchTool::new(Some(provider), PromptLoader::new("/nonexistent"));
        let ctx = mock_context();

        let args = serde_json::json!({ "query": "rust", "max_results": 100 });
        let output = tool.execute("web_search", args, &ctx).await.unwrap();
        assert!(output.text_content().contains("Rust Programming"));
    }

    #[test]
    fn create_search_provider_returns_none_with_empty_config() {
        let settings = crate::core::config::SearchConfig::default();
        assert!(create_search_provider(crate::build_http_client(), &settings).is_none());
    }

    #[test]
    fn create_search_provider_searxng_from_config() {
        let settings = crate::core::config::SearchConfig {
            provider: Some("searxng".into()),
            searxng_base_url: Some("http://localhost:3400".into()),
        };
        assert!(create_search_provider(crate::build_http_client(), &settings).is_some());
    }

    #[test]
    fn create_search_provider_searxng_autodetect() {
        let settings = crate::core::config::SearchConfig {
            provider: None,
            searxng_base_url: Some("http://localhost:3400".into()),
        };
        assert!(create_search_provider(crate::build_http_client(), &settings).is_some());
    }

    #[test]
    fn create_search_provider_keenable_works_without_a_key() {
        let settings = crate::core::config::SearchConfig {
            provider: Some("keenable".into()),
            searxng_base_url: None,
        };
        assert!(create_search_provider(crate::build_http_client(), &settings).is_some());
    }

    #[test]
    fn keenable_request_uses_public_endpoint_without_key() {
        let provider = KeenableProvider::new(reqwest::Client::new(), Some("  ".into()));
        let req = provider.request("rust", 3).build().unwrap();
        assert_eq!(
            req.url().as_str(),
            "https://api.keenable.ai/v1/search/public"
        );
        assert_eq!(req.headers()["X-Keenable-Title"], KEENABLE_APP_TITLE);
        assert!(req.headers().get("X-API-Key").is_none());
    }

    #[test]
    fn keenable_request_uses_keyed_endpoint_with_key() {
        let provider = KeenableProvider::new(reqwest::Client::new(), Some("k".into()));
        let req = provider.request("rust", 3).build().unwrap();
        assert_eq!(req.url().as_str(), "https://api.keenable.ai/v1/search");
        assert_eq!(req.headers()["X-API-Key"], "k");
    }

    #[test]
    fn keenable_result_falls_back_to_description() {
        let r: KeenableResult = serde_json::from_value(serde_json::json!({
            "title": "T", "url": "https://a", "snippet": "", "description": "D"
        }))
        .unwrap();
        assert_eq!(SearchResult::from(r).snippet, "D");
    }

    #[test]
    fn create_search_provider_youcom_works_without_a_key() {
        let settings = crate::core::config::SearchConfig {
            provider: Some("youcom".into()),
            searxng_base_url: None,
        };
        assert!(create_search_provider(crate::build_http_client(), &settings).is_some());
    }

    #[test]
    fn youcom_request_uses_keyless_endpoint_without_key() {
        let provider = YouComProvider::new(reqwest::Client::new(), Some("  ".into()));
        let req = provider.request("rust lang", 3).build().unwrap();
        assert_eq!(req.method(), reqwest::Method::GET);
        assert_eq!(req.url().path(), "/v1/agents/search");
        assert_eq!(req.url().host_str(), Some("api.you.com"));
        let pairs: Vec<(String, String)> = req
            .url()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(pairs.contains(&("query".into(), "rust lang".into())));
        assert!(pairs.contains(&("count".into(), "3".into())));
        assert!(req.headers().get("X-API-Key").is_none());
        assert_eq!(req.headers()["User-Agent"], YOUCOM_USER_AGENT);
    }

    #[test]
    fn youcom_keyless_count_is_capped_at_fifty() {
        let provider = YouComProvider::new(reqwest::Client::new(), None);
        let req = provider.request("rust", 80).build().unwrap();
        assert!(
            req.url()
                .query_pairs()
                .any(|(k, v)| k == "count" && v == "50")
        );
    }

    #[test]
    fn youcom_request_uses_keyed_endpoint_with_key() {
        let provider = YouComProvider::new(reqwest::Client::new(), Some("k".into()));
        let req = provider.request("rust", 3).build().unwrap();
        assert_eq!(req.method(), reqwest::Method::POST);
        assert_eq!(req.url().as_str(), "https://ydc-index.io/v1/search");
        assert_eq!(req.headers()["X-API-Key"], "k");
        assert_eq!(req.headers()["User-Agent"], YOUCOM_USER_AGENT);
        let body: Value = serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body, serde_json::json!({ "query": "rust", "count": 3 }));
    }

    #[test]
    fn youcom_response_maps_snippets_then_description() {
        let data: YouComResponse = serde_json::from_value(serde_json::json!({
            "results": { "web": [
                { "title": "A", "url": "https://a", "description": "D", "snippets": ["one", "two"] },
                { "title": "B", "url": "https://b", "description": "D2", "snippets": [] }
            ] }
        }))
        .unwrap();
        let mapped: Vec<SearchResult> = data
            .results
            .web
            .into_iter()
            .map(SearchResult::from)
            .collect();
        assert_eq!(mapped[0].snippet, "one two");
        assert_eq!(mapped[1].snippet, "D2");
        let empty: YouComResponse = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(empty.results.web.is_empty());
    }

    #[test]
    fn firecrawl_request_sends_key_limit_and_origin() {
        let provider = FirecrawlProvider::new(reqwest::Client::new(), "fc-k".into());
        let req = provider.request("rust", 3).build().unwrap();
        assert_eq!(req.method(), reqwest::Method::POST);
        assert_eq!(req.url().as_str(), "https://api.firecrawl.dev/v2/search");
        assert_eq!(req.headers()["Authorization"], "Bearer fc-k");
        let body: Value = serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "query": "rust", "limit": 3, "origin": FIRECRAWL_ORIGIN })
        );
    }

    #[test]
    fn firecrawl_response_maps_web_results() {
        let data: FirecrawlResponse = serde_json::from_value(serde_json::json!({
            "success": true,
            "data": { "web": [
                { "title": "A", "url": "https://a", "description": "D", "position": 1 },
                { "title": null, "url": "https://b", "description": null, "position": 2 }
            ] }
        }))
        .unwrap();
        let mapped: Vec<SearchResult> = data.data.web.into_iter().map(SearchResult::from).collect();
        assert_eq!(mapped[0].title, "A");
        assert_eq!(mapped[0].snippet, "D");
        assert_eq!(mapped[1].title, "");
        assert_eq!(mapped[1].url, "https://b");
        assert_eq!(mapped[1].snippet, "");
        let empty: FirecrawlResponse = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(empty.data.web.is_empty());
    }

    #[test]
    fn searchapi_request_sends_the_key_only_in_the_header() {
        let provider = SearchApiProvider::new(reqwest::Client::new(), " sa-k ".into());
        let req = provider.request("rust & async").unwrap().build().unwrap();
        assert_eq!(req.method(), reqwest::Method::GET);
        assert_eq!(
            req.url().as_str(),
            "https://www.searchapi.io/api/v1/search?engine=google&q=rust+%26+async"
        );
        assert_eq!(req.headers()["Authorization"], "Bearer sa-k");

        for bad in ["", "sa\nk", "sa-ké"] {
            let provider = SearchApiProvider::new(reqwest::Client::new(), bad.into());
            let msg = provider.request("rust").unwrap_err().to_string();
            assert!(msg.contains("SEARCHAPI_API_KEY"));
            assert!(bad.is_empty() || !msg.contains(bad));
        }
    }

    fn searchapi_results(body: Value, max_results: usize) -> Result<Vec<SearchResult>, AppError> {
        serde_json::from_value::<SearchApiResponse>(body)
            .unwrap()
            .into_results(max_results)
    }

    #[test]
    fn searchapi_response_names_the_site_and_drops_inline_images() {
        let image = "data:image/png;base64,AAAA";
        let body = serde_json::json!({
            "search_metadata": { "status": "Success" },
            "knowledge_graph": { "image": image },
            "organic_results": [
                { "title": "A", "link": "https://a.example/", "domain": "a.example", "snippet": "S",
                  "favicon": image, "thumbnail": image, "sitelinks": { "inline": [{ "image": image }] } },
                { "title": "B", "link": "https://www.google.com/goto?url=x", "domain": "b.example" },
                { "title": "C", "link": "https://www.google.com/goto?url=y", "snippet": null },
                { "title": "no link" },
                { "title": "D", "link": "https://www.google.com/maps", "domain": "google.com" }
            ]
        });
        let results = searchapi_results(body.clone(), 20).unwrap();
        let titles: Vec<&str> = results.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, ["A", "B (b.example)", "C", "D"]);
        assert_eq!(results[0].snippet, "S");
        assert_eq!(results[1].url, "https://www.google.com/goto?url=x");
        assert_eq!(results[2].snippet, "");
        for r in &results {
            assert!(
                ![&r.title, &r.url, &r.snippet]
                    .iter()
                    .any(|s| s.contains("data:image"))
            );
        }
        assert_eq!(searchapi_results(body, 2).unwrap().len(), 2);
    }

    #[test]
    fn searchapi_response_tells_no_results_from_failures() {
        let ok = serde_json::json!({ "status": "Success" });
        for empty in [
            serde_json::json!({ "search_metadata": ok, "error": SEARCHAPI_NO_RESULTS }),
            serde_json::json!({ "search_metadata": ok }),
            serde_json::json!({ "search_metadata": ok, "organic_results": [] }),
        ] {
            assert!(searchapi_results(empty, 5).unwrap().is_empty());
        }
        for failed in [
            serde_json::json!({ "error": SEARCHAPI_NO_RESULTS }),
            serde_json::json!({ "search_metadata": ok, "error": "detail", "organic_results": [{ "link": "https://a" }] }),
            serde_json::json!({ "search_metadata": { "status": "Processing" }, "organic_results": [] }),
            serde_json::json!({ "search_metadata": {} }),
            serde_json::json!({}),
            serde_json::json!({ "search_metadata": ok, "organic_results": [{ "title": "x" }] }),
        ] {
            let msg = searchapi_results(failed, 5).unwrap_err().to_string();
            assert!(msg.contains("SearchApi") && !msg.contains("detail"));
        }
    }

    #[test]
    fn create_search_provider_unknown_returns_none() {
        let settings = crate::core::config::SearchConfig {
            provider: Some("nonexistent".into()),
            searxng_base_url: None,
        };
        assert!(create_search_provider(crate::build_http_client(), &settings).is_none());
    }

    #[tokio::test]
    async fn test_web_search_tool_no_provider() {
        let tool = WebSearchTool::new(None, PromptLoader::new("/nonexistent"));
        let ctx = mock_context();
        let args = serde_json::json!({ "query": "rust" });
        let result = tool.execute("web_search", args, &ctx).await;
        match result {
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains("No search provider configured"));
                assert!(msg.contains("TAVILY_API_KEY"));
            }
            Ok(_) => panic!("Expected error when no provider configured"),
        }
    }
}
