use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use cli_to_api::config::{AgyConfig, Config};
use cli_to_api::limits::Guardrails;
use cli_to_api::provider::agy::AgyProvider;
use cli_to_api::provider::{
    CliProvider, ProviderError, ProviderHealth, ProviderRequest, ProviderResponse, ProviderUsage,
    StreamEvent,
};
use cli_to_api::server::{build_router, AppState};
use cli_to_api::session_cache::SessionCache;
use futures::stream::BoxStream;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tower::ServiceExt;

struct MockProvider {
    requests: Mutex<Vec<ProviderRequest>>,
    evicted: Mutex<Vec<String>>,
    response_text: String,
    structured_output: Option<Value>,
    stream_chunks: Vec<String>,
    hold: Option<Arc<Notify>>,
    conversation_id: Option<String>,
    fail_on_resume: AtomicBool,
}

impl MockProvider {
    fn simple(text: &str) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            evicted: Mutex::new(Vec::new()),
            response_text: text.to_string(),
            structured_output: None,
            stream_chunks: vec!["Hello ".to_string(), "world!".to_string()],
            hold: None,
            conversation_id: Some("mock-conv-1".to_string()),
            fail_on_resume: AtomicBool::new(false),
        }
    }

    fn last_request(&self) -> Option<ProviderRequest> {
        self.requests.lock().unwrap().last().cloned()
    }
}

#[async_trait]
impl CliProvider for MockProvider {
    fn name(&self) -> &str {
        "mock-agy"
    }

    async fn evict_session(&self, conversation_id: &str) {
        self.evicted
            .lock()
            .unwrap()
            .push(conversation_id.to_string());
    }

    async fn check(&self) -> ProviderHealth {
        ProviderHealth {
            ok: true,
            provider: "mock-agy".to_string(),
            binary: "mock".to_string(),
            version: Some("1.0.0".to_string()),
            authenticated: Some(true),
            details: None,
        }
    }

    async fn list_models(&self) -> Vec<String> {
        vec!["gemini-helium".to_string(), "gemini-4-neon".to_string()]
    }

    async fn complete(&self, req: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        let is_resume = req.resume_conversation_id.is_some();
        self.requests.lock().unwrap().push(req);
        if let Some(notify) = &self.hold {
            notify.notified().await;
        }
        if is_resume && self.fail_on_resume.load(Ordering::SeqCst) {
            return Err(ProviderError::Remote("conversation expired".to_string()));
        }
        let call_num = self.requests.lock().unwrap().len() as u64;
        Ok(ProviderResponse {
            text: self.response_text.clone(),
            structured_output: self.structured_output.clone(),
            usage: ProviderUsage {
                input_tokens: 12 * call_num,
                output_tokens: 8 * call_num,
                total_tokens: 20 * call_num,
            },
            conversation_id: self.conversation_id.clone(),
        })
    }

    async fn stream(
        &self,
        req: ProviderRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let is_resume = req.resume_conversation_id.is_some();
        self.requests.lock().unwrap().push(req);
        if is_resume && self.fail_on_resume.load(Ordering::SeqCst) {
            return Err(ProviderError::Remote("stream conversation expired".to_string()));
        }
        let chunks = self.stream_chunks.clone();
        let hold = self.hold.clone();
        let cid = self.conversation_id.clone();
        let s = async_stream::stream! {
            if let Some(notify) = hold {
                notify.notified().await;
            }
            if let Some(c) = cid {
                yield Ok(StreamEvent::ConversationId(c));
            }
            for c in chunks {
                yield Ok(StreamEvent::TextDelta(c));
            }
            yield Ok(StreamEvent::Usage(ProviderUsage {
                input_tokens: 5,
                output_tokens: 4,
                total_tokens: 9,
            }));
            yield Ok(StreamEvent::Done);
        };
        Ok(Box::pin(s))
    }
}

fn build_app(config: Config, provider: Arc<dyn CliProvider>) -> axum::Router {
    let guardrails = Arc::new(Guardrails::new(&config.limits));
    let session_cache = if config.agy.session_cache_enabled
        && config.agy.session_cache_max_entries > 0
        && config.agy.session_cache_ttl_secs > 0
    {
        Some(Arc::new(SessionCache::new(
            config.agy.session_cache_max_entries,
            Duration::from_secs(config.agy.session_cache_ttl_secs),
        )))
    } else {
        None
    };
    let state = Arc::new(AppState {
        config,
        guardrails,
        provider,
        session_cache,
    });
    build_router(state)
}

