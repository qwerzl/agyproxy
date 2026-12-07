use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_core::Stream;
use serde_json::json;
use tokio::sync::mpsc;

use crate::accounts::{AccountPool, UsageSnapshot};
use crate::acp::{AcpStreamEvent, AcpUsage, TurnUsage};
use crate::config::ServeArgs;
use crate::diagnostics::ConversationSummary;
use crate::error::ApiError;
use crate::keys::KeyStore;
use crate::openai::{
    AssistantResponseMessage, ChatChoice, ChatChunkChoice, ChatCompletionChunk,
    ChatCompletionRequest, ChatCompletionResponse, ChatDelta, ModelListResponse, ModelObject,
};
use crate::telemetry::TelemetryStore;
use crate::translate::{
    StreamParsedItem, ToolStreamParser, apply_stop_sequences, convert_usage, generate_id,
    map_stop_reason, parse_tool_calls_batch, prepare_chat_prompt, resolve_model,
    strip_json_markdown_fences, unix_timestamp,
};
use crate::ui;

const SYSTEM_FINGERPRINT: &str = "fp_agyproxy_acp_v1";
pub const SESSION_COOKIE_NAME: &str = "agyproxy_key";

#[derive(Clone)]
pub struct AppState {
    pub native: Arc<crate::native::NativeStore>,
    pub accounts: Arc<AccountPool>,
    pub telemetry: Arc<TelemetryStore>,
    pub api_keys: Arc<Vec<String>>,
    pub managed_keys: Arc<KeyStore>,
    pub default_model: Option<String>,
    pub strict_models: bool,
    pub include_reasoning: bool,
    pub ui_enabled: bool,
}

impl AppState {
    pub fn auth_required(&self) -> bool {
        !self.api_keys.is_empty() || self.managed_keys.enabled()
    }

    pub fn is_admin_key(&self, provided: &str) -> bool {
        self.api_keys
            .iter()
            .any(|expected| constant_time_eq(expected.as_bytes(), provided.as_bytes()))
    }
}

pub fn build_router(state: AppState, args: &ServeArgs) -> Router {
    let max_bytes = args
        .max_body_mib
        .saturating_mul(1024 * 1024)
        .max(1024 * 1024);

    let api_routes = Router::new()
        .route("/v1/usage", get(get_usage))
        .route("/usage", get(get_usage))
        .route("/v1/models", get(list_models))
        .route("/models", get(list_models))
        .route("/v1/models/{model}", get(get_model))
        .route("/models/{model}", get(get_model))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/chat/completions", post(chat_completions))
        .route("/v1/responses", post(crate::responses::endpoint))
        .route("/responses", post(crate::responses::endpoint))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    let mut router = Router::new()
        .route("/", get(root_handler))
        .route("/health", get(health))
        .route("/v1/health", get(health))
        .merge(api_routes);

    if !args.disable_ui {
        let ui_routes = Router::new()
            .route("/ui", get(ui::ui_overview))
            .route("/ui/", get(ui::ui_overview))
            .route("/ui/partials/dashboard", get(ui::ui_dashboard_partial))
            .route("/ui/logs/clear", post(ui::ui_clear_logs))
            .route("/ui/models", get(ui::ui_models))
            .route("/ui/keys", get(ui::ui_keys).post(ui::ui_create_key))
            .route("/ui/keys/{id}/revoke", post(ui::ui_revoke_key))
            .route("/ui/login", get(ui::ui_login_get).post(ui::ui_login_post))
            .route("/ui/logout", post(ui::ui_logout_post))
            .layer(middleware::from_fn(portal_cache_middleware));
        router = router.merge(ui_routes);
    }

    router
        .layer(DefaultBodyLimit::max(max_bytes))
        .layer(middleware::from_fn(cors_middleware))
        .with_state(state)
}

// ============================================================================
// Middleware: CORS & Constant-Time API Key / Cookie Auth
// ============================================================================

async fn cors_middleware(req: Request, next: Next) -> Response {
    if req.method() == Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        attach_cors_headers(res.headers_mut());
        return res;
    }
    let mut res = next.run(req).await;
    attach_cors_headers(res.headers_mut());
    res
}

fn attach_cors_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "Authorization, Content-Type, X-API-Key, OpenAI-Organization, OpenAI-Project, OpenAI-Beta",
        ),
    );
}

