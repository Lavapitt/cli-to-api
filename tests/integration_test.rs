use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
#[cfg(unix)]
use cli_to_api::config::AgyConfig;
use cli_to_api::config::Config;
use cli_to_api::limits::Guardrails;
#[cfg(unix)]
use cli_to_api::provider::agy::AgyProvider;
use cli_to_api::provider::{
    CliProvider, ProviderError, ProviderHealth, ProviderRequest, ProviderResponse, ProviderUsage,
    StreamEvent,
};
use cli_to_api::server::{build_router, AppState};
use futures::stream::BoxStream;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
    fail_in_stream_on_resume: AtomicBool,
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
            fail_in_stream_on_resume: AtomicBool::new(false),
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
                cache_read_tokens: if call_num > 1 { 6 * call_num } else { 0 },
                thinking_tokens: 2 * call_num,
            },
            conversation_id: self.conversation_id.clone(),
            num_turns: Some(1),
        })
    }

    async fn stream(
        &self,
        req: ProviderRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        let is_resume = req.resume_conversation_id.is_some();
        self.requests.lock().unwrap().push(req);
        if is_resume && self.fail_on_resume.load(Ordering::SeqCst) {
            return Err(ProviderError::Remote(
                "stream conversation expired".to_string(),
            ));
        }
        let fail_in_stream = is_resume && self.fail_in_stream_on_resume.load(Ordering::SeqCst);
        let chunks = self.stream_chunks.clone();
        let hold = self.hold.clone();
        let cid = self.conversation_id.clone();
        let s = async_stream::stream! {
            if let Some(notify) = hold {
                notify.notified().await;
            }
            if fail_in_stream {
                yield Err(ProviderError::Remote("stream resume expired".to_string()));
                return;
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
                cache_read_tokens: 3,
                thinking_tokens: 1,
            }));
            yield Ok(StreamEvent::Done);
        };
        Ok(Box::pin(s))
    }
}

fn build_app(config: Config, provider: Arc<dyn CliProvider>) -> axum::Router {
    let guardrails = Arc::new(Guardrails::new(&config.limits));
    let state = Arc::new(AppState::from_config(config, guardrails, provider));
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
    assert!(text.contains("\"prompt_tokens\":8"));
    assert!(text.contains("\"cached_tokens\":3"));
    assert!(text.contains("\"reasoning_tokens\":1"));
    assert!(text.contains("\"total_tokens\":12"));
    assert!(text.contains("data: [DONE]"));
}

#[tokio::test]
async fn hermes_tool_calling_non_streaming_and_streaming() {
    // Default `prompt_tool_calling = true`: no --json-schema, parses fenced JSON tool calls.
    let provider = Arc::new(MockProvider {
        requests: Mutex::new(Vec::new()),
        evicted: Mutex::new(Vec::new()),
        response_text: "```json\n{\"type\":\"tool_calls\",\"content\":null,\"tool_calls\":[{\"name\":\"read_file\",\"arguments\":{\"path\":\"README.md\",\"mode\":\"r\"}}]}\n```".to_string(),
        structured_output: None,
        stream_chunks: vec![],
        hold: None,
        conversation_id: Some("tool-conv-1".to_string()),
        fail_on_resume: AtomicBool::new(false),
        fail_in_stream_on_resume: AtomicBool::new(false),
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
    let req1 = provider.last_request().unwrap();
    assert!(req1.json_schema.is_none());
    assert!(req1.prompt.contains("=== TOOLS ==="));
    assert!(!req1.prompt.contains("\"type\":\"function\""));

    // Turn 2: re-serialize tool_call arguments with spaces and reversed key order -> MUST still hit cache!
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
                "function": {"name": "read_file", "arguments": "{ \"mode\": \"r\", \"path\": \"README.md\" }"}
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
    assert!(!req2.prompt.contains("=== TOOLS ==="));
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
async fn legacy_json_schema_tool_calling_when_disabled() {
    let mut cfg = Config::default();
    cfg.agy.prompt_tool_calling = false;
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
        conversation_id: Some("legacy-tool-conv".to_string()),
        fail_on_resume: AtomicBool::new(false),
        fail_in_stream_on_resume: AtomicBool::new(false),
    });
    let app = build_app(cfg, provider.clone());

    let tool_req = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "Read README.md"}],
        "tools": [{
            "type": "function",
            "function": {
                "name": "read_file",
                "parameters": { "type": "object" }
            }
        }],
        "stream": false
    });

    let resp = app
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
    assert!(provider.last_request().unwrap().json_schema.is_some());
}

