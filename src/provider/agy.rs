use crate::config::AgyConfig;
use crate::provider::{
    CliProvider, ProviderError, ProviderHealth, ProviderRequest, ProviderResponse, ProviderUsage,
    StreamEvent,
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::RwLock;
use tracing::{debug, warn};

const STDERR_CAP_BYTES: usize = 32 * 1024;
const WORKER_REAP_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogEntry {
    pub base: String,
    pub supported_efforts: Vec<String>,
}

impl ModelCatalogEntry {
    pub fn sorted_efforts(&self) -> Vec<String> {
        let mut sorted = self.supported_efforts.clone();
        sorted.sort_by_key(|e| effort_rank(e));
        sorted
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerConfigSig {
    model: Option<String>,
    effort: Option<String>,
    schema_hash: Option<[u8; 32]>,
    minimal_agent: bool,
}

#[derive(Debug)]
struct IsolatedWorkspace {
    _temp_dir: TempDir,
    root: PathBuf,
    settings_path: PathBuf,
    minimal_agent: bool,
    schema_paths: Mutex<HashMap<[u8; 32], PathBuf>>,
}

const CHAT_ONLY_AGENT_NAME: &str = "chat-only";
const CHAT_ONLY_AGENT_MD: &str = r#"---
name: chat-only
description: Minimal chat-only language model backend for cli-to-api.
tools: []
excludeDefaultComponents: true
mainAgent: true
subagent: false
---
You are a chat-only language model behind an OpenAI-compatible API. Respond directly and concisely to the conversation. Do not invoke any local tools, commands, or file operations.
"#;

impl IsolatedWorkspace {
    fn create(minimal_agent: bool, excluded_plugins: &[String]) -> Result<Self, ProviderError> {
        let dir = TempDir::new()?;
        let root = dir.path().to_path_buf();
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
        let settings_path = root.join("settings.json");
        std::fs::write(&settings_path, serde_json::to_vec(&settings).unwrap())?;

        if minimal_agent {
            let agent_dir = root.join(".agents").join("agents").join(CHAT_ONLY_AGENT_NAME);
            std::fs::create_dir_all(&agent_dir)?;
            std::fs::write(agent_dir.join("agent.md"), CHAT_ONLY_AGENT_MD)?;
        }

        if !excluded_plugins.is_empty() {
            let agents_dir = root.join(".agents");
            std::fs::create_dir_all(&agents_dir)?;
            let plugins_json = json!({ "exclude": excluded_plugins });
            std::fs::write(
                agents_dir.join("plugins.json"),
                serde_json::to_vec(&plugins_json).unwrap(),
            )?;
        }

        Ok(Self {
            _temp_dir: dir,
            root,
            settings_path,
            minimal_agent,
            schema_paths: Mutex::new(HashMap::new()),
        })
    }

    fn schema_path_for(&self, schema: &Value) -> Result<([u8; 32], PathBuf), ProviderError> {
        let bytes = serde_json::to_vec(schema).map_err(|e| ProviderError::Parse(e.to_string()))?;
        let hash: [u8; 32] = Sha256::digest(&bytes).into();

        let mut cache = self
            .schema_paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = cache.get(&hash) {
            if existing.exists() {
                return Ok((hash, existing.clone()));
            }
        }

        let hex_prefix: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
        let path = self.root.join(format!("schema-{hex_prefix}.json"));
        std::fs::write(&path, &bytes)?;
        cache.insert(hash, path.clone());
        Ok((hash, path))
    }
}

struct WarmWorker {
    conversation_id: String,
    sig: WorkerConfigSig,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_lines: tokio::io::Lines<BufReader<ChildStdout>>,
    stderr_buf: Arc<Mutex<String>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    last_used: Instant,
    turn_count: u32,
}

impl WarmWorker {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn flush_stderr_and_snapshot(&mut self) -> String {
        if let Some(task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(200), task).await;
        }
        self.stderr_buf
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .trim()
            .to_string()
    }
}

enum PrimeOutcome {
    Completed(Vec<StreamEvent>),
    Streaming(Box<PrimedStream>),
}

struct PrimedStream {
    worker: WarmWorker,
    write_handle: tokio::task::JoinHandle<Result<ChildStdin, std::io::Error>>,
    buffered: Vec<StreamEvent>,
    total_bytes: usize,
    emitted_cid: bool,
    saw_text_delta: bool,
    deadline: tokio::time::Instant,
}

struct WarmWorkerPool {
    max_workers: usize,
    ttl: Duration,
    workers: Mutex<Vec<WarmWorker>>,
}

impl std::fmt::Debug for WarmWorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.workers.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("WarmWorkerPool")
            .field("max_workers", &self.max_workers)
            .field("ttl", &self.ttl)
            .field("active_workers", &count)
            .finish()
    }
}