#[tokio::test]
async fn health_and_models_endpoints_work() {
    let app = build_app(Config::default(), Arc::new(MockProvider::simple("ok")));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["object"], "list");
    assert_eq!(json["data"][0]["id"], "gemini-helium");
}

#[tokio::test]
async fn bearer_auth_enforced_when_configured() {
    let mut cfg = Config::default();
    cfg.server.api_key = Some("secret-token".to_string());
    let app = build_app(cfg, Arc::new(MockProvider::simple("ok")));

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let auth = app
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header(header::AUTHORIZATION, "Bearer secret-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(auth.status(), StatusCode::OK);
}

#[tokio::test]
async fn non_streaming_and_streaming_chat_completions() {
    let provider = Arc::new(MockProvider::simple("Hi from mock agy"));
    let app = build_app(Config::default(), provider.clone());

    let payload = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "Say hi"}],
        "stream": false,
        "temperature": 0.2
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["object"], "chat.completion");
    assert_eq!(json["choices"][0]["message"]["content"], "Hi from mock agy");
    assert_eq!(json["choices"][0]["finish_reason"], "stop");
    assert_eq!(json["usage"]["total_tokens"], 20);

    let stream_payload = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "Stream hi"}],
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(stream_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(text.contains("\"Hello \""));
    assert!(text.contains("\"world!\""));
    assert!(text.contains("\"finish_reason\":\"stop\""));
    assert!(text.contains("\"total_tokens\":9"));
    assert!(text.contains("data: [DONE]"));
}

#[tokio::test]
async fn hermes_tool_calling_non_streaming_and_streaming() {
    let provider = Arc::new(MockProvider {
        requests: Mutex::new(Vec::new()),
        evicted: Mutex::new(Vec::new()),
        response_text: String::new(),
        structured_output: Some(json!({
            "type": "tool_calls",
            "content": null,
            "tool_calls": [
                { "name": "read_file", "arguments": { "path": "README.md" } }
            ]
        })),
        stream_chunks: vec![],
        hold: None,
        conversation_id: Some("tool-conv-1".to_string()),
        fail_on_resume: AtomicBool::new(false),
    });
    let app = build_app(Config::default(), provider.clone());

    let tool_req = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "Read README.md"}],
        "tools": [{
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }
            }
        }],
        "stream": false
    });

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(tool_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(
        json["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "read_file"
    );
    assert_eq!(
        json["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
        "{\"path\":\"README.md\"}"
    );
    assert!(provider.last_request().unwrap().json_schema.is_some());

    // Turn 2: send tool result using the generated tool_call ID -> should hit session cache!
    let tool_call_id = json["choices"][0]["message"]["tool_calls"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut turn2_req = tool_req.clone();
    turn2_req["messages"] = json!([
        {"role": "user", "content": "Read README.md"},
        {
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": tool_call_id,
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"README.md\"}"}
            }]
        },
        {
            "role": "tool",
            "tool_call_id": tool_call_id,
            "name": "read_file",
            "content": "README content"
        }
    ]);
    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(turn2_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let req2 = provider.last_request().unwrap();
    assert_eq!(req2.resume_conversation_id.as_deref(), Some("tool-conv-1"));
    assert!(!req2.prompt.contains("=== AVAILABLE TOOLS (JSON) ==="));
    assert!(req2.prompt.contains("README content"));

    let mut stream_req = tool_req;
    stream_req["stream"] = json!(true);
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(stream_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sse = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(sse.contains("\"read_file\""));
    assert!(sse.contains("\"finish_reason\":\"tool_calls\""));
    assert!(sse.contains("data: [DONE]"));
}

#[tokio::test]
async fn session_cache_resumes_and_falls_back_cleanly_on_error() {
    let provider = Arc::new(MockProvider::simple("Answer 1"));
    let app = build_app(Config::default(), provider.clone());

    // Turn 1: cache miss
    let turn1 = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "Secret is ALPHA"}],
        "stream": false
    });
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(turn1.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert!(provider.last_request().unwrap().resume_conversation_id.is_none());

    // Turn 2: cache hit -> delta prompt + --resume
    let turn2 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "user", "content": "Secret is ALPHA"},
            {"role": "assistant", "content": "Answer 1"},
            {"role": "user", "content": "Repeat the secret"}
        ],
        "stream": false
    });
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(turn2.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let req2 = provider.last_request().unwrap();
    assert_eq!(req2.resume_conversation_id.as_deref(), Some("mock-conv-1"));
    assert!(!req2.prompt.contains("Secret is ALPHA"));
    assert!(req2.prompt.contains("Repeat the secret"));

    // Turn 3: simulate expired session on --resume -> must transparently fallback to full prompt
    provider.fail_on_resume.store(true, Ordering::SeqCst);
    let turn3 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "user", "content": "Secret is ALPHA"},
            {"role": "assistant", "content": "Answer 1"},
            {"role": "user", "content": "Repeat the secret"},
            {"role": "assistant", "content": "Answer 1"},
            {"role": "user", "content": "One more time"}
        ],
        "stream": false
    });
    let r3 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(turn3.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    // The final retry request must have been stateless (full history, no resume_conversation_id)
    let final_req = provider.last_request().unwrap();
    assert!(final_req.resume_conversation_id.is_none());
    assert!(final_req.prompt.contains("Secret is ALPHA"));
    assert!(final_req.prompt.contains("One more time"));
    assert_eq!(provider.evicted.lock().unwrap().as_slice(), &["mock-conv-1"]);
}