#[tokio::test]
async fn system_prompt_drift_hits_session_cache_and_sends_update() {
    let provider = Arc::new(MockProvider::simple("Noted"));
    let app = build_app(Config::default(), provider.clone());

    let turn1 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "system", "content": "Time: 10:00"},
            {"role": "user", "content": "Remember ALPHA"}
        ],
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

    let turn2 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "system", "content": "Time: 10:05"},
            {"role": "user", "content": "Remember ALPHA"},
            {"role": "assistant", "content": "Noted"},
            {"role": "user", "content": "What was the word?"}
        ],
        "stream": false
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
    let body = r2.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["usage"]["prompt_tokens_details"]["cached_tokens"], 12);
    assert_eq!(json["usage"]["completion_tokens_details"]["reasoning_tokens"], 2);

    let req2 = provider.last_request().unwrap();
    assert_eq!(req2.resume_conversation_id.as_deref(), Some("mock-conv-1"));
    assert!(req2.prompt.contains("[SYSTEM UPDATE]\nTime: 10:05"));
    assert!(!req2.prompt.contains("Remember ALPHA"));
    assert!(req2.prompt.contains("What was the word?"));
}

#[tokio::test]
async fn persisted_session_cache_survives_server_restart() {
    let dir = tempfile::TempDir::new().unwrap();
    let cache_path = dir.path().join("sessions.json");

    let mut cfg1 = Config::default();
    cfg1.agy.session_cache_persist = true;
    cfg1.agy.session_cache_path = Some(cache_path.to_string_lossy().into_owned());
    let provider1 = Arc::new(MockProvider::simple("Got it"));
    let app1 = build_app(cfg1, provider1.clone());

    let turn1 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "system", "content": "Time: 10:00"},
            {"role": "user", "content": "Persistent token test"}
        ],
        "stream": false
    });
    let r1 = app1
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
    assert!(provider1
        .last_request()
        .unwrap()
        .resume_conversation_id
        .is_none());
    drop(provider1);

    // Simulate a server restart with a brand-new AppState & MockProvider.
    let mut cfg2 = Config::default();
    cfg2.agy.session_cache_persist = true;
    cfg2.agy.session_cache_path = Some(cache_path.to_string_lossy().into_owned());
    let provider2 = Arc::new(MockProvider::simple("Resumed reply"));
    let app2 = build_app(cfg2, provider2.clone());

    let turn2 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "system", "content": "Time: 10:30"},
            {"role": "user", "content": "Persistent token test"},
            {"role": "assistant", "content": "Got it"},
            {"role": "user", "content": "Still there?"}
        ],
        "stream": false
    });
    let r2 = app2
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

    let req2 = provider2.last_request().unwrap();
    assert_eq!(req2.resume_conversation_id.as_deref(), Some("mock-conv-1"));
    assert!(req2.prompt.contains("[SYSTEM UPDATE]\nTime: 10:30"));
    assert!(req2.prompt.contains("Still there?"));
    assert!(!req2.prompt.contains("Persistent token test"));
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
    assert!(provider
        .last_request()
        .unwrap()
        .resume_conversation_id
        .is_none());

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
    assert_eq!(
        provider.evicted.lock().unwrap().as_slice(),
        &["mock-conv-1"]
    );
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
        fail_in_stream_on_resume: AtomicBool::new(false),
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
async fn branching_after_turn_two_misses_session_cache() {
    let provider = Arc::new(MockProvider::simple("Reply"));
    let app = build_app(Config::default(), provider.clone());

    let turn1 = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "U1"}],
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

    let turn2 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "user", "content": "U1"},
            {"role": "assistant", "content": "Reply"},
            {"role": "user", "content": "U2"}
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
    assert_eq!(
        provider
            .last_request()
            .unwrap()
            .resume_conversation_id
            .as_deref(),
        Some("mock-conv-1")
    );

    // Edit U2 (branching from [U1, Reply]) -> MUST miss session cache and send full prompt.
    let branched = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "user", "content": "U1"},
            {"role": "assistant", "content": "Reply"},
            {"role": "user", "content": "U2-edited"}
        ],
        "stream": false
    });
    let r3 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(branched.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let req3 = provider.last_request().unwrap();
    assert!(req3.resume_conversation_id.is_none());
    assert!(req3.prompt.contains("U1"));
    assert!(req3.prompt.contains("U2-edited"));
}

