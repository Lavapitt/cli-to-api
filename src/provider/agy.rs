use crate::config::AgyConfig;
use crate::provider::{
    CliProvider, ProviderError, ProviderHealth, ProviderRequest, ProviderResponse, ProviderUsage,
    StreamEvent,
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::RwLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogEntry {
    pub base: String,
    pub supported_efforts: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AgyProvider {
    binary: String,
    default_model: Option<String>,
    default_effort: Option<String>,
    configured_models: Vec<String>,
    extra_args: Vec<String>,
    timeout_secs: u64,
    max_output_bytes: usize,
    catalog: Arc<RwLock<Vec<ModelCatalogEntry>>>,
}

impl AgyProvider {
    pub fn new(config: &AgyConfig, timeout_secs: u64, max_output_bytes: usize) -> Self {
        Self {
            binary: config.binary.clone(),
            default_model: config.default_model.clone(),
            default_effort: config.default_effort.clone(),
            configured_models: config.models.clone(),
            extra_args: config.extra_args.clone(),
            timeout_secs,
            max_output_bytes,
            catalog: Arc::new(RwLock::new(Vec::new())),
        }
    }

    async fn get_catalog(&self) -> Vec<ModelCatalogEntry> {
        {
            let guard = self.catalog.read().await;
            if !guard.is_empty() {
                return guard.clone();
            }
        }
        let fetched = self.fetch_models_catalog().await;
        if !fetched.is_empty() {
            let mut guard = self.catalog.write().await;
            *guard = fetched.clone();
        }
        fetched
    }

    async fn fetch_models_catalog(&self) -> Vec<ModelCatalogEntry> {
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new(&self.binary)
                .arg("models")
                .stdin(Stdio::null())
                .output(),
        )
        .await;

        if let Ok(Ok(res)) = out {
            if res.status.success() {
                let text = String::from_utf8_lossy(&res.stdout);
                let parsed = parse_models_catalog(&text);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
        Vec::new()
    }

    fn prepare_temp_dir(&self, json_schema: Option<&Value>) -> Result<TempDir, ProviderError> {
        let dir = TempDir::new()?;
        let settings = json!({
            "agentMode": "",
            "toolPermission": "strict",
            "permissions": {
                "deny": [
                    "read_file(*)",
                    "write_file(*)",
                    "read_url(*)",
                    "execute_url(*)",
                    "download_url(*)",
                    "command(*)",
                    "mcp(*)"
                ]
            }
        });
        let settings_path = dir.path().join("settings.json");
        std::fs::write(&settings_path, serde_json::to_vec(&settings).unwrap())?;

        if let Some(schema) = json_schema {
            let schema_path = dir.path().join("schema.json");
            std::fs::write(
                &schema_path,
                serde_json::to_vec(schema).map_err(|e| ProviderError::Parse(e.to_string()))?,
            )?;
        }
        Ok(dir)
    }

    fn build_command(
        &self,
        req: &ProviderRequest,
        output_format: &str,
        temp_dir: &Path,
        catalog: &[ModelCatalogEntry],
    ) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(temp_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let settings_path = temp_dir.join("settings.json");
        cmd.arg("-p")
            .arg(&req.prompt)
            .arg("--output-format")
            .arg(output_format)
            .arg("--disable-slash-commands")
            .arg("--print-timeout")
            .arg(format!("{}s", self.timeout_secs))
            .arg("--settings")
            .arg(settings_path);

        if req.json_schema.is_some() {
            cmd.arg("--json-schema").arg(temp_dir.join("schema.json"));
        }

        let (resolved_model, resolved_effort) = resolve_model_and_effort(
            req.model.as_deref(),
            req.effort.as_deref(),
            self.default_model.as_deref(),
            self.default_effort.as_deref(),
            catalog,
        );

        if let Some(model) = resolved_model {
            cmd.arg("--model").arg(model);
        }

        if let Some(effort) = resolved_effort {
            cmd.arg("--effort").arg(effort);
        }

        for arg in &self.extra_args {
            cmd.arg(arg);
        }

        cmd
    }
}

#[derive(Debug, Deserialize)]
struct AgyJsonEnvelope {
    status: Option<String>,
    response: Option<String>,
    error: Option<String>,
    structured_output: Option<Value>,
    usage: Option<AgyUsage>,
}

#[derive(Debug, Deserialize)]
struct AgyUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

impl From<AgyUsage> for ProviderUsage {
    fn from(u: AgyUsage) -> Self {
        let total = if u.total_tokens > 0 {
            u.total_tokens
        } else {
            u.input_tokens.saturating_add(u.output_tokens)
        };
        Self {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            total_tokens: total,
        }
    }
}

#[derive(Debug, Deserialize)]
struct AgyStreamEnvelope {
    event: Option<String>,
    step_update: Option<AgyStepUpdate>,
    result: Option<AgyJsonEnvelope>,
}

#[derive(Debug, Deserialize)]
struct AgyStepUpdate {
    step_type: Option<String>,
    text_delta: Option<String>,
    usage: Option<AgyUsage>,
}

pub fn parse_agy_json_output(raw: &str) -> Result<ProviderResponse, ProviderError> {
    let trimmed = raw.trim();
    let envelope: AgyJsonEnvelope = serde_json::from_str(trimmed)
        .map_err(|e| ProviderError::Parse(format!("invalid JSON from agy: {e}; raw: {trimmed}")))?;

    if let Some(status) = envelope.status.as_deref() {
        if !status.eq_ignore_ascii_case("SUCCESS") {
            let msg = envelope
                .error
                .unwrap_or_else(|| format!("agy finished with status {status}"));
            return Err(ProviderError::Remote(msg));
        }
    }

    let text = envelope.response.unwrap_or_default();
    let usage = envelope.usage.map(Into::into).unwrap_or_default();
    Ok(ProviderResponse {
        text,
        structured_output: envelope.structured_output,
        usage,
    })
}

pub fn parse_agy_stream_line(line: &str) -> Result<Option<StreamEvent>, ProviderError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let env: AgyStreamEnvelope = serde_json::from_str(trimmed)
        .map_err(|e| ProviderError::Parse(format!("invalid NDJSON line from agy: {e}")))?;

    match env.event.as_deref() {
        Some("step_update") => {
            if let Some(step) = env.step_update {
                if step.step_type.as_deref() == Some("agent_response") {
                    if let Some(delta) = step.text_delta {
                        if !delta.is_empty() {
                            return Ok(Some(StreamEvent::TextDelta(delta)));
                        }
                    }
                    if let Some(usage) = step.usage {
                        return Ok(Some(StreamEvent::Usage(usage.into())));
                    }
                }
            }
            Ok(None)
        }
        Some("result") => {
            if let Some(res) = env.result {
                if let Some(status) = res.status.as_deref() {
                    if !status.eq_ignore_ascii_case("SUCCESS") {
                        let msg = res
                            .error
                            .unwrap_or_else(|| format!("agy finished with status {status}"));
                        return Err(ProviderError::Remote(msg));
                    }
                }
                if let Some(usage) = res.usage {
                    return Ok(Some(StreamEvent::Usage(usage.into())));
                }
            }
            Ok(Some(StreamEvent::Done))
        }
        _ => Ok(None),
    }
}

const EFFORT_SUFFIXES: &[&str] = &["minimal", "xhigh", "medium", "ultra", "high", "low", "max"];
const EFFORT_RANK: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

pub fn split_effort_suffix(slug: &str) -> (&str, Option<&str>) {
    for suffix in EFFORT_SUFFIXES {
        if let Some(prefix) = slug.strip_suffix(suffix) {
            if let Some(base) = prefix.strip_suffix('-') {
                if !base.is_empty() {
                    return (base, Some(suffix));
                }
            }
        }
    }
    (slug, None)
}

pub fn normalize_effort(effort: &str) -> Option<&'static str> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" => None,
        "min" | "minimal" => Some("minimal"),
        "low" => Some("low"),
        "med" | "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => None,
    }
}

