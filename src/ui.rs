use std::collections::HashMap;

use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use dioxus::prelude::*;

use crate::accounts::UsageSnapshot;
use crate::acp::CatalogSnapshot;
use crate::error::ApiError;
use crate::keys::KeyInfo;
use crate::quota::{QuotaBucket, QuotaGroup};
use crate::server::{AppState, SESSION_COOKIE_NAME, is_portal_authorized};
use crate::telemetry::{
    RequestLogEntry, TelemetrySnapshot, format_compact_int, format_uptime, format_utc_hms,
};
use crate::translate::resolve_model;

// ============================================================================
// Dioxus SSR Render Helpers
// ============================================================================

fn render_page<P: Clone + PartialEq + 'static>(comp: fn(P) -> Element, props: P) -> Html<String> {
    let mut vdom = VirtualDom::new_with_props(comp, props);
    vdom.rebuild_in_place();
    Html(format!(
        "<!DOCTYPE html>\n<html lang=\"en\">{}</html>",
        dioxus_ssr::render(&vdom)
    ))
}

pub fn render_fragment_str<P: Clone + PartialEq + 'static>(
    comp: fn(P) -> Element,
    props: P,
) -> String {
    let mut vdom = VirtualDom::new_with_props(comp, props);
    vdom.rebuild_in_place();
    dioxus_ssr::render(&vdom)
}

fn detect_base_origin(headers: &HeaderMap) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or("http");
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1:8080");
    format!("{proto}://{host}")
}

// ============================================================================
// Axum Route Handlers for `/ui/*`
// ============================================================================

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct LoginQuery {
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct LoginForm {
    pub api_key: String,
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct OverviewQuery {
    #[serde(default)]
    pub refresh: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct ModelsQuery {
    #[serde(default)]
    pub probe: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

pub async fn ui_login_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LoginQuery>,
) -> Response {
    if is_portal_authorized(&state, &headers) {
        return Redirect::to("/ui").into_response();
    }
    render_page(LoginPage, LoginPageProps { error_msg: q.error }).into_response()
}

pub async fn ui_login_post(State(state): State<AppState>, Form(form): Form<LoginForm>) -> Response {
    let trimmed = form.api_key.trim();
    let valid = state.is_admin_key(trimmed);

    if !valid {
        return Redirect::to("/ui/login?error=Invalid+API+key").into_response();
    }

    let cookie =
        format!("{SESSION_COOKIE_NAME}={trimmed}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000");
    let mut resp = Redirect::to("/ui").into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

pub async fn ui_logout_post() -> Response {
    let clear_cookie = format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    let mut resp = Redirect::to("/ui/login").into_response();
    if let Ok(val) = HeaderValue::from_str(&clear_cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

pub async fn ui_overview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<OverviewQuery>,
) -> Response {
    if !is_portal_authorized(&state, &headers) {
        return Redirect::to("/ui/login").into_response();
    }
    let force_refresh = q
        .refresh
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let (catalog_res, quota_res) = tokio::join!(
        state.accounts.catalog_snapshot(),
        state.accounts.usage(force_refresh)
    );

    let (catalog, catalog_err) = match catalog_res {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(e.message)),
    };
    let (quota, quota_err) = match quota_res {
        Ok(qs) => (Some(qs), None),
        Err(e) => (None, Some(e.message)),
    };

    let telemetry = state.telemetry.snapshot();

    render_page(
        UsageDashboardPage,
        UsageDashboardPageProps {
            catalog,
            catalog_err,
            quota,
            quota_err,
            telemetry,
            active_requests: state.accounts.active_requests(),
            auth_protected: state.auth_required(),
        },
    )
    .into_response()
}

pub async fn ui_dashboard_partial(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<OverviewQuery>,
) -> Response {
    if !is_portal_authorized(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let force_refresh = q
        .refresh
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let (quota, quota_err) = match state.accounts.usage(force_refresh).await {
        Ok(qs) => (Some(qs), None),
        Err(e) => (None, Some(e.message)),
    };

    Html(render_fragment_str(
        UsageContentFragment,
        UsageContentFragmentProps {
            quota,
            quota_err,
            telemetry: state.telemetry.snapshot(),
            active_requests: state.accounts.active_requests(),
        },
    ))
    .into_response()
}

pub async fn ui_clear_logs(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !is_portal_authorized(&state, &headers) {
        return Redirect::to("/ui/login").into_response();
    }
    state.telemetry.clear_logs();
    Redirect::to("/ui").into_response()
}

pub async fn ui_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ModelsQuery>,
) -> Response {
    if !is_portal_authorized(&state, &headers) {
        return Redirect::to("/ui/login").into_response();
    }
    let (catalog, catalog_err) = match state.accounts.catalog_snapshot().await {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(e.message)),
    };

    let probe_input = q.probe.unwrap_or_default();
    let effort_input = q.effort.unwrap_or_default();
    let probe_result = if !probe_input.trim().is_empty() {
        if let Some(cat) = catalog.as_ref() {
            let eff = if effort_input.trim().is_empty() {
                None
            } else {
                Some(effort_input.trim())
            };
            match resolve_model(
                probe_input.trim(),
                eff,
                cat,
                state.default_model.as_deref(),
                state.strict_models,
            ) {
                Ok(resolved) => Some(Ok(resolved)),
                Err(err) => Some(Err(err.message)),
            }
        } else {
            Some(Err("Catalog unavailable".to_string()))
        }
    } else {
        None
    };

    let origin = detect_base_origin(&headers);

    render_page(
        ModelsAndSetupPage,
        ModelsAndSetupPageProps {
            origin,
            catalog,
            catalog_err,
            configured_default: state.default_model.clone(),
            auth_protected: state.auth_required(),
            strict_models: state.strict_models,
            probe_input,
            effort_input,
            probe_result,
        },
    )
    .into_response()
}

#[derive(serde::Deserialize)]
pub struct CreateKeyForm {
    name: String,
    csrf_token: String,
}

#[derive(serde::Deserialize)]
pub struct RevokeKeyForm {
    csrf_token: String,
}

fn authorize_key_change(
    state: &AppState,
    headers: &HeaderMap,
    token: &str,
) -> Result<(), ApiError> {
    if state.api_keys.is_empty() || !is_portal_authorized(state, headers) {
        return Err(ApiError::unauthorized(
            "Sign in to the portal to manage API keys.",
        ));
    }
    if !crate::server::constant_time_eq(state.managed_keys.csrf_token.as_bytes(), token.as_bytes())
    {
        let mut error = ApiError::bad_request(
            "This form has expired. Refresh the API Keys page and try again.",
        );
        error.status = StatusCode::FORBIDDEN;
        return Err(error);
    }
    Ok(())
}

pub async fn ui_keys(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !is_portal_authorized(&state, &headers) {
        return Redirect::to("/ui/login").into_response();
    }
    render_keys(&state, None, None).await
}

pub async fn ui_create_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<CreateKeyForm>,
) -> Response {
    if let Err(error) = authorize_key_change(&state, &headers, &form.csrf_token) {
        return error.into_response();
    }
    match state.managed_keys.create(&form.name).await {
        Ok(secret) => render_keys(&state, Some(secret), None).await,
        Err(error) => {
            let status = error.status;
            (status, render_keys(&state, None, Some(error.message)).await).into_response()
        }
    }
}

pub async fn ui_revoke_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<RevokeKeyForm>,
) -> Result<Redirect, ApiError> {
    authorize_key_change(&state, &headers, &form.csrf_token)?;
    state.managed_keys.revoke(id).await?;
    Ok(Redirect::to("/ui/keys"))
}

async fn render_keys(state: &AppState, secret: Option<String>, error: Option<String>) -> Response {
    let catalog = state.accounts.catalog_snapshot().await.ok();
    render_page(
        ApiKeysPage,
        ApiKeysPageProps {
            catalog,
            keys: state.managed_keys.list(),
            enabled: state.managed_keys.enabled() && !state.api_keys.is_empty(),
            auth_protected: state.auth_required(),
            csrf_token: state.managed_keys.csrf_token.clone(),
            secret,
            error,
        },
    )
    .into_response()
}

// ============================================================================
// Shared Shell (Dioxus Component)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Usage,
    Models,
    Keys,
}