impl WarmWorkerPool {
    fn new(max_workers: usize, ttl: Duration) -> Arc<Self> {
        let pool = Arc::new(Self {
            max_workers,
            ttl,
            workers: Mutex::new(Vec::new()),
        });

        if max_workers > 0 && !ttl.is_zero() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let weak: Weak<Self> = Arc::downgrade(&pool);
                handle.spawn(async move {
                    let mut ticker = tokio::time::interval(WORKER_REAP_INTERVAL);
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    ticker.tick().await;
                    loop {
                        ticker.tick().await;
                        let Some(p) = weak.upgrade() else {
                            break;
                        };
                        p.prune_expired();
                    }
                });
            }
        }

        pool
    }

    fn enabled(&self) -> bool {
        self.max_workers > 0 && !self.ttl.is_zero()
    }

    fn prune_expired(&self) {
        let now = Instant::now();
        let mut guard = self
            .workers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain_mut(|w| now.saturating_duration_since(w.last_used) < self.ttl && w.is_alive());
    }

    fn take_matching(&self, conversation_id: &str, sig: &WorkerConfigSig) -> Option<WarmWorker> {
        if !self.enabled() {
            return None;
        }
        let now = Instant::now();
        let mut guard = self
            .workers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain_mut(|w| now.saturating_duration_since(w.last_used) < self.ttl && w.is_alive());

        if let Some(pos) = guard
            .iter()
            .position(|w| w.conversation_id == conversation_id && w.sig == *sig)
        {
            return Some(guard.swap_remove(pos));
        }
        None
    }

    fn park(&self, mut worker: WarmWorker) {
        if !self.enabled() || worker.conversation_id.is_empty() || worker.stdin.is_none() {
            return;
        }
        if !worker.is_alive() {
            return;
        }
        worker.last_used = Instant::now();

        let now = worker.last_used;
        let mut guard = self
            .workers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain_mut(|w| {
            w.conversation_id != worker.conversation_id
                && now.saturating_duration_since(w.last_used) < self.ttl
                && w.is_alive()
        });

        while guard.len() >= self.max_workers {
            // Prefer evicting single-turn utility workers before multi-turn active chats.
            let victim_idx = guard
                .iter()
                .enumerate()
                .filter(|(_, w)| w.turn_count <= 1)
                .min_by_key(|(_, w)| w.last_used)
                .map(|(i, _)| i)
                .or_else(|| {
                    guard
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, w)| w.last_used)
                        .map(|(i, _)| i)
                });
            if let Some(evict_idx) = victim_idx {
                let evicted = guard.swap_remove(evict_idx);
                debug!(
                    conversation_id = %evicted.conversation_id,
                    turn_count = evicted.turn_count,
                    "evicting idle warm agy worker"
                );
                drop(evicted);
            } else {
                break;
            }
        }

        debug!(
            conversation_id = %worker.conversation_id,
            pool_size = guard.len() + 1,
            "parked warm agy worker"
        );
        guard.push(worker);
    }

    fn evict_conversation(&self, conversation_id: &str) {
        let mut guard = self
            .workers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|w| w.conversation_id != conversation_id);
    }
}

#[derive(Debug, Clone)]
pub struct AgyProvider {
    binary: String,
    default_model: Option<String>,
    default_effort: Option<String>,
    max_effort: Option<String>,
    configured_models: Vec<String>,
    extra_args: Vec<String>,
    timeout_secs: u64,
    max_output_bytes: usize,
    minimal_agent: bool,
    exclude_global_plugins: bool,
    catalog: Arc<RwLock<Vec<ModelCatalogEntry>>>,
    workspace: Arc<tokio::sync::Mutex<Option<Arc<IsolatedWorkspace>>>>,
    warm_pool: Arc<WarmWorkerPool>,
}

impl AgyProvider {
    pub fn new(config: &AgyConfig, timeout_secs: u64, max_output_bytes: usize) -> Self {
        let warm_pool = WarmWorkerPool::new(
            config.max_warm_workers,
            Duration::from_secs(config.warm_worker_ttl_secs),
        );
        Self {
            binary: config.binary.clone(),
            default_model: config.default_model.clone(),
            default_effort: config.default_effort.clone(),
            max_effort: config.max_effort.clone(),
            configured_models: config.models.clone(),
            extra_args: config.extra_args.clone(),
            timeout_secs,
            max_output_bytes,
            minimal_agent: config.minimal_agent,
            exclude_global_plugins: config.exclude_global_plugins,
            catalog: Arc::new(RwLock::new(Vec::new())),
            workspace: Arc::new(tokio::sync::Mutex::new(None)),
            warm_pool,
        }
    }

    async fn fetch_installed_plugins(&self) -> Vec<String> {
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new(&self.binary)
                .args(["plugin", "list"])
                .stdin(Stdio::null())
                .output(),
        )
        .await;

