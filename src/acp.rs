use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{RwLock, Semaphore, mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::error::ApiError;

const AGENT_PROFILE_NAME: &str = "agyproxy";
const AGENT_PROFILE_MARKDOWN: &str = r#"---
name: agyproxy
description: OpenAI-compatible responder with client MCP tools and no host tools.
tools: []
mcpServers:
  - name: client
    tools: [call_tools, read_result]
mainAgent: true
subagent: false
commandExecutionPolicy: off
---

# System Prompt
You are an AI model serving completions over an OpenAI-compatible HTTP API.
Respond directly, accurately, and naturally as the assistant.
Local host tools are disabled. Use the client MCP bridge for client-side functions.
The HTTP client executes those functions and supplies their results.
"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AvailableModel {
    #[serde(rename = "modelId")]
    pub model_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSnapshot {
    pub agy_version: String,
    pub subscription_tier: Option<String>,
    pub default_model_id: String,
    pub available_models: Vec<AvailableModel>,
    pub base_families: Vec<AvailableModel>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AcpUsage {
    #[serde(rename = "inputTokens", default)]
    pub input_tokens: u64,
    #[serde(rename = "outputTokens", default)]
    pub output_tokens: u64,
    #[serde(rename = "cachedReadTokens", default)]
    pub cached_read_tokens: u64,
    #[serde(rename = "thoughtTokens", default)]
    pub thought_tokens: Option<u64>,
    #[serde(rename = "totalTokens", default)]
    pub total_tokens: u64,
}

impl AcpUsage {
    pub fn prompt_tokens(&self) -> u64 {
        // agy 1.5.25 splits cache reads out of inputTokens. The total
        // also handles agents whose inputTokens already includes cache hits.
        if self.total_tokens > 0 && self.total_tokens >= self.output_tokens {
            self.total_tokens - self.output_tokens
        } else {
            self.input_tokens.saturating_add(self.cached_read_tokens)
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "type")]
pub enum AcpContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct TurnUsage {
    pub aggregate: AcpUsage,
    pub last_generation: Option<AcpUsage>,
}

impl TurnUsage {
    pub fn response_usage(&self) -> &AcpUsage {
        self.last_generation.as_ref().unwrap_or(&self.aggregate)
    }
}

impl From<AcpUsage> for TurnUsage {
    fn from(aggregate: AcpUsage) -> Self {
        Self {
            aggregate,
            last_generation: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum AcpStreamEvent {
    TextDelta(String),
    ThoughtDelta(String),
    ToolCalls(Vec<crate::openai::ToolCall>),
    Completed {
        stop_reason: String,
        usage: TurnUsage,
    },
    Error(ApiError),
}

#[derive(Debug, Clone)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn into_api_error(self) -> ApiError {
        let lower = self.message.to_ascii_lowercase();
        if lower.contains("tos_violation")
            || (lower.contains("disabled") && lower.contains("terms of service"))
        {
            ApiError::account_disabled(self.message)
        } else if lower.contains("quota")
            || lower.contains("rate limit")
            || lower.contains("rate_limit")
            || lower.contains("resource_exhausted")
            || lower.contains("resource exhausted")
            || lower.contains("429")
        {
            ApiError::overloaded(self.message)
        } else if self.code == -32000
            || lower.contains("authentication required")
            || lower.contains("not logged in")
            || lower.contains("secret keyring")
        {
            ApiError::upstream_auth_required(self.message)
        } else if lower.contains("model") && lower.contains("not") {
            ApiError::bad_request(self.message)
        } else {
            ApiError::internal(format!("ACP error ({}): {}", self.code, self.message))
        }
    }
}

pub struct AcpWorker {
    writer_tx: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    alive: AtomicBool,
    pending_rpcs: Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>,
    session_listeners: Mutex<HashMap<String, mpsc::UnboundedSender<AcpStreamEvent>>>,
    client_sessions: Mutex<std::collections::HashSet<String>>,
    recent_stderr: Mutex<VecDeque<String>>,
    workspace_dir: PathBuf,
    _child: tokio::sync::Mutex<Child>,
}

impl AcpWorker {
    pub async fn spawn(
        agy_bin: &str,
        workspace_dir: PathBuf,
        enable_agent_tools: bool,
    ) -> Result<(Arc<Self>, CatalogSnapshot), ApiError> {
        ensure_runtime_workspace(&workspace_dir).await?;

        let mut cmd = Command::new(agy_bin);
        cmd.arg("acp")
            // Isolate native MCP state across concurrent sessions.
            .arg("--process-per-session")
            .arg("--include-default-customizations=false")
            .arg("--disable-telemetry");

        if !enable_agent_tools {
            cmd.arg("--agent").arg(AGENT_PROFILE_NAME).arg("--sandbox");
        }

        cmd.current_dir(&workspace_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            ApiError::internal(format!(
                "Failed to launch `{agy_bin} acp`: {e}. Verify Antigravity CLI is installed (`curl -fsSL https://antigravity.google/cli/install.sh | bash`) and on PATH."
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ApiError::internal("Failed to open stdin pipe to `agy acp`"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ApiError::internal("Failed to open stdout pipe from `agy acp`"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ApiError::internal("Failed to open stderr pipe from `agy acp`"))?;

        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<String>();

        let worker = Arc::new(Self {
            writer_tx,
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
            pending_rpcs: Mutex::new(HashMap::new()),
            session_listeners: Mutex::new(HashMap::new()),
            client_sessions: Mutex::new(std::collections::HashSet::new()),
            recent_stderr: Mutex::new(VecDeque::with_capacity(16)),
            workspace_dir,
            _child: tokio::sync::Mutex::new(child),
        });

        // Writer task
        let writer_worker = Arc::downgrade(&worker);
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(mut line) = writer_rx.recv().await {
                if !line.ends_with('\n') {
                    line.push('\n');
                }
                if let Err(e) = stdin.write_all(line.as_bytes()).await {
                    debug!("agy acp stdin write closed: {e}");
                    if let Some(worker) = writer_worker.upgrade() {
                        worker.mark_dead("agy acp stdin closed");
                    }
                    break;
                }
                if let Err(e) = stdin.flush().await {
                    debug!("agy acp stdin flush failed: {e}");
                    if let Some(worker) = writer_worker.upgrade() {
                        worker.mark_dead("agy acp stdin flush failed");
                    }
                    break;
                }
            }
        });

        // Stderr collector task
        let stderr_worker = Arc::clone(&worker);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    debug!(target: "agy_acp_stderr", "{trimmed}");
                    let mut buf = stderr_worker.recent_stderr.lock().unwrap();
                    if buf.len() >= 16 {
                        buf.pop_front();
                    }
                    buf.push_back(trimmed.to_string());
                }
            }
        });

        // Reader / JSON-RPC router task
        let reader_worker = Arc::clone(&worker);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(trimmed) {
                            Ok(msg) => reader_worker.handle_incoming(msg, enable_agent_tools),
                            Err(e) => {
                                debug!("Ignoring non-JSON line from agy acp: {e}");
                            }
                        }
                    }
                    Ok(None) => {
                        let tail = reader_worker.stderr_summary();
                        let reason = if tail.is_empty() {
                            "`agy acp` exited unexpectedly".to_string()
                        } else {
                            format!("`agy acp` exited: {tail}")
                        };
                        reader_worker.mark_dead(&reason);
                        break;
                    }
                    Err(e) => {
                        reader_worker.mark_dead(&format!("`agy acp` stdout read error: {e}"));
                        break;
                    }
                }
            }
        });

        match worker.handshake_and_discover().await {
            Ok(snapshot) => Ok((worker, snapshot)),
            Err(error) => {
                let _ = worker._child.lock().await.kill().await;
                Err(error)
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn stderr_summary(&self) -> String {
        let buf = self.recent_stderr.lock().unwrap();
        buf.iter().cloned().collect::<Vec<_>>().join(" | ")
    }

    fn mark_dead(&self, reason: &str) {
        if self.alive.swap(false, Ordering::SeqCst) {
            warn!("ACP worker marked offline: {reason}");
        }
        let mut pending = self.pending_rpcs.lock().unwrap();
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(RpcError {
                code: -32099,
                message: reason.to_string(),
            }));
        }
        let mut listeners = self.session_listeners.lock().unwrap();
        for (_, tx) in listeners.drain() {
            let _ = tx.send(AcpStreamEvent::Error(ApiError::internal(
                reason.to_string(),
            )));
        }
    }

    fn handle_incoming(&self, msg: Value, enable_agent_tools: bool) {
        let has_method = msg.get("method").and_then(Value::as_str).is_some();
        let has_id = msg.get("id").is_some();

        match (has_id, has_method) {
            // Response to one of our client -> agent RPC calls
            (true, false) => {
                let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                    return;
                };
                let tx = self.pending_rpcs.lock().unwrap().remove(&id);
                if let Some(tx) = tx {
                    if let Some(err) = msg.get("error") {
                        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                        let message = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("Unknown ACP error")
                            .to_string();
                        let _ = tx.send(Err(RpcError { code, message }));
                    } else {
                        let result = msg.get("result").cloned().unwrap_or(Value::Null);
                        let _ = tx.send(Ok(result));
                    }
                }
            }
            // Agent -> client RPC request (e.g. permission or host capability prompt)
            (true, true) => {
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let reply = if method == "session/request_permission" {
                    let client_tool = msg
                        .pointer("/params/sessionId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| self.client_sessions.lock().unwrap().contains(id))
                        && match msg.pointer("/params/toolCall/name").and_then(Value::as_str) {
                            Some("mcp_client_call_tools" | "mcp_client_read_result") => true,
                            // CLI 1.5.26+ dispatches lazy MCP tools through this
                            // shared name. Authorize only this session's bridge.
                            Some("call_mcp_tool") => {
                                msg.pointer("/params/toolCall/args/ServerName")
                                    .and_then(Value::as_str)
                                    == Some("client")
                                    && matches!(
                                        msg.pointer("/params/toolCall/args/ToolName")
                                            .and_then(Value::as_str),
                                        Some("call_tools" | "read_result")
                                    )
                            }
                            _ => false,
                        };
                    if enable_agent_tools || client_tool {
                        let allow_option = msg
                            .pointer("/params/options")
                            .and_then(Value::as_array)
                            .and_then(|opts| {
                                opts.iter().find_map(|o| {
                                    let kind = o.get("kind").and_then(Value::as_str).unwrap_or("");
                                    if kind.starts_with("allow") {
                                        o.get("optionId").and_then(Value::as_str)
                                    } else {
                                        None
                                    }
                                })
                            });
                        if let Some(option_id) = allow_option {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "outcome": { "outcome": "cancelled" } }
                            })
                        }
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "outcome": { "outcome": "cancelled" } }
                        })
                    }
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32601,
                            "message": format!("Client method `{method}` is disabled in agyproxy")
                        }
                    })
                };
                let _ = self.writer_tx.send(reply.to_string());
            }
            // Notification (`session/update`, etc.)
            (false, true) => {
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                if method != "session/update" {
                    return;
                }
                let Some(session_id) = msg.pointer("/params/sessionId").and_then(Value::as_str)
                else {
                    return;
                };
                let Some(update) = msg.pointer("/params/update") else {
                    return;
                };
                let update_kind = update
                    .get("sessionUpdate")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let event = match update_kind {
                    "agent_message_chunk" => update
                        .pointer("/content/text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| AcpStreamEvent::TextDelta(s.to_string())),
                    "agent_thought_chunk" => update
                        .pointer("/content/text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| AcpStreamEvent::ThoughtDelta(s.to_string())),
                    _ => None,
                };

                if let Some(ev) = event
                    && let Some(tx) = self.session_listeners.lock().unwrap().get(session_id)
                {
                    let _ = tx.send(ev);
                }
            }
            (false, false) => {}
        }
    }

    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, ApiError> {
        if !self.is_alive() {
            return Err(ApiError::internal("ACP worker is no longer running"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_rpcs.lock().unwrap().insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if self.writer_tx.send(payload.to_string()).is_err() {
            self.pending_rpcs.lock().unwrap().remove(&id);
            self.mark_dead("Failed to write request to ACP worker");
            return Err(ApiError::internal("Failed to send RPC to `agy acp`"));
        }

        match rx.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(rpc_err)) => Err(rpc_err.into_api_error()),
            Err(_) => Err(ApiError::internal("ACP worker closed before replying")),
        }
    }

    fn send_notification(&self, method: &str, params: Value) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.writer_tx.send(payload.to_string());
    }

    fn send_fire_and_forget_rpc(&self, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let _ = self.writer_tx.send(payload.to_string());
    }

    async fn handshake_and_discover(&self) -> Result<CatalogSnapshot, ApiError> {
        let init_res = tokio::time::timeout(
            Duration::from_secs(20),
            self.rpc_call(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "agyproxy",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
        )
        .await
        .map_err(|_| ApiError::timeout("Timed out initializing `agy acp`"))??;

        let agy_version = init_res
            .pointer("/agentInfo/version")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();

        let session_res = tokio::time::timeout(
            Duration::from_secs(25),
            self.rpc_call(
                "session/new",
                json!({
                    "cwd": self.workspace_dir,
                    "mcpServers": []
                }),
            ),
        )
        .await
        .map_err(|_| ApiError::timeout("Timed out opening initial session in `agy acp`"))??;

        let probe_session_id = session_res
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let available_models: Vec<AvailableModel> = session_res
            .pointer("/models/availableModels")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let default_model_id = session_res
            .pointer("/models/currentModelId")
            .and_then(Value::as_str)
            .or_else(|| available_models.first().map(|m| m.model_id.as_str()))
            .unwrap_or("gemini-4-hydrogen-medium")
            .to_string();

        let mut base_families = Vec::new();
        if let Some(opts) = session_res
            .pointer("/configOptions")
            .and_then(Value::as_array)
        {
            for opt in opts {
                if opt.get("id").and_then(Value::as_str) == Some("model")
                    && let Some(values) = opt.get("options").and_then(Value::as_array)
                {
                    for item in values {
                        if let (Some(val), Some(name)) = (
                            item.get("value").and_then(Value::as_str),
                            item.get("name").and_then(Value::as_str),
                        ) && !available_models.iter().any(|m| m.model_id == val)
                        {
                            base_families.push(AvailableModel {
                                model_id: val.to_string(),
                                name: name.to_string(),
                            });
                        }
                    }
                }
            }
        }

        let subscription_tier = session_res
            .pointer("/_meta/antigravity/tier/name")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        if !probe_session_id.is_empty() {
            let _ = self
                .rpc_call("session/close", json!({ "sessionId": probe_session_id }))
                .await;
        }

        Ok(CatalogSnapshot {
            agy_version,
            subscription_tier,
            default_model_id,
            available_models,
            base_families,
        })
    }
}