#[tokio::test]
async fn streaming_multi_turn_hits_session_cache() {
    let provider = Arc::new(MockProvider::simple("unused"));
    let app = build_app(Config::default(), provider.clone());

    let turn1 = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "Start stream"}],
        "stream": true
    });
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(turn1.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let _ = r1.into_body().collect().await.unwrap().to_bytes();

    // Stream chunks were "Hello " + "world!" => "Hello world!"
    let turn2 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "user", "content": "Start stream"},
            {"role": "assistant", "content": "Hello world!"},
            {"role": "user", "content": "Follow up stream"}
        ],
        "stream": true
    });
    let r2 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(turn2.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let _ = r2.into_body().collect().await.unwrap().to_bytes();

    let req2 = provider.last_request().unwrap();
    assert_eq!(req2.resume_conversation_id.as_deref(), Some("mock-conv-1"));
    assert!(!req2.prompt.contains("Start stream"));
    assert!(req2.prompt.contains("Follow up stream"));
}

#[tokio::test]
async fn rate_limit_returns_429_with_retry_after() {
    let mut cfg = Config::default();
    cfg.limits.requests_per_minute = 1;
    let app = build_app(cfg, Arc::new(MockProvider::simple("ok")));

    let payload = json!({
        "messages": [{"role": "user", "content": "one"}]
    });

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);

    let second = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(second.headers().contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn concurrency_limit_returns_429_while_in_flight() {
    let notify = Arc::new(Notify::new());
    let provider = Arc::new(MockProvider {
        requests: Mutex::new(Vec::new()),
        evicted: Mutex::new(Vec::new()),
        response_text: "done".to_string(),
        structured_output: None,
        stream_chunks: vec!["chunk".to_string()],
        hold: Some(notify.clone()),
        conversation_id: Some("hold-conv".to_string()),
        fail_on_resume: AtomicBool::new(false),
    });
    let app = build_app(Config::default(), provider);

    let payload = json!({
        "messages": [{"role": "user", "content": "hold"}],
        "stream": true
    });

    let first_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first_resp.status(), StatusCode::OK);

    let second_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(second_resp.headers().contains_key(header::RETRY_AFTER));

    notify.notify_waiters();
    drop(first_resp);
}