#[tokio::test]
async fn streaming_resume_error_inside_stream_falls_back_statelessly() {
    let provider = Arc::new(MockProvider::simple("unused"));
    let app = build_app(Config::default(), provider.clone());

    let turn1 = json!({
        "model": "gemini-helium",
        "messages": [{"role": "user", "content": "Start secret"}],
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

    // Simulate a resumed stream that opens Ok(stream) but yields Err as its first item.
    provider
        .fail_in_stream_on_resume
        .store(true, Ordering::SeqCst);
    let turn2 = json!({
        "model": "gemini-helium",
        "messages": [
            {"role": "user", "content": "Start secret"},
            {"role": "assistant", "content": "Hello world!"},
            {"role": "user", "content": "Continue stream"}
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
    let text =
        String::from_utf8(r2.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(text.contains("\"Hello \""));
    assert!(text.contains("\"world!\""));
    assert!(text.contains("data: [DONE]"));
    assert!(!text.contains("stream resume expired"));

    let final_req = provider.last_request().unwrap();
    assert!(final_req.resume_conversation_id.is_none());
    assert!(final_req.prompt.contains("Start secret"));
    assert!(final_req.prompt.contains("Continue stream"));
    assert_eq!(
        provider.evicted.lock().unwrap().as_slice(),
        &["mock-conv-1"]
    );
}

// This subprocess test uses a POSIX /bin/sh mock script to test warm-worker reuse and 180 KiB stdin.
#[cfg(unix)]
#[tokio::test]
async fn agy_provider_subprocess_reuses_warm_worker_and_handles_large_stdin() {
    use futures::StreamExt;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().unwrap();

    let script_path = {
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
if [ "$1" = "plugin" ] && [ "$2" = "list" ]; then
  echo "Installed plugins:"
  echo "- cad (enabled, 0.6.19)"
  exit 0
fi
INPUT_FMT=""
OUTPUT_FMT=""
SETTINGS=""
SCHEMA=""
AGENT=""
while [ $# -gt 0 ]; do
  case "$1" in
    --input-format) INPUT_FMT="$2"; shift 2 ;;
    --output-format) OUTPUT_FMT="$2"; shift 2 ;;
    --settings) SETTINGS="$2"; shift 2 ;;
    --json-schema) SCHEMA="$2"; shift 2 ;;
    --agent) AGENT="$2"; shift 2 ;;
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
if [ ! -f ".agents/plugins.json" ]; then
  echo "missing .agents/plugins.json" >&2
  exit 5
fi
if ! grep -q "cad" ".agents/plugins.json"; then
  echo "plugins.json missing cad exclusion" >&2
  exit 6
fi
if [ ! -f ".agents/agents/chat-only/agent.md" ]; then
  echo "missing chat-only agent.md" >&2
  exit 7
fi
if [ -n "$SCHEMA" ]; then
  if [ ! -f "$SCHEMA" ]; then
    echo "missing schema file" >&2
    exit 3
  fi
  if [ -n "$AGENT" ]; then
    echo "must not pass --agent with --json-schema" >&2
    exit 8
  fi
else
  if [ "$AGENT" != "chat-only" ]; then
    echo "expected --agent chat-only without schema, got '$AGENT'" >&2
    exit 9
  fi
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
  printf '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"turn=%s len=%s agent=%s"}}\n' "$TURN" "$LEN" "${AGENT:-none}"
  printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"pid=%s turn=%s len=%s agent=%s","num_turns":1,"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}}\n' "$CID" "$$" "$TURN" "$LEN" "${AGENT:-none}"
done
exit 0
"#;
        std::fs::write(&p, script).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };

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
    assert!(collected.contains("agent=chat-only"));
}

#[cfg(unix)]
#[tokio::test]
async fn agy_provider_preserves_stderr_error_on_early_exit() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().unwrap();
    let p = dir.path().join("mock-agy-err.sh");
    let script = r#"#!/bin/sh
if [ "$1" = "models" ]; then
  exit 0
fi
echo "custom auth error" >&2
exit 1
"#;
    std::fs::write(&p, script).unwrap();
    let mut perms = std::fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&p, perms).unwrap();

    let cfg = AgyConfig {
        binary: p.to_string_lossy().into_owned(),
        max_warm_workers: 1,
        warm_worker_ttl_secs: 60,
        ..AgyConfig::default()
    };
    let provider = AgyProvider::new(&cfg, 15, 1024 * 1024);

    let err = provider
        .complete(ProviderRequest {
            prompt: "x".repeat(180 * 1024),
            model: Some("gemini-helium".to_string()),
            effort: None,
            json_schema: None,
            resume_conversation_id: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, ProviderError::Remote(ref msg) if msg.contains("custom auth error")),
        "expected ProviderError::Remote with stderr message, got: {err:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn agy_provider_stream_falls_back_from_dead_warm_worker_to_l2_resume() {
    use futures::StreamExt;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().unwrap();
    let p = dir.path().join("mock-agy-one-turn.sh");
    let script = r#"#!/bin/sh
if [ "$1" = "models" ]; then
  exit 0
fi
RESUME_ID=""
while [ $# -gt 0 ]; do
  case "$1" in
    --resume) RESUME_ID="$2"; shift 2 ;;
    *) shift ;;
  esac
done
CID="${RESUME_ID:-cid-one-turn}"
printf '{"event":"init","conversation_id":"%s","init":{"cwd":"."}}\n' "$CID"
if IFS= read -r _line; then
  printf '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"resumed=%s"}}\n' "${RESUME_ID:-none}"
  printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"resumed=%s","usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}\n' "$CID" "${RESUME_ID:-none}"
fi
# Wait briefly before exiting so Turn 1 parks this worker in the warm pool,
# then close stdout on Turn 2 to force an L1 -> L2 fallback!
if [ -z "$RESUME_ID" ]; then
  IFS= read -r _second || true
fi
exit 0
"#;
    std::fs::write(&p, script).unwrap();
    let mut perms = std::fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&p, perms).unwrap();

    let cfg = AgyConfig {
        binary: p.to_string_lossy().into_owned(),
        max_warm_workers: 2,
        warm_worker_ttl_secs: 60,
        ..AgyConfig::default()
    };
    let provider = AgyProvider::new(&cfg, 15, 1024 * 1024);

    // Turn 1: parks warm worker with cid-one-turn (which exits on its 2nd read).
    let resp1 = provider
        .complete(ProviderRequest {
            prompt: "turn 1".to_string(),
            model: Some("gemini-helium".to_string()),
            effort: None,
            json_schema: None,
            resume_conversation_id: None,
        })
        .await
        .unwrap();
    let cid = resp1.conversation_id.expect("expected cid");
    assert_eq!(cid, "cid-one-turn");

    // Turn 2 (streaming): L1 warm worker exits without answering -> must fall back to L2 --resume spawn!
    let mut stream = provider
        .stream(ProviderRequest {
            prompt: "turn 2".to_string(),
            model: Some("gemini-helium".to_string()),
            effort: None,
            json_schema: None,
            resume_conversation_id: Some(cid.clone()),
        })
        .await
        .unwrap();
    let mut collected = String::new();
    while let Some(ev) = stream.next().await {
        if let StreamEvent::TextDelta(t) = ev.unwrap() {
            collected.push_str(&t);
        }
    }
    assert_eq!(collected, "resumed=cid-one-turn");
}