pub fn is_portal_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    if !state.auth_required() {
        return true;
    }

    if let Some(provided) = extract_bearer_or_header_key(headers)
        && state.is_admin_key(provided)
    {
        return true;
    }

    let cookies = ui::parse_cookies(headers);
    if let Some(cookie_key) = cookies.get(SESSION_COOKIE_NAME) {
        return state.is_admin_key(cookie_key);
    }

    false
}

async fn portal_cache_middleware(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

fn is_api_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    !state.auth_required()
        || extract_bearer_or_header_key(headers)
            .is_some_and(|token| state.is_admin_key(token) || state.managed_keys.accepts(token))
}

async fn auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if is_api_authorized(&state, req.headers()) {
        return Ok(next.run(req).await);
    }

    let has_any_creds = extract_bearer_or_header_key(req.headers()).is_some()
        || ui::parse_cookies(req.headers()).contains_key(SESSION_COOKIE_NAME);

    if has_any_creds {
        Err(ApiError::unauthorized("Invalid API key provided."))
    } else {
        Err(ApiError::unauthorized(
            "Missing API key. Pass `Authorization: Bearer <AGYPROXY_API_KEY>` or `x-api-key`.",
        ))
    }
}

pub(crate) fn extract_bearer_or_header_key(headers: &HeaderMap) -> Option<&str> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let token = rest.trim();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// Root, Health & Models Endpoints
// ============================================================================

async fn root_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let accepts_html = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));

    if state.ui_enabled && accepts_html {
        return Redirect::to("/ui").into_response();
    }

    health(State(state)).await.into_response()
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let snap = state.telemetry.snapshot();
    match state.accounts.catalog_snapshot().await {
        Ok(cat) => (
            StatusCode::OK,
            Json(json!({
                "status": "ok",
                "service": "agyproxy",
                "version": env!("CARGO_PKG_VERSION"),
                "agy_version": cat.agy_version,
                "subscription_tier": cat.subscription_tier,
                "default_model": state.default_model.as_deref().unwrap_or(&cat.default_model_id),
                "available_models": cat.available_models.len(),
                "active_requests": state.accounts.active_requests(),
                "total_requests": snap.total_requests,
                "uptime_secs": snap.uptime_secs,
                "auth_protected": state.auth_required(),
                "web_ui": if state.ui_enabled { Some("/ui") } else { None::<&str> },
            })),
        ),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "degraded",
                "service": "agyproxy",
                "version": env!("CARGO_PKG_VERSION"),
                "error": err.message,
            })),
        ),
    }
}

fn build_model_object(id: &str, name: Option<&str>) -> ModelObject {
    let owned_by = if id.starts_with("claude-") {
        "anthropic-via-antigravity"
    } else {
        "google-antigravity"
    };
    ModelObject {
        id: id.to_string(),
        object: "model",
        created: 1_735_689_600,
        owned_by: owned_by.to_string(),
        name: name.map(ToString::to_string),
    }
}

async fn get_usage(
    State(state): State<AppState>,
    Query(q): Query<ui::OverviewQuery>,
) -> Result<Json<UsageSnapshot>, ApiError> {
    let force = q
        .refresh
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let snap = state.accounts.usage(force).await?;
    Ok(Json(snap))
}

async fn list_models(State(state): State<AppState>) -> Result<Json<ModelListResponse>, ApiError> {
    let cat = state.accounts.catalog_snapshot().await?;
    let mut data = Vec::with_capacity(cat.available_models.len() + cat.base_families.len());

    for m in &cat.available_models {
        data.push(build_model_object(&m.model_id, Some(&m.name)));
    }
    for fam in &cat.base_families {
        data.push(build_model_object(&fam.model_id, Some(&fam.name)));
    }

    Ok(Json(ModelListResponse {
        object: "list",
        data,
    }))
}

async fn get_model(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
) -> Result<Json<ModelObject>, ApiError> {
    let cat = state.accounts.catalog_snapshot().await?;
    if let Some(m) = cat
        .available_models
        .iter()
        .chain(cat.base_families.iter())
        .find(|m| m.model_id.eq_ignore_ascii_case(&model_id))
    {
        return Ok(Json(build_model_object(&m.model_id, Some(&m.name))));
    }

    let resolved = resolve_model(
        &model_id,
        None,
        &cat,
        state.default_model.as_deref(),
        state.strict_models,
    )?;
    Ok(Json(build_model_object(&resolved, None)))
}

