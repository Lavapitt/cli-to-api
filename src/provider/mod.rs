pub mod agy;

use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct ProviderRequest {
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub json_schema: Option<Value>,
    pub resume_conversation_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub thinking_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct ProviderResponse {
    pub text: String,
    pub structured_output: Option<Value>,
    pub usage: ProviderUsage,
    pub conversation_id: Option<String>,
    pub num_turns: Option<u32>,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    ConversationId(String),
    TextDelta(String),
    Usage(ProviderUsage),
    Done,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderHealth {
    pub ok: bool,
    pub provider: String,
    pub binary: String,
    pub version: Option<String>,
    pub authenticated: Option<bool>,
    pub details: Option<String>,
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("failed to launch CLI '{binary}': {source}")]
    Spawn {
        binary: String,
        source: std::io::Error,
    },
    #[error("CLI request timed out after {timeout_secs}s")]
    Timeout { timeout_secs: u64 },
    #[error("CLI output exceeded max limit of {max_bytes} bytes")]
    OutputTooLarge { max_bytes: usize },
    #[error("CLI returned error: {0}")]
    Remote(String),
    #[error("failed to parse CLI output: {0}")]
    Parse(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[async_trait]
pub trait CliProvider: Send + Sync {
    fn name(&self) -> &str;
    async fn check(&self) -> ProviderHealth;
    async fn list_models(&self) -> Vec<String>;
    async fn complete(&self, req: ProviderRequest) -> Result<ProviderResponse, ProviderError>;
    async fn stream(
        &self,
        req: ProviderRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError>;
    async fn evict_session(&self, _conversation_id: &str) {}
    async fn resolve_cache_key(&self, model: Option<&str>, effort: Option<&str>) -> (String, String) {
        let m = model
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let e = effort
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default();
        (m, e)
    }
}
