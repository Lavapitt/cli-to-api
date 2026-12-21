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
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct AgyProvider {
    binary: String,
    default_model: Option<String>,
    default_effort: Option<String>,
    configured_models: Vec<String>,
    extra_args: Vec<String>,
    timeout_secs: u64,
    max_output_bytes: usize,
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
        }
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

        if let Some(model) = req.model.as_deref().or(self.default_model.as_deref()) {
            let trimmed = model.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("default") {
                cmd.arg("--model").arg(trimmed);
            }
        }

        if let Some(effort) = req.effort.as_deref().or(self.default_effort.as_deref()) {
            let trimmed = effort.trim();
            if !trimmed.is_empty() {
                cmd.arg("--effort").arg(trimmed);
            }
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

pub fn parse_models_output(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.to_ascii_lowercase().starts_with("available models")
                && !line.starts_with("---")
        })
        .filter_map(|line| {
            let trimmed = line.trim_start_matches(['-', '*', ' ']).trim();
            if trimmed.contains('\t') {
                trimmed.split('\t').next().map(str::trim)
            } else {
                Some(trimmed)
            }
        })
        .filter(|s| !s.is_empty())
        .map(str::to_string)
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
                let parsed = parse_models_output(&text);
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }

        if !self.configured_models.is_empty() {
            return self.configured_models.clone();
        }

        if let Some(default) = &self.default_model {
            return vec![default.clone()];
        }

        vec!["default".to_string()]
    }

    async fn complete(&self, req: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let temp_dir = self.prepare_temp_dir(req.json_schema.as_ref())?;
        let mut cmd = self.build_command(&req, "json", temp_dir.path());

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
        let temp_dir = self.prepare_temp_dir(req.json_schema.as_ref())?;
        let mut cmd = self.build_command(&req, "stream-json", temp_dir.path());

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
    fn parses_models_list_output() {
        let raw = "Available models:\n  Gemini 3.6 Flash (High)\n- Claude Sonnet\ngemini-4-neon-high\tGemini Neon (High)\n\n";
        let models = parse_models_output(raw);
        assert_eq!(
            models,
            vec![
                "Gemini 3.6 Flash (High)",
                "Claude Sonnet",
                "gemini-4-neon-high"
            ]
        );
    }
}
