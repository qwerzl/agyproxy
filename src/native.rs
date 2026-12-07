//! Stateful ACP conversations with client functions executed through native MCP calls.
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};

use crate::accounts::AccountPool;
use crate::acp::{AcpClientSession, AcpContentBlock, AcpStreamEvent};
use crate::error::ApiError;
use crate::openai::{ChatCompletionRequest, ChatMessage, FunctionCall, ToolCall};
use crate::translate::{append_message_blocks, extract_text_only, generate_id};

const IDLE_TTL: Duration = Duration::from_secs(3600);
const MAX_SESSIONS: usize = 32;
const MAX_RESULT_BYTES: usize = 256 * 1024 * 1024;

type Hash = [u8; 32];
fn hash(value: &impl serde::Serialize) -> Hash {
    Sha256::digest(serde_json::to_vec(value).expect("JSON values are serializable")).into()
}

#[derive(Clone)]
enum Atom {
    User(Vec<AcpContentBlock>),
    Assistant(String),
    Call(ToolCall),
    Result(String, String),
}

impl Atom {
    fn hash(&self) -> Hash {
        hash(&match self {
            Self::User(blocks) => json!(["user", blocks]),
            Self::Assistant(text) => json!(["assistant", text.trim()]),
            Self::Call(call) => json!([
                "call",
                call.id,
                call.function.name,
                serde_json::from_str::<Value>(&call.function.arguments)
                    .unwrap_or(Value::String(call.function.arguments.clone()))
            ]),
            Self::Result(id, text) => json!(["result", id, text]),
        })
    }
}

fn atoms(messages: &[ChatMessage]) -> Result<Vec<Atom>, ApiError> {
    let mut result = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "system" | "developer" => continue,
            "user" => {
                let mut blocks = Vec::new();
                append_message_blocks(message, &mut blocks)?;
                result.push(Atom::User(blocks));
            }
            "assistant" => {
                let text = extract_text_only(message);
                if !text.trim().is_empty() {
                    result.push(Atom::Assistant(text));
                }
                result.extend(message.tool_calls.iter().flatten().cloned().map(Atom::Call));
            }
            "tool" => result.push(Atom::Result(
                message
                    .tool_call_id
                    .clone()
                    .ok_or_else(|| ApiError::bad_request("Tool result requires tool_call_id"))?,
                extract_text_only(message),
            )),
            _ => {
                return Err(ApiError::bad_request(
                    "Unsupported native conversation role",
                ));
            }
        }
    }
    Ok(result)
}

struct Batch {
    calls: Vec<ToolCall>,
    respond: oneshot::Sender<Value>,
}

#[derive(Default)]
struct Results {
    values: HashMap<String, String>,
    bytes: usize,
    budget: Arc<AtomicUsize>,
}
impl Results {
    // Each new value is private to this bridge. Charge it before making it readable.
    fn insert_all(&mut self, entries: Vec<(String, String)>) -> Result<(), ApiError> {
        let bytes = entries
            .iter()
            .map(|(id, value)| id.len() + value.len())
            .sum::<usize>();
        if self.bytes + bytes > 32 * 1024 * 1024
            || self
                .budget
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(bytes)
                        .filter(|next| *next <= MAX_RESULT_BYTES)
                })
                .is_err()
        {
            return Err(ApiError::overloaded(
                "Tool history exceeds the proxy storage limit",
            ));
        }
        self.bytes += bytes;
        self.values.extend(entries);
        Ok(())
    }
}

fn readable(id: String, value: String, cache: &mut Vec<(String, String)>, inline: bool) -> Value {
    if inline {
        json!({"output":value})
    } else {
        let reference = json!({"call_id":id,"bytes":value.len(),"read_with":"read_result"});
        cache.push((id, value));
        reference
    }
}