#[tokio::test]
async fn agy_provider_subprocess_reuses_warm_worker_and_handles_large_stdin() {
    use futures::StreamExt;
    let dir = tempfile::TempDir::new().unwrap();

    #[cfg(unix)]
    let script_path = {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.path().join("mock-agy.sh");
        let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "agy 1.6.1-mock"
  exit 0
fi
if [ "$1" = "login" ] && [ "$2" = "--status" ]; then
  exit 0
fi
if [ "$1" = "models" ]; then
  echo "Available models:"
  echo "gemini-helium-low	Gemini Helium (Low)"
  exit 0
fi
INPUT_FMT=""
OUTPUT_FMT=""
SETTINGS=""
SCHEMA=""
while [ $# -gt 0 ]; do
  case "$1" in
    --input-format) INPUT_FMT="$2"; shift 2 ;;
    --output-format) OUTPUT_FMT="$2"; shift 2 ;;
    --settings) SETTINGS="$2"; shift 2 ;;
    --json-schema) SCHEMA="$2"; shift 2 ;;
    --resume) shift 2 ;;
    --model) shift 2 ;;
    --effort) shift 2 ;;
    *) shift ;;
  esac
done
if [ ! -f "$SETTINGS" ]; then
  echo "missing settings file" >&2
  exit 2
fi
if [ -n "$SCHEMA" ] && [ ! -f "$SCHEMA" ]; then
  echo "missing schema file" >&2
  exit 3
fi
if [ "$INPUT_FMT" != "stream-json" ] || [ "$OUTPUT_FMT" != "stream-json" ]; then
  echo "expected stream-json input/output" >&2
  exit 4
fi
CID="cid-pid-$$"
printf '{"event":"init","conversation_id":"%s","init":{"cwd":"."}}\n' "$CID"
TURN=0
while IFS= read -r line; do
  TURN=$((TURN + 1))
  LEN=${#line}
  printf '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"pid=%s "}}\n' "$$"
  printf '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"turn=%s len=%s"}}\n' "$TURN" "$LEN"
  printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"pid=%s turn=%s len=%s","usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}}\n' "$CID" "$$" "$TURN" "$LEN"
done
exit 0
"#;
        std::fs::write(&p, script).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };

    #[cfg(not(unix))]
    return;

    let cfg = AgyConfig {
        binary: script_path.to_string_lossy().into_owned(),
        max_warm_workers: 2,
        warm_worker_ttl_secs: 60,
        ..AgyConfig::default()
    };
    let provider = AgyProvider::new(&cfg, 15, 1024 * 1024);

    let health = provider.check().await;
    assert!(health.ok);
    assert_eq!(health.version.as_deref(), Some("agy 1.6.1-mock"));

    let models = provider.list_models().await;
    assert_eq!(models, vec!["gemini-helium"]);

    // Turn 1: fresh spawn, returns cid-pid-<PID>
    let resp1 = provider
        .complete(ProviderRequest {
            prompt: "hello turn 1".to_string(),
            model: Some("gemini-helium".to_string()),
            effort: Some("low".to_string()),
            json_schema: Some(json!({"type": "object"})),
            resume_conversation_id: None,
        })
        .await
        .unwrap();
    let cid = resp1.conversation_id.clone().expect("expected cid");
    assert!(resp1.text.contains("turn=1"));

    // Turn 2: same cid + same config + >180 KiB prompt -> MUST reuse the SAME warm worker PID!
    let big_prompt = "x".repeat(180 * 1024);
    let resp2 = provider
        .complete(ProviderRequest {
            prompt: big_prompt,
            model: Some("gemini-helium".to_string()),
            effort: Some("low".to_string()),
            json_schema: Some(json!({"type": "object"})),
            resume_conversation_id: Some(cid.clone()),
        })
        .await
        .unwrap();
    assert_eq!(resp2.conversation_id.as_deref(), Some(cid.as_str()));
    assert!(
        resp2.text.contains("turn=2"),
        "expected warm worker reuse on turn 2, got: {}",
        resp2.text
    );

    // Streaming test (no schema -> new warm worker)
    let mut stream = provider
        .stream(ProviderRequest {
            prompt: "hello stream".to_string(),
            model: Some("gemini-helium".to_string()),
            effort: Some("low".to_string()),
            json_schema: None,
            resume_conversation_id: None,
        })
        .await
        .unwrap();
    let mut collected = String::new();
    let mut stream_cid = None;
    while let Some(ev) = stream.next().await {
        match ev.unwrap() {
            StreamEvent::ConversationId(c) => stream_cid = Some(c),
            StreamEvent::TextDelta(t) => collected.push_str(&t),
            _ => {}
        }
    }
    assert!(stream_cid.is_some());
    assert!(collected.contains("turn=1"));
}
