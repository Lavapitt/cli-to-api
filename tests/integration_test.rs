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
use futures::stream::BoxStream;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tower::ServiceExt;

struct MockProvider {
    last_request: Mutex<Option<ProviderRequest>>,
    response_text: String,
    structured_output: Option<Value>,
    stream_chunks: Vec<String>,
    hold: Option<Arc<Notify>>,
}

impl MockProvider {
    fn simple(text: &str) -> Self {
        Self {
            last_request: Mutex::new(None),
            response_text: text.to_string(),
            structured_output: None,
            stream_chunks: vec!["Hello ".to_string(), "world!".to_string()],
            hold: None,
        }
    }
}

#[async_trait]
impl CliProvider for MockProvider {
    fn name(&self) -> &str {
        "mock-agy"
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
        vec!["gemini-test".to_string(), "claude-test".to_string()]
    }

    async fn complete(&self, req: ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        *self.last_request.lock().unwrap() = Some(req);
        if let Some(notify) = &self.hold {
            notify.notified().await;
        }
        Ok(ProviderResponse {
            text: self.response_text.clone(),
            structured_output: self.structured_output.clone(),
            usage: ProviderUsage {
                input_tokens: 12,
                output_tokens: 8,
                total_tokens: 20,
            },
        })
    }

    async fn stream(
        &self,
        req: ProviderRequest,
    ) -> Result<BoxStream<'static, Result<StreamEvent, ProviderError>>, ProviderError> {
        *self.last_request.lock().unwrap() = Some(req);
        let chunks = self.stream_chunks.clone();
        let hold = self.hold.clone();
        let s = async_stream::stream! {
            if let Some(notify) = hold {
                notify.notified().await;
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
    let state = Arc::new(AppState {
        config,
        guardrails,
        provider,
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
    assert_eq!(json["data"][0]["id"], "gemini-test");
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
        "model": "gemini-test",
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
        "model": "gemini-test",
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
        last_request: Mutex::new(None),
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
    });
    let app = build_app(Config::default(), provider.clone());

    let tool_req = json!({
        "model": "gemini-test",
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
    assert!(provider
        .last_request
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .json_schema
        .is_some());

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
        last_request: Mutex::new(None),
        response_text: "done".to_string(),
        structured_output: None,
        stream_chunks: vec!["chunk".to_string()],
        hold: Some(notify.clone()),
    });
    let app = build_app(Config::default(), provider);

    let payload = json!({
        "messages": [{"role": "user", "content": "hold"}],
        "stream": true
    });

    // Acquire streaming response; the stream body holds the concurrency permit.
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

    // Release first stream and drop it cleanly.
    notify.notify_waiters();
    drop(first_resp);
}

#[tokio::test]
async fn agy_provider_subprocess_handles_json_and_stream_json() {
    use futures::StreamExt;
    let dir = tempfile::TempDir::new().unwrap();

    #[cfg(unix)]
    let script_path = {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.path().join("mock-agy.sh");
        let script = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "agy 1.0.0-mock"
  exit 0
fi
if [ "$1" = "login" ] && [ "$2" = "--status" ]; then
  exit 0
fi
if [ "$1" = "models" ]; then
  echo "Available models:"
  echo "  Mock Model A"
  exit 0
fi
FORMAT="text"
SETTINGS=""
SCHEMA=""
while [ $# -gt 0 ]; do
  case "$1" in
    --output-format) FORMAT="$2"; shift 2 ;;
    --settings) SETTINGS="$2"; shift 2 ;;
    --json-schema) SCHEMA="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ ! -f "$SETTINGS" ]; then
  echo "missing settings file" >&2
  exit 2
fi
if [ "$FORMAT" = "json" ]; then
  if [ -n "$SCHEMA" ] && [ ! -f "$SCHEMA" ]; then
    echo "missing schema file" >&2
    exit 3
  fi
  printf '%s\n' '{"status":"SUCCESS","response":"mock json ok","usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}'
  exit 0
fi
if [ "$FORMAT" = "stream-json" ]; then
  printf '%s\n' '{"event":"init","init":{"cwd":"."}}'
  printf '%s\n' '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"mock "}}'
  printf '%s\n' '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"stream"}}'
  printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"mock stream","usage":{"input_tokens":2,"output_tokens":2,"total_tokens":4}}}'
  exit 0
fi
exit 1
"#;
        std::fs::write(&p, script).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };

    #[cfg(windows)]
    let script_path = {
        let p = dir.path().join("mock-agy.cmd");
        let script = r#"@echo off
if "%1"=="--version" (
  echo agy 1.0.0-mock
  exit /b 0
)
if "%1"=="login" (
  exit /b 0
)
if "%1"=="models" (
  echo Available models:
  echo   Mock Model A
  exit /b 0
)
echo %* | findstr /C:"stream-json" >nul
if not errorlevel 1 (
  echo {"event":"init","init":{"cwd":"."}}
  echo {"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"mock "}}
  echo {"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"stream"}}
  echo {"event":"result","result":{"status":"SUCCESS","response":"mock stream","usage":{"input_tokens":2,"output_tokens":2,"total_tokens":4}}}
  exit /b 0
)
echo {"status":"SUCCESS","response":"mock json ok","usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}}
exit /b 0
"#;
        std::fs::write(&p, script).unwrap();
        p
    };

    let cfg = AgyConfig {
        binary: script_path.to_string_lossy().into_owned(),
        ..AgyConfig::default()
    };
    let provider = AgyProvider::new(&cfg, 15, 1024 * 1024);

    let health = provider.check().await;
    assert!(health.ok);
    assert_eq!(health.version.as_deref(), Some("agy 1.0.0-mock"));

    let models = provider.list_models().await;
    assert_eq!(models, vec!["Mock Model A"]);

    let resp = provider
        .complete(ProviderRequest {
            prompt: "hello".to_string(),
            model: None,
            effort: None,
            json_schema: Some(json!({"type": "object"})),
        })
        .await
        .unwrap();
    assert_eq!(resp.text, "mock json ok");
    assert_eq!(resp.usage.total_tokens, 6);

    let mut stream = provider
        .stream(ProviderRequest {
            prompt: "hello".to_string(),
            model: None,
            effort: None,
            json_schema: None,
        })
        .await
        .unwrap();
    let mut collected = String::new();
    while let Some(ev) = stream.next().await {
        if let Ok(StreamEvent::TextDelta(t)) = ev {
            collected.push_str(&t);
        }
    }
    assert_eq!(collected, "mock stream");
}
