use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::Path;
use thiserror::Error;

pub const HARD_MAX_CONCURRENT: usize = 2;
pub const HARD_MAX_RPM: usize = 60;
pub const HARD_MAX_RPH: usize = 600;
pub const HARD_MAX_RPD: usize = 3000;
pub const HARD_MIN_TIMEOUT_SECS: u64 = 5;
pub const HARD_MAX_TIMEOUT_SECS: u64 = 900;
pub const HARD_MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
pub const HARD_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
pub const HARD_MAX_SESSION_CACHE_ENTRIES: usize = 128;
pub const HARD_MAX_SESSION_CACHE_TTL_SECS: u64 = 2_592_000;
pub const HARD_MAX_WARM_WORKERS: usize = 4;
pub const HARD_MAX_WARM_WORKER_TTL_SECS: u64 = 3_600;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to parse config TOML: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid configuration: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub limits: LimitsConfig,
    pub agy: AgyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub allow_non_localhost: bool,
    pub api_key: Option<String>,
    pub max_body_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8080,
            allow_non_localhost: false,
            api_key: None,
            max_body_bytes: 2 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LimitsConfig {
    pub max_concurrent: usize,
    pub requests_per_minute: usize,
    pub requests_per_hour: usize,
    pub requests_per_day: usize,
    pub request_timeout_secs: u64,
    pub max_output_bytes: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 1,
            requests_per_minute: 15,
            requests_per_hour: 200,
            requests_per_day: 1000,
            request_timeout_secs: 300,
            max_output_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgyConfig {
    pub binary: String,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub models: Vec<String>,
    pub extra_args: Vec<String>,
    /// Enable prefix-matched `--resume <conversation_id>` delta session caching.
    pub session_cache_enabled: bool,
    /// Maximum cached conversation prefixes kept in memory (hard ceiling: 128).
    pub session_cache_max_entries: usize,
    /// Idle TTL in seconds for cached conversation prefixes (hard ceiling: 2592000 / 30 days).
    pub session_cache_ttl_secs: u64,
    /// Persist session cache hash mappings to disk so chats resume the same `agy` conversation across restarts.
    pub session_cache_persist: bool,
    /// Optional explicit path for the persisted session cache JSON file (defaults to OS cache dir on `serve`).
    pub session_cache_path: Option<String>,
    /// Maximum persistent warm `agy --input-format stream-json` workers kept alive (0 disables, hard ceiling: 4).
    #[serde(alias = "warm_workers")]
    pub max_warm_workers: usize,
    /// Idle TTL in seconds before an unused warm `agy` worker process is terminated.
    pub warm_worker_ttl_secs: u64,
    /// Generate a minimal `chat-only` custom agent (`excludeDefaultComponents: true`, `tools: []`)
    /// inside the isolated workspace and pass `--agent chat-only` when no `--json-schema` is active.
    pub minimal_agent: bool,
    /// Discover installed global plugins via `<binary> plugin list` and exclude them inside the
    /// isolated workspace via `.agents/plugins.json`.
    pub exclude_global_plugins: bool,
    /// Use a single-turn prompt-level JSON envelope for OpenAI `tools` instead of `--json-schema`
    /// (avoids `agy`'s internal multi-turn structured-output loop).
    pub prompt_tool_calling: bool,
    /// Keep reusing a cached conversation when only leading system/developer messages change,
    /// sending a compact `[SYSTEM UPDATE]` delta to preserve live KV prompt caching.
    pub allow_system_prompt_drift: bool,
    /// Optional upper bound on reasoning effort (`minimal|low|medium|high|xhigh|max|ultra`).
    pub max_effort: Option<String>,
}

impl Default for AgyConfig {
    fn default() -> Self {
        Self {
            binary: "agy".to_string(),
            default_model: None,
            default_effort: None,
            models: Vec::new(),
            extra_args: Vec::new(),
            session_cache_enabled: true,
            session_cache_max_entries: 32,
            session_cache_ttl_secs: 604_800,
            session_cache_persist: true,
            session_cache_path: None,
            max_warm_workers: 2,
            warm_worker_ttl_secs: 300,
            minimal_agent: true,
            exclude_global_plugins: true,
            prompt_tool_calling: true,
            allow_system_prompt_drift: true,
            max_effort: None,
        }
    }
}

impl Config {
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        match path {
            Some(p) => {
                let raw = std::fs::read_to_string(p).map_err(|source| ConfigError::Read {
                    path: p.display().to_string(),
                    source,
                })?;
                let cfg: Config = toml::from_str(&raw)?;
                Ok(cfg)
            }
            None => Ok(Self::default()),
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let loopback = is_loopback_host(&self.server.host);
        let has_api_key = self
            .server
            .api_key
            .as_deref()
            .map(|k| !k.trim().is_empty())
            .unwrap_or(false);

        if !loopback && (!self.server.allow_non_localhost || !has_api_key) {
            return Err(ConfigError::Validation(format!(
                "refusing to bind to non-localhost host '{}' unless both allow_non_localhost = true and a non-empty api_key are configured",
                self.server.host
            )));
        }

        if self.server.max_body_bytes == 0 || self.server.max_body_bytes > HARD_MAX_BODY_BYTES {
            return Err(ConfigError::Validation(format!(
                "server.max_body_bytes must be between 1 and {HARD_MAX_BODY_BYTES}"
            )));
        }

        let l = &self.limits;
        if l.max_concurrent == 0 || l.max_concurrent > HARD_MAX_CONCURRENT {
            return Err(ConfigError::Validation(format!(
                "limits.max_concurrent must be between 1 and {HARD_MAX_CONCURRENT}"
            )));
        }
        if l.requests_per_minute == 0 || l.requests_per_minute > HARD_MAX_RPM {
            return Err(ConfigError::Validation(format!(
                "limits.requests_per_minute must be between 1 and {HARD_MAX_RPM}"
            )));
        }
        if l.requests_per_hour == 0 || l.requests_per_hour > HARD_MAX_RPH {
            return Err(ConfigError::Validation(format!(
                "limits.requests_per_hour must be between 1 and {HARD_MAX_RPH}"
            )));
        }
        if l.requests_per_day == 0 || l.requests_per_day > HARD_MAX_RPD {
            return Err(ConfigError::Validation(format!(
                "limits.requests_per_day must be between 1 and {HARD_MAX_RPD}"
            )));
        }
        if l.request_timeout_secs < HARD_MIN_TIMEOUT_SECS
            || l.request_timeout_secs > HARD_MAX_TIMEOUT_SECS
        {
            return Err(ConfigError::Validation(format!(
                "limits.request_timeout_secs must be between {HARD_MIN_TIMEOUT_SECS} and {HARD_MAX_TIMEOUT_SECS}"
            )));
        }
        if l.max_output_bytes == 0 || l.max_output_bytes > HARD_MAX_OUTPUT_BYTES {
            return Err(ConfigError::Validation(format!(
                "limits.max_output_bytes must be between 1 and {HARD_MAX_OUTPUT_BYTES}"
            )));
        }
        if self.agy.binary.trim().is_empty() {
            return Err(ConfigError::Validation(
                "agy.binary must not be empty".to_string(),
            ));
        }
        if self.agy.session_cache_enabled
            && (self.agy.session_cache_max_entries == 0
                || self.agy.session_cache_max_entries > HARD_MAX_SESSION_CACHE_ENTRIES)
        {
            return Err(ConfigError::Validation(format!(
                "agy.session_cache_max_entries must be between 1 and {HARD_MAX_SESSION_CACHE_ENTRIES}"
            )));
        }
        if self.agy.session_cache_ttl_secs > HARD_MAX_SESSION_CACHE_TTL_SECS {
            return Err(ConfigError::Validation(format!(
                "agy.session_cache_ttl_secs must be between 0 and {HARD_MAX_SESSION_CACHE_TTL_SECS}"
            )));
        }
        if self.agy.max_warm_workers > HARD_MAX_WARM_WORKERS {
            return Err(ConfigError::Validation(format!(
                "agy.max_warm_workers must be between 0 and {HARD_MAX_WARM_WORKERS}"
            )));
        }
        if self.agy.warm_worker_ttl_secs > HARD_MAX_WARM_WORKER_TTL_SECS {
            return Err(ConfigError::Validation(format!(
                "agy.warm_worker_ttl_secs must be between 0 and {HARD_MAX_WARM_WORKER_TTL_SECS}"
            )));
        }
        if let Some(max_eff) = self.agy.max_effort.as_deref() {
            let trimmed = max_eff.trim();
            if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("none")
                && crate::provider::agy::normalize_effort(trimmed).is_none()
            {
                return Err(ConfigError::Validation(format!(
                    "agy.max_effort '{trimmed}' is invalid; expected one of minimal, low, medium, high, xhigh, max, ultra"
                )));
            }
        }

        Ok(())
    }

    pub fn default_toml_template() -> &'static str {
        r#"# cli-to-api configuration (all values shown are defaults)

[server]
host = "127.0.0.1"
port = 8080
# Both allow_non_localhost = true and a non-empty api_key are required to bind off-loopback.
allow_non_localhost = false
# api_key = "change-me-local-secret"
max_body_bytes = 2097152

[limits]
# Single-user software guardrails (hard ceilings are enforced in code)
max_concurrent = 1        # hard ceiling: 2
requests_per_minute = 15  # hard ceiling: 60
requests_per_hour = 200   # hard ceiling: 600
requests_per_day = 1000   # hard ceiling: 3000
request_timeout_secs = 300 # range: 5..=900
max_output_bytes = 4194304 # hard ceiling: 33554432

[agy]
binary = "agy"
# default_model = "gemini-helium"
# default_effort = "low"
# Optional static fallback list returned by GET /v1/models when `agy models` is unavailable
models = []
extra_args = []
# Prefix-matched `--resume <conversation_id>` delta caching (falls back to full prompt on edit/branch)
session_cache_enabled = true
session_cache_max_entries = 32   # hard ceiling: 128
session_cache_ttl_secs = 604800  # hard ceiling: 2592000 (30 days)
session_cache_persist = true     # persist hash -> conversation_id mappings on disk (no chat text stored)
# session_cache_path = "~/.cache/cli-to-api/sessions.json"
# Persistent warm `agy --input-format stream-json` workers kept alive between turns (0 disables)
max_warm_workers = 2             # hard ceiling: 4
warm_worker_ttl_secs = 300       # hard ceiling: 3600
# Token & live prompt-cache optimizations
minimal_agent = true             # use minimal chat-only custom agent (excludeDefaultComponents: true)
exclude_global_plugins = true    # exclude global agy plugins/rules/MCPs via .agents/plugins.json
prompt_tool_calling = true       # single-turn prompt JSON tool envelope instead of --json-schema
allow_system_prompt_drift = true # keep live conversation_id on leading system-prompt updates
# max_effort = "medium"          # optional ceiling: minimal|low|medium|high|xhigh|max|ultra
"#
    }
}