/// Ensures every ACP session is cancelled (if still active) and closed when dropped,
/// including when a streaming HTTP client disconnects early.
struct SessionLifecycleGuard {
    worker: Arc<AcpWorker>,
    session_id: String,
    finished: bool,
}

impl SessionLifecycleGuard {
    fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for SessionLifecycleGuard {
    fn drop(&mut self) {
        self.worker
            .session_listeners
            .lock()
            .unwrap()
            .remove(&self.session_id);
        if !self.finished {
            self.worker
                .send_notification("session/cancel", json!({ "sessionId": self.session_id }));
        }
        self.worker
            .send_fire_and_forget_rpc("session/close", json!({ "sessionId": self.session_id }));
    }
}

pub struct AcpPool {
    agy_bin: String,
    workspace_dir: PathBuf,
    enable_agent_tools: bool,
    request_timeout: Option<Duration>,
    slots: Vec<tokio::sync::Mutex<Option<Arc<AcpWorker>>>>,
    rr_index: AtomicUsize,
    active_requests: AtomicUsize,
    concurrency: Arc<Semaphore>,
    catalog: RwLock<Option<CatalogSnapshot>>,
}

impl AcpPool {
    pub async fn open_client_session(
        self: &Arc<Self>,
        model: &str,
        system: Option<String>,
        mcp: Value,
        concurrency: Arc<Semaphore>,
    ) -> Result<AcpClientSession, ApiError> {
        let worker = self.acquire_worker().await?;
        let mut params = json!({"cwd":self.workspace_dir, "mcpServers":[mcp]});
        if let Some(system) = system {
            params["_meta"] = json!({"antigravity":{"systemPrompt":{"append":system}}});
        }
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            worker.rpc_call("session/new", params),
        )
        .await
        .map_err(|_| ApiError::timeout("Timed out opening native client session"))??;
        let id = result["sessionId"]
            .as_str()
            .ok_or_else(|| ApiError::internal("Missing native session ID"))?
            .to_string();
        let session = AcpClientSession {
            guard: SessionLifecycleGuard {
                worker: worker.clone(),
                session_id: id.clone(),
                finished: false,
            },
            pool: self.clone(),
            concurrency,
        };
        worker.client_sessions.lock().unwrap().insert(id.clone());
        worker
            .rpc_call("session/set_model", json!({"sessionId":id,"modelId":model}))
            .await?;
        Ok(session)
    }