        match out {
            Ok(Ok(res)) if res.status.success() => {
                let text = String::from_utf8_lossy(&res.stdout);
                let plugins = parse_plugin_list(&text);
                debug!(count = plugins.len(), "discovered installed agy plugins");
                plugins
            }
            Ok(Ok(res)) => {
                debug!(status = %res.status, "agy plugin list returned non-zero status");
                Vec::new()
            }
            Ok(Err(err)) => {
                debug!(error = %err, "failed to execute agy plugin list");
                Vec::new()
            }
            Err(_) => {
                debug!("agy plugin list timed out");
                Vec::new()
            }
        }
    }

    async fn get_workspace(&self) -> Result<Arc<IsolatedWorkspace>, ProviderError> {
        let mut guard = self.workspace.lock().await;
        if let Some(ws) = guard.as_ref() {
            if ws.settings_path.exists() {
                return Ok(ws.clone());
            }
        }
        let excluded_plugins = if self.exclude_global_plugins {
            self.fetch_installed_plugins().await
        } else {
            Vec::new()
        };
        let created = Arc::new(IsolatedWorkspace::create(
            self.minimal_agent,
            &excluded_plugins,
        )?);
        *guard = Some(created.clone());
        Ok(created)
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

    pub async fn list_model_catalog(&self) -> Vec<ModelCatalogEntry> {
        let fetched = self.fetch_models_catalog().await;
        if !fetched.is_empty() {
            let mut guard = self.catalog.write().await;
            *guard = fetched.clone();
            return fetched
                .into_iter()
                .map(|e| ModelCatalogEntry {
                    supported_efforts: e.sorted_efforts(),
                    base: e.base,
                })
                .collect();
        }

        if !self.configured_models.is_empty() {
            let fallback = parse_models_catalog(&self.configured_models.join("\n"));
            return fallback
                .into_iter()
                .map(|e| ModelCatalogEntry {
                    supported_efforts: e.sorted_efforts(),
                    base: e.base,
                })
                .collect();
        }

        Vec::new()
    }

    fn build_stream_worker_command(
        &self,
        ws: &IsolatedWorkspace,
        sig: &WorkerConfigSig,
        schema_path: Option<&Path>,
        resume_id: Option<&str>,
    ) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(&ws.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        cmd.arg("--input-format")
            .arg("stream-json")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--disable-slash-commands")
            .arg("--settings")
            .arg(&ws.settings_path);

        if sig.minimal_agent {
            cmd.arg("--agent").arg(CHAT_ONLY_AGENT_NAME);
        }

        if let Some(sp) = schema_path {
            cmd.arg("--json-schema").arg(sp);
        }

        if let Some(cid) = resume_id {
            cmd.arg("--resume").arg(cid);
        }

        if let Some(model) = &sig.model {
            cmd.arg("--model").arg(model);
        }

        if let Some(effort) = &sig.effort {
            cmd.arg("--effort").arg(effort);
        }

        for arg in &self.extra_args {
            cmd.arg(arg);
        }

        cmd
    }

    fn spawn_worker(
        &self,
        ws: &IsolatedWorkspace,
        sig: WorkerConfigSig,
        schema_path: Option<&Path>,
        resume_id: Option<&str>,
    ) -> Result<WarmWorker, ProviderError> {
        let mut cmd = self.build_stream_worker_command(ws, &sig, schema_path, resume_id);
        let mut child = cmd.spawn().map_err(|source| ProviderError::Spawn {
            binary: self.binary.clone(),
            source,
        })?;

        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf_clone = stderr_buf.clone();
        let stderr_task = tokio::spawn(async move {
            drain_stderr(stderr, stderr_buf_clone, STDERR_CAP_BYTES).await;
        });

        Ok(WarmWorker {
            conversation_id: resume_id.unwrap_or_default().to_string(),
            sig,
            child,
            stdin: Some(stdin),
            stdout_lines: BufReader::new(stdout).lines(),
            stderr_buf,
            stderr_task: Some(stderr_task),
            last_used: Instant::now(),
            turn_count: 0,
        })
    }

    async fn execute_complete_turn(
        &self,
        mut worker: WarmWorker,
        prompt: &str,
    ) -> Result<(ProviderResponse, WarmWorker), ProviderError> {
        let payload = encode_stream_json_user_turn(prompt)?;
        let mut stdin = worker
            .stdin
            .take()
            .ok_or_else(|| ProviderError::Remote("warm worker missing stdin".to_string()))?;

        let write_handle = tokio::spawn(async move {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.flush().await?;
            Ok::<ChildStdin, std::io::Error>(stdin)
        });

        let max_bytes = self.max_output_bytes;
        let timeout_secs = self.timeout_secs;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        let mut total_bytes = 0usize;
        let mut fallback_text = String::new();

        let turn_res: Result<ProviderResponse, ProviderError> = loop {
            let next_line =
                tokio::time::timeout_at(deadline, worker.stdout_lines.next_line()).await;
            let line = match next_line {
                Err(_) => break Err(ProviderError::Timeout { timeout_secs }),
                Ok(Err(e)) => break Err(ProviderError::Io(e)),
                Ok(Ok(None)) => {
                    let status_res = worker.child.wait().await;
                    let stderr_msg = worker.flush_stderr_and_snapshot().await;
                    let msg = if !stderr_msg.is_empty() {
                        stderr_msg
                    } else {
                        match status_res {
                            Ok(st) => format!("agy exited with status {st}"),
                            Err(e) => format!("agy process wait error: {e}"),
                        }
                    };
                    break Err(ProviderError::Remote(msg));
                }
                Ok(Ok(Some(l))) => l,
            };

            total_bytes = total_bytes.saturating_add(line.len());
            if total_bytes > max_bytes {
                break Err(ProviderError::OutputTooLarge { max_bytes });
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let env: AgyStreamEnvelope = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    break Err(ProviderError::Parse(format!(
                        "invalid NDJSON line from agy: {e}; raw: {trimmed}"
                    )));
                }
            };

            if let Some(cid) = env.conversation_id.filter(|s| !s.is_empty()) {
                worker.conversation_id = cid;
            }

            match env.event.as_deref() {
                Some("step_update") => {
                    if let Some(step) = env.step_update {
                        if step.step_type.as_deref() == Some("agent_response") {
                            if let Some(delta) = step.text_delta {
                                if !delta.is_empty() {
                                    fallback_text.push_str(&delta);
                                }
                            }
                        }
                    }
                }
                Some("result") => {
                    let Some(res) = env.result else {
                        break Err(ProviderError::Parse(
                            "agy result event missing result payload".to_string(),
                        ));
                    };
                    if let Some(status) = res.status.as_deref() {
                        if !status.eq_ignore_ascii_case("SUCCESS") {
                            let msg = res
                                .error
                                .unwrap_or_else(|| format!("agy finished with status {status}"));
                            break Err(ProviderError::Remote(msg));
                        }
                    }
                    let cid = res.conversation_id.filter(|s| !s.is_empty()).or_else(|| {
                        if worker.conversation_id.is_empty() {
                            None
                        } else {
                            Some(worker.conversation_id.clone())
                        }
                    });
                    if let Some(ref c) = cid {
                        worker.conversation_id = c.clone();
                    }
                    let text = match res.response {
                        Some(s) if !s.is_empty() => s,
                        _ => fallback_text,
                    };
                    let usage = res.usage.map(Into::into).unwrap_or_default();
                    break Ok(ProviderResponse {
                        text,
                        structured_output: res.structured_output,
                        usage,
                        conversation_id: cid,
                        num_turns: res.num_turns,
                    });
                }
                _ => {}
            }
        };

        match turn_res {
            Ok(resp) => {
                worker.turn_count = worker.turn_count.saturating_add(1);
                match tokio::time::timeout(Duration::from_secs(5), write_handle).await {
                    Ok(Ok(Ok(recovered_stdin))) => {
                        worker.stdin = Some(recovered_stdin);
                    }
                    _ => {
                        worker.stdin = None;
                    }
                }
                Ok((resp, worker))
            }
            Err(e) => {
                // Never overwrite the real CLI/stderr error with a stdin BrokenPipe error.
                write_handle.abort();
                let _ = worker.child.kill().await;
                Err(e)
            }
        }
    }

    async fn prime_warm_stream_worker(
        &self,
        mut worker: WarmWorker,
        payload: String,
    ) -> Result<PrimeOutcome, ProviderError> {
        let Some(mut stdin) = worker.stdin.take() else {
            return Err(ProviderError::Remote(
                "warm worker missing stdin".to_string(),
            ));
        };

        let write_handle = tokio::spawn(async move {
            stdin.write_all(payload.as_bytes()).await?;
            stdin.flush().await?;
            Ok::<ChildStdin, std::io::Error>(stdin)
        });

        let mut buffered = Vec::new();
        let mut emitted_cid = false;
        if !worker.conversation_id.is_empty() {
            emitted_cid = true;
            buffered.push(StreamEvent::ConversationId(worker.conversation_id.clone()));
        }

        let max_bytes = self.max_output_bytes;
        let timeout_secs = self.timeout_secs;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        let mut total_bytes = 0usize;
        let mut saw_text_delta = false;

        loop {
            let next_line =
                tokio::time::timeout_at(deadline, worker.stdout_lines.next_line()).await;
            let line = match next_line {
                Err(_) => {
                    write_handle.abort();
                    let _ = worker.child.kill().await;
                    return Err(ProviderError::Timeout { timeout_secs });
                }
                Ok(Err(e)) => {
                    write_handle.abort();
                    let _ = worker.child.kill().await;
                    return Err(ProviderError::Io(e));
                }
                Ok(Ok(None)) => {
                    write_handle.abort();
                    let status_res = worker.child.wait().await;
                    let stderr_msg = worker.flush_stderr_and_snapshot().await;
                    let msg = if !stderr_msg.is_empty() {
                        stderr_msg
                    } else {
                        match status_res {
                            Ok(st) => {
                                format!("warm agy worker exited with status {st} before response")
                            }
                            Err(e) => format!("agy process wait error: {e}"),
                        }
                    };
                    return Err(ProviderError::Remote(msg));
                }
                Ok(Ok(Some(l))) => l,
            };

            total_bytes = total_bytes.saturating_add(line.len());
            if total_bytes > max_bytes {
                write_handle.abort();
                let _ = worker.child.kill().await;
                return Err(ProviderError::OutputTooLarge { max_bytes });
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let env: AgyStreamEnvelope = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    write_handle.abort();
                    let _ = worker.child.kill().await;
                    return Err(ProviderError::Parse(format!(
                        "invalid NDJSON line from agy: {e}"
                    )));
                }
            };

            if let Some(cid) = env.conversation_id.filter(|s| !s.is_empty()) {
                worker.conversation_id = cid.clone();
                if !emitted_cid {
                    emitted_cid = true;
                    buffered.push(StreamEvent::ConversationId(cid));
                }
            }

            match env.event.as_deref() {
                Some("step_update") => {
                    if let Some(step) = env.step_update {
                        if step.step_type.as_deref() == Some("agent_response") {
                            if let Some(delta) = step.text_delta {
                                if !delta.is_empty() {
                                    saw_text_delta = true;
                                    buffered.push(StreamEvent::TextDelta(delta));
                                }
                            }
                            if let Some(usage) = step.usage {
                                buffered.push(StreamEvent::Usage(usage.into()));
                            }
                            if saw_text_delta {
                                return Ok(PrimeOutcome::Streaming(Box::new(PrimedStream {
                                    worker,
                                    write_handle,
                                    buffered,
                                    total_bytes,
                                    emitted_cid,
                                    saw_text_delta,
                                    deadline,
                                })));
                            }
                        }
                    }
                }
                Some("result") => {
                    if let Some(res) = env.result {
                        if let Some(status) = res.status.as_deref() {
                            if !status.eq_ignore_ascii_case("SUCCESS") {
                                write_handle.abort();
                                let _ = worker.child.kill().await;
                                let msg = res.error.unwrap_or_else(|| {
                                    format!("agy finished with status {status}")
                                });
                                return Err(ProviderError::Remote(msg));
                            }
                        }
                        if let Some(cid) = res.conversation_id.filter(|s| !s.is_empty()) {
                            worker.conversation_id = cid.clone();
                            if !emitted_cid {
                                buffered.push(StreamEvent::ConversationId(cid));
                            }
                        }
                        if !saw_text_delta {
                            if let Some(resp_text) = res.response.filter(|s| !s.is_empty()) {
                                buffered.push(StreamEvent::TextDelta(resp_text));
                            }
                        }
                        if let Some(usage) = res.usage {
                            buffered.push(StreamEvent::Usage(usage.into()));
                        }
                    }
                    if let Ok(Ok(Ok(recovered_stdin))) =
                        tokio::time::timeout(Duration::from_secs(5), write_handle).await
                    {
                        worker.turn_count = worker.turn_count.saturating_add(1);
                        worker.stdin = Some(recovered_stdin);
                        self.warm_pool.park(worker);
                    }
                    buffered.push(StreamEvent::Done);
                    return Ok(PrimeOutcome::Completed(buffered));
                }
                _ => {}
            }
        }
    }
}