fn effort_rank(effort: &str) -> usize {
    EFFORT_RANK.iter().position(|&e| e == effort).unwrap_or(1)
}

fn clamp_effort(target: &str, supported: &[String]) -> String {
    if supported.iter().any(|s| s == target) {
        return target.to_string();
    }
    let target_rank = effort_rank(target);
    // Prefer the closest supported effort, breaking ties toward the lower rank.
    supported
        .iter()
        .min_by_key(|s| {
            let r = effort_rank(s);
            let dist = r.abs_diff(target_rank);
            (dist, r)
        })
        .cloned()
        .unwrap_or_else(|| target.to_string())
}

pub fn resolve_model_and_effort(
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    default_model: Option<&str>,
    default_effort: Option<&str>,
    catalog: &[ModelCatalogEntry],
) -> (Option<String>, Option<String>) {
    let raw_model = requested_model
        .or(default_model)
        .map(str::trim)
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("default"));

    let (base_model, embedded_effort) = match raw_model {
        Some(m) => {
            let (base, embedded) = split_effort_suffix(m);
            (Some(base.to_string()), embedded)
        }
        None => (None, None),
    };

    let explicit_none = requested_effort
        .map(|e| e.trim().eq_ignore_ascii_case("none"))
        .unwrap_or(false);

    let mut chosen_effort: Option<String> = if explicit_none {
        None
    } else if let Some(req_e) = requested_effort.and_then(normalize_effort) {
        Some(req_e.to_string())
    } else if let Some(emb_e) = embedded_effort {
        Some(emb_e.to_string())
    } else {
        default_effort
            .and_then(normalize_effort)
            .map(str::to_string)
    };

    if let Some(ref base) = base_model {
        if let Some(entry) = catalog.iter().find(|e| e.base == *base) {
            if entry.supported_efforts.is_empty() {
                chosen_effort = None;
            } else if let Some(ref eff) = chosen_effort {
                chosen_effort = Some(clamp_effort(eff, &entry.supported_efforts));
            }
        }
    }

    (base_model, chosen_effort)
}