    pub fn new(
        agy_bin: String,
        runtime_dir: Option<PathBuf>,
        workers: usize,
        max_concurrent: usize,
        request_timeout: Option<Duration>,
        enable_agent_tools: bool,
    ) -> Arc<Self> {
        let workspace_dir = runtime_dir.unwrap_or_else(|| {
            std::env::temp_dir().join(format!("agyproxy-runtime-{}", std::process::id()))
        });
        let worker_count = workers.max(1);
        let mut slots = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            slots.push(tokio::sync::Mutex::new(None));
        }
        Arc::new(Self {
            agy_bin,
            workspace_dir,
            enable_agent_tools,
            request_timeout,
            slots,
            rr_index: AtomicUsize::new(0),
            active_requests: AtomicUsize::new(0),
            concurrency: Arc::new(Semaphore::new(max_concurrent.max(1))),
            catalog: RwLock::new(None),
        })
    }

    pub fn active_requests(&self) -> usize {
        self.active_requests.load(Ordering::Relaxed)
    }

    /// Warms up the first worker and populates the live subscription model catalog.
    pub async fn warmup(&self) -> Result<CatalogSnapshot, ApiError> {
        let _ = self.acquire_worker().await?;
        self.catalog_snapshot().await
    }

    pub async fn catalog_snapshot(&self) -> Result<CatalogSnapshot, ApiError> {
        if let Some(existing) = self.catalog.read().await.clone() {
            return Ok(existing);
        }
        let _ = self.acquire_worker().await?;
        self.catalog
            .read()
            .await
            .clone()
            .ok_or_else(|| ApiError::internal("Model catalog unavailable after ACP initialization"))
    }

    async fn acquire_worker(&self) -> Result<Arc<AcpWorker>, ApiError> {
        let idx = self.rr_index.fetch_add(1, Ordering::Relaxed) % self.slots.len();
        let mut slot = self.slots[idx].lock().await;
        if let Some(existing) = slot.as_ref()
            && existing.is_alive()
        {
            return Ok(Arc::clone(existing));
        }

        info!("Spawning warm `agy acp` worker #{idx}...");
        let (worker, snapshot) = AcpWorker::spawn(
            &self.agy_bin,
            self.workspace_dir.clone(),
            self.enable_agent_tools,
        )
        .await?;
        info!(
            version = %snapshot.agy_version,
            tier = %snapshot.subscription_tier.as_deref().unwrap_or("Authenticated"),
            models = snapshot.available_models.len(),
            "ACP worker #{idx} ready"
        );
        *self.catalog.write().await = Some(snapshot);
        *slot = Some(Arc::clone(&worker));
        Ok(worker)
    }

    /// Starts a streaming prompt turn in an isolated ACP session.
    /// Dropping the returned `mpsc::Receiver` automatically cancels the in-flight turn
    /// and closes the session in `agy acp`.
    pub async fn start_prompt_stream(
        self: &Arc<Self>,
        model_id: String,
        system_prompt: Option<String>,
        prompt_blocks: Vec<AcpContentBlock>,
    ) -> Result<mpsc::Receiver<AcpStreamEvent>, ApiError> {
        let permit = Arc::clone(&self.concurrency)
            .try_acquire_owned()
            .map_err(|_| {
                let mut error = ApiError::overloaded(
                    "Maximum concurrent requests reached on agyproxy; retry shortly.",
                );
                error.code = Some("proxy_concurrency_limit");
                error
            })?;

        let worker = self.acquire_worker().await?;

        let mut new_params = json!({
            "cwd": self.workspace_dir,
            "mcpServers": [],
        });
        if let Some(sys) = system_prompt.as_deref().filter(|s| !s.trim().is_empty()) {
            new_params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": {
                        "append": sys
                    }
                }
            });
        }

        let session_res = worker.rpc_call("session/new", new_params).await?;
        let session_id = session_res
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::internal("`session/new` did not return a sessionId"))?
            .to_string();

        let mut guard = SessionLifecycleGuard {
            worker: Arc::clone(&worker),
            session_id: session_id.clone(),
            finished: false,
        };

        worker
            .rpc_call(
                "session/set_model",
                json!({
                    "sessionId": session_id,
                    "modelId": model_id,
                }),
            )
            .await?;

        let (unbounded_tx, mut unbounded_rx) = mpsc::unbounded_channel::<AcpStreamEvent>();
        worker
            .session_listeners
            .lock()
            .unwrap()
            .insert(session_id.clone(), unbounded_tx.clone());

        let (out_tx, out_rx) = mpsc::channel::<AcpStreamEvent>(128);
        let pool = Arc::clone(self);
        let timeout = self.request_timeout;

        pool.active_requests.fetch_add(1, Ordering::Relaxed);

        tokio::spawn(async move {
            let _permit = permit;
            let _active_guard = ActiveCounterGuard(&pool.active_requests);

            let prompt_val = serde_json::to_value(&prompt_blocks).unwrap_or_else(|_| json!([]));
            let prompt_rpc = worker.rpc_call(
                "session/prompt",
                json!({
                    "sessionId": guard.session_id,
                    "prompt": prompt_val,
                }),
            );
            tokio::pin!(prompt_rpc);

            let deadline = timeout.map(|d| tokio::time::Instant::now() + d);

            loop {
                tokio::select! {
                    biased;

                    // If the downstream HTTP handler or SSE stream dropped `out_rx`,
                    // abort immediately so `guard` cancels & closes the ACP session!
                    _ = out_tx.closed() => {
                        debug!(session_id = %guard.session_id, "Downstream client disconnected; cancelling ACP turn");
                        return;
                    }

                    maybe_ev = unbounded_rx.recv() => {
                        if let Some(ev) = maybe_ev
                            && out_tx.send(ev).await.is_err() {
                                return;
                            }
                    }

                    res = &mut prompt_rpc => {
                        // Drain any remaining buffered chunk notifications that arrived right before `result`
                        while let Ok(ev) = unbounded_rx.try_recv() {
                            if out_tx.send(ev).await.is_err() {
                                return;
                            }
                        }
                        guard.mark_finished();
                        match res {
                            Ok(val) => {
                                let stop_reason = val
                                    .get("stopReason")
                                    .and_then(Value::as_str)
                                    .unwrap_or("end_turn")
                                    .to_string();
                                let usage: AcpUsage = val
                                    .get("usage")
                                    .cloned()
                                    .and_then(|u| serde_json::from_value(u).ok())
                                    .unwrap_or_default();
                                let _ = out_tx.send(AcpStreamEvent::Completed { stop_reason, usage: usage.into() }).await;
                            }
                            Err(err) => {
                                let _ = out_tx.send(AcpStreamEvent::Error(err)).await;
                            }
                        }
                        return;
                    }

                    _ = async {
                        match deadline {
                            Some(instant) => tokio::time::sleep_until(instant).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        let _ = out_tx
                            .send(AcpStreamEvent::Error(ApiError::timeout(
                                "Antigravity model turn timed out",
                            )))
                            .await;
                        return;
                    }
                }
            }
        });

        Ok(out_rx)
    }
}