pub fn default_session_cache_path() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return Some(std::path::PathBuf::from(dir).join("cli-to-api").join("sessions.json"));
        }
        if let Some(home) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(
                std::path::PathBuf::from(home)
                    .join(".cache")
                    .join("cli-to-api")
                    .join("sessions.json"),
            );
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return Some(
                std::path::PathBuf::from(dir)
                    .join("cli-to-api")
                    .join("sessions.json"),
            );
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return Some(
                std::path::PathBuf::from(home)
                    .join(".cache")
                    .join("cli-to-api")
                    .join("sessions.json"),
            );
        }
        None
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let cfg = Config::default();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn default_toml_template_parses_and_validates() {
        let cfg: Config = toml::from_str(Config::default_toml_template()).unwrap();
        assert!(cfg.validate().is_ok());
        assert!(cfg.agy.session_cache_enabled);
        assert_eq!(cfg.agy.session_cache_max_entries, 32);
        assert_eq!(cfg.agy.session_cache_ttl_secs, 604_800);
        assert!(cfg.agy.session_cache_persist);
        assert!(cfg.agy.session_cache_path.is_none());
        assert_eq!(cfg.agy.max_warm_workers, 2);
        assert!(cfg.agy.minimal_agent);
        assert!(cfg.agy.exclude_global_plugins);
        assert!(cfg.agy.prompt_tool_calling);
        assert!(cfg.agy.allow_system_prompt_drift);
        assert!(cfg.agy.max_effort.is_none());
    }

    #[test]
    fn non_localhost_requires_opt_in_and_api_key() {
        let mut cfg = Config::default();
        cfg.server.host = "0.0.0.0".to_string();
        assert!(cfg.validate().is_err());

        cfg.server.allow_non_localhost = true;
        assert!(cfg.validate().is_err());

        cfg.server.api_key = Some("   ".to_string());
        assert!(cfg.validate().is_err());

        cfg.server.api_key = Some("local-secret".to_string());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn loopback_hosts_are_recognized() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.0.0.42"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("192.168.1.10"));
    }

    #[test]
    fn hard_ceilings_are_enforced() {
        let mut cfg = Config::default();
        cfg.limits.max_concurrent = HARD_MAX_CONCURRENT + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.limits.requests_per_minute = HARD_MAX_RPM + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.limits.requests_per_hour = HARD_MAX_RPH + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.limits.requests_per_day = HARD_MAX_RPD + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.limits.request_timeout_secs = 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.limits.request_timeout_secs = HARD_MAX_TIMEOUT_SECS + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.agy.session_cache_max_entries = HARD_MAX_SESSION_CACHE_ENTRIES + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.agy.session_cache_ttl_secs = HARD_MAX_SESSION_CACHE_TTL_SECS + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.agy.max_warm_workers = HARD_MAX_WARM_WORKERS + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.agy.warm_worker_ttl_secs = HARD_MAX_WARM_WORKER_TTL_SECS + 1;
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.agy.max_effort = Some("bogus".to_string());
        assert!(cfg.validate().is_err());

        let mut cfg = Config::default();
        cfg.agy.max_effort = Some("medium".to_string());
        assert!(cfg.validate().is_ok());

        let mut cfg = Config::default();
        cfg.agy.max_effort = Some("none".to_string());
        assert!(cfg.validate().is_ok());
    }
}
