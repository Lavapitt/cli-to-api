use crate::config::Config;
use crate::limits::{Guardrails, LimitError};
use crate::openai::{
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, Choice,
    ChunkChoice, ChunkDelta, ChunkFunctionCall, ChunkToolCall, CompletionTokensDetails,
    MessageContent, ModelObject, ModelsListResponse, OpenAiErrorResponse, PromptTokensDetails,
    ResponseMessage, Usage,
};
use crate::prompt::{
    flatten_delta_messages, flatten_messages, parse_tool_envelope, tool_response_json_schema,
    tools_are_active, ParsedTurn,
};
use crate::provider::{
    CliProvider, ProviderError, ProviderRequest, ProviderResponse, ProviderUsage, StreamEvent,
};
use crate::session_cache::{SessionCache, SessionLookup};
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
use tracing::{info, warn};
use uuid::Uuid;

pub struct AppState {
    pub config: Config,
    pub guardrails: Arc<Guardrails>,
    pub provider: Arc<dyn CliProvider>,
    pub session_cache: Option<Arc<SessionCache>>,
}

impl AppState {
    pub fn from_config(
        config: Config,
        guardrails: Arc<Guardrails>,
        provider: Arc<dyn CliProvider>,
    ) -> Self {
        let session_cache = if config.agy.session_cache_enabled
            && config.agy.session_cache_max_entries > 0
            && config.agy.session_cache_ttl_secs > 0
        {
            let persist_path = if config.agy.session_cache_persist {
                config
                    .agy
                    .session_cache_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(std::path::PathBuf::from)
            } else {
                None
            };
            Some(Arc::new(SessionCache::with_persistence(
                config.agy.session_cache_max_entries,
                std::time::Duration::from_secs(config.agy.session_cache_ttl_secs),
                persist_path,
            )))
        } else {
            None
        };
        Self {
            config,
            guardrails,
            provider,
            session_cache,
        }
    }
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
    let prompt_tokens = u.input_tokens.saturating_add(u.cache_read_tokens);
    let completion_tokens = u.output_tokens;
    let total_tokens = if u.cache_read_tokens > 0 {
        prompt_tokens.saturating_add(completion_tokens)
    } else if u.total_tokens > 0 {
        u.total_tokens
    } else {
        prompt_tokens.saturating_add(completion_tokens)
    };
    Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        prompt_tokens_details: (u.cache_read_tokens > 0).then_some(PromptTokensDetails {
            cached_tokens: u.cache_read_tokens,
        }),
        completion_tokens_details: (u.thinking_tokens > 0).then_some(CompletionTokensDetails {
            reasoning_tokens: u.thinking_tokens,
        }),
    }
}

/// Computes per-turn delta usage when `agy` returns cumulative conversation usage on `--resume`.
fn compute_turn_usage(raw: &ProviderUsage, prev: Option<&ProviderUsage>) -> ProviderUsage {
    let Some(p) = prev else {
        return raw.clone();
    };
    let is_cumulative = raw.input_tokens >= p.input_tokens
        && raw.output_tokens >= p.output_tokens
        && raw.total_tokens >= p.total_tokens
        && (p.input_tokens > 0 || p.output_tokens > 0);
    if !is_cumulative {
        return raw.clone();
    }
    let input = raw.input_tokens - p.input_tokens;
    let output = raw.output_tokens - p.output_tokens;
    let cache_read = raw.cache_read_tokens.saturating_sub(p.cache_read_tokens);
    let thinking = raw.thinking_tokens.saturating_sub(p.thinking_tokens);
    ProviderUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input.saturating_add(output),
        cache_read_tokens: cache_read,
        thinking_tokens: thinking,
    }
}

fn sse_json<T: serde::Serialize>(payload: &T) -> Event {
    let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    Event::default().data(data)
}

async fn complete_with_resume_fallback(
    state: &AppState,
    provider_req: ProviderRequest,
    full_prompt: &str,
) -> Result<(ProviderResponse, bool), ProviderError> {
    let resumed_cid = provider_req.resume_conversation_id.clone();
    match state.provider.complete(provider_req.clone()).await {
        Ok(resp) => Ok((resp, resumed_cid.is_some())),
        Err(err) => {
            if let Some(cid) = resumed_cid {
                warn!(
                    conversation_id = %cid,
                    error = %err,
                    "resumed session failed; invalidating cache and retrying with full stateless prompt"
                );
                if let Some(cache) = &state.session_cache {
                    cache.invalidate_conversation(&cid);
                }
                state.provider.evict_session(&cid).await;

                let retry_req = ProviderRequest {
                    prompt: full_prompt.to_string(),
                    model: provider_req.model,
                    effort: provider_req.effort,
                    json_schema: provider_req.json_schema,
                    resume_conversation_id: None,
                };
                let resp = state.provider.complete(retry_req).await?;
                Ok((resp, false))
            } else {
                Err(err)
            }
        }
    }
}

