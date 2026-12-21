use crate::config::Config;
use crate::limits::{Guardrails, LimitError};
use crate::openai::{
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, Choice, ChunkChoice,
    ChunkDelta, ChunkFunctionCall, ChunkToolCall, ModelObject, ModelsListResponse,
    OpenAiErrorResponse, ResponseMessage, Usage,
};
use crate::prompt::{
    flatten_messages, parse_tool_envelope, tool_response_json_schema, tools_are_active, ParsedTurn,
};
use crate::provider::{CliProvider, ProviderError, ProviderRequest, ProviderUsage, StreamEvent};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tower_http::cors::CorsLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;
use uuid::Uuid;

pub struct AppState {
    pub config: Config,
    pub guardrails: Arc<Guardrails>,
    pub provider: Arc<dyn CliProvider>,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let max_body = state.config.server.max_body_bytes;
    Router::new()
        .route("/health", get(health_handler))
        .route("/v1/models", get(models_handler))
        .route("/v1/chat/completions", post(chat_completions_handler))
        .layer(RequestBodyLimitLayer::new(max_body))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn check_auth(headers: &HeaderMap, expected_key: Option<&str>) -> Result<(), Response> {
    let Some(expected) = expected_key.map(str::trim).filter(|k| !k.is_empty()) else {
        return Ok(());
    };

    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim);

    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(error_response(
            StatusCode::UNAUTHORIZED,
            "Invalid or missing API key",
            "authentication_error",
            Some("invalid_api_key"),
            None,
        )),
    }
}

fn error_response(
    status: StatusCode,
    message: impl Into<String>,
    error_type: &str,
    code: Option<&str>,
    retry_after_secs: Option<u64>,
) -> Response {
    let body = OpenAiErrorResponse::new(message, error_type, code);
    let mut resp = (status, Json(body)).into_response();
    if let Some(secs) = retry_after_secs {
        if let Ok(val) = HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, val);
        }
    }
    resp
}

fn map_limit_error(err: LimitError) -> Response {
    let retry = err.retry_after_secs();
    error_response(
        StatusCode::TOO_MANY_REQUESTS,
        err.to_string(),
        "rate_limit_error",
        Some("rate_limit_exceeded"),
        Some(retry),
    )
}

fn map_provider_error(err: ProviderError) -> Response {
    let status = match &err {
        ProviderError::Timeout { .. } => StatusCode::GATEWAY_TIMEOUT,
        ProviderError::Spawn { .. } => StatusCode::BAD_GATEWAY,
        ProviderError::OutputTooLarge { .. } => StatusCode::BAD_GATEWAY,
        ProviderError::Remote(_) => StatusCode::BAD_GATEWAY,
        ProviderError::Parse(_) => StatusCode::BAD_GATEWAY,
        ProviderError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, err.to_string(), "server_error", None, None)
}

fn to_usage(u: ProviderUsage) -> Usage {
    Usage {
        prompt_tokens: u.input_tokens,
        completion_tokens: u.output_tokens,
        total_tokens: if u.total_tokens > 0 {
            u.total_tokens
        } else {
            u.input_tokens.saturating_add(u.output_tokens)
        },
    }
}

fn sse_json<T: serde::Serialize>(payload: &T) -> Event {
    let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    Event::default().data(data)
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Response {
    let health = state.provider.check().await;
    let status = if health.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "status": if health.ok { "ok" } else { "degraded" },
            "provider": health,
        })),
    )
        .into_response()
}

async fn models_handler(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&headers, state.config.server.api_key.as_deref()) {
        return resp;
    }

    let now = unix_timestamp();
    let models = state.provider.list_models().await;
    let owner = state.provider.name().to_string();
    let data = models
        .into_iter()
        .map(|id| ModelObject {
            id,
            object: "model",
            created: now,
            owned_by: owner.clone(),
        })
        .collect();

    Json(ModelsListResponse {
        object: "list",
        data,
    })
    .into_response()
}