pub fn encode_stream_json_user_turn(prompt: &str) -> Result<String, ProviderError> {
    let payload = json!({
        "event": "user",
        "message": {
            "role": "user",
            "content": prompt,
        }
    });
    let mut line =
        serde_json::to_string(&payload).map_err(|e| ProviderError::Parse(e.to_string()))?;
    line.push('\n');
    Ok(line)
}

async fn drain_stderr<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    buf: Arc<Mutex<String>>,
    cap_bytes: usize,
) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let text = String::from_utf8_lossy(&chunk[..n]);
                let mut guard = buf.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if guard.len() < cap_bytes {
                    let remaining = cap_bytes - guard.len();
                    if text.len() <= remaining {
                        guard.push_str(&text);
                    } else {
                        let mut end = remaining;
                        while end > 0 && !text.is_char_boundary(end) {
                            end -= 1;
                        }
                        guard.push_str(&text[..end]);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct AgyJsonEnvelope {
    conversation_id: Option<String>,
    status: Option<String>,
    response: Option<String>,
    error: Option<String>,
    structured_output: Option<Value>,
    usage: Option<AgyUsage>,
    num_turns: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct AgyUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    #[serde(default)]
    thinking_tokens: u64,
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
            cache_read_tokens: u.cache_read_tokens,
            thinking_tokens: u.thinking_tokens,
        }
    }
}