// Keep the native response small enough for the CLI preview. Retain the exact
// bytes separately so a preview never changes what read_result can return.
fn batch_records(
    batch: &Batch,
    outputs: &HashMap<&str, &str>,
    cache: &mut Vec<(String, String)>,
) -> Vec<Value> {
    let mut remaining = 4000;
    let mut sizes: Vec<_> = outputs.iter().map(|(&id, text)| (text.len(), id)).collect();
    sizes.sort_unstable();
    let mut inline = HashSet::new();
    for (size, id) in sizes {
        if size > remaining {
            break;
        }
        remaining -= size;
        inline.insert(id);
    }
    let referenced = outputs.len() - inline.len();
    let preview = remaining.checked_div(referenced).unwrap_or(0).min(1800);
    batch
        .calls
        .iter()
        .map(|call| {
            let text = outputs[call.id.as_str()];
            let mut record = readable(
                call.id.clone(),
                text.to_owned(),
                cache,
                inline.contains(call.id.as_str()),
            );
            record["call_id"] = json!(call.id);
            record["name"] = json!(call.function.name);
            if !inline.contains(call.id.as_str()) && preview >= 16 {
                let head = text.floor_char_boundary(preview / 2);
                let tail = text.ceil_char_boundary(text.len() - preview / 2);
                record["first_text"] = json!(&text[..head]);
                record["last_text"] = json!(&text[tail..]);
            }
            record
        })
        .collect()
}

fn result_page(id: &str, text: &str, offset: u64, query: Option<&str>) -> Value {
    let offset = text.floor_char_boundary(offset.min(text.len() as u64) as usize);
    let matched = query.and_then(|q| text[offset..].find(q).map(|i| i + offset));
    if query.is_some() && matched.is_none() {
        return json!({"call_id":id,"found":false,"total_bytes":text.len()});
    }
    let start = matched.map_or(offset, |pos| {
        text.floor_char_boundary(pos.saturating_sub(512))
    });
    let end = text.floor_char_boundary((start + 4000).min(text.len()));
    let mut page = json!({"call_id":id,"offset":start,"next_offset":(end < text.len()).then_some(end),"total_bytes":text.len(),"output":&text[start..end]});
    if let (Some(pos), Some(q)) = (matched, query) {
        page["found"] = json!(true);
        page["match_offset"] = json!(pos);
        page["next_search_offset"] = json!(pos + q.len());
    }
    page
}