/// The CLI owns the native conversation. A tool continuation keeps its prompt RPC open.
pub struct AcpClientSession {
    guard: SessionLifecycleGuard,
    pool: Arc<AcpPool>,
    concurrency: Arc<Semaphore>,
}

impl AcpClientSession {
    pub fn id(&self) -> &str {
        &self.guard.session_id
    }
    pub async fn prompt(
        &self,
        blocks: Vec<AcpContentBlock>,
    ) -> Result<mpsc::Receiver<AcpStreamEvent>, ApiError> {
        let permit = self.concurrency.clone().try_acquire_owned().map_err(|_| {
            let mut error =
                ApiError::overloaded("Maximum concurrent native turns reached; retry shortly.");
            error.code = Some("proxy_concurrency_limit");
            error
        })?;
        let worker = self.guard.worker.clone();
        let id = self.guard.session_id.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        worker
            .session_listeners
            .lock()
            .unwrap()
            .insert(id.clone(), events_tx);
        let (tx, rx) = mpsc::channel(128);
        let pool = self.pool.clone();
        pool.active_requests.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            let _permit = permit;
            let _active = ActiveCounterGuard(&pool.active_requests);
            let rpc = worker.rpc_call("session/prompt", json!({"sessionId":id,"prompt":blocks}));
            tokio::pin!(rpc);
            loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => {
                        worker.send_notification("session/cancel", json!({"sessionId":id}));
                        break;
                    }
                    event = events_rx.recv() => {
                        if let Some(event) = event && tx.send(event).await.is_err() { break; }
                    }
                    result = &mut rpc => {
                        while let Ok(event) = events_rx.try_recv() {
                            if tx.send(event).await.is_err() { break; }
                        }
                        let event = match result {
                            Ok(value) => AcpStreamEvent::Completed {
                                stop_reason:value["stopReason"].as_str().unwrap_or("end_turn").to_string(),
                                usage:serde_json::from_value::<AcpUsage>(value["usage"].clone()).unwrap_or_default().into(),
                            },
                            Err(error) => AcpStreamEvent::Error(error),
                        };
                        worker.session_listeners.lock().unwrap().remove(&id);
                        let _ = tx.send(event).await;
                        return;
                    }
                }
            }
            worker.session_listeners.lock().unwrap().remove(&id);
        });
        Ok(rx)
    }
}

impl Drop for AcpClientSession {
    fn drop(&mut self) {
        self.guard
            .worker
            .client_sessions
            .lock()
            .unwrap()
            .remove(&self.guard.session_id);
    }
}

struct ActiveCounterGuard<'a>(&'a AtomicUsize);

impl Drop for ActiveCounterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

async fn ensure_runtime_workspace(workspace_dir: &Path) -> Result<(), ApiError> {
    let agents_dir = workspace_dir.join(".agents").join("agents");
    tokio::fs::create_dir_all(&agents_dir)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to create runtime workspace: {e}")))?;
    let profile_path = agents_dir.join(format!("{AGENT_PROFILE_NAME}.md"));
    tokio::fs::write(&profile_path, AGENT_PROFILE_MARKDOWN)
        .await
        .map_err(|e| ApiError::internal(format!("Failed to write runtime agent profile: {e}")))?;
    Ok(())
}