// ============================================================================
// Chat Completions Endpoint (`/v1/chat/completions`)
// ============================================================================

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ChatCompletionRequest>,
) -> Result<Response, ApiError> {
    chat_completion(state, req, "/v1/chat/completions", headers).await
}

pub(crate) async fn chat_completion(
    state: AppState,
    req: ChatCompletionRequest,
    endpoint: &'static str,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let started_at = Instant::now();
    let requested_model = req.model.clone();

    let catalog = state.accounts.catalog_snapshot().await?;
    let resolved_model = resolve_model(
        &req.model,
        req.reasoning_effort.as_deref(),
        &catalog,
        state.default_model.as_deref(),
        state.strict_models,
    )?;

    let max_toks = req.max_completion_tokens.or(req.max_tokens);
    let native = req.tools.as_ref().is_some_and(|tools| !tools.is_empty())
        || req
            .messages
            .iter()
            .any(|m| m.role == "tool" || m.tool_calls.as_ref().is_some_and(|c| !c.is_empty()));
    let mut native_messages: Vec<_> = req
        .messages
        .iter()
        .filter(|m| matches!(m.role.as_str(), "system" | "developer"))
        .cloned()
        .collect();
    native_messages.push(crate::openai::ChatMessage {
        role: "user".into(),
        content: None,
        name: None,
        tool_calls: None,
        tool_call_id: None,
    });
    let prepared = prepare_chat_prompt(
        if native {
            &native_messages
        } else {
            &req.messages
        },
        req.response_format.as_ref(),
        if native { None } else { req.tools.as_deref() },
        req.tool_choice.as_ref(),
        max_toks,
    )?;

    let stops = req.stop.clone().map(|s| s.into_vec()).unwrap_or_default();
    let include_usage = req.stream_options.as_ref().is_some_and(|o| o.include_usage);
    let completion_id = generate_id(if endpoint == "/v1/responses" {
        "resp"
    } else {
        "chatcmpl"
    });
    tracing::info!(
        request_id = %completion_id,
        endpoint,
        native_tools = native,
        requested_model = %req.model,
        resolved_model = %resolved_model,
        has_reasoning_effort = req.reasoning_effort.is_some(),
        tool_definitions = req.tools.as_ref().map_or(0, Vec::len),
        tools_enabled = prepared.tools_enabled,
        history = %serde_json::to_string(&ConversationSummary::new(&req.messages, &prepared)).unwrap_or_default(),
        "Prepared conversation for ACP"
    );
    let created = unix_timestamp();

    state.telemetry.record_start(req.stream);

    let start = if native {
        state
            .native
            .start(
                &state.accounts,
                extract_bearer_or_header_key(&headers).unwrap_or("anonymous"),
                &resolved_model,
                &req,
                prepared.system_prompt.clone(),
                &completion_id,
            )
            .await
    } else {
        state
            .accounts
            .start_prompt_stream(
                resolved_model.clone(),
                prepared.system_prompt,
                prepared.blocks,
            )
            .await
    };
    let mut acp_rx = match start {
        Ok(rx) => rx,
        Err(err) => {
            state.telemetry.record_finish(
                completion_id,
                endpoint,
                requested_model,
                resolved_model,
                req.stream,
                "error",
                started_at,
                &AcpUsage::default(),
                Some(err.message.clone()),
            );
            return Err(err);
        }
    };

    if !req.stream {
        let mut full_text = String::new();
        let mut full_reasoning = String::new();
        let mut final_stop_reason = "end_turn".to_string();
        let mut final_usage = TurnUsage::default();
        let mut native_calls = Vec::new();

        while let Some(ev) = acp_rx.recv().await {
            match ev {
                AcpStreamEvent::TextDelta(t) => full_text.push_str(&t),
                AcpStreamEvent::ThoughtDelta(t) => full_reasoning.push_str(&t),
                AcpStreamEvent::ToolCalls(calls) => native_calls.extend(calls),
                AcpStreamEvent::Completed { stop_reason, usage } => {
                    final_stop_reason = stop_reason;
                    final_usage = usage;
                    break;
                }
                AcpStreamEvent::Error(err) => {
                    state.telemetry.record_finish(
                        completion_id,
                        endpoint,
                        requested_model,
                        resolved_model,
                        false,
                        "error",
                        started_at,
                        &final_usage.aggregate,
                        Some(err.message.clone()),
                    );
                    return Err(err);
                }
            }
        }

        state.telemetry.record_finish(
            completion_id.clone(),
            endpoint,
            requested_model,
            resolved_model.clone(),
            false,
            "ok",
            started_at,
            &final_usage.aggregate,
            None,
        );

        let (truncated_text, hit_stop_seq) = if stops.is_empty() {
            (full_text, false)
        } else {
            apply_stop_sequences(&full_text, &stops)
        };

        let normalized_text = if prepared.json_mode && !prepared.tools_enabled {
            strip_json_markdown_fences(&truncated_text)
        } else {
            truncated_text
        };

        let (content, tool_calls) = if native {
            (
                if normalized_text.is_empty() {
                    None
                } else {
                    Some(normalized_text)
                },
                if native_calls.is_empty() {
                    None
                } else {
                    Some(native_calls)
                },
            )
        } else if prepared.tools_enabled {
            let (c, calls) = parse_tool_calls_batch(&normalized_text);
            (c, if calls.is_empty() { None } else { Some(calls) })
        } else {
            (Some(normalized_text), None)
        };

        let finish_reason = map_stop_reason(&final_stop_reason, tool_calls.is_some(), hit_stop_seq);
        let reasoning_content = if state.include_reasoning && !full_reasoning.is_empty() {
            Some(full_reasoning)
        } else {
            None
        };

        let resp = ChatCompletionResponse {
            id: completion_id,
            object: "chat.completion",
            created,
            model: resolved_model,
            choices: vec![ChatChoice {
                index: 0,
                message: AssistantResponseMessage {
                    role: "assistant",
                    content,
                    reasoning_content,
                    tool_calls,
                },
                finish_reason,
            }],
            usage: convert_usage(final_usage.response_usage()),
            system_fingerprint: SYSTEM_FINGERPRINT,
        };

        return Ok(Json(resp).into_response());
    }

    // Streaming SSE mode (`stream: true`)
    let include_reasoning = state.include_reasoning;
    let tools_enabled = prepared.tools_enabled;
    let telemetry = Arc::clone(&state.telemetry);
    let (sse_tx, sse_rx) = mpsc::channel::<Event>(64);

    tokio::spawn(async move {
        let mut final_stop_reason = "end_turn".to_string();
        let mut final_usage = TurnUsage::default();

        // 1. Emit initial assistant role delta
        let role_chunk = ChatCompletionChunk {
            id: completion_id.clone(),
            object: "chat.completion.chunk",
            created,
            model: resolved_model.clone(),
            choices: vec![ChatChunkChoice {
                index: 0,
                delta: ChatDelta {
                    role: Some("assistant"),
                    content: Some(String::new()),
                    ..Default::default()
                },
                finish_reason: None,
            }],
            usage: None,
            system_fingerprint: SYSTEM_FINGERPRINT,
        };
        if send_sse_json(&sse_tx, &role_chunk).await.is_err() {
            telemetry.record_finish(
                completion_id,
                endpoint,
                requested_model,
                resolved_model,
                true,
                "cancelled",
                started_at,
                &final_usage.aggregate,
                None,
            );
            return;
        }

        let mut tool_parser = ToolStreamParser::default();
        let mut native_call_count = 0;
        let mut stop_buffer = String::new();
        let mut hit_stop_seq = false;

        loop {
            tokio::select! {
                biased;

                _ = sse_tx.closed() => {
                    telemetry.record_finish(
                        completion_id,
                        endpoint,
                        requested_model,
                        resolved_model,
                        true,
                        "cancelled",
                        started_at,
                        &final_usage.aggregate,
                        None,
                    );
                    return;
                }

                maybe_ev = acp_rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        break;
                    };
                    match ev {
                        AcpStreamEvent::ToolCalls(calls) => {
                            for call in calls {
                                let delta = crate::openai::ToolCallDelta {
                                    index:native_call_count, id:Some(call.id), call_type:Some("function"),
                                    function:Some(crate::openai::FunctionCallDelta {name:Some(call.function.name),arguments:Some(call.function.arguments)}),
                                };
                                native_call_count += 1;
                                if emit_parsed_stream_item(&sse_tx,&completion_id,created,&resolved_model,StreamParsedItem::ToolCall(delta)).await.is_err() { return; }
                            }
                        }
                        AcpStreamEvent::ThoughtDelta(thought) => {
                            if include_reasoning && !thought.is_empty() {
                                let chunk = ChatCompletionChunk {
                                    id: completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: resolved_model.clone(),
                                    choices: vec![ChatChunkChoice {
                                        index: 0,
                                        delta: ChatDelta {
                                            reasoning_content: Some(thought),
                                            ..Default::default()
                                        },
                                        finish_reason: None,
                                    }],
                                    usage: None,
                                    system_fingerprint: SYSTEM_FINGERPRINT,
                                };
                                if send_sse_json(&sse_tx, &chunk).await.is_err() {
                                    telemetry.record_finish(
                                        completion_id,
                                        endpoint,
                                        requested_model,
                                        resolved_model,
                                        true,
                                        "cancelled",
                                        started_at,
                                        &final_usage.aggregate,
                                        None,
                                    );
                                    return;
                                }
                            }
                        }
                        AcpStreamEvent::TextDelta(delta_text) => {
                            if hit_stop_seq {
                                continue;
                            }

                            let text_to_emit = if stops.is_empty() {
                                delta_text
                            } else {
                                stop_buffer.push_str(&delta_text);
                                let (trunc, hit) = apply_stop_sequences(&stop_buffer, &stops);
                                if hit {
                                    hit_stop_seq = true;
                                    stop_buffer.clear();
                                    trunc
                                } else {
                                    let max_stop_len = stops.iter().map(String::len).max().unwrap_or(0);
                                    let keep = max_stop_len.saturating_sub(1);
                                    if stop_buffer.len() > keep {
                                        let mut split = stop_buffer.len() - keep;
                                        while split > 0 && !stop_buffer.is_char_boundary(split) {
                                            split -= 1;
                                        }
                                        let out = stop_buffer[..split].to_string();
                                        stop_buffer.drain(..split);
                                        out
                                    } else {
                                        String::new()
                                    }
                                }
                            };

                            if text_to_emit.is_empty() {
                                continue;
                            }

                            if tools_enabled {
                                for item in tool_parser.push(&text_to_emit) {
                                    if emit_parsed_stream_item(
                                        &sse_tx,
                                        &completion_id,
                                        created,
                                        &resolved_model,
                                        item,
                                    )
                                    .await
                                    .is_err()
                                    {
                                        telemetry.record_finish(
                                            completion_id,
                                            endpoint,
                                            requested_model,
                                            resolved_model,
                                            true,
                                            "cancelled",
                                            started_at,
                                            &final_usage.aggregate,
                                            None,
                                        );
                                        return;
                                    }
                                }
                            } else {
                                let chunk = ChatCompletionChunk {
                                    id: completion_id.clone(),
                                    object: "chat.completion.chunk",
                                    created,
                                    model: resolved_model.clone(),
                                    choices: vec![ChatChunkChoice {
                                        index: 0,
                                        delta: ChatDelta {
                                            content: Some(text_to_emit),
                                            ..Default::default()
                                        },
                                        finish_reason: None,
                                    }],
                                    usage: None,
                                    system_fingerprint: SYSTEM_FINGERPRINT,
                                };
                                if send_sse_json(&sse_tx, &chunk).await.is_err() {
                                    telemetry.record_finish(
                                        completion_id,
                                        endpoint,
                                        requested_model,
                                        resolved_model,
                                        true,
                                        "cancelled",
                                        started_at,
                                        &final_usage.aggregate,
                                        None,
                                    );
                                    return;
                                }
                            }
                        }
                        AcpStreamEvent::Completed { stop_reason, usage } => {
                            final_stop_reason = stop_reason;
                            final_usage = usage;
                            break;
                        }
                        AcpStreamEvent::Error(err) => {
                            telemetry.record_finish(
                                completion_id,
                                endpoint,
                                requested_model,
                                resolved_model,
                                true,
                                "error",
                                started_at,
                                &final_usage.aggregate,
                                Some(err.message.clone()),
                            );
                            let err_payload = json!({
                                "error": {
                                    "message": err.message,
                                    "type": err.error_type,
                                    "code": err.code,
                                }
                            });
                            let _ = sse_tx.send(Event::default().data(err_payload.to_string())).await;
                            let _ = sse_tx.send(Event::default().data("[DONE]")).await;
                            return;
                        }
                    }
                }
            }
        }

        // Flush any held stop-sequence tail
        if !hit_stop_seq && !stop_buffer.is_empty() {
            let tail = std::mem::take(&mut stop_buffer);
            if tools_enabled {
                for item in tool_parser.push(&tail) {
                    if emit_parsed_stream_item(
                        &sse_tx,
                        &completion_id,
                        created,
                        &resolved_model,
                        item,
                    )
                    .await
                    .is_err()
                    {
                        return;
                    }
                }
            } else {
                let chunk = ChatCompletionChunk {
                    id: completion_id.clone(),
                    object: "chat.completion.chunk",
                    created,
                    model: resolved_model.clone(),
                    choices: vec![ChatChunkChoice {
                        index: 0,
                        delta: ChatDelta {
                            content: Some(tail),
                            ..Default::default()
                        },
                        finish_reason: None,
                    }],
                    usage: None,
                    system_fingerprint: SYSTEM_FINGERPRINT,
                };
                if send_sse_json(&sse_tx, &chunk).await.is_err() {
                    return;
                }
            }
        }

        if tools_enabled {
            for item in tool_parser.finish() {
                if emit_parsed_stream_item(&sse_tx, &completion_id, created, &resolved_model, item)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }

        telemetry.record_finish(
            completion_id.clone(),
            endpoint,
            requested_model,
            resolved_model.clone(),
            true,
            "ok",
            started_at,
            &final_usage.aggregate,
            None,
        );

        let finish_reason = map_stop_reason(
            &final_stop_reason,
            tool_parser.has_tool_calls() || native_call_count > 0,
            hit_stop_seq,
        );

        let finish_chunk = ChatCompletionChunk {
            id: completion_id.clone(),
            object: "chat.completion.chunk",
            created,
            model: resolved_model.clone(),
            choices: vec![ChatChunkChoice {
                index: 0,
                delta: ChatDelta::default(),
                finish_reason: Some(finish_reason),
            }],
            usage: None,
            system_fingerprint: SYSTEM_FINGERPRINT,
        };
        if send_sse_json(&sse_tx, &finish_chunk).await.is_err() {
            return;
        }

        if include_usage {
            let usage_chunk = ChatCompletionChunk {
                id: completion_id,
                object: "chat.completion.chunk",
                created,
                model: resolved_model,
                choices: vec![],
                usage: convert_usage(final_usage.response_usage()),
                system_fingerprint: SYSTEM_FINGERPRINT,
            };
            if send_sse_json(&sse_tx, &usage_chunk).await.is_err() {
                return;
            }
        }

        let _ = sse_tx.send(Event::default().data("[DONE]")).await;
    });

    Ok(Sse::new(MpscEventStream(sse_rx))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response())
}