impl Drop for Results {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

struct McpState {
    token: String,
    names: Vec<String>,
    allowed: Mutex<HashSet<String>>,
    calls: mpsc::Sender<Batch>,
    results: Mutex<Results>,
}

async fn mcp(
    State(state): State<Arc<McpState>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    if !headers
        .get("authorization")
        .is_some_and(|h| crate::server::constant_time_eq(h.as_bytes(), state.token.as_bytes()))
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(id) = request.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = &request["params"];
    let outcome: Result<Value, String> = match request["method"].as_str().unwrap_or("") {
        "initialize" => Ok(
            json!({"protocolVersion":params["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"agyproxy-client","version":"1"}}),
        ),
        "tools/list" => Ok(json!({"tools":[
            {"name":"call_tools","description":"Execute client functions. Put independent calls in one batch and wait for their real results.","inputSchema":{
                "type":"object","properties":{"calls":{"type":"array","minItems":1,"maxItems":32,"items":{
                    "type":"object","properties":{"name":{"type":"string","enum":state.names},"arguments":{"type":"object"}},"required":["name","arguments"],"additionalProperties":false
                }}},"required":["calls"],"additionalProperties":false}},
            {"name":"read_result","description":"Read a retained result or history. Supply query to jump directly to a literal match with context. For another match pass next_search_offset as offset. Without query, read the page at byte offset.","inputSchema":{
                "type":"object","properties":{"call_id":{"type":"string"},"offset":{"type":"integer","minimum":0},"query":{"type":"string","minLength":1,"maxLength":512}},"required":["call_id"],"additionalProperties":false}}
        ]})),
        "tools/call" if params["name"] == "call_tools" => {
            let items = params["arguments"]["calls"].as_array();
            if let Some(items) = items.filter(|items| !items.is_empty() && items.len() <= 32) {
                let mut calls = Vec::new();
                for item in items {
                    let name = item["name"].as_str().unwrap_or("");
                    if !state.allowed.lock().unwrap().contains(name)
                        || !item["arguments"].is_object()
                    {
                        break;
                    }
                    calls.push(ToolCall {
                        id: generate_id("call"),
                        call_type: "function".into(),
                        function: FunctionCall {
                            name: name.into(),
                            arguments: item["arguments"].to_string(),
                        },
                    });
                }
                if calls.len() != items.len() {
                    Err("Unknown client function or invalid arguments".into())
                } else {
                    let (tx, rx) = oneshot::channel();
                    if state
                        .calls
                        .send(Batch { calls, respond: tx })
                        .await
                        .is_err()
                    {
                        Err("Client conversation closed".into())
                    } else {
                        rx.await.map_err(|_| "Client conversation cancelled".into())
                    }
                }
            } else {
                Err("call_tools requires 1 to 32 calls".into())
            }
        }
        "tools/call" if params["name"] == "read_result" => {
            let results = state.results.lock().unwrap();
            let id = params["arguments"]["call_id"].as_str().unwrap_or("");
            match results.values.get(id) {
                None => Err("Unknown result in this conversation".into()),
                Some(text) => {
                    let args = &params["arguments"];
                    let query = args.get("query").and_then(Value::as_str);
                    if args.get("query").is_some()
                        && !query.is_some_and(|q| {
                            !q.is_empty() && q.len() <= 2048 && q.chars().count() <= 512
                        })
                    {
                        Err("Provide a nonempty literal query of up to 512 characters".into())
                    } else {
                        let page =
                            result_page(id, text, args["offset"].as_u64().unwrap_or(0), query);
                        Ok(json!({"content":[{"type":"text","text":page.to_string()}]}))
                    }
                }
            }
        }
        "ping" => Ok(json!({})),
        _ => Err("Unsupported MCP method".into()),
    };
    let response = match outcome {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(message) => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":message}}),
    };
    Json(response).into_response()
}

struct Bridge {
    state: Arc<McpState>,
    calls: mpsc::Receiver<Batch>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Bridge {
    async fn new(
        names: Vec<String>,
        allowed: HashSet<String>,
        budget: Arc<AtomicUsize>,
    ) -> Result<(Self, Value), ApiError> {
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(|e| ApiError::internal(e.to_string()))?;
        let token = format!(
            "Bearer {}",
            random
                .iter()
                .map(|v| format!("{v:02x}"))
                .collect::<String>()
        );
        let (tx, rx) = mpsc::channel(1);
        let state = Arc::new(McpState {
            token: token.clone(),
            names,
            allowed: Mutex::new(allowed),
            calls: tx,
            results: Mutex::new(Results {
                budget,
                values: HashMap::new(),
                bytes: 0,
            }),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let addr = listener
            .local_addr()
            .map_err(|e| ApiError::internal(e.to_string()))?;
        let app = Router::new()
            .route("/mcp", post(mcp))
            .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let spec = json!({"type":"http","name":"client","url":format!("http://{addr}/mcp"),"headers":[{"name":"Authorization","value":token}]});
        Ok((
            Self {
                state,
                calls: rx,
                task,
            },
            spec,
        ))
    }

    // A client can send a complete transcript originating on another worker or
    // provider. Seed only from the HTTP request, never another cached session.
    fn restore(&self, history: &[Atom]) -> Result<Vec<AcpContentBlock>, ApiError> {
        let last_event = history
            .iter()
            .rposition(|a| !matches!(a, Atom::User(_)))
            .unwrap();
        let mut cache = Vec::new();
        let mut records = Vec::new();
        let mut calls = HashSet::new();
        let mut completed = HashSet::new();
        for atom in &history[..=last_event] {
            let (role, value) = match atom {
                Atom::User(parts) => ("user", json!(parts)),
                Atom::Assistant(text) => ("assistant", json!(text)),
                Atom::Call(call) => {
                    if !calls.insert(&call.id) {
                        return Err(ApiError::bad_request(
                            "Duplicate historical function call ID",
                        ));
                    }
                    ("function_call", json!(call))
                }
                Atom::Result(id, text) => {
                    if !calls.contains(id) || !completed.insert(id) {
                        return Err(ApiError::bad_request(
                            "Unknown or duplicate historical tool result ID",
                        ));
                    }
                    let data = readable(
                        generate_id("history"),
                        text.clone(),
                        &mut cache,
                        text.len() < 1500,
                    );
                    records.push(json!({"role":"function_call_output","call_id":id,"data":data}));
                    continue;
                }
            };
            let data = value.to_string();
            let inline = data.len() < 1500;
            records.push(json!({"role":role,"data":readable(generate_id("history"), data, &mut cache, inline)}));
        }
        if calls.len() != completed.len() {
            return Err(ApiError::bad_request("Missing historical tool results"));
        }
        let manifest = serde_json::to_string(&records).unwrap();
        let reference = generate_id("history");
        cache.push((reference.clone(), manifest));
        self.state.results.lock().unwrap().insert_all(cache)?;
        let mut blocks = vec![AcpContentBlock::Text {
            text: format!(
                "Resume the supplied conversation. Read its ordered history using client.read_result with call_id {reference}, starting at offset 0. Use query to locate relevant entries and referenced content. Read sequential pages only when necessary. Previous function calls have already finished. Use their recorded outputs. Continue from the latest user request."
            ),
        }];
        for atom in &history[last_event + 1..] {
            if let Atom::User(parts) = atom {
                blocks.extend(parts.clone());
            }
        }
        Ok(blocks)
    }

    fn outputs(&self, batch: &Batch, suffix: &[Atom]) -> Result<Value, ApiError> {
        let mut outputs = HashMap::new();
        let mut updates = Vec::new();
        let mut cache = Vec::new();
        for atom in suffix {
            match atom {
                Atom::Result(id, text) => {
                    if outputs.insert(id.as_str(), text.as_str()).is_some() {
                        return Err(ApiError::bad_request("Duplicate tool result ID"));
                    }
                }
                Atom::User(parts) => {
                    let data = serde_json::to_string(parts).unwrap();
                    let inline = data.len() < 1500;
                    updates.push(readable(generate_id("user"), data, &mut cache, inline));
                }
                _ => {
                    return Err(ApiError::bad_request(
                        "Unexpected assistant event after pending client functions",
                    ));
                }
            }
        }
        if outputs.len() != batch.calls.len()
            || batch
                .calls
                .iter()
                .any(|c| !outputs.contains_key(c.id.as_str()))
        {
            return Err(ApiError::bad_request(
                "Tool results must match every pending call ID exactly once",
            ));
        }
        let results = batch_records(batch, &outputs, &mut cache);
        self.state.results.lock().unwrap().insert_all(cache)?;
        Ok(
            json!({"content":[{"type":"text","text":json!({"results":results,"user_messages":updates}).to_string()}]}),
        )
    }
}

struct Conversation {
    usage: crate::token_usage::SessionUsage,
    account_name: String,
    session: AcpClientSession,
    bridge: Bridge,
    stream: Option<mpsc::Receiver<AcpStreamEvent>>,
    pending: Option<Batch>,
}
struct Entry {
    config: Hash,
    history: Mutex<Vec<Hash>>,
    used: Mutex<Instant>,
    valid: AtomicBool,
    conversation: Arc<tokio::sync::Mutex<Conversation>>,
}
pub struct NativeStore {
    entries: Mutex<Vec<Arc<Entry>>>,
    result_bytes: Arc<AtomicUsize>,
}
impl NativeStore {
    pub fn new() -> Arc<Self> {
        let store = Arc::new(Self {
            entries: Mutex::new(Vec::new()),
            result_bytes: Arc::new(AtomicUsize::new(0)),
        });
        let weak = Arc::downgrade(&store);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let Some(store) = weak.upgrade() else {
                    break;
                };
                store.entries.lock().unwrap().retain(|entry| {
                    entry.valid.load(Ordering::Relaxed)
                        && (entry.used.lock().unwrap().elapsed() < IDLE_TTL
                            || entry.conversation.try_lock().is_err())
                });
            }
        });
        store
    }

    pub async fn start(
        self: &Arc<Self>,
        accounts: &Arc<AccountPool>,
        scope: &str,
        model: &str,
        request: &ChatCompletionRequest,
        system: Option<String>,
        request_id: &str,
    ) -> Result<mpsc::Receiver<AcpStreamEvent>, ApiError> {
        let input = atoms(&request.messages)?;
        let hashes: Vec<_> = input.iter().map(Atom::hash).collect();
        let tools = request.tools.clone().unwrap_or_default();
        let names: Vec<_> = tools.iter().map(|t| t.function.name.clone()).collect();
        let allowed = match request.tool_choice.as_ref() {
            None => names.iter().cloned().collect(),
            Some(Value::String(choice)) if choice == "auto" || choice == "required" => {
                names.iter().cloned().collect()
            }
            Some(Value::String(choice)) if choice == "none" => HashSet::new(),
            Some(choice)
                if choice["type"] == "function"
                    && names.iter().any(|n| choice["function"]["name"] == *n) =>
            {
                HashSet::from([choice["function"]["name"].as_str().unwrap().to_string()])
            }
            _ => {
                return Err(ApiError::bad_request(
                    "Invalid tool_choice for native client functions",
                ));
            }
        };
        if tools.len() > 128
            || names.iter().collect::<HashSet<_>>().len() != names.len()
            || tools.iter().any(|t| {
                t.tool_type != "function"
                    || t.function.name.is_empty()
                    || t.function.name.len() > 64
                    || !t
                        .function
                        .name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            })
        {
            return Err(ApiError::bad_request(
                "Provide at most 128 functions with unique names of 1 to 64 ASCII letters, digits, underscores or hyphens",
            ));
        }
        if request.stop.is_some() {
            return Err(ApiError::bad_request(
                "stop sequences are not supported for native client-tool conversations",
            ));
        }
        let config = hash(&json!([scope, model, system, tools]));
        let entry = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.config == config && e.valid.load(Ordering::Relaxed))
            .filter_map(|e| {
                let history = e.history.lock().unwrap();
                (!history.is_empty()
                    && hashes.starts_with(&history)
                    && hashes.len() > history.len())
                .then(|| (history.len(), e.clone()))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, e)| e);
        let mut restored = None;
        let entry = match entry {
            Some(entry) => entry,
            None => {
                if input.is_empty() {
                    return Err(ApiError::bad_request("A user message is required"));
                }
                let (bridge, spec) =
                    Bridge::new(names, allowed.clone(), self.result_bytes.clone()).await?;
                if input.iter().any(|a| !matches!(a, Atom::User(_))) {
                    restored = Some(bridge.restore(&input)?);
                }
                let instructions = format!(
                    "{}\n\nClient functions are executed through MCP client.call_tools. Send independent calls together in its calls array. Never print or simulate a tool call or result. Wait for actual results. The user_messages field of a batch contains additional user messages supplied alongside completed results, in order. Apply those updates before continuing. Long results include first_text and last_text previews. Use these if sufficient, or call client.read_result with call_id and a literal query to jump to the relevant passage. The complete content remains available by byte offset. Function definitions:\n{}",
                    system.unwrap_or_default(),
                    serde_json::to_string(&tools).unwrap()
                );
                let (session, account_name, usage) = accounts
                    .open_client_session(model, Some(instructions), spec)
                    .await?;
                let entry = Arc::new(Entry {
                    config,
                    history: Mutex::new(Vec::new()),
                    used: Mutex::new(Instant::now()),
                    valid: AtomicBool::new(true),
                    conversation: Arc::new(tokio::sync::Mutex::new(Conversation {
                        usage,
                        account_name,
                        session,
                        bridge,
                        stream: None,
                        pending: None,
                    })),
                });
                let mut entries = self.entries.lock().unwrap();
                entries.retain(|e| {
                    e.valid.load(Ordering::Relaxed) && e.used.lock().unwrap().elapsed() < IDLE_TTL
                });
                if entries.len() >= MAX_SESSIONS {
                    return Err(ApiError::overloaded(
                        "Native conversation capacity reached. Retry after idle conversations expire.",
                    ));
                }
                entries.push(entry.clone());
                entry
            }
        };
        let mut conversation = entry.conversation.clone().try_lock_owned().map_err(|_| {
            let mut error = ApiError::bad_request(
                "Another request is already continuing this native conversation",
            );
            error.status = StatusCode::CONFLICT;
            error
        })?;
        let prefix = entry.history.lock().unwrap().len();
        if prefix > 0 && !hashes.starts_with(&entry.history.lock().unwrap()) {
            return Err(ApiError::bad_request(
                "Conversation advanced during this request",
            ));
        }
        let suffix = &input[prefix..];
        tracing::info!(
            request_id,
            native_session = conversation.session.id(),
            reused = prefix > 0,
            restored_history = restored.is_some(),
            retained_events = prefix,
            new_events = suffix.len(),
            pending_calls = conversation.pending.as_ref().map_or(0, |b| b.calls.len()),
            "Continuing native ACP conversation"
        );
        *conversation.bridge.state.allowed.lock().unwrap() = allowed;
        if let Some(batch) = conversation.pending.as_ref() {
            let results = conversation.bridge.outputs(batch, suffix)?;
            let batch = conversation.pending.take().unwrap();
            if batch.respond.send(results).is_err() {
                entry.valid.store(false, Ordering::Relaxed);
                conversation.stream = None;
                return Err(ApiError::timeout(
                    "Native tool call expired; start a new chat",
                ));
            }
        } else {
            let mut blocks = restored.unwrap_or_default();
            if blocks.is_empty() {
                for atom in suffix {
                    let Atom::User(parts) = atom else {
                        return Err(ApiError::bad_request("Expected a new user turn"));
                    };
                    blocks.extend(parts.clone());
                }
            }
            if let Some(choice) = request
                .tool_choice
                .as_ref()
                .filter(|c| **c != json!("auto"))
            {
                blocks.push(AcpContentBlock::Text {text:format!("Client tool policy for this request: {choice}. Use call_tools for permitted functions; never simulate execution.")});
            }
            match conversation.session.prompt(blocks).await {
                Ok(stream) => conversation.stream = Some(stream),
                Err(error) => {
                    if prefix == 0 {
                        entry.valid.store(false, Ordering::Relaxed);
                    }
                    return Err(error);
                }
            }
        }
        *entry.used.lock().unwrap() = Instant::now();
        let timeout = accounts.request_timeout();
        let accounts = accounts.clone();
        let model = model.to_string();
        let request_id = request_id.to_string();
        let normalize_json = !request.stream
            && request
                .response_format
                .as_ref()
                .is_some_and(|f| matches!(f.format_type.as_str(), "json_object" | "json_schema"));
        let (tx, rx) = mpsc::channel(128);
        tokio::spawn(async move {
            let mut history = hashes;
            let mut text = String::new();
            let mut first_text = Some(String::new());
            let assistant_hash = |text: &str| {
                Atom::Assistant(if normalize_json {
                    crate::translate::strip_json_markdown_fences(text)
                } else {
                    text.to_string()
                })
                .hash()
            };
            let result = tokio::select! {
                biased;
                _ = tx.closed() => Err(ApiError::internal("Native client disconnected")),
                result = tokio::time::timeout(timeout, async {
                    loop {
                        let Conversation {bridge,stream,..} = &mut *conversation;
                        tokio::select! {
                            biased;
                            batch = bridge.calls.recv() => {
                                let batch = batch.ok_or_else(|| ApiError::internal("Native MCP bridge closed"))?;
                                tracing::info!(request_id, native_session = conversation.session.id(), client_calls = batch.calls.len(), "Native MCP requested client function batch");
                                if let Some(tail) = first_text.take().filter(|s| !s.is_empty()) {
                                    text.push_str(&tail);
                                    tx.send(AcpStreamEvent::TextDelta(tail)).await.map_err(|_|ApiError::internal("Client disconnected"))?;
                                }
                                if !text.trim().is_empty() { history.push(assistant_hash(&text)); }
                                history.extend(batch.calls.iter().cloned().map(Atom::Call).map(|a|a.hash()));
                                tx.send(AcpStreamEvent::ToolCalls(batch.calls.clone())).await.map_err(|_|ApiError::internal("Client disconnected"))?;
                                conversation.pending = Some(batch);
                                return Ok(AcpStreamEvent::Completed {stop_reason:"tool_calls".into(),usage:conversation.usage.boundary(None).await});
                            }
                            event = stream.as_mut().unwrap().recv() => {
                                match event {
                                    Some(AcpStreamEvent::Completed {stop_reason,usage}) => {
                                        if let Some(tail) = first_text.take().filter(|s| !s.is_empty()) {
                                            text.push_str(&tail);
                                            tx.send(AcpStreamEvent::TextDelta(tail)).await.map_err(|_|ApiError::internal("Client disconnected"))?;
                                        }
                                        if text.trim().is_empty() { return Err(ApiError::internal("Native turn ended without assistant text or client function calls")); }
                                        history.push(assistant_hash(&text));
                                        conversation.stream = None;
                                        let usage = conversation.usage.boundary(Some(&usage.aggregate)).await;
                                        return Ok(AcpStreamEvent::Completed {stop_reason,usage});
                                    }
                                    Some(AcpStreamEvent::Error(error)) => return Err(error),
                                    Some(mut event) => {
                                        if let AcpStreamEvent::TextDelta(delta) = &event {
                                            if let Some(pending) = first_text.as_mut() {
                                                pending.push_str(delta);
                                                let candidate = pending.trim_start_matches([' ', '\n', '\r', '\t', '⚠', '\u{fe0f}']);
                                                let denial = "This service has been disabled in this account";
                                                if candidate.starts_with(denial) { return Err(ApiError::account_disabled(pending.trim().to_string())); }
                                                if denial.starts_with(candidate) && pending.len() < 256 { continue; }
                                                event = AcpStreamEvent::TextDelta(first_text.take().unwrap());
                                            }
                                            if let AcpStreamEvent::TextDelta(delta) = &event { text.push_str(delta); }
                                        }
                                        tx.send(event).await.map_err(|_|ApiError::internal("Client disconnected"))?;
                                    }
                                    None => return Err(ApiError::internal("Native ACP stream closed without completion")),
                                }
                            }
                        }
                    }
                }) => result.unwrap_or_else(|_|Err(ApiError::timeout("Native model turn timed out"))),
            };
            let event = match result {
                Ok(event) => {
                    *entry.history.lock().unwrap() = history;
                    event
                }
                Err(error) => {
                    accounts
                        .report_native_error(&conversation.account_name, &model, &error)
                        .await;
                    entry.valid.store(false, Ordering::Relaxed);
                    conversation.stream = None;
                    conversation.pending = None;
                    AcpStreamEvent::Error(error)
                }
            };
            *entry.used.lock().unwrap() = Instant::now();
            drop(conversation);
            let _ = tx.send(event).await;
        });
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_query_jumps_across_pages_and_preserves_utf8() {
        let prefix = "文件".repeat(20_000);
        let text = format!("{prefix}目标一{prefix}目标二");
        let first = result_page("test", &text, 0, Some("目标"));
        assert_eq!(first["match_offset"], prefix.len());
        assert!(first["output"].as_str().unwrap().contains("目标一"));
        let second = result_page(
            "test",
            &text,
            first["next_search_offset"].as_u64().unwrap(),
            Some("目标"),
        );
        assert!(second["output"].as_str().unwrap().contains("目标二"));
        let missing = result_page(
            "test",
            &text,
            second["next_search_offset"].as_u64().unwrap(),
            Some("目标"),
        );
        assert_eq!(missing["found"], false);
    }

    #[test]
    fn mixed_batch_previews_preserve_small_results_and_budget() {
        let values = ["文件".repeat(1000), "ok".to_string(), "文件".repeat(1000)];
        let calls: Vec<_> = values
            .iter()
            .enumerate()
            .map(|(index, _)| ToolCall {
                id: index.to_string(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "lookup".into(),
                    arguments: "{}".into(),
                },
            })
            .collect();
        let (respond, _) = oneshot::channel();
        let batch = Batch { calls, respond };
        let outputs = batch
            .calls
            .iter()
            .zip(&values)
            .map(|(call, value)| (call.id.as_str(), value.as_str()))
            .collect();
        let mut cache = Vec::new();
        let records = batch_records(&batch, &outputs, &mut cache);
        assert_eq!(records[1]["output"], "ok");
        assert_eq!(cache.len(), 2);
        for (index, record) in [(0, &records[0]), (2, &records[2])] {
            assert!(values[index].starts_with(record["first_text"].as_str().unwrap()));
            assert!(values[index].ends_with(record["last_text"].as_str().unwrap()));
        }
    }
}