#[component]
fn Shell(
    title: String,
    active: NavTab,
    tier: Option<String>,
    agy_version: Option<String>,
    healthy: bool,
    auth_protected: bool,
    children: Element,
) -> Element {
    let status_label = if healthy {
        match tier.as_deref() {
            Some(t) => format!("Online · {t}"),
            None => "Online".to_string(),
        }
    } else {
        "ACP Auth Needed".to_string()
    };

    rsx! {
        head {
            meta { charset: "utf-8" }
            meta { name: "viewport", content: "width=device-width, initial-scale=1" }
            title { "{title} — agyproxy" }
            style { dangerous_inner_html: "{GLOBAL_CSS}" }
        }
        body {
            header { class: "topbar",
                div { class: "topbar-inner",
                    div { class: "brand-group",
                        a { href: "/ui", class: "brand",
                            span { class: "brand-mark", "◆" }
                            span { class: "brand-name", "agyproxy" }
                            span { class: "version-pill", "v{env!(\"CARGO_PKG_VERSION\")}" }
                        }
                        nav { class: "nav-links",
                            a {
                                href: "/ui",
                                class: if active == NavTab::Usage { "nav-link active" } else { "nav-link" },
                                "Usage & Quota"
                            }
                            a {
                                href: "/ui/models",
                                class: if active == NavTab::Models { "nav-link active" } else { "nav-link" },
                                "Models & Setup"
                            }
                            a {
                                href: "/ui/keys",
                                class: if active == NavTab::Keys { "nav-link active" } else { "nav-link" },
                                "API Keys"
                            }
                        }
                    }
                    div { class: "topbar-right",
                        if let Some(ver) = agy_version {
                            span { class: "subtle-chip", "agy v{ver}" }
                        }
                        span {
                            class: if healthy { "status-badge ok" } else { "status-badge warn" },
                            span { class: "status-dot" }
                            "{status_label}"
                        }
                        button {
                            r#type: "button",
                            class: "btn-ghost btn-sm",
                            "data-action": "toggle-theme",
                            title: "Toggle light/dark theme",
                            "◐"
                        }
                        if auth_protected {
                            form { method: "post", action: "/ui/logout", class: "inline-form",
                                button { r#type: "submit", class: "btn-ghost btn-sm", "Sign out" }
                            }
                        }
                    }
                }
            }
            main { class: "container",
                {children}
            }
            footer { class: "footer",
                span { "agyproxy · OpenAI-compatible bridge & quota monitor" }
                div { class: "row-gap-sm",
                    a { href: "/v1/usage", target: "_blank", "JSON /v1/usage ↗" }
                    span { class: "muted", "·" }
                    a { href: "/health", target: "_blank", "JSON /health ↗" }
                }
            }
            script { dangerous_inner_html: "{COMMON_JS}" }
        }
    }
}

// ============================================================================
// Page 1: Login Page (`/ui/login`)
// ============================================================================

#[derive(Clone, PartialEq, Eq, Props)]
struct LoginPageProps {
    error_msg: Option<String>,
}

#[component]
fn LoginPage(props: LoginPageProps) -> Element {
    rsx! {
        head {
            meta { charset: "utf-8" }
            meta { name: "viewport", content: "width=device-width, initial-scale=1" }
            title { "Sign in — agyproxy" }
            style { dangerous_inner_html: "{GLOBAL_CSS}" }
        }
        body { class: "login-body",
            div { class: "login-card card",
                div { class: "login-header",
                    span { class: "brand-mark large", "◆" }
                    h1 { "agyproxy" }
                    p { class: "muted",
                        "Enter your server's configured "
                        code { "AGYPROXY_API_KEY" }
                        " to view your subscription usage and models."
                    }
                }
                if let Some(err) = props.error_msg {
                    div { class: "alert error", "{err}" }
                }
                form { method: "post", action: "/ui/login", class: "stack-md",
                    div { class: "field",
                        label { r#for: "api_key", "API Key" }
                        input {
                            id: "api_key",
                            name: "api_key",
                            r#type: "password",
                            placeholder: "sk-...",
                            required: true,
                            autofocus: true,
                        }
                    }
                    button { r#type: "submit", class: "btn-primary full-width", "Unlock Dashboard" }
                }
            }
            script { dangerous_inner_html: "{COMMON_JS}" }
        }
    }
}

// ============================================================================
// Page 2: Usage & Quota Dashboard (`/ui`)
// ============================================================================

#[derive(Clone, PartialEq, Props)]
struct UsageDashboardPageProps {
    catalog: Option<CatalogSnapshot>,
    catalog_err: Option<String>,
    quota: Option<UsageSnapshot>,
    quota_err: Option<String>,
    telemetry: TelemetrySnapshot,
    active_requests: usize,
    auth_protected: bool,
}

#[component]
fn UsageDashboardPage(props: UsageDashboardPageProps) -> Element {
    let healthy = props.catalog.is_some();
    let tier = props
        .catalog
        .as_ref()
        .and_then(|c| c.subscription_tier.clone());
    let agy_ver = props.catalog.as_ref().map(|c| c.agy_version.clone());

    rsx! {
        Shell {
            title: "Usage & Quota".to_string(),
            active: NavTab::Usage,
            tier,
            agy_version: agy_ver,
            healthy,
            auth_protected: props.auth_protected,

            if let Some(err) = props.catalog_err {
                div { class: "alert error",
                    strong { "ACP warning: " }
                    span { "{err}" }
                }
            }

            div { class: "page-header",
                div {
                    h1 { "Subscription Usage & Limits" }
                    p { class: "muted",
                        "Real-time 5-hour burst limits, weekly subscription quotas, and proxy token consumption."
                    }
                }
                div { class: "row-gap-sm",
                    label { class: "toggle-inline",
                        input { id: "auto-refresh-toggle", r#type: "checkbox" }
                        span { "Auto-refresh (30s)" }
                    }
                    a {
                        href: "/ui?refresh=1",
                        class: "btn-primary",
                        "data-action": "refresh-dashboard",
                        "↻ Refresh Limits"
                    }
                }
            }

            div { id: "dashboard-root",
                UsageContentFragment {
                    quota: props.quota,
                    quota_err: props.quota_err,
                    telemetry: props.telemetry,
                    active_requests: props.active_requests,
                }
            }
        }
    }
}

#[derive(Clone, PartialEq, Props)]
pub struct UsageContentFragmentProps {
    pub quota: Option<UsageSnapshot>,
    pub quota_err: Option<String>,
    pub telemetry: TelemetrySnapshot,
    pub active_requests: usize,
}

#[component]
pub fn UsageContentFragment(props: UsageContentFragmentProps) -> Element {
    let t = &props.telemetry;
    let total_tokens = t.total_prompt_tokens + t.total_completion_tokens;

    rsx! {
        div { class: "stack-lg",
            if let Some(err) = props.quota_err {
                div { class: "alert error",
                    strong { "Failed to query `agy -p /usage`: " }
                    span { "{err}" }
                }
            }

            // 1. Hero Subscription Quota Cards (5-Hour Limit & Weekly Limit per Model Group)
            if let Some(q) = props.quota {
                for account in q.accounts.iter() {
                    section { class: "stack-lg",
                        h2 { "{account.name}" }
                        if let Some(error) = account.error.as_deref() {
                            div { class: "alert error", "{error}" }
                        }
                        if !account.last_models.is_empty() {
                            p { class: "muted small-text", "Last used for: " {account.last_models.join(", ")} }
                        }
                        if let Some(quota) = account.quota.as_ref() {
                            div { class: "quota-groups-grid",
                                for group in quota.groups.iter() {
                                    QuotaGroupCard { group: group.clone() }
                                }
                            }
                            div { class: "quota-footnote muted small-text",
                                span { "Last synced {format_utc_hms(quota.fetched_at)}" }
                                if let Some(credits) = quota.remaining_credits {
                                    span { " · AI Credits balance: " strong { "{credits}" } }
                                }
                            }
                        }
                    }
                }
            }

            // 2. Proxy Session Telemetry Strip
            div { class: "kpi-grid",
                div { class: "card kpi-card",
                    span { class: "kpi-label", "Proxy Requests" }
                    div { class: "kpi-value", "{format_compact_int(t.total_requests)}" }
                    div { class: "kpi-meta",
                        "{t.completed_requests} ok · {t.streaming_requests} stream · {props.active_requests} active"
                    }
                }
                div { class: "card kpi-card",
                    span { class: "kpi-label", "Proxy Tokens" }
                    div { class: "kpi-value", "{format_compact_int(total_tokens)}" }
                    div { class: "kpi-meta",
                        "{format_compact_int(t.total_prompt_tokens)} in · {format_compact_int(t.total_completion_tokens)} out"
                    }
                }
                div { class: "card kpi-card",
                    span { class: "kpi-label", "Thought & Cached" }
                    div { class: "kpi-value", "{format_compact_int(t.total_reasoning_tokens)}" }
                    div { class: "kpi-meta",
                        "reasoning · {format_compact_int(t.total_cached_tokens)} cache read"
                    }
                }
                div { class: "card kpi-card",
                    span { class: "kpi-label", "Proxy Uptime" }
                    div { class: "kpi-value", "{format_uptime(t.uptime_secs)}" }
                    div { class: "kpi-meta",
                        "{t.failed_requests} errors · {t.cancelled_requests} cancelled"
                    }
                }
            }

            // 3. Recent Proxy Requests Table
            section { class: "card",
                div { class: "card-header",
                    div { class: "row-gap-sm",
                        h2 { "Recent Proxy Requests" }
                        span { class: "subtle-chip", "Last {t.recent_logs.len()}" }
                    }
                    if !t.recent_logs.is_empty() {
                        form { method: "post", action: "/ui/logs/clear", class: "inline-form",
                            button { r#type: "submit", class: "btn-ghost btn-sm", "Clear Log" }
                        }
                    }
                }

                if t.recent_logs.is_empty() {
                    div { class: "empty-state",
                        p { "No OpenAI API requests routed through this proxy session yet." }
                        p { class: "muted",
                            "Requests sent to "
                            code { "POST /v1/chat/completions" }
                            " or "
                            code { "POST /v1/responses" }
                            " appear here with token counts and latency."
                        }
                    }
                } else {
                    div { class: "table-wrap",
                        table { class: "data-table",
                            thead {
                                tr {
                                    th { "Time" }
                                    th { "Endpoint" }
                                    th { "Model" }
                                    th { "Mode" }
                                    th { "Latency" }
                                    th { "Tokens (in / out)" }
                                    th { "Status" }
                                }
                            }
                            tbody {
                                for entry in t.recent_logs.iter() {
                                    RequestRow { entry: entry.clone() }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn QuotaGroupCard(group: QuotaGroup) -> Element {
    // Sort so 5-Hour Limit appears first (left/top), then Weekly Limit!
    let mut ordered_buckets = group.buckets.clone();
    ordered_buckets.sort_by_key(|b| match b.window.as_str() {
        "5h" => 0,
        "weekly" => 1,
        _ => 2,
    });

    let models_subtitle = group
        .description
        .as_deref()
        .map(|d| d.strip_prefix("Models within this group: ").unwrap_or(d))
        .unwrap_or("");

    let is_anthropic = group.name.to_ascii_lowercase().contains("claude");

    rsx! {
        section { class: "card quota-card",
            div { class: "quota-card-header",
                div {
                    div { class: "row-gap-sm",
                        h2 { "{group.name}" }
                        if is_anthropic {
                            span { class: "pill amber", "Partner Pool" }
                        } else {
                            span { class: "pill indigo", "Primary Pool" }
                        }
                    }
                    if !models_subtitle.is_empty() {
                        p { class: "muted small-text mt-xs", "{models_subtitle}" }
                    }
                }
            }

            div { class: "gauges-stack",
                for bucket in ordered_buckets.iter() {
                    QuotaBucketGauge { bucket: bucket.clone() }
                }
            }
        }
    }
}

#[component]
fn QuotaBucketGauge(bucket: QuotaBucket) -> Element {
    let rem_pct = bucket.remaining_pct();
    let used_pct = bucket.used_pct();

    let window_badge = match bucket.window.as_str() {
        "5h" => "5-Hour Window",
        "weekly" => "Weekly Window",
        other => other,
    };

    let tone = if rem_pct <= 15.0 {
        "critical"
    } else if rem_pct <= 40.0 {
        "warn"
    } else {
        "healthy"
    };

    let reset_text = bucket.reset_summary();

    rsx! {
        div { class: "gauge-box",
            div { class: "gauge-top",
                div { class: "row-gap-sm",
                    span { class: "gauge-title", "{window_badge}" }
                    span { class: "muted small-text", "({used_pct:.1}% used)" }
                }
                div { class: "gauge-pct {tone}", "{rem_pct:.1}% left" }
            }
            div { class: "progress-track",
                div {
                    class: "progress-fill {tone}",
                    style: "width: {rem_pct:.1}%",
                }
            }
            div { class: "gauge-footer muted small-text",
                span { "{reset_text}" }
            }
        }
    }
}

#[component]
fn RequestRow(entry: RequestLogEntry) -> Element {
    let model_display = if entry.requested_model.is_empty()
        || entry
            .requested_model
            .eq_ignore_ascii_case(&entry.resolved_model)
    {
        entry.resolved_model.clone()
    } else {
        format!("{} → {}", entry.requested_model, entry.resolved_model)
    };
    let status_class = match entry.status {
        "ok" => "pill emerald",
        "cancelled" => "pill amber",
        _ => "pill rose",
    };

    rsx! {
        tr {
            td { class: "mono muted", "{format_utc_hms(entry.timestamp)}" }
            td { code { "{entry.endpoint}" } }
            td { class: "mono", "{model_display}" }
            td {
                if entry.stream {
                    span { class: "pill indigo", "SSE" }
                } else {
                    span { class: "pill neutral", "JSON" }
                }
            }
            td { class: "mono", "{format_compact_int(entry.duration_ms)} ms" }
            td { class: "mono",
                "{format_compact_int(entry.prompt_tokens)} / {format_compact_int(entry.completion_tokens)}"
            }
            td {
                span {
                    class: "{status_class}",
                    title: "{entry.error_preview.as_deref().unwrap_or(\"\")}",
                    "{entry.status}"
                }
            }
        }
    }
}

// ============================================================================
// Page 3: Models & Setup (`/ui/models`)
// ============================================================================

#[derive(Clone, PartialEq, Eq, Props)]
struct ModelsAndSetupPageProps {
    origin: String,
    catalog: Option<CatalogSnapshot>,
    catalog_err: Option<String>,
    configured_default: Option<String>,
    auth_protected: bool,
    strict_models: bool,
    probe_input: String,
    effort_input: String,
    probe_result: Option<Result<String, String>>,
}

#[component]
fn ModelsAndSetupPage(props: ModelsAndSetupPageProps) -> Element {
    let healthy = props.catalog.is_some();
    let tier = props
        .catalog
        .as_ref()
        .and_then(|c| c.subscription_tier.clone());
    let agy_ver = props.catalog.as_ref().map(|c| c.agy_version.clone());
    let active_default = props
        .configured_default
        .clone()
        .or_else(|| props.catalog.as_ref().map(|c| c.default_model_id.clone()))
        .unwrap_or_else(|| "gemini-4-neon-high".to_string());

    let v1_url = format!("{}/v1", props.origin);
    let key_placeholder = if props.auth_protected {
        "<YOUR_API_KEY>"
    } else {
        "local-dev"
    };
    let curl_snippet = format!(
        "curl {v1_url}/chat/completions \\\n  -H \"Content-Type: application/json\" \\\n  -H \"Authorization: Bearer {key_placeholder}\" \\\n  -d '{{\n    \"model\": \"{active_default}\",\n    \"stream\": true,\n    \"messages\": [{{\"role\": \"user\", \"content\": \"Hello!\"}}]\n  }}'"
    );

    rsx! {
        Shell {
            title: "Models & Setup".to_string(),
            active: NavTab::Models,
            tier,
            agy_version: agy_ver,
            healthy,
            auth_protected: props.auth_protected,

            div { class: "page-header",
                div {
                    h1 { "Models & Client Setup" }
                    p { class: "muted",
                        "Connect any OpenAI-compatible client to "
                        code { "{v1_url}" }
                        " and select from your subscription's available models."
                    }
                }
            }

            if let Some(err) = props.catalog_err {
                div { class: "alert error", "{err}" }
            }

            div { class: "two-col",
                section { class: "card",
                    div { class: "card-header",
                        h2 { "OpenAI Endpoint Configuration" }
                    }
                    dl { class: "kv-list",
                        div { class: "kv-row",
                            dt { "Base URL" }
                            dd {
                                code { class: "mono-accent", "{v1_url}" }
                                button { r#type: "button", class: "btn-copy", "data-copy": "{v1_url}", "Copy" }
                            }
                        }
                        div { class: "kv-row",
                            dt { "Default Model" }
                            dd { code { "{active_default}" } }
                        }
                        if props.auth_protected {
                            div { class: "kv-row",
                                dt { "API Key" }
                                dd { a { href: "/ui/keys", "Create or manage keys" } }
                            }
                        }
                        div { class: "kv-row",
                            dt { "Supported Routes" }
                            dd {
                                code { "/v1/chat/completions" }
                                code { "/v1/responses" }
                                code { "/v1/models" }
                            }
                        }
                    }
                }

                section { class: "card",
                    div { class: "card-header",
                        h2 { "Quick cURL Snippet" }
                        button { r#type: "button", class: "btn-copy", "data-copy": "{curl_snippet}", "Copy" }
                    }
                    pre { class: "code-block", "{curl_snippet}" }
                }
            }

            section { class: "card",
                div { class: "card-header",
                    h2 { "Model & OpenAI Alias Resolver" }
                    span { class: "muted small-text",
                        if props.strict_models {
                            "Strict mode enabled"
                        } else {
                            "OpenAI alias mapping active (gpt-4o, gpt-4o-mini, o3, …)"
                        }
                    }
                }
                form { method: "get", action: "/ui/models", class: "resolver-bar",
                    input {
                        name: "probe",
                        r#type: "text",
                        value: "{props.probe_input}",
                        placeholder: "Test incoming model (e.g. gpt-4o, gpt-4o-mini, claude-sonnet-5.5, gemini-4-neon)",
                    }
                    select { name: "effort",
                        option { value: "", selected: props.effort_input.is_empty(), "No effort override" }
                        option { value: "low", selected: props.effort_input == "low", "effort = low" }
                        option { value: "medium", selected: props.effort_input == "medium", "effort = medium" }
                        option { value: "high", selected: props.effort_input == "high", "effort = high" }
                        option { value: "xhigh", selected: props.effort_input == "xhigh", "effort = xhigh" }
                    }
                    button { r#type: "submit", class: "btn-primary", "Resolve" }
                }
                if let Some(res) = props.probe_result {
                    match res {
                        Ok(slug) => rsx! {
                            div { class: "alert ok",
                                "Resolves to Antigravity model slug: "
                                code { "{slug}" }
                            }
                        },
                        Err(msg) => rsx! {
                            div { class: "alert error", "{msg}" }
                        },
                    }
                }
            }

            if let Some(cat) = props.catalog {
                section { class: "card",
                    div { class: "card-header",
                        h2 { "Available Models ({cat.available_models.len()})" }
                    }
                    div { class: "table-wrap",
                        table { class: "data-table",
                            thead {
                                tr {
                                    th { "Model Slug (`model`)" }
                                    th { "Display Name" }
                                    th { "Quota Pool" }
                                }
                            }
                            tbody {
                                for m in cat.available_models.iter() {
                                    tr {
                                        td {
                                            code { class: "mono-accent", "{m.model_id}" }
                                            if m.model_id == active_default {
                                                span { class: "pill emerald ml-sm", "default" }
                                            }
                                            button {
                                                r#type: "button",
                                                class: "btn-copy ml-sm",
                                                "data-copy": "{m.model_id}",
                                                "Copy"
                                            }
                                        }
                                        td { "{m.name}" }
                                        td {
                                            if m.model_id.starts_with("claude-") {
                                                span { class: "pill amber", "Claude & GPT Pool" }
                                            } else {
                                                span { class: "pill indigo", "Gemini Models Pool" }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// API Keys (`/ui/keys`)
// ============================================================================

#[derive(Clone, PartialEq, Props)]
struct ApiKeysPageProps {
    catalog: Option<CatalogSnapshot>,
    keys: Vec<KeyInfo>,
    enabled: bool,
    auth_protected: bool,
    csrf_token: String,
    secret: Option<String>,
    error: Option<String>,
}

#[component]
fn ApiKeysPage(props: ApiKeysPageProps) -> Element {
    rsx! {
        Shell {
            title: "API Keys".to_string(),
            active: NavTab::Keys,
            tier: props.catalog.as_ref().and_then(|catalog| catalog.subscription_tier.clone()),
            agy_version: props.catalog.as_ref().map(|catalog| catalog.agy_version.clone()),
            healthy: props.catalog.is_some(),
            auth_protected: props.auth_protected,

            div { class: "page-header",
                div {
                    h1 { "API Keys" }
                    p { class: "muted", "Create a separate key for each app. Revoked keys stop working immediately." }
                }
            }
            if let Some(error) = props.error {
                div { class: "alert error", role: "alert", "{error}" }
            }
            if let Some(secret) = props.secret {
                section { class: "card stack-md", role: "status",
                    h2 { "Your new API key" }
                    p { "Copy this key now. It won't be shown again." }
                    div { class: "field",
                        label { r#for: "new-api-key", "API key" }
                        input { id: "new-api-key", class: "mono", r#type: "text", readonly: true, value: "{secret}", autocomplete: "off" }
                    }
                    div { class: "row-gap-sm",
                        button { r#type: "button", class: "btn-primary", "data-copy": "{secret}", "Copy key" }
                        a { href: "/ui/keys", class: "btn-ghost", "Done" }
                    }
                }
            }
            if props.enabled {
                section { class: "card stack-md",
                    h2 { "Create a key" }
                    form { method: "post", action: "/ui/keys", class: "key-create-form",
                        input { r#type: "hidden", name: "csrf_token", value: "{props.csrf_token}" }
                        div { class: "field",
                            label { r#for: "key-name", "Key name" }
                            input { id: "key-name", name: "name", r#type: "text", placeholder: "e.g. Open WebUI", required: true, maxlength: "80", autocomplete: "off" }
                        }
                        button { r#type: "submit", class: "btn-primary", "Create key" }
                    }
                    p { class: "muted small-text", "Use these keys with the OpenAI-compatible API. Portal access is managed separately." }
                }
            } else {
                div { class: "alert warn", "Key management is not enabled on this server. Configure a writable API key store and a portal administrator key." }
            }
            section { class: "card",
                div { class: "card-header", h2 { "Your keys" } }
                if props.keys.is_empty() {
                    p { class: "muted", "No API keys yet. Create one above to connect an app." }
                } else {
                    div { class: "table-wrap",
                        table { class: "data-table",
                            thead { tr { th { "Name" } th { "Key" } th { "Created" } th { "Status" } th { "Actions" } } }
                            tbody {
                                for key in props.keys {
                                    tr {
                                        td { "{key.name}" }
                                        td { code { "{key.prefix}…" } }
                                        td { time { "data-timestamp": "{key.created_at}", "{format_utc_hms(key.created_at)}" } }
                                        td {
                                            if key.revoked_at.is_some() {
                                                span { class: "pill neutral", "Revoked" }
                                            } else {
                                                span { class: "pill emerald", "Active" }
                                            }
                                        }
                                        td {
                                            if key.revoked_at.is_none() && props.enabled {
                                                form { method: "post", action: "/ui/keys/{key.id}/revoke", "data-confirm": "Revoke this key? Apps using it will lose API access immediately.",
                                                    input { r#type: "hidden", name: "csrf_token", value: "{props.csrf_token}" }
                                                    button { r#type: "submit", class: "btn-ghost btn-sm", "aria-label": "Revoke key {key.name}", "Revoke" }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            p { class: "muted small-text", "Your existing server-configured key stays active and is managed through server configuration." }
        }
    }
}

// ============================================================================
// Cookie Parsing Helper
// ============================================================================

pub fn parse_cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for val in headers.get_all(header::COOKIE) {
        if let Ok(raw) = val.to_str() {
            for pair in raw.split(';') {
                if let Some((k, v)) = pair.trim().split_once('=') {
                    map.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }
    }
    map
}

// ============================================================================
// Embedded CSS & Progressive Client JS
// ============================================================================

const GLOBAL_CSS: &str = r#"
:root {
  --bg: #090b10;
  --surface: #11151f;
  --surface-2: #171c29;
  --code-bg: #06080c;
  --border: #202738;
  --text: #eef2ff;
  --muted: #8b95b0;
  --accent: #6366f1;
  --accent-hover: #818cf8;
  --emerald: #10b981;
  --amber: #f59e0b;
  --rose: #ef4444;
  --font-sans: -apple-system, BlinkMacSystemFont, "Inter", "Segoe UI", Roboto, sans-serif;
  --font-mono: ui-monospace, "SFMono-Regular", Menlo, Monaco, Consolas, monospace;
}
html[data-theme="light"] {
  --bg: #f6f8fc;
  --surface: #ffffff;
  --surface-2: #eef2f9;
  --code-bg: #f0f3f9;
  --border: #dce2ee;
  --text: #0f172a;
  --muted: #5b6782;
  --accent: #4f46e5;
  --accent-hover: #4338ca;
  --emerald: #059669;
  --amber: #d97706;
  --rose: #dc2626;
}
* { box-sizing: border-box; margin: 0; padding: 0; }
body {
  background: var(--bg);
  color: var(--text);
  font-family: var(--font-sans);
  font-size: 14px;
  line-height: 1.55;
  min-height: 100vh;
  display: flex;
  flex-direction: column;
}
a { color: var(--accent-hover); text-decoration: none; }
a:hover { text-decoration: underline; }
code, pre, .mono { font-family: var(--font-mono); font-size: 12.5px; }
code {
  background: var(--surface-2);
  padding: 2px 6px;
  border-radius: 5px;
  border: 1px solid var(--border);
}
.mono-accent { color: var(--accent-hover); }
.muted { color: var(--muted); }
.small-text { font-size: 12px; }
.ml-sm { margin-left: 8px; }
.mt-xs { margin-top: 4px; }

.topbar {
  border-bottom: 1px solid var(--border);
  background: var(--surface);
  position: sticky;
  top: 0;
  z-index: 20;
}
.topbar-inner {
  max-width: 1140px;
  margin: 0 auto;
  padding: 12px 20px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  flex-wrap: wrap;
}
.brand-group, .topbar-right, .row-gap-sm {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}
.brand {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  color: var(--text);
  font-weight: 650;
  font-size: 15px;
}
.brand:hover { text-decoration: none; }
.brand-mark { color: var(--accent); font-size: 16px; }
.brand-mark.large { font-size: 28px; display: block; margin-bottom: 6px; }
.version-pill, .subtle-chip {
  font-size: 11.5px;
  font-family: var(--font-mono);
  color: var(--muted);
  background: var(--surface-2);
  border: 1px solid var(--border);
  padding: 2px 7px;
  border-radius: 999px;
}
.nav-links { display: flex; gap: 4px; margin-left: 8px; }
.nav-link {
  color: var(--muted);
  padding: 6px 11px;
  border-radius: 7px;
  font-weight: 500;
  transition: background 0.15s, color 0.15s;
}
.nav-link:hover { color: var(--text); background: var(--surface-2); text-decoration: none; }
.nav-link.active { color: var(--text); background: var(--surface-2); border: 1px solid var(--border); }

.status-badge {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
  font-weight: 500;
  padding: 4px 10px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface-2);
}
.status-dot { width: 7px; height: 7px; border-radius: 50%; background: var(--muted); }
.status-badge.ok .status-dot { background: var(--emerald); box-shadow: 0 0 8px var(--emerald); }
.status-badge.warn .status-dot { background: var(--amber); }

.container {
  max-width: 1140px;
  width: 100%;
  margin: 0 auto;
  padding: 24px 20px 40px;
  flex: 1;
  display: flex;
  flex-direction: column;
  gap: 20px;
}
.footer {
  max-width: 1140px;
  width: 100%;
  margin: 0 auto;
  padding: 16px 20px;
  border-top: 1px solid var(--border);
  color: var(--muted);
  font-size: 12px;
  display: flex;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: 10px;
}
.page-header {
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  gap: 16px;
  flex-wrap: wrap;
}
.page-header h1 { font-size: 21px; font-weight: 650; letter-spacing: -0.01em; }
h2 { font-size: 15.5px; font-weight: 620; }

.card {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 18px;
}
.card-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 14px;
  flex-wrap: wrap;
}
.stack-lg { display: flex; flex-direction: column; gap: 18px; }
.stack-md { display: flex; flex-direction: column; gap: 14px; }

/* Quota Group Cards & 5h / Weekly Gauges */
.quota-groups-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(380px, 1fr));
  gap: 16px;
}
@media (max-width: 600px) {
  .quota-groups-grid { grid-template-columns: 1fr; }
}
.quota-card {
  display: flex;
  flex-direction: column;
  gap: 16px;
}
.quota-card-header {
  padding-bottom: 12px;
  border-bottom: 1px solid var(--border);
  min-height: 74px;
}
.gauges-stack {
  display: flex;
  flex-direction: column;
  gap: 14px;
}
.gauge-box {
  background: var(--surface-2);
  border: 1px solid var(--border);
  border-radius: 10px;
  padding: 13px 14px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.gauge-top {
  display: flex;
  align-items: baseline;
  justify-content: space-between;
  gap: 10px;
}
.gauge-title {
  font-weight: 600;
  font-size: 13.5px;
}
.gauge-pct {
  font-family: var(--font-mono);
  font-size: 17px;
  font-weight: 700;
}
.gauge-pct.healthy { color: var(--emerald); }
.gauge-pct.warn { color: var(--amber); }
.gauge-pct.critical { color: var(--rose); }

.progress-track {
  width: 100%;
  height: 9px;
  background: var(--code-bg);
  border-radius: 999px;
  overflow: hidden;
  border: 1px solid var(--border);
}
.progress-fill {
  height: 100%;
  border-radius: 999px;
  transition: width 0.25s ease;
}
.progress-fill.healthy { background: linear-gradient(90deg, #059669, #10b981); }
.progress-fill.warn { background: linear-gradient(90deg, #d97706, #f59e0b); }
.progress-fill.critical { background: linear-gradient(90deg, #dc2626, #ef4444); }
.quota-footnote { margin-top: -8px; }

.kpi-grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(210px, 1fr));
  gap: 14px;
}
.kpi-card { display: flex; flex-direction: column; gap: 5px; }
.kpi-label { font-size: 11.5px; color: var(--muted); font-weight: 550; text-transform: uppercase; letter-spacing: 0.04em; }
.kpi-value { font-size: 24px; font-weight: 700; font-family: var(--font-mono); letter-spacing: -0.02em; }
.kpi-meta { font-size: 12px; color: var(--muted); }

.two-col {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(360px, 1fr));
  gap: 16px;
}
.kv-list { display: flex; flex-direction: column; gap: 10px; }
.kv-row {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 12px;
  padding-bottom: 10px;
  border-bottom: 1px solid var(--border);
}
.kv-row:last-child { border-bottom: none; padding-bottom: 0; }
.kv-row dt { color: var(--muted); font-size: 13px; }
.kv-row dd { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }

.code-block {
  background: var(--code-bg);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 13px;
  overflow-x: auto;
  line-height: 1.5;
  color: var(--text);
}

.table-wrap { overflow-x: auto; }
.data-table { width: 100%; border-collapse: collapse; text-align: left; }
.data-table th {
  font-size: 11.5px;
  text-transform: uppercase;
  letter-spacing: 0.04em;
  color: var(--muted);
  padding: 9px 10px;
  border-bottom: 1px solid var(--border);
}
.data-table td {
  padding: 10px;
  border-bottom: 1px solid var(--border);
  vertical-align: middle;
  white-space: nowrap;
}
.data-table tr:last-child td { border-bottom: none; }

.pill {
  display: inline-block;
  font-size: 11.5px;
  font-weight: 550;
  padding: 2px 8px;
  border-radius: 999px;
  border: 1px solid transparent;
}
.pill.emerald { color: #34d399; background: rgba(16, 185, 129, 0.12); border-color: rgba(16, 185, 129, 0.28); }
.pill.amber { color: #fbbf24; background: rgba(245, 158, 11, 0.12); border-color: rgba(245, 158, 11, 0.28); }
.pill.rose { color: #f87171; background: rgba(239, 68, 68, 0.12); border-color: rgba(239, 68, 68, 0.28); }
.pill.indigo { color: #a5b4fc; background: rgba(99, 102, 241, 0.14); border-color: rgba(99, 102, 241, 0.3); }
.pill.neutral { color: var(--muted); background: var(--surface-2); border-color: var(--border); }

button, .btn-primary, .btn-ghost, .btn-copy {
  font-family: inherit;
  font-size: 13px;
  font-weight: 550;
  border-radius: 8px;
  cursor: pointer;
  transition: opacity 0.15s, background 0.15s;
}
.btn-primary {
  background: var(--accent);
  color: #fff;
  border: none;
  padding: 8px 14px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
}
.btn-primary:hover { background: var(--accent-hover); text-decoration: none; }
.btn-ghost {
  background: var(--surface-2);
  color: var(--text);
  border: 1px solid var(--border);
  padding: 7px 12px;
}
.btn-ghost:hover { border-color: var(--muted); }
.btn-sm { padding: 4px 9px; font-size: 12px; }
.btn-copy {
  background: var(--surface-2);
  color: var(--muted);
  border: 1px solid var(--border);
  padding: 2px 8px;
  font-size: 11.5px;
}
.btn-copy:hover { color: var(--text); }
.full-width { width: 100%; }
.inline-form { display: inline; }
.key-create-form { display: flex; align-items: flex-end; gap: 12px; flex-wrap: wrap; }
.key-create-form .field { flex: 1; min-width: 180px; }

input[type="text"], input[type="password"], select {
  width: 100%;
  background: var(--code-bg);
  color: var(--text);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 9px 11px;
  font-family: inherit;
  font-size: 13.5px;
}
input:focus, select:focus {
  outline: none;
  border-color: var(--accent);
}
.field { display: flex; flex-direction: column; gap: 6px; }
.field label { font-size: 12px; font-weight: 550; color: var(--muted); }
.toggle-inline { display: inline-flex; align-items: center; gap: 7px; font-size: 12.5px; color: var(--muted); cursor: pointer; }

.resolver-bar {
  display: grid;
  grid-template-columns: 1fr 200px auto;
  gap: 10px;
}
@media (max-width: 760px) {
  .resolver-bar { grid-template-columns: 1fr; }
}

.alert {
  padding: 11px 14px;
  border-radius: 8px;
  margin-top: 12px;
  font-size: 13px;
}
.alert.error { background: rgba(239, 68, 68, 0.12); border: 1px solid rgba(239, 68, 68, 0.35); color: #fca5a5; }
.alert.ok { background: rgba(16, 185, 129, 0.12); border: 1px solid rgba(16, 185, 129, 0.35); color: #6ee7b7; }

.empty-state {
  text-align: center;
  padding: 28px 16px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.login-body { justify-content: center; align-items: center; padding: 20px; }
.login-card { max-width: 410px; width: 100%; display: flex; flex-direction: column; gap: 18px; }
.login-header { text-align: center; display: flex; flex-direction: column; gap: 6px; }
"#;

const COMMON_JS: &str = r#"
(function() {
  document.querySelectorAll('time[data-timestamp]').forEach(function(el) {
    const date = new Date(Number(el.dataset.timestamp) * 1000);
    el.dateTime = date.toISOString();
    el.textContent = date.toLocaleString(undefined, {dateStyle: 'medium', timeStyle: 'short'});
  });
  document.addEventListener('submit', function(e) {
    const message = e.target.getAttribute('data-confirm');
    if (message && !window.confirm(message)) e.preventDefault();
  });
  const saved = localStorage.getItem('agyproxy_theme');
  if (saved) document.documentElement.setAttribute('data-theme', saved);

  window.__toggleTheme = function() {
    const cur = document.documentElement.getAttribute('data-theme') === 'light' ? 'dark' : 'light';
    document.documentElement.setAttribute('data-theme', cur);
    localStorage.setItem('agyproxy_theme', cur);
  };

  window.__refreshDashboard = async function(force) {
    const root = document.getElementById('dashboard-root');
    if (!root) return false;
    const qs = force ? '?refresh=1' : '';
    try {
      const r = await fetch('/ui/partials/dashboard' + qs, { credentials: 'same-origin' });
      if (r.ok) {
        root.innerHTML = await r.text();
        return true;
      }
    } catch (_) {}
    return false;
  };

  document.addEventListener('click', async function(e) {
    const actionBtn = e.target.closest('[data-action]');
    if (actionBtn) {
      const act = actionBtn.getAttribute('data-action');
      if (act === 'toggle-theme') {
        e.preventDefault();
        window.__toggleTheme();
        return;
      }
      if (act === 'refresh-dashboard') {
        e.preventDefault();
        const prev = actionBtn.textContent;
        actionBtn.textContent = 'Refreshing…';
        await window.__refreshDashboard(true);
        actionBtn.textContent = prev;
        return;
      }
    }
    const btn = e.target.closest('[data-copy]');
    if (!btn) return;
    const text = btn.getAttribute('data-copy') || '';
    navigator.clipboard.writeText(text).then(function() {
      const prev = btn.textContent;
      btn.textContent = 'Copied!';
      setTimeout(function() { btn.textContent = prev; }, 1200);
    });
  });

  let refreshTimer = null;
  document.addEventListener('change', function(e) {
    if (e.target && e.target.id === 'auto-refresh-toggle') {
      if (refreshTimer) { clearInterval(refreshTimer); refreshTimer = null; }
      if (e.target.checked) {
        refreshTimer = setInterval(function() { window.__refreshDashboard(true); }, 30000);
      }
    }
  });
})();
"#;