async fn emit_parsed_stream_item(
    sse_tx: &mpsc::Sender<Event>,
    completion_id: &str,
    created: u64,
    model: &str,
    item: StreamParsedItem,
) -> Result<(), ()> {
    let delta = match item {
        StreamParsedItem::Text(text) => {
            if text.is_empty() {
                return Ok(());
            }
            ChatDelta {
                content: Some(text),
                ..Default::default()
            }
        }
        StreamParsedItem::ToolCall(tc) => ChatDelta {
            tool_calls: Some(vec![tc]),
            ..Default::default()
        },
    };
    let chunk = ChatCompletionChunk {
        id: completion_id.to_string(),
        object: "chat.completion.chunk",
        created,
        model: model.to_string(),
        choices: vec![ChatChunkChoice {
            index: 0,
            delta,
            finish_reason: None,
        }],
        usage: None,
        system_fingerprint: SYSTEM_FINGERPRINT,
    };
    send_sse_json(sse_tx, &chunk).await
}

async fn send_sse_json<T: serde::Serialize>(
    tx: &mpsc::Sender<Event>,
    payload: &T,
) -> Result<(), ()> {
    let serialized = serde_json::to_string(payload).map_err(|_| ())?;
    tx.send(Event::default().data(serialized))
        .await
        .map_err(|_| ())
}

pub(crate) struct MpscEventStream(pub(crate) mpsc::Receiver<Event>);

impl Stream for MpscEventStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|opt| opt.map(Ok))
    }
}