async fn chat_completions_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ChatCompletionRequest>,
) -> Response {
    if let Err(resp) = check_auth(&headers, state.config.server.api_key.as_deref()) {
        return resp;
    }

    if req.messages.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "messages array must not be empty",
            "invalid_request_error",
            Some("invalid_value"),
            None,
        );
    }

    if let Err(err) = state.guardrails.check_rate_limit() {
        return map_limit_error(err);
    }
    let permit = match state.guardrails.try_acquire_concurrency() {
        Ok(p) => p,
        Err(err) => return map_limit_error(err),
    };

    let model_name = req
        .model
        .clone()
        .or_else(|| state.config.agy.default_model.clone())
        .unwrap_or_else(|| "default".to_string());
    let include_usage = req
        .stream_options
        .as_ref()
        .map(|o| o.include_usage)
        .unwrap_or(false);
    let completion_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let created = unix_timestamp();

    let active_tools = tools_are_active(req.tools.as_deref(), req.tool_choice.as_ref());
    let prompt = flatten_messages(
        &req.messages,
        req.tools.as_deref(),
        req.tool_choice.as_ref(),
    );

    let json_schema = if active_tools {
        Some(tool_response_json_schema())
    } else {
        req.response_format.as_ref().and_then(|rf| {
            if rf.format_type == "json_schema" {
                rf.json_schema.as_ref().and_then(|s| s.schema.clone())
            } else {
                None
            }
        })
    };

    let provider_req = ProviderRequest {
        prompt,
        model: req.model.clone(),
        effort: req.reasoning_effort.clone(),
        json_schema,
    };

    if active_tools {
        let resp = match state.provider.complete(provider_req).await {
            Ok(r) => r,
            Err(err) => return map_provider_error(err),
        };
        drop(permit);

        let parsed = parse_tool_envelope(resp.structured_output.as_ref(), &resp.text);
        let usage = to_usage(resp.usage);

        if req.stream {
            return tool_turn_sse(
                completion_id,
                created,
                model_name,
                parsed,
                usage,
                include_usage,
            );
        }

        let (message, finish_reason) = match parsed {
            ParsedTurn::Message(text) => (
                ResponseMessage {
                    role: "assistant",
                    content: Some(text),
                    tool_calls: None,
                },
                "stop",
            ),
            ParsedTurn::ToolCalls { content, calls } => (
                ResponseMessage {
                    role: "assistant",
                    content,
                    tool_calls: Some(calls),
                },
                "tool_calls",
            ),
        };

        return Json(ChatCompletionResponse {
            id: completion_id,
            object: "chat.completion",
            created,
            model: model_name,
            choices: vec![Choice {
                index: 0,
                message,
                finish_reason,
            }],
            usage,
        })
        .into_response();
    }

    if !req.stream {
        let resp = match state.provider.complete(provider_req).await {
            Ok(r) => r,
            Err(err) => return map_provider_error(err),
        };
        drop(permit);

        return Json(ChatCompletionResponse {
            id: completion_id,
            object: "chat.completion",
            created,
            model: model_name,
            choices: vec![Choice {
                index: 0,
                message: ResponseMessage {
                    role: "assistant",
                    content: Some(resp.text),
                    tool_calls: None,
                },
                finish_reason: "stop",
            }],
            usage: to_usage(resp.usage),
        })
        .into_response();
    }

    let mut provider_stream = match state.provider.stream(provider_req).await {
        Ok(s) => s,
        Err(err) => return map_provider_error(err),
    };

    let s = async_stream::stream! {
        // Hold concurrency permit until stream completes or client disconnects.
        let _permit = permit;
        let mut last_usage: Option<Usage> = None;

        // Opening role chunk per OpenAI SSE convention.
        yield Ok::<Event, Infallible>(sse_json(&ChatCompletionChunk {
            id: completion_id.clone(),
            object: "chat.completion.chunk",
            created,
            model: model_name.clone(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: ChunkDelta {
                    role: Some("assistant"),
                    content: Some(String::new()),
                    tool_calls: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }));

        while let Some(item) = provider_stream.next().await {
            match item {
                Ok(StreamEvent::TextDelta(text)) => {
                    yield Ok(sse_json(&ChatCompletionChunk {
                        id: completion_id.clone(),
                        object: "chat.completion.chunk",
                        created,
                        model: model_name.clone(),
                        choices: vec![ChunkChoice {
                            index: 0,
                            delta: ChunkDelta {
                                role: None,
                                content: Some(text),
                                tool_calls: None,
                            },
                            finish_reason: None,
                        }],
                        usage: None,
                    }));
                }
                Ok(StreamEvent::Usage(u)) => {
                    last_usage = Some(to_usage(u));
                }
                Ok(StreamEvent::Done) => break,
                Err(err) => {
                    let err_payload = OpenAiErrorResponse::new(err.to_string(), "server_error", None);
                    yield Ok(sse_json(&err_payload));
                    yield Ok(Event::default().data("[DONE]"));
                    return;
                }
            }
        }

        yield Ok(sse_json(&ChatCompletionChunk {
            id: completion_id.clone(),
            object: "chat.completion.chunk",
            created,
            model: model_name.clone(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: ChunkDelta::default(),
                finish_reason: Some("stop"),
            }],
            usage: None,
        }));

        if include_usage {
            if let Some(usage) = last_usage {
                yield Ok(sse_json(&ChatCompletionChunk {
                    id: completion_id,
                    object: "chat.completion.chunk",
                    created,
                    model: model_name,
                    choices: vec![],
                    usage: Some(usage),
                }));
            }
        }

        yield Ok(Event::default().data("[DONE]"));
    };

    Sse::new(s).keep_alive(KeepAlive::default()).into_response()
}