pub fn parse_models_catalog(raw: &str) -> Vec<ModelCatalogEntry> {
    let mut entries: Vec<ModelCatalogEntry> = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.to_ascii_lowercase().starts_with("available models")
            || line.starts_with("---")
        {
            continue;
        }
        let trimmed = line.trim_start_matches(['-', '*', ' ']).trim();
        let slug = if trimmed.contains('\t') {
            trimmed.split('\t').next().map(str::trim).unwrap_or("")
        } else {
            trimmed
        };
        if slug.is_empty() {
            continue;
        }

        let (base, effort) = split_effort_suffix(slug);
        if let Some(existing) = entries.iter_mut().find(|e| e.base == base) {
            if let Some(eff) = effort {
                if !existing.supported_efforts.iter().any(|x| x == eff) {
                    existing.supported_efforts.push(eff.to_string());
                }
            }
        } else {
            let supported_efforts = effort.map(|eff| vec![eff.to_string()]).unwrap_or_default();
            entries.push(ModelCatalogEntry {
                base: base.to_string(),
                supported_efforts,
            });
        }
    }
    entries
}

pub fn parse_models_output(raw: &str) -> Vec<String> {
    parse_models_catalog(raw)
        .into_iter()
        .map(|entry| entry.base)
        .collect()
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> Result<String, ProviderError> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Err(ProviderError::OutputTooLarge { max_bytes });
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[async_trait]
impl CliProvider for AgyProvider {
    fn name(&self) -> &str {
        "agy"
    }

    async fn check(&self) -> ProviderHealth {
        let version_out = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new(&self.binary)
                .arg("--version")
                .stdin(Stdio::null())
                .output(),
        )
        .await;

        let version = match version_out {
            Ok(Ok(out)) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                Some(if text.is_empty() {
                    "unknown".to_string()
                } else {
                    text
                })
            }
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return ProviderHealth {
                    ok: false,
                    provider: "agy".to_string(),
                    binary: self.binary.clone(),
                    version: None,
                    authenticated: None,
                    details: Some(if stderr.is_empty() {
                        format!("exited with status {}", out.status)
                    } else {
                        stderr
                    }),
                };
            }
            Ok(Err(err)) => {
                return ProviderHealth {
                    ok: false,
                    provider: "agy".to_string(),
                    binary: self.binary.clone(),
                    version: None,
                    authenticated: None,
                    details: Some(format!("binary not executable: {err}")),
                };
            }
            Err(_) => {
                return ProviderHealth {
                    ok: false,
                    provider: "agy".to_string(),
                    binary: self.binary.clone(),
                    version: None,
                    authenticated: None,
                    details: Some("version check timed out".to_string()),
                };
            }
        };

        let auth_out = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new(&self.binary)
                .args(["login", "--status"])
                .stdin(Stdio::null())
                .output(),
        )
        .await;

        let (authenticated, details) = match auth_out {
            Ok(Ok(out)) if out.status.success() => (Some(true), None),
            Ok(Ok(out)) => {
                let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let alt = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let detail = if !msg.is_empty() { msg } else { alt };
                (
                    Some(false),
                    if detail.is_empty() {
                        Some("not authenticated; run `agy login`".to_string())
                    } else {
                        Some(detail)
                    },
                )
            }
            _ => (None, Some("could not determine login status".to_string())),
        };

        ProviderHealth {
            ok: authenticated.unwrap_or(true),
            provider: "agy".to_string(),
            binary: self.binary.clone(),
            version,
            authenticated,
            details,
        }
    }

    async fn list_models(&self) -> Vec<String> {
        let fetched = self.fetch_models_catalog().await;
        if !fetched.is_empty() {
            let names: Vec<String> = fetched.iter().map(|e| e.base.clone()).collect();
            let mut guard = self.catalog.write().await;
            *guard = fetched;
            return names;
        }

        if !self.configured_models.is_empty() {
            return self.configured_models.clone();
        }

        if let Some(default) = &self.default_model {
            let (base, _) = split_effort_suffix(default.trim());
            return vec![base.to_string()];
        }

        vec!["default".to_string()]
    }

    async fn complete(&self, req: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let catalog = self.get_catalog().await;
        let temp_dir = self.prepare_temp_dir(req.json_schema.as_ref())?;
        let mut cmd = self.build_command(&req, "json", temp_dir.path(), &catalog);

        let mut child = cmd.spawn().map_err(|source| ProviderError::Spawn {
            binary: self.binary.clone(),
            source,
        })?;

        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let max_bytes = self.max_output_bytes;
        let timeout_secs = self.timeout_secs;

        let run = async move {
            let (stdout_res, stderr_res, status_res) = tokio::join!(
                read_capped(stdout, max_bytes),
                read_capped(stderr, 64 * 1024),
                child.wait(),
            );
            let stdout_str = stdout_res?;
            let stderr_str = stderr_res.unwrap_or_default();
            let status = status_res?;

            if !stdout_str.trim().is_empty() {
                if let Ok(parsed) = parse_agy_json_output(&stdout_str) {
                    return Ok(parsed);
                }
                if !status.success() {
                    parse_agy_json_output(&stdout_str)?;
                }
            }

            if !status.success() {
                let msg = if !stderr_str.trim().is_empty() {
                    stderr_str.trim().to_string()
                } else if !stdout_str.trim().is_empty() {
                    stdout_str.trim().to_string()
                } else {
                    format!("agy exited with status {status}")
                };
                return Err(ProviderError::Remote(msg));
            }

            parse_agy_json_output(&stdout_str)
        };

        let result = tokio::time::timeout(Duration::from_secs(timeout_secs), run)
            .await
            .map_err(|_| ProviderError::Timeout { timeout_secs })?;

        drop(temp_dir);
        result
    }

    async fn stream(
        &self,
        req: ProviderRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let catalog = self.get_catalog().await;
        let temp_dir = self.prepare_temp_dir(req.json_schema.as_ref())?;
        let mut cmd = self.build_command(&req, "stream-json", temp_dir.path(), &catalog);

        let mut child = cmd.spawn().map_err(|source| ProviderError::Spawn {
            binary: self.binary.clone(),
            source,
        })?;

        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let max_bytes = self.max_output_bytes;
        let timeout_secs = self.timeout_secs;

        let s = async_stream::stream! {
            // Keep child process and isolated temp_dir alive for the lifetime of the stream.
            let _temp_dir = temp_dir;
            let mut child = child;
            let mut lines = BufReader::new(stdout).lines();
            let mut total_bytes = 0usize;
            let mut saw_done = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

            loop {
                let next_line = tokio::time::timeout_at(deadline, lines.next_line()).await;
                let line = match next_line {
                    Err(_) => {
                        let _ = child.kill().await;
                        yield Err(ProviderError::Timeout { timeout_secs });
                        return;
                    }
                    Ok(Err(e)) => {
                        let _ = child.kill().await;
                        yield Err(ProviderError::Io(e));
                        return;
                    }
                    Ok(Ok(None)) => break,
                    Ok(Ok(Some(l))) => l,
                };

                total_bytes = total_bytes.saturating_add(line.len());
                if total_bytes > max_bytes {
                    let _ = child.kill().await;
                    yield Err(ProviderError::OutputTooLarge { max_bytes });
                    return;
                }

                match parse_agy_stream_line(&line) {
                    Ok(Some(StreamEvent::Done)) => {
                        saw_done = true;
                        yield Ok(StreamEvent::Done);
                    }
                    Ok(Some(ev)) => yield Ok(ev),
                    Ok(None) => {}
                    Err(e) => {
                        let _ = child.kill().await;
                        yield Err(e);
                        return;
                    }
                }
            }

            let status = child.wait().await;
            let stderr_text = read_capped(stderr, 16 * 1024).await.unwrap_or_default();

            match status {
                Ok(st) if st.success() => {
                    if !saw_done {
                        yield Ok(StreamEvent::Done);
                    }
                }
                Ok(st) => {
                    let msg = if !stderr_text.trim().is_empty() {
                        stderr_text.trim().to_string()
                    } else {
                        format!("agy exited with status {st}")
                    };
                    yield Err(ProviderError::Remote(msg));
                }
                Err(e) => yield Err(ProviderError::Io(e)),
            }
        };

        Ok(Box::pin(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_success_json_envelope() {
        let raw = r#"{
            "conversation_id": "abc",
            "status": "SUCCESS",
            "response": "Hello world\n",
            "duration_seconds": 1.2,
            "num_turns": 1,
            "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 }
        }"#;
        let res = parse_agy_json_output(raw).unwrap();
        assert_eq!(res.text, "Hello world\n");
        assert_eq!(res.usage.input_tokens, 10);
        assert_eq!(res.usage.output_tokens, 5);
        assert_eq!(res.usage.total_tokens, 15);
    }

    #[test]
    fn parses_error_json_envelope() {
        let raw = r#"{
            "status": "ERROR",
            "response": "",
            "error": "invalid model selection"
        }"#;
        let err = parse_agy_json_output(raw).unwrap_err();
        assert!(err.to_string().contains("invalid model selection"));
    }

    #[test]
    fn parses_stream_json_events() {
        let init = r#"{"event":"init","init":{"cwd":"/tmp"}}"#;
        assert!(parse_agy_stream_line(init).unwrap().is_none());

        let delta = r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"Hi "}}"#;
        match parse_agy_stream_line(delta).unwrap() {
            Some(StreamEvent::TextDelta(t)) => assert_eq!(t, "Hi "),
            other => panic!("expected TextDelta, got {other:?}"),
        }

        let res = r#"{"event":"result","result":{"status":"SUCCESS","response":"Hi ","usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}}"#;
        match parse_agy_stream_line(res).unwrap() {
            Some(StreamEvent::Usage(u)) => assert_eq!(u.total_tokens, 4),
            other => panic!("expected Usage, got {other:?}"),
        }

        let err_res = r#"{"event":"result","result":{"status":"ERROR","error":"boom"}}"#;
        assert!(parse_agy_stream_line(err_res).is_err());
    }

    #[test]
    fn parses_models_catalog_and_deduplicates() {
        let raw = "\
gemini-4-neon-high\tGemini Neon (High)
gemini-4-neon-xhigh\tGemini Neon (XHigh)
gemini-4-neon-medium\tGemini Neon (Medium)
gemini-4-neon-low\tGemini Neon (Low)
gemini-pro-orchestrator\tOrchestrator (Carbon)
claude-sonnet-5-5-low\tClaude Sonnet 5.5 (Low)
claude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)
future-model-minimal\tFuture (Minimal)
future-model-max\tFuture (Max)
future-model-ultra\tFuture (Ultra)
";
        let catalog = parse_models_catalog(raw);
        assert_eq!(catalog.len(), 4);
        assert_eq!(catalog[0].base, "gemini-4-neon");
        assert_eq!(
            catalog[0].supported_efforts,
            vec!["high", "xhigh", "medium", "low"]
        );
        assert_eq!(catalog[1].base, "gemini-pro-orchestrator");
        assert!(catalog[1].supported_efforts.is_empty());
        assert_eq!(catalog[2].base, "claude-sonnet-5-5");
        assert_eq!(catalog[2].supported_efforts, vec!["low", "high"]);
        assert_eq!(catalog[3].base, "future-model");
        assert_eq!(
            catalog[3].supported_efforts,
            vec!["minimal", "max", "ultra"]
        );

        let names = parse_models_output(raw);
        assert_eq!(
            names,
            vec![
                "gemini-4-neon",
                "gemini-pro-orchestrator",
                "claude-sonnet-5-5",
                "future-model"
            ]
        );
    }

    #[test]
    fn resolves_model_and_effort_without_conflicts() {
        let catalog = parse_models_catalog(
            "gemini-4-neon-low\tL\ngemini-4-neon-medium\tM\ngemini-4-neon-high\tH\ngemini-4-neon-xhigh\tX\n\
             gemini-pro-orchestrator\tO\n\
             claude-sonnet-5-5-low\tSL\nclaude-sonnet-5-5-medium\tSM\nclaude-sonnet-5-5-high\tSH\n\
             future-model-minimal\tFM\nfuture-model-max\tFX\nfuture-model-ultra\tFU\n",
        );

        // Base model + effort
        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-neon"), Some("low"), None, None, &catalog),
            (Some("gemini-4-neon".into()), Some("low".into()))
        );

        // Suffixed model + conflicting requested effort strips suffix and uses requested effort
        assert_eq!(
            resolve_model_and_effort(
                Some("gemini-4-neon-medium"),
                Some("low"),
                None,
                None,
                &catalog
            ),
            (Some("gemini-4-neon".into()), Some("low".into()))
        );

        // Suffixed model with no requested effort preserves embedded effort
        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-neon-medium"), None, None, None, &catalog),
            (Some("gemini-4-neon".into()), Some("medium".into()))
        );

        // Explicit none drops effort even if embedded or default exists
        assert_eq!(
            resolve_model_and_effort(
                Some("gemini-4-neon-medium"),
                Some("none"),
                None,
                Some("high"),
                &catalog
            ),
            (Some("gemini-4-neon".into()), None)
        );

        // Model without effort support drops --effort
        assert_eq!(
            resolve_model_and_effort(
                Some("gemini-pro-orchestrator"),
                Some("medium"),
                None,
                None,
                &catalog
            ),
            (Some("gemini-pro-orchestrator".into()), None)
        );

        // Preserves minimal, max, and ultra when the model supports them
        assert_eq!(
            resolve_model_and_effort(Some("future-model"), Some("minimal"), None, None, &catalog),
            (Some("future-model".into()), Some("minimal".into()))
        );
        assert_eq!(
            resolve_model_and_effort(Some("future-model"), Some("max"), None, None, &catalog),
            (Some("future-model".into()), Some("max".into()))
        );
        assert_eq!(
            resolve_model_and_effort(Some("future-model"), Some("ultra"), None, None, &catalog),
            (Some("future-model".into()), Some("ultra".into()))
        );

        // Clamps minimal -> low and max/ultra -> nearest supported effort when unsupported
        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-neon"), Some("minimal"), None, None, &catalog),
            (Some("gemini-4-neon".into()), Some("low".into()))
        );
        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-neon"), Some("max"), None, None, &catalog),
            (Some("gemini-4-neon".into()), Some("xhigh".into()))
        );
        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-neon"), Some("ultra"), None, None, &catalog),
            (Some("gemini-4-neon".into()), Some("xhigh".into()))
        );
        assert_eq!(
            resolve_model_and_effort(
                Some("claude-sonnet-5-5"),
                Some("xhigh"),
                None,
                None,
                &catalog
            ),
            (Some("claude-sonnet-5-5".into()), Some("high".into()))
        );
        assert_eq!(
            resolve_model_and_effort(
                Some("claude-sonnet-5-5"),
                Some("ultra"),
                None,
                None,
                &catalog
            ),
            (Some("claude-sonnet-5-5".into()), Some("high".into()))
        );

        // Hermes effort aliases & native levels
        assert_eq!(normalize_effort("min"), Some("minimal"));
        assert_eq!(normalize_effort("minimal"), Some("minimal"));
        assert_eq!(normalize_effort("med"), Some("medium"));
        assert_eq!(normalize_effort("max"), Some("max"));
        assert_eq!(normalize_effort("ultra"), Some("ultra"));
        assert_eq!(normalize_effort("none"), None);
    }

    #[test]
    fn parses_models_list_output() {
        let raw = "Available models:\n  Gemini 3.6 Flash (High)\n- Claude Sonnet\ngemini-4-neon-high\tGemini Neon (High)\n\n";
        let models = parse_models_output(raw);
        assert_eq!(
            models,
            vec!["Gemini 3.6 Flash (High)", "Claude Sonnet", "gemini-4-neon"]
        );
    }
}