async fn open_stream_with_resume_fallback(
    state: &AppState,
    provider_req: ProviderRequest,
    full_prompt: &str,
) -> Result<
    (
        futures::stream::BoxStream<'static, Result<StreamEvent, ProviderError>>,
        Vec<StreamEvent>,
        bool,
    ),
    ProviderError,
> {
    let Some(cid) = provider_req.resume_conversation_id.clone() else {
        let stream = state.provider.stream(provider_req).await?;
        return Ok((stream, Vec::new(), false));
    };

    let fallback_reason: String = match state.provider.stream(provider_req.clone()).await {
        Ok(mut stream) => {
            let mut buffered = Vec::new();
            loop {
                match stream.next().await {
                    Some(Ok(ev)) => {
                        let ready = matches!(ev, StreamEvent::TextDelta(_) | StreamEvent::Done);
                        buffered.push(ev);
                        if ready {
                            return Ok((stream, buffered, true));
                        }
                    }
                    Some(Err(err)) => {
                        break err.to_string();
                    }
                    None => {
                        break "resumed stream ended before yielding any output".to_string();
                    }
                }
            }
        }
        Err(err) => err.to_string(),
    };

    warn!(
        conversation_id = %cid,
        error = %fallback_reason,
        "resumed stream failed; invalidating cache and retrying with full stateless prompt"
    );
    if let Some(cache) = &state.session_cache {
        cache.invalidate_conversation(&cid);
    }
    state.provider.evict_session(&cid).await;

    let retry_req = ProviderRequest {
        prompt: full_prompt.to_string(),
        model: provider_req.model,
        effort: provider_req.effort,
        json_schema: provider_req.json_schema,
        resume_conversation_id: None,
    };
    let stream = state.provider.stream(retry_req).await?;
    Ok((stream, Vec::new(), false))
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
    let (cache_model, cache_effort) = state
        .provider
        .resolve_cache_key(req.model.as_deref(), req.reasoning_effort.as_deref())
        .await;
    let include_usage = req
        .stream_options
        .as_ref()
        .map(|o| o.include_usage)
        .unwrap_or(false);
    let completion_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    let created = unix_timestamp();

    let active_tools = tools_are_active(req.tools.as_deref(), req.tool_choice.as_ref());
    let json_schema = if active_tools {
        if state.config.agy.prompt_tool_calling {
            None
        } else {
            Some(tool_response_json_schema())
        }
    } else {
        req.response_format.as_ref().and_then(|rf| {
            if rf.format_type == "json_schema" {
                rf.json_schema.as_ref().and_then(|s| s.schema.clone())
            } else {
                None
            }
        })
    };

    let schema_sig = SessionCache::hash_schema_context(
        if active_tools {
            req.tools.as_deref()
        } else {
            None
        },
        json_schema.as_ref(),
    );

    let full_prompt = flatten_messages(
        &req.messages,
        req.tools.as_deref(),
        req.tool_choice.as_ref(),
    );

    let cache_lookup = match state.session_cache.as_ref() {
        Some(cache) => cache.take_longest_prefix(
            Some(cache_model.as_str()),
            Some(cache_effort.as_str()),
            &schema_sig,
            &req.messages,
            state.config.agy.allow_system_prompt_drift,
        ),
        None => SessionLookup::Miss("cache_disabled"),
    };

    let (prompt, resume_conversation_id, prev_usage, cache_label) = match cache_lookup {
        SessionLookup::Hit(hit) => {
            let delta = flatten_delta_messages(
                &req.messages[hit.split_index..],
                req.tools.as_deref(),
                req.tool_choice.as_ref(),
                hit.system_prompt_updated.as_deref(),
            );
            info!(
                model = %model_name,
                session_cache = "hit",
                match_kind = hit.match_kind,
                conversation_id = %hit.conversation_id,
                prefix_msgs = hit.split_index,
                delta_msgs = req.messages.len() - hit.split_index,
                delta_bytes = delta.len(),
                full_bytes = full_prompt.len(),
                "using cached conversation prefix"
            );
            (
                delta,
                Some(hit.conversation_id),
                Some(hit.prev_usage),
                hit.match_kind,
            )
        }
        SessionLookup::Miss(reason) => {
            info!(
                model = %model_name,
                session_cache = "miss",
                miss_reason = reason,
                total_msgs = req.messages.len(),
                prompt_bytes = full_prompt.len(),
                "starting fresh conversation turn"
            );
            (full_prompt.clone(), None, None, reason)
        }
    };

    let provider_req = ProviderRequest {
        prompt,
        model: req.model.clone(),
        effort: req.reasoning_effort.clone(),
        json_schema,
        resume_conversation_id,
    };

    if active_tools {
        let (resp, used_resume) =
            match complete_with_resume_fallback(&state, provider_req, &full_prompt).await {
                Ok(r) => r,
                Err(err) => return map_provider_error(err),
            };
        drop(permit);

        let parsed = parse_tool_envelope(resp.structured_output.as_ref(), &resp.text);
        let turn_usage = compute_turn_usage(
            &resp.usage,
            if used_resume {
                prev_usage.as_ref()
            } else {
                None
            },
        );
        info!(
            model = %model_name,
            session_cache = if used_resume { cache_label } else { "miss" },
            input_tokens = turn_usage.input_tokens,
            cache_read_tokens = turn_usage.cache_read_tokens,
            output_tokens = turn_usage.output_tokens,
            thinking_tokens = turn_usage.thinking_tokens,
            num_turns = ?resp.num_turns,
            "completed tool-enabled turn"
        );
        let usage = to_usage(turn_usage);

        // Record updated conversation transcript (including generated tool call IDs) for next turn.
        if let (Some(cache), Some(cid)) = (&state.session_cache, resp.conversation_id) {
            let assistant_msg = match &parsed {
                ParsedTurn::Message(text) => ChatMessage {
                    role: "assistant".to_string(),
                    content: Some(MessageContent::Text(text.clone())),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                },
                ParsedTurn::ToolCalls { content, calls } => ChatMessage {
                    role: "assistant".to_string(),
                    content: content.clone().map(MessageContent::Text),
                    name: None,
                    tool_calls: Some(calls.clone()),
                    tool_call_id: None,
                },
            };
            let mut next_history = req.messages;
            next_history.push(assistant_msg);
            cache.store(
                Some(cache_model.as_str()),
                Some(cache_effort.as_str()),
                &schema_sig,
                &next_history,
                cid,
                resp.usage,
            );
        }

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
        let (resp, used_resume) =
            match complete_with_resume_fallback(&state, provider_req, &full_prompt).await {
                Ok(r) => r,
                Err(err) => return map_provider_error(err),
            };
        drop(permit);

        let turn_usage = compute_turn_usage(
            &resp.usage,
            if used_resume {
                prev_usage.as_ref()
            } else {
                None
            },
        );
        info!(
            model = %model_name,
            session_cache = if used_resume { cache_label } else { "miss" },
            input_tokens = turn_usage.input_tokens,
            cache_read_tokens = turn_usage.cache_read_tokens,
            output_tokens = turn_usage.output_tokens,
            thinking_tokens = turn_usage.thinking_tokens,
            num_turns = ?resp.num_turns,
            "completed chat turn"
        );

        if let (Some(cache), Some(cid)) = (&state.session_cache, resp.conversation_id) {
            let mut next_history = req.messages;
            next_history.push(ChatMessage {
                role: "assistant".to_string(),
                content: Some(MessageContent::Text(resp.text.clone())),
                name: None,
                tool_calls: None,
                tool_call_id: None,
            });
            cache.store(
                Some(cache_model.as_str()),
                Some(cache_effort.as_str()),
                &schema_sig,
                &next_history,
                cid,
                resp.usage,
            );
        }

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
            usage: to_usage(turn_usage),
        })
        .into_response();
    }

    let resumed_cid_for_stream = provider_req.resume_conversation_id.clone();
    let (mut provider_stream, buffered_events, used_resume) =
        match open_stream_with_resume_fallback(&state, provider_req, &full_prompt).await {
            Ok(res) => res,
            Err(err) => return map_provider_error(err),
        };

    let session_cache = state.session_cache.clone();
    let provider_for_stream = state.provider.clone();
    let req_messages = req.messages;
    let stream_cache_model = cache_model;
    let stream_cache_effort = cache_effort;

    let s = async_stream::stream! {
        // Hold concurrency permit until stream completes or client disconnects.
        let _permit = permit;
        let mut last_raw_usage: Option<ProviderUsage> = None;
        let mut captured_cid: Option<String> = None;
        let mut accumulated_text = String::new();
        let mut completed_cleanly = false;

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

        for ev in buffered_events {
            match ev {
                StreamEvent::ConversationId(cid) => {
                    captured_cid = Some(cid);
                }
                StreamEvent::TextDelta(text) => {
                    accumulated_text.push_str(&text);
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
                StreamEvent::Usage(u) => {
                    last_raw_usage = Some(u);
                }
                StreamEvent::Done => {
                    completed_cleanly = true;
                    break;
                }
            }
        }

        while !completed_cleanly {
            let Some(item) = provider_stream.next().await else {
                break;
            };
            match item {
                Ok(StreamEvent::ConversationId(cid)) => {
                    captured_cid = Some(cid);
                }
                Ok(StreamEvent::TextDelta(text)) => {
                    accumulated_text.push_str(&text);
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
                    last_raw_usage = Some(u);
                }
                Ok(StreamEvent::Done) => {
                    completed_cleanly = true;
                    break;
                }
                Err(err) => {
                    if let Some(cid) = captured_cid
                        .as_deref()
                        .or(resumed_cid_for_stream.as_deref())
                    {
                        if let Some(cache) = &session_cache {
                            cache.invalidate_conversation(cid);
                        }
                        provider_for_stream.evict_session(cid).await;
                    }
                    let err_payload = OpenAiErrorResponse::new(err.to_string(), "server_error", None);
                    yield Ok(sse_json(&err_payload));
                    yield Ok(Event::default().data("[DONE]"));
                    return;
                }
            }
        }

        if completed_cleanly {
            if let (Some(cache), Some(cid)) = (&session_cache, captured_cid) {
                let mut next_history = req_messages;
                next_history.push(ChatMessage {
                    role: "assistant".to_string(),
                    content: Some(MessageContent::Text(accumulated_text)),
                    name: None,
                    tool_calls: None,
                    tool_call_id: None,
                });
                cache.store(
                    Some(stream_cache_model.as_str()),
                    Some(stream_cache_effort.as_str()),
                    &schema_sig,
                    &next_history,
                    cid,
                    last_raw_usage.clone().unwrap_or_default(),
                );
            }
        }

        if let Some(ref raw_u) = last_raw_usage {
            let turn_u = compute_turn_usage(
                raw_u,
                if used_resume {
                    prev_usage.as_ref()
                } else {
                    None
                },
            );
            info!(
                model = %model_name,
                session_cache = if used_resume { cache_label } else { "miss" },
                input_tokens = turn_u.input_tokens,
                cache_read_tokens = turn_u.cache_read_tokens,
                output_tokens = turn_u.output_tokens,
                thinking_tokens = turn_u.thinking_tokens,
                "completed streaming turn"
            );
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
            if let Some(raw_u) = last_raw_usage {
                let turn_u = compute_turn_usage(
                    &raw_u,
                    if used_resume {
                        prev_usage.as_ref()
                    } else {
                        None
                    },
                );
                yield Ok(sse_json(&ChatCompletionChunk {
                    id: completion_id,
                    object: "chat.completion.chunk",
                    created,
                    model: model_name,
                    choices: vec![],
                    usage: Some(to_usage(turn_u)),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_turn_usage_for_first_cumulative_equal_and_reset() {
        let first = ProviderUsage {
            input_tokens: 100,
            output_tokens: 25,
            total_tokens: 125,
            cache_read_tokens: 40,
            thinking_tokens: 10,
        };
        assert_eq!(compute_turn_usage(&first, None).total_tokens, 125);
        assert_eq!(compute_turn_usage(&first, None).cache_read_tokens, 40);

        let increased = ProviderUsage {
            input_tokens: 140,
            output_tokens: 55,
            total_tokens: 195,
            cache_read_tokens: 110,
            thinking_tokens: 22,
        };
        let delta = compute_turn_usage(&increased, Some(&first));
        assert_eq!(delta.input_tokens, 40);
        assert_eq!(delta.output_tokens, 30);
        assert_eq!(delta.total_tokens, 70);
        assert_eq!(delta.cache_read_tokens, 70);
        assert_eq!(delta.thinking_tokens, 12);

        let openai_usage = to_usage(delta);
        assert_eq!(openai_usage.prompt_tokens, 110);
        assert_eq!(openai_usage.completion_tokens, 30);
        assert_eq!(openai_usage.total_tokens, 140);
        assert_eq!(
            openai_usage.prompt_tokens_details.unwrap().cached_tokens,
            70
        );
        assert_eq!(
            openai_usage
                .completion_tokens_details
                .unwrap()
                .reasoning_tokens,
            12
        );

        let equal = compute_turn_usage(&first, Some(&first));
        assert_eq!(equal.input_tokens, 0);
        assert_eq!(equal.output_tokens, 0);
        assert_eq!(equal.total_tokens, 0);
        assert_eq!(equal.cache_read_tokens, 0);
        assert_eq!(equal.thinking_tokens, 0);

        let reset = ProviderUsage {
            input_tokens: 30,
            output_tokens: 10,
            total_tokens: 40,
            cache_read_tokens: 0,
            thinking_tokens: 0,
        };
        let non_mono = compute_turn_usage(&reset, Some(&first));
        assert_eq!(non_mono.input_tokens, 30);
        assert_eq!(non_mono.output_tokens, 10);
        assert_eq!(non_mono.total_tokens, 40);
    }
}