fn tool_turn_sse(
    completion_id: String,
    created: u64,
    model_name: String,
    parsed: ParsedTurn,
    usage: Usage,
    include_usage: bool,
) -> Response {
    let s = async_stream::stream! {
        let finish_reason = match parsed {
            ParsedTurn::Message(text) => {
                yield Ok::<Event, Infallible>(sse_json(&ChatCompletionChunk {
                    id: completion_id.clone(),
                    object: "chat.completion.chunk",
                    created,
                    model: model_name.clone(),
                    choices: vec![ChunkChoice {
                        index: 0,
                        delta: ChunkDelta {
                            role: Some("assistant"),
                            content: Some(text),
                            tool_calls: None,
                        },
                        finish_reason: None,
                    }],
                    usage: None,
                }));
                "stop"
            }
            ParsedTurn::ToolCalls { content, calls } => {
                yield Ok::<Event, Infallible>(sse_json(&ChatCompletionChunk {
                    id: completion_id.clone(),
                    object: "chat.completion.chunk",
                    created,
                    model: model_name.clone(),
                    choices: vec![ChunkChoice {
                        index: 0,
                        delta: ChunkDelta {
                            role: Some("assistant"),
                            content,
                            tool_calls: None,
                        },
                        finish_reason: None,
                    }],
                    usage: None,
                }));

                for (idx, call) in calls.into_iter().enumerate() {
                    yield Ok::<Event, Infallible>(sse_json(&ChatCompletionChunk {
                        id: completion_id.clone(),
                        object: "chat.completion.chunk",
                        created,
                        model: model_name.clone(),
                        choices: vec![ChunkChoice {
                            index: 0,
                            delta: ChunkDelta {
                                role: None,
                                content: None,
                                tool_calls: Some(vec![ChunkToolCall {
                                    index: idx as u32,
                                    id: Some(call.id),
                                    call_type: Some("function"),
                                    function: ChunkFunctionCall {
                                        name: Some(call.function.name),
                                        arguments: call.function.arguments,
                                    },
                                }]),
                            },
                            finish_reason: None,
                        }],
                        usage: None,
                    }));
                }
                "tool_calls"
            }
        };

        yield Ok(sse_json(&ChatCompletionChunk {
            id: completion_id.clone(),
            object: "chat.completion.chunk",
            created,
            model: model_name.clone(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: ChunkDelta::default(),
                finish_reason: Some(finish_reason),
            }],
            usage: None,
        }));

        if include_usage {
            yield Ok(sse_json(&ChatCompletionChunk {
                id: completion_id,
                object: "chat.completion.chunk",
                created,
                model: model_name,
                choices: vec![],
                usage: Some(usage),
            }));
        }

        yield Ok(Event::default().data("[DONE]"));
    };

    Sse::new(s).keep_alive(KeepAlive::default()).into_response()
}