#[derive(Debug, Deserialize)]
struct AgyStreamEnvelope {
    event: Option<String>,
    conversation_id: Option<String>,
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
        conversation_id: envelope.conversation_id.filter(|s| !s.is_empty()),
        num_turns: envelope.num_turns,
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
        Some("init") => {
            if let Some(cid) = env.conversation_id.filter(|s| !s.is_empty()) {
                return Ok(Some(StreamEvent::ConversationId(cid)));
            }
            Ok(None)
        }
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

pub fn resolve_model_and_effort_with_cap(
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    default_model: Option<&str>,
    default_effort: Option<&str>,
    max_effort: Option<&str>,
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

    if let Some(cap) = max_effort.and_then(normalize_effort) {
        if let Some(ref eff) = chosen_effort {
            if effort_rank(eff) > effort_rank(cap) {
                chosen_effort = Some(cap.to_string());
            }
        }
    }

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

pub fn resolve_model_and_effort(
    requested_model: Option<&str>,
    requested_effort: Option<&str>,
    default_model: Option<&str>,
    default_effort: Option<&str>,
    catalog: &[ModelCatalogEntry],
) -> (Option<String>, Option<String>) {
    resolve_model_and_effort_with_cap(
        requested_model,
        requested_effort,
        default_model,
        default_effort,
        None,
        catalog,
    )
}

pub fn parse_plugin_list(raw: &str) -> Vec<String> {
    let mut plugins = Vec::new();
    for line in raw.lines() {
        let Some(rest) = line.strip_prefix("- ") else {
            continue;
        };
        let slug = rest
            .split(|c: char| c.is_whitespace() || c == '(')
            .next()
            .unwrap_or("")
            .trim();
        if !slug.is_empty() && !plugins.iter().any(|p| p == slug) {
            plugins.push(slug.to_string());
        }
    }
    plugins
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

#[async_trait]
impl CliProvider for AgyProvider {
    fn name(&self) -> &str {
        "agy"
    }

    async fn evict_session(&self, conversation_id: &str) {
        self.warm_pool.evict_conversation(conversation_id);
    }

    async fn resolve_cache_key(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> (String, String) {
        let catalog = self.get_catalog().await;
        let (resolved_model, resolved_effort) = resolve_model_and_effort_with_cap(
            model,
            effort,
            self.default_model.as_deref(),
            self.default_effort.as_deref(),
            self.max_effort.as_deref(),
            &catalog,
        );
        (
            resolved_model
                .map(|m| m.to_ascii_lowercase())
                .unwrap_or_default(),
            resolved_effort
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default(),
        )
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
        let ws = self.get_workspace().await?;

        let (resolved_model, resolved_effort) = resolve_model_and_effort_with_cap(
            req.model.as_deref(),
            req.effort.as_deref(),
            self.default_model.as_deref(),
            self.default_effort.as_deref(),
            self.max_effort.as_deref(),
            &catalog,
        );

        let (schema_hash, schema_path) = match req.json_schema.as_ref() {
            Some(schema) => {
                let (h, p) = ws.schema_path_for(schema)?;
                (Some(h), Some(p))
            }
            None => (None, None),
        };

        // Never combine `--agent chat-only` (tools: []) with `--json-schema`, because
        // `agy --json-schema` requires its internal finish tool and would loop extra turns.
        let use_minimal_agent = ws.minimal_agent && schema_path.is_none();
        let sig = WorkerConfigSig {
            model: resolved_model,
            effort: resolved_effort,
            schema_hash,
            minimal_agent: use_minimal_agent,
        };

        if let Some(ref cid) = req.resume_conversation_id {
            if let Some(warm_worker) = self.warm_pool.take_matching(cid, &sig) {
                debug!(conversation_id = %cid, "reusing warm agy worker (L1 hit)");
                match self.execute_complete_turn(warm_worker, &req.prompt).await {
                    Ok((resp, worker)) => {
                        self.warm_pool.park(worker);
                        return Ok(resp);
                    }
                    Err(err) => {
                        warn!(
                            conversation_id = %cid,
                            error = %err,
                            "warm agy worker failed; falling back to fresh --resume spawn (L2)"
                        );
                    }
                }
            }
        }

        let worker = self.spawn_worker(
            &ws,
            sig,
            schema_path.as_deref(),
            req.resume_conversation_id.as_deref(),
        )?;
        let (resp, worker) = self.execute_complete_turn(worker, &req.prompt).await?;
        self.warm_pool.park(worker);
        Ok(resp)
    }

    async fn stream(
        &self,
        req: ProviderRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let catalog = self.get_catalog().await;
        let ws = self.get_workspace().await?;

        let (resolved_model, resolved_effort) = resolve_model_and_effort_with_cap(
            req.model.as_deref(),
            req.effort.as_deref(),
            self.default_model.as_deref(),
            self.default_effort.as_deref(),
            self.max_effort.as_deref(),
            &catalog,
        );

        let (schema_hash, schema_path) = match req.json_schema.as_ref() {
            Some(schema) => {
                let (h, p) = ws.schema_path_for(schema)?;
                (Some(h), Some(p))
            }
            None => (None, None),
        };

        let use_minimal_agent = ws.minimal_agent && schema_path.is_none();
        let sig = WorkerConfigSig {
            model: resolved_model,
            effort: resolved_effort,
            schema_hash,
            minimal_agent: use_minimal_agent,
        };

        let payload = encode_stream_json_user_turn(&req.prompt)?;
        let max_bytes = self.max_output_bytes;
        let timeout_secs = self.timeout_secs;
        let warm_pool = self.warm_pool.clone();

        if let Some(ref cid) = req.resume_conversation_id {
            if let Some(warm) = self.warm_pool.take_matching(cid, &sig) {
                debug!(conversation_id = %cid, "reusing warm agy worker for stream (L1 hit)");
                match self.prime_warm_stream_worker(warm, payload.clone()).await {
                    Ok(PrimeOutcome::Completed(buffered)) => {
                        let s = async_stream::stream! {
                            let _ws = ws;
                            for ev in buffered {
                                yield Ok(ev);
                            }
                        };
                        return Ok(Box::pin(s));
                    }
                    Ok(PrimeOutcome::Streaming(primed)) => {
                        return Ok(stream_from_worker(
                            ws,
                            warm_pool,
                            max_bytes,
                            timeout_secs,
                            primed.worker,
                            primed.write_handle,
                            primed.buffered,
                            primed.total_bytes,
                            primed.emitted_cid,
                            primed.saw_text_delta,
                            primed.deadline,
                        ));
                    }
                    Err(err) => {
                        warn!(
                            conversation_id = %cid,
                            error = %err,
                            "warm agy worker stream failed; falling back to fresh --resume spawn (L2)"
                        );
                    }
                }
            }
        }

        let worker = self.spawn_worker(
            &ws,
            sig,
            schema_path.as_deref(),
            req.resume_conversation_id.as_deref(),
        )?;

        let s = async_stream::stream! {
            let _ws = ws;
            let mut worker = worker;

            let Some(mut stdin) = worker.stdin.take() else {
                yield Err(ProviderError::Remote("warm worker missing stdin".to_string()));
                return;
            };

            let write_handle = tokio::spawn(async move {
                stdin.write_all(payload.as_bytes()).await?;
                stdin.flush().await?;
                Ok::<ChildStdin, std::io::Error>(stdin)
            });

            let mut buffered = Vec::new();
            let mut emitted_cid = false;
            if !worker.conversation_id.is_empty() {
                emitted_cid = true;
                buffered.push(StreamEvent::ConversationId(worker.conversation_id.clone()));
            }

            let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
            let mut inner = drive_worker_stream(
                warm_pool,
                max_bytes,
                timeout_secs,
                worker,
                write_handle,
                buffered,
                0,
                emitted_cid,
                false,
                deadline,
            );
            while let Some(item) = futures::StreamExt::next(&mut inner).await {
                yield item;
            }
        };

        Ok(Box::pin(s))
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_from_worker(
    ws: Arc<IsolatedWorkspace>,
    warm_pool: Arc<WarmWorkerPool>,
    max_bytes: usize,
    timeout_secs: u64,
    worker: WarmWorker,
    write_handle: tokio::task::JoinHandle<Result<ChildStdin, std::io::Error>>,
    buffered: Vec<StreamEvent>,
    total_bytes: usize,
    emitted_cid: bool,
    saw_text_delta: bool,
    deadline: tokio::time::Instant,
) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
    let s = async_stream::stream! {
        let _ws = ws;
        let mut inner = drive_worker_stream(
            warm_pool,
            max_bytes,
            timeout_secs,
            worker,
            write_handle,
            buffered,
            total_bytes,
            emitted_cid,
            saw_text_delta,
            deadline,
        );
        while let Some(item) = futures::StreamExt::next(&mut inner).await {
            yield item;
        }
    };
    Box::pin(s)
}

#[allow(clippy::too_many_arguments)]
fn drive_worker_stream(
    warm_pool: Arc<WarmWorkerPool>,
    max_bytes: usize,
    timeout_secs: u64,
    mut worker: WarmWorker,
    write_handle: tokio::task::JoinHandle<Result<ChildStdin, std::io::Error>>,
    buffered: Vec<StreamEvent>,
    mut total_bytes: usize,
    mut emitted_cid: bool,
    mut saw_text_delta: bool,
    deadline: tokio::time::Instant,
) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
    let s = async_stream::stream! {
        for ev in buffered {
            yield Ok(ev);
        }

        loop {
            let next_line = tokio::time::timeout_at(deadline, worker.stdout_lines.next_line()).await;
            let line = match next_line {
                Err(_) => {
                    write_handle.abort();
                    let _ = worker.child.kill().await;
                    yield Err(ProviderError::Timeout { timeout_secs });
                    return;
                }
                Ok(Err(e)) => {
                    write_handle.abort();
                    let _ = worker.child.kill().await;
                    yield Err(ProviderError::Io(e));
                    return;
                }
                Ok(Ok(None)) => {
                    let status = worker.child.wait().await;
                    let stderr_msg = worker.flush_stderr_and_snapshot().await;
                    match status {
                        Ok(st) if st.success() => {
                            if !saw_text_delta {
                                if let Ok(Ok(Err(io_err))) =
                                    tokio::time::timeout(Duration::from_secs(1), write_handle).await
                                {
                                    yield Err(ProviderError::Io(io_err));
                                    return;
                                }
                            } else {
                                write_handle.abort();
                            }
                            yield Ok(StreamEvent::Done);
                            return;
                        }
                        Ok(st) => {
                            write_handle.abort();
                            let msg = if !stderr_msg.is_empty() {
                                stderr_msg
                            } else {
                                format!("agy exited with status {st}")
                            };
                            yield Err(ProviderError::Remote(msg));
                            return;
                        }
                        Err(e) => {
                            write_handle.abort();
                            yield Err(ProviderError::Io(e));
                            return;
                        }
                    }
                }
                Ok(Ok(Some(l))) => l,
            };

            total_bytes = total_bytes.saturating_add(line.len());
            if total_bytes > max_bytes {
                write_handle.abort();
                let _ = worker.child.kill().await;
                yield Err(ProviderError::OutputTooLarge { max_bytes });
                return;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let env: AgyStreamEnvelope = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    write_handle.abort();
                    let _ = worker.child.kill().await;
                    yield Err(ProviderError::Parse(format!("invalid NDJSON line from agy: {e}")));
                    return;
                }
            };

            if let Some(cid) = env.conversation_id.filter(|s| !s.is_empty()) {
                worker.conversation_id = cid.clone();
                if !emitted_cid {
                    emitted_cid = true;
                    yield Ok(StreamEvent::ConversationId(cid));
                }
            }

            match env.event.as_deref() {
                Some("step_update") => {
                    if let Some(step) = env.step_update {
                        if step.step_type.as_deref() == Some("agent_response") {
                            if let Some(delta) = step.text_delta {
                                if !delta.is_empty() {
                                    saw_text_delta = true;
                                    yield Ok(StreamEvent::TextDelta(delta));
                                }
                            }
                            if let Some(usage) = step.usage {
                                yield Ok(StreamEvent::Usage(usage.into()));
                            }
                        }
                    }
                }
                Some("result") => {
                    if let Some(res) = env.result {
                        if let Some(status) = res.status.as_deref() {
                            if !status.eq_ignore_ascii_case("SUCCESS") {
                                write_handle.abort();
                                let _ = worker.child.kill().await;
                                let msg = res
                                    .error
                                    .unwrap_or_else(|| format!("agy finished with status {status}"));
                                yield Err(ProviderError::Remote(msg));
                                return;
                            }
                        }
                        if let Some(cid) = res.conversation_id.filter(|s| !s.is_empty()) {
                            worker.conversation_id = cid.clone();
                            if !emitted_cid {
                                yield Ok(StreamEvent::ConversationId(cid));
                            }
                        }
                        if !saw_text_delta {
                            if let Some(resp_text) = res.response.filter(|s| !s.is_empty()) {
                                yield Ok(StreamEvent::TextDelta(resp_text));
                            }
                        }
                        if let Some(usage) = res.usage {
                            yield Ok(StreamEvent::Usage(usage.into()));
                        }
                    }

                    if let Ok(Ok(Ok(recovered_stdin))) =
                        tokio::time::timeout(Duration::from_secs(5), write_handle).await
                    {
                        worker.turn_count = worker.turn_count.saturating_add(1);
                        worker.stdin = Some(recovered_stdin);
                        warm_pool.park(worker);
                    }
                    yield Ok(StreamEvent::Done);
                    return;
                }
                _ => {}
            }
        }
    };
    Box::pin(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_single_line_ndjson_for_large_prompts() {
        let large = "hello\nworld \"quoted\" ".repeat(10_000);
        let encoded = encode_stream_json_user_turn(&large).unwrap();
        assert!(encoded.ends_with('\n'));
        let body = &encoded[..encoded.len() - 1];
        assert!(!body.contains('\n'));
        let parsed: Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["event"], "user");
        assert_eq!(parsed["message"]["role"], "user");
        assert_eq!(parsed["message"]["content"].as_str().unwrap(), large);
    }

    #[test]
    fn isolated_workspace_caches_schema_paths_deterministically() {
        let ws =
            IsolatedWorkspace::create(true, &["cad".to_string(), "canva".to_string()]).unwrap();
        assert!(ws.settings_path.exists());
        let agent_md = ws
            .root
            .join(".agents")
            .join("agents")
            .join(CHAT_ONLY_AGENT_NAME)
            .join("agent.md");
        assert!(agent_md.exists());
        let agent_text = std::fs::read_to_string(&agent_md).unwrap();
        assert!(agent_text.contains("excludeDefaultComponents: true"));
        assert!(agent_text.contains("tools: []"));

        let plugins_json = ws.root.join(".agents").join("plugins.json");
        assert!(plugins_json.exists());
        let parsed: Value =
            serde_json::from_slice(&std::fs::read(&plugins_json).unwrap()).unwrap();
        assert_eq!(parsed["exclude"], json!(["cad", "canva"]));

        let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let (h1, p1) = ws.schema_path_for(&schema).unwrap();
        let (h2, p2) = ws.schema_path_for(&schema).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(p1, p2);
        assert!(p1.exists());
    }

    #[test]
    fn parses_plugin_list_and_caps_max_effort() {
        let raw = "\
Installed plugins:
- cad (enabled, 0.6.19)
    Source:     antigravity-plugins-official
    Components: 8 skills, 1 rule, 1 MCP server
- canva (enabled, 1.2.0-agy.6746c964)
- cad (duplicate)
  - ignored-indented (enabled)
";
        assert_eq!(parse_plugin_list(raw), vec!["cad", "canva"]);

        let catalog = parse_models_catalog(
            "gemini-4-neon-low\tL\ngemini-4-neon-medium\tM\ngemini-4-neon-high\tH\ngemini-4-neon-xhigh\tX\n",
        );
        assert_eq!(
            resolve_model_and_effort_with_cap(
                Some("gemini-4-neon"),
                Some("xhigh"),
                None,
                None,
                Some("medium"),
                &catalog
            ),
            (Some("gemini-4-neon".into()), Some("medium".into()))
        );
        assert_eq!(
            resolve_model_and_effort_with_cap(
                Some("gemini-4-neon"),
                Some("low"),
                None,
                None,
                Some("medium"),
                &catalog
            ),
            (Some("gemini-4-neon".into()), Some("low".into()))
        );
    }

    #[test]
    fn parses_success_json_envelope() {
        let raw = r#"{
            "conversation_id": "abc",
            "status": "SUCCESS",
            "response": "Hello world\n",
            "duration_seconds": 1.2,
            "num_turns": 1,
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "thinking_tokens": 3,
                "cache_read_tokens": 7,
                "total_tokens": 15
            }
        }"#;
        let res = parse_agy_json_output(raw).unwrap();
        assert_eq!(res.text, "Hello world\n");
        assert_eq!(res.conversation_id.as_deref(), Some("abc"));
        assert_eq!(res.num_turns, Some(1));
        assert_eq!(res.usage.input_tokens, 10);
        assert_eq!(res.usage.output_tokens, 5);
        assert_eq!(res.usage.thinking_tokens, 3);
        assert_eq!(res.usage.cache_read_tokens, 7);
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
        let init = r#"{"event":"init","conversation_id":"cid-123","init":{"cwd":"/tmp"}}"#;
        match parse_agy_stream_line(init).unwrap() {
            Some(StreamEvent::ConversationId(cid)) => assert_eq!(cid, "cid-123"),
            other => panic!("expected ConversationId, got {other:?}"),
        }

        let init_no_cid = r#"{"event":"init","init":{"cwd":"/tmp"}}"#;
        assert!(parse_agy_stream_line(init_no_cid).unwrap().is_none());

        let delta = r#"{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"Hi "}}"#;
        match parse_agy_stream_line(delta).unwrap() {
            Some(StreamEvent::TextDelta(t)) => assert_eq!(t, "Hi "),
            other => panic!("expected TextDelta, got {other:?}"),
        }

        let res = r#"{"event":"result","result":{"conversation_id":"cid-123","status":"SUCCESS","response":"Hi ","usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}}"#;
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
gemini-helium-low\tGemini Helium (Low)
gemini-helium-high\tGemini Helium (High)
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
        assert_eq!(
            catalog[0].sorted_efforts(),
            vec!["low", "medium", "high", "xhigh"]
        );
        assert_eq!(catalog[1].base, "gemini-pro-orchestrator");
        assert!(catalog[1].supported_efforts.is_empty());
        assert!(catalog[1].sorted_efforts().is_empty());
        assert_eq!(catalog[2].base, "gemini-helium");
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
                "gemini-helium",
                "future-model"
            ]
        );
    }

    #[test]
    fn resolves_model_and_effort_without_conflicts() {
        let catalog = parse_models_catalog(
            "gemini-4-neon-low\tL\ngemini-4-neon-medium\tM\ngemini-4-neon-high\tH\ngemini-4-neon-xhigh\tX\n\
             gemini-pro-orchestrator\tO\n\
             gemini-4-carbon-low\tCL\ngemini-4-carbon-medium\tCM\ngemini-4-carbon-high\tCH\n\
             future-model-minimal\tFM\nfuture-model-max\tFX\nfuture-model-ultra\tFU\n",
        );

        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-neon"), Some("low"), None, None, &catalog),
            (Some("gemini-4-neon".into()), Some("low".into()))
        );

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

        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-neon-medium"), None, None, None, &catalog),
            (Some("gemini-4-neon".into()), Some("medium".into()))
        );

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
            resolve_model_and_effort(Some("gemini-4-carbon"), Some("xhigh"), None, None, &catalog),
            (Some("gemini-4-carbon".into()), Some("high".into()))
        );
        assert_eq!(
            resolve_model_and_effort(Some("gemini-4-carbon"), Some("ultra"), None, None, &catalog),
            (Some("gemini-4-carbon".into()), Some("high".into()))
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
        let raw = "Available models:\n  Gemini 3.6 Flash (High)\n- Gemini Helium\ngemini-4-neon-high\tGemini Neon (High)\n\n";
        let models = parse_models_output(raw);
        assert_eq!(
            models,
            vec!["Gemini 3.6 Flash (High)", "Gemini Helium", "gemini-4-neon"]
        );
    }
}
