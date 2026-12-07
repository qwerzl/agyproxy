use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::acp::{AcpContentBlock, AcpUsage, CatalogSnapshot};
use crate::error::ApiError;
use crate::openai::{
    ChatMessage, CompletionTokensDetails, ContentPart, FunctionCall, FunctionCallDelta,
    MessageContent, OpenAiUsage, PromptTokensDetails, ResponseFormat, ToolCall, ToolCallDelta,
    ToolDefinition,
};

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub const TOOL_OPEN_TAG: &str = "<tool_call>";
pub const TOOL_CLOSE_TAG: &str = "</tool_call>";

pub fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn generate_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos:x}{seq:04x}")
}

pub fn convert_usage(u: &AcpUsage) -> Option<OpenAiUsage> {
    let prompt_tokens = u.prompt_tokens();
    let completion_tokens = u.output_tokens;
    let total_tokens = if u.total_tokens > 0 {
        u.total_tokens
    } else {
        prompt_tokens + completion_tokens
    };

    (total_tokens > 0).then(|| OpenAiUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        prompt_tokens_details: Some(PromptTokensDetails {
            cached_tokens: u.cached_read_tokens,
        }),
        completion_tokens_details: u
            .thought_tokens
            .map(|reasoning_tokens| CompletionTokensDetails { reasoning_tokens }),
    })
}

pub fn map_stop_reason(acp_reason: &str, has_tool_calls: bool, hit_stop_seq: bool) -> &'static str {
    if has_tool_calls {
        "tool_calls"
    } else if hit_stop_seq {
        "stop"
    } else {
        match acp_reason {
            "max_tokens" | "length" => "length",
            "refusal" | "content_filter" => "content_filter",
            _ => "stop",
        }
    }
}

// ============================================================================
// Model Resolution
// ============================================================================

pub fn normalize_effort(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" | "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" => Some("high"),
        "xhigh" | "extra" | "max" => Some("xhigh"),
        _ => None,
    }
}

fn strip_known_effort_suffix(slug: &str) -> &str {
    for suffix in ["-xhigh", "-high", "-medium", "-low"] {
        if let Some(stem) = slug.strip_suffix(suffix) {
            return stem;
        }
    }
    slug
}

fn pick_with_effort(
    base: &str,
    effort: Option<&str>,
    available: &[crate::acp::AvailableModel],
) -> Option<String> {
    let prefer_order: &[&str] = match effort {
        Some("low") => &["low", "medium", "high", "xhigh"],
        Some("medium") => &["medium", "high", "low", "xhigh"],
        Some("high") => &["high", "xhigh", "medium", "low"],
        Some("xhigh") => &["xhigh", "high", "medium", "low"],
        _ => &["high", "medium", "xhigh", "low"],
    };

    for lvl in prefer_order {
        let candidate = format!("{base}-{lvl}");
        if let Some(found) = available
            .iter()
            .find(|m| m.model_id.eq_ignore_ascii_case(&candidate))
        {
            return Some(found.model_id.clone());
        }
    }

    available
        .iter()
        .find(|m| m.model_id.eq_ignore_ascii_case(base))
        .map(|m| m.model_id.clone())
}

pub fn resolve_model(
    requested: &str,
    reasoning_effort: Option<&str>,
    catalog: &CatalogSnapshot,
    configured_default: Option<&str>,
    strict_models: bool,
) -> Result<String, ApiError> {
    let effort = reasoning_effort.and_then(normalize_effort);
    let trimmed = requested.trim();
    let fallback_default = configured_default
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&catalog.default_model_id);

    // 1. Empty / "default" / "auto"
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        if effort.is_some() {
            let base = strip_known_effort_suffix(fallback_default);
            if let Some(picked) = pick_with_effort(base, effort, &catalog.available_models) {
                return Ok(picked);
            }
        }
        return Ok(fallback_default.to_string());
    }

    // Normalize dots in Claude slugs (`claude-sonnet-5.5` -> `claude-sonnet-5-5`)
    let normalized_claude = if trimmed.to_ascii_lowercase().starts_with("claude-") {
        trimmed.replace('.', "-")
    } else {
        trimmed.to_string()
    };

    // 2. Exact match against `availableModels` ID or display name
    if let Some(exact) = catalog.available_models.iter().find(|m| {
        m.model_id.eq_ignore_ascii_case(trimmed)
            || m.model_id.eq_ignore_ascii_case(&normalized_claude)
            || m.name.eq_ignore_ascii_case(trimmed)
    }) {
        // If explicit `reasoning_effort` was also supplied and user passed a family or variant, try applying effort
        if effort.is_some() {
            let base = strip_known_effort_suffix(&exact.model_id);
            if (base != exact.model_id || catalog.base_families.iter().any(|b| b.model_id == base))
                && let Some(picked) = pick_with_effort(base, effort, &catalog.available_models)
            {
                return Ok(picked);
            }
        }
        return Ok(exact.model_id.clone());
    }

    // 3. Base family match (e.g. `gemini-4-carbon`, `gemini-4-neon`, `claude-opus-5-5`, `orchestrator`)
    if trimmed.eq_ignore_ascii_case("orchestrator") {
        for candidate in [
            "gemini-pro-orchestrator-neon",
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-argon",
        ] {
            if let Some(m) = catalog
                .available_models
                .iter()
                .find(|m| m.model_id.eq_ignore_ascii_case(candidate))
            {
                return Ok(m.model_id.clone());
            }
        }
    }

    for candidate_base in [trimmed, normalized_claude.as_str()] {
        if let Some(picked) = pick_with_effort(candidate_base, effort, &catalog.available_models) {
            return Ok(picked);
        }
    }

    // 4. OpenAI client alias compatibility (unless `--strict-models` is enabled)
    if !strict_models {
        let lower = trimmed.to_ascii_lowercase();
        let is_fast_alias = matches!(
            lower.as_str(),
            "gpt-4o-mini"
                | "gpt-4.1-mini"
                | "gpt-4.1-nano"
                | "gpt-3.5-turbo"
                | "gemini-flash"
                | "flash"
        );
        if is_fast_alias
            && let Some(fast) = pick_with_effort(
                "gemini-4-hydrogen",
                effort.or(Some("medium")),
                &catalog.available_models,
            )
        {
            return Ok(fast);
        }

        let is_claude_sonnet_alias = lower.starts_with("claude-") && lower.contains("sonnet");
        if is_claude_sonnet_alias
            && let Some(c) =
                pick_with_effort("claude-sonnet-5-5", effort, &catalog.available_models)
        {
            return Ok(c);
        }

        let is_claude_opus_alias = lower.starts_with("claude-") && lower.contains("opus");
        if is_claude_opus_alias
            && let Some(c) = pick_with_effort("claude-opus-5-5", effort, &catalog.available_models)
        {
            return Ok(c);
        }

        let is_flagship_openai_alias = lower.starts_with("gpt-4")
            || lower.starts_with("gpt-5")
            || lower == "o1"
            || lower.starts_with("o1-")
            || lower == "o3"
            || lower.starts_with("o3-")
            || lower.starts_with("o4-")
            || lower == "pro";
        if is_flagship_openai_alias {
            let base = strip_known_effort_suffix(fallback_default);
            if effort.is_some()
                && let Some(picked) = pick_with_effort(base, effort, &catalog.available_models)
            {
                return Ok(picked);
            }
            return Ok(fallback_default.to_string());
        }
    }

    Err(ApiError::model_not_found(trimmed))
}

// ============================================================================
// Prompt & Multimodal Translation
// ============================================================================

#[derive(Debug)]
pub struct PreparedPrompt {
    pub system_prompt: Option<String>,
    pub blocks: Vec<AcpContentBlock>,
    pub tools_enabled: bool,
    pub json_mode: bool,
}

pub fn prepare_chat_prompt(
    messages: &[ChatMessage],
    response_format: Option<&ResponseFormat>,
    tools: Option<&[ToolDefinition]>,
    tool_choice: Option<&Value>,
    max_tokens: Option<u32>,
) -> Result<PreparedPrompt, ApiError> {
    if messages.is_empty() {
        return Err(ApiError::bad_request("`messages` must not be empty"));
    }

    let mut system_sections: Vec<String> = Vec::new();
    let mut non_system_turns: Vec<&ChatMessage> = Vec::new();

    for msg in messages {
        match msg.role.as_str() {
            "system" | "developer" => {
                let txt = extract_text_only(msg);
                if !txt.trim().is_empty() {
                    system_sections.push(txt);
                }
            }
            _ => non_system_turns.push(msg),
        }
    }

    let tools_disallowed = tool_choice
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("none"));
    let active_tools = tools
        .filter(|t| !t.is_empty() && !tools_disallowed)
        .unwrap_or(&[]);
    let tools_enabled = !active_tools.is_empty();

    if tools_enabled {
        system_sections.push(build_tool_instructions(active_tools, tool_choice));
    }

    let mut json_mode = false;
    if let Some(rf) = response_format {
        match rf.format_type.as_str() {
            "json_object" => {
                json_mode = true;
                system_sections.push(
                    "IMPORTANT: Respond ONLY with a valid JSON object. Do not wrap the JSON in markdown code fences or add explanatory text.".to_string(),
                );
            }
            "json_schema" => {
                json_mode = true;
                let spec = rf.json_schema.as_ref();
                let header_meta = spec
                    .map(|s| match (s.name.as_deref(), s.description.as_deref()) {
                        (Some(n), Some(d)) => format!(" (`{n}`: {d})"),
                        (Some(n), None) => format!(" (`{n}`)"),
                        (None, Some(d)) => format!(" ({d})"),
                        (None, None) => String::new(),
                    })
                    .unwrap_or_default();
                let schema_str = spec
                    .and_then(|s| s.schema.as_ref())
                    .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
                    .unwrap_or_default();
                if schema_str.is_empty() {
                    system_sections.push(format!(
                        "IMPORTANT: Respond ONLY with valid JSON matching the requested schema{header_meta}. Do not include markdown code fences."
                    ));
                } else {
                    system_sections.push(format!(
                        "IMPORTANT: Respond ONLY with valid JSON conforming strictly to this JSON Schema{header_meta} (no markdown fences, no extra prose):\n{schema_str}"
                    ));
                }
            }
            _ => {}
        }
    }

    if let Some(limit) = max_tokens {
        system_sections.push(format!(
            "Keep your response concise and within approximately {limit} tokens."
        ));
    }

    let mut blocks: Vec<AcpContentBlock> = Vec::new();

    if non_system_turns.is_empty() {
        // Edge case: caller passed only system/developer messages
        let combined = system_sections.join("\n\n");
        system_sections.clear();
        blocks.push(AcpContentBlock::Text { text: combined });
    } else if non_system_turns.len() == 1 && non_system_turns[0].role == "user" {
        // Fast path: single user message -> pass content & images directly with zero transcript overhead
        append_message_blocks(non_system_turns[0], &mut blocks)?;
    } else {
        // Multi-turn stateless OpenAI conversation -> preserve prior turns & images cleanly
        system_sections.insert(
            0,
            "The prompt includes prior `<conversation_history>` turns followed by the latest turn. These are completed conversation events, not a new task to replay. Tool entries are results of functions the client already executed. Continue from the latest turn using those results; do not restart the task or repeat completed calls unless new information requires it. Respond as `assistant` without repeating history XML tags.".to_string(),
        );

        let (history, last_msg) = non_system_turns.split_at(non_system_turns.len() - 1);
        push_text(&mut blocks, "<conversation_history>\n");
        for turn in history {
            let header = match turn.role.as_str() {
                "tool" => {
                    let id = turn.tool_call_id.as_deref().unwrap_or("unknown");
                    format!("<turn role=\"tool\" tool_call_id=\"{id}\">\n")
                }
                role => {
                    if let Some(name) = turn.name.as_deref() {
                        format!("<turn role=\"{role}\" name=\"{name}\">\n")
                    } else {
                        format!("<turn role=\"{role}\">\n")
                    }
                }
            };
            push_text(&mut blocks, &header);
            append_message_blocks(turn, &mut blocks)?;
            append_tool_calls(turn, &mut blocks);
            push_text(&mut blocks, "\n</turn>\n");
        }
        push_text(&mut blocks, "</conversation_history>\n\n");

        let latest = last_msg[0];
        if latest.role == "tool" {
            let id = latest.tool_call_id.as_deref().unwrap_or("unknown");
            push_text(
                &mut blocks,
                &format!("Latest tool result (`tool_call_id=\"{id}\"`):\n"),
            );
            append_message_blocks(latest, &mut blocks)?;
            push_text(
                &mut blocks,
                "\n\nRespond now as the assistant based on the conversation and tool output above.",
            );
        } else if latest.role != "user" {
            push_text(&mut blocks, &format!("Latest `{}` message:\n", latest.role));
            append_message_blocks(latest, &mut blocks)?;
            append_tool_calls(latest, &mut blocks);
        } else {
            append_message_blocks(latest, &mut blocks)?;
        }
    }

    if blocks.is_empty() {
        blocks.push(AcpContentBlock::Text {
            text: String::new(),
        });
    }

    let system_prompt = if system_sections.is_empty() {
        None
    } else {
        Some(system_sections.join("\n\n"))
    };

    Ok(PreparedPrompt {
        system_prompt,
        blocks,
        tools_enabled,
        json_mode,
    })
}

pub(crate) fn extract_text_only(msg: &ChatMessage) -> String {
    match &msg.content {
        Some(MessageContent::Text(s)) => s.clone(),
        Some(MessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    }
}

fn push_text(blocks: &mut Vec<AcpContentBlock>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(AcpContentBlock::Text { text }) = blocks.last_mut() {
        text.push_str(s);
    } else {
        blocks.push(AcpContentBlock::Text {
            text: s.to_string(),
        });
    }
}

pub(crate) fn append_message_blocks(
    msg: &ChatMessage,
    blocks: &mut Vec<AcpContentBlock>,
) -> Result<(), ApiError> {
    match &msg.content {
        Some(MessageContent::Text(s)) => push_text(blocks, s),
        Some(MessageContent::Parts(parts)) => {
            for part in parts {
                match part {
                    ContentPart::Text { text } => push_text(blocks, text),
                    ContentPart::ImageUrl { image_url } => {
                        let block = parse_image_url(image_url.url())?;
                        blocks.push(block);
                    }
                    ContentPart::Unsupported => {}
                }
            }
        }
        None => {}
    }
    Ok(())
}

fn append_tool_calls(msg: &ChatMessage, blocks: &mut Vec<AcpContentBlock>) {
    if let Some(calls) = msg.tool_calls.as_ref().filter(|c| !c.is_empty()) {
        for call in calls {
            let args_val: Value = serde_json::from_str(&call.function.arguments)
                .unwrap_or_else(|_| Value::String(call.function.arguments.clone()));
            let serialized = json!({
                "id": call.id,
                "name": call.function.name,
                "arguments": args_val,
            });
            push_text(
                blocks,
                &format!("\n{TOOL_OPEN_TAG}{serialized}{TOOL_CLOSE_TAG}"),
            );
        }
    }
}

fn parse_image_url(url: &str) -> Result<AcpContentBlock, ApiError> {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((meta, data)) = rest.split_once(',') else {
            return Err(ApiError::bad_request(
                "Invalid `image_url` data URI: missing comma separator",
            ));
        };
        let mime_type = meta
            .split(';')
            .next()
            .filter(|m| !m.is_empty())
            .unwrap_or("image/png")
            .to_string();
        if !meta.contains("base64") {
            return Err(ApiError::bad_request(
                "Only base64-encoded `data:image/...;base64,...` image URLs are supported",
            ));
        }
        Ok(AcpContentBlock::Image {
            data: data.trim().to_string(),
            mime_type,
        })
    } else {
        Err(ApiError::bad_request(
            "Remote HTTP `image_url` is not supported directly; pass a base64 `data:image/<ext>;base64,...` URI.",
        ))
    }
}

fn build_tool_instructions(tools: &[ToolDefinition], tool_choice: Option<&Value>) -> String {
    let specs: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.function.name,
                "description": t.function.description,
                "parameters": t.function.parameters.clone().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            })
        })
        .collect();
    let specs_json = serde_json::to_string_pretty(&specs).unwrap_or_default();

    let choice_rule = match tool_choice {
        Some(Value::String(s)) if s.eq_ignore_ascii_case("required") => {
            "You MUST invoke at least one tool in your response.".to_string()
        }
        Some(Value::Object(map)) => {
            if let Some(forced_name) = map
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
            {
                format!("You MUST invoke the tool named `{forced_name}`.")
            } else {
                "Call a tool whenever appropriate to fulfill the user's request.".to_string()
            }
        }
        _ => "Call a tool only when needed; otherwise respond directly in plain text.".to_string(),
    };

    format!(
        "## Available Functions\n\
You may call one or more of the following functions:\n\
{specs_json}\n\n\
### Function Calling Protocol\n\
- {choice_rule}\n\
- To call a function, output an XML block in this exact format (valid JSON inside, no markdown code fences around `<tool_call>`):\n\
{TOOL_OPEN_TAG}{{\"name\": \"<function_name>\", \"arguments\": {{...}}}}{TOOL_CLOSE_TAG}\n\
- You may emit multiple `{TOOL_OPEN_TAG}...{TOOL_CLOSE_TAG}` blocks if multiple calls are needed.\n\
- When calling a function, do not fabricate its return value; stop after emitting the `{TOOL_CLOSE_TAG}` tag(s)."
    )
}

// ============================================================================
// Post-processing: Stop sequences, JSON fence cleanup, and Tool Call Parsing
// ============================================================================

pub fn apply_stop_sequences(text: &str, stops: &[String]) -> (String, bool) {
    let mut earliest: Option<usize> = None;
    for stop in stops {
        if stop.is_empty() {
            continue;
        }
        if let Some(idx) = text.find(stop) {
            earliest = Some(earliest.map_or(idx, |cur| cur.min(idx)));
        }
    }
    if let Some(idx) = earliest {
        (text[..idx].to_string(), true)
    } else {
        (text.to_string(), false)
    }
}

pub fn strip_json_markdown_fences(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix("```") {
        let after_lang = inner
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(inner);
        if let Some(stripped) = after_lang.trim_end().strip_suffix("```") {
            return stripped.trim().to_string();
        }
    }
    trimmed.to_string()
}

pub fn parse_tool_calls_batch(raw: &str) -> (Option<String>, Vec<ToolCall>) {
    let mut remaining = String::new();
    let mut calls = Vec::new();
    let mut cursor = raw;

    while let Some(start) = cursor.find(TOOL_OPEN_TAG) {
        remaining.push_str(&cursor[..start]);
        let after_open = &cursor[start + TOOL_OPEN_TAG.len()..];
        if let Some(end) = after_open.find(TOOL_CLOSE_TAG) {
            let inner = after_open[..end].trim();
            if let Some(call) = parse_single_tool_json(inner) {
                calls.push(call);
            } else {
                // Malformed JSON inside tag: preserve original text so nothing is silently lost
                remaining.push_str(
                    &cursor[start..start + TOOL_OPEN_TAG.len() + end + TOOL_CLOSE_TAG.len()],
                );
            }
            cursor = &after_open[end + TOOL_CLOSE_TAG.len()..];
        } else {
            remaining.push_str(&cursor[start..]);
            cursor = "";
            break;
        }
    }
    remaining.push_str(cursor);

    let cleaned = remaining.trim().to_string();
    let content = if cleaned.is_empty() && !calls.is_empty() {
        None
    } else {
        Some(if calls.is_empty() {
            raw.to_string()
        } else {
            cleaned
        })
    };

    (content, calls)
}

fn parse_single_tool_json(inner: &str) -> Option<ToolCall> {
    let cleaned = strip_json_markdown_fences(inner);
    let val: Value = serde_json::from_str(&cleaned).ok()?;
    let name = val.get("name")?.as_str()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let args_val = val.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let arguments = match args_val {
        Value::String(s) => s,
        other => serde_json::to_string(&other).ok()?,
    };
    Some(ToolCall {
        id: generate_id("call"),
        call_type: "function".to_string(),
        function: FunctionCall { name, arguments },
    })
}

/// Incremental streaming parser for `<tool_call>...</tool_call>` blocks so SSE streams
/// emit normal `delta.content` immediately while converting tool blocks into `delta.tool_calls`.
#[derive(Debug, Default)]
pub struct ToolStreamParser {
    buf: String,
    in_tool: bool,
    next_tool_index: usize,
    emitted_any_tool: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StreamParsedItem {
    Text(String),
    ToolCall(ToolCallDelta),
}

impl ToolStreamParser {
    pub fn has_tool_calls(&self) -> bool {
        self.emitted_any_tool
    }

    pub fn push(&mut self, chunk: &str) -> Vec<StreamParsedItem> {
        self.buf.push_str(chunk);
        let mut out = Vec::new();

        loop {
            if !self.in_tool {
                if let Some(pos) = self.buf.find(TOOL_OPEN_TAG) {
                    if pos > 0 {
                        out.push(StreamParsedItem::Text(self.buf[..pos].to_string()));
                    }
                    self.buf.drain(..pos + TOOL_OPEN_TAG.len());
                    self.in_tool = true;
                } else {
                    let hold = longest_tag_prefix_suffix(&self.buf, TOOL_OPEN_TAG);
                    let safe_len = self.buf.len() - hold;
                    if safe_len > 0 {
                        let emit = self.buf[..safe_len].to_string();
                        self.buf.drain(..safe_len);
                        out.push(StreamParsedItem::Text(emit));
                    }
                    break;
                }
            } else if let Some(end) = self.buf.find(TOOL_CLOSE_TAG) {
                let inner = self.buf[..end].trim().to_string();
                self.buf.drain(..end + TOOL_CLOSE_TAG.len());
                self.in_tool = false;

                if let Some(call) = parse_single_tool_json(&inner) {
                    let idx = self.next_tool_index;
                    self.next_tool_index += 1;
                    self.emitted_any_tool = true;
                    out.push(StreamParsedItem::ToolCall(ToolCallDelta {
                        index: idx,
                        id: Some(call.id),
                        call_type: Some("function"),
                        function: Some(FunctionCallDelta {
                            name: Some(call.function.name),
                            arguments: Some(call.function.arguments),
                        }),
                    }));
                } else {
                    out.push(StreamParsedItem::Text(format!(
                        "{TOOL_OPEN_TAG}{inner}{TOOL_CLOSE_TAG}"
                    )));
                }
            } else {
                break;
            }
        }

        out
    }

    pub fn finish(&mut self) -> Vec<StreamParsedItem> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let leftover = std::mem::take(&mut self.buf);
            if self.in_tool {
                self.in_tool = false;
                out.push(StreamParsedItem::Text(format!("{TOOL_OPEN_TAG}{leftover}")));
            } else {
                out.push(StreamParsedItem::Text(leftover));
            }
        }
        out
    }
}

fn longest_tag_prefix_suffix(haystack: &str, tag: &str) -> usize {
    let max_check = haystack.len().min(tag.len() - 1);
    for len in (1..=max_check).rev() {
        let start = haystack.len() - len;
        if haystack.is_char_boundary(start) && tag.starts_with(&haystack[start..]) {
            return len;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::AvailableModel;
    use crate::openai::FunctionDefinition;

    fn sample_catalog() -> CatalogSnapshot {
        CatalogSnapshot {
            agy_version: "1.5.20".to_string(),
            subscription_tier: Some("Google AI Ultra".to_string()),
            default_model_id: "gemini-4-neon-high".to_string(),
            available_models: vec![
                AvailableModel {
                    model_id: "gemini-4-neon-high".to_string(),
                    name: "Gemini 4 Neon (High)".to_string(),
                },
                AvailableModel {
                    model_id: "gemini-4-neon-xhigh".to_string(),
                    name: "Gemini 4 Neon (XHigh)".to_string(),
                },
                AvailableModel {
                    model_id: "gemini-4-carbon-medium".to_string(),
                    name: "Gemini 4 Carbon (Medium)".to_string(),
                },
                AvailableModel {
                    model_id: "gemini-4-carbon-high".to_string(),
                    name: "Gemini 4 Carbon (High)".to_string(),
                },
                AvailableModel {
                    model_id: "gemini-4-hydrogen-medium".to_string(),
                    name: "Gemini 4 Hydrogen (Medium)".to_string(),
                },
                AvailableModel {
                    model_id: "claude-sonnet-5-5-high".to_string(),
                    name: "Claude Sonnet 5.5 (High)".to_string(),
                },
            ],
            base_families: vec![
                AvailableModel {
                    model_id: "gemini-4-neon".to_string(),
                    name: "Gemini 4 Neon".to_string(),
                },
                AvailableModel {
                    model_id: "gemini-4-carbon".to_string(),
                    name: "Gemini 4 Carbon".to_string(),
                },
            ],
        }
    }

    #[test]
    fn resolves_exact_family_effort_and_aliases() {
        let cat = sample_catalog();

        assert_eq!(
            resolve_model("gemini-4-carbon-medium", None, &cat, None, false).unwrap(),
            "gemini-4-carbon-medium"
        );
        assert_eq!(
            resolve_model("gemini-4-carbon", Some("high"), &cat, None, false).unwrap(),
            "gemini-4-carbon-high"
        );
        assert_eq!(
            resolve_model("gemini-4-neon", Some("xhigh"), &cat, None, false).unwrap(),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            resolve_model("claude-sonnet-5.5", None, &cat, None, false).unwrap(),
            "claude-sonnet-5-5-high"
        );
        assert_eq!(
            resolve_model("gpt-4o-mini", None, &cat, None, false).unwrap(),
            "gemini-4-hydrogen-medium"
        );
        assert_eq!(
            resolve_model("gpt-4o", None, &cat, Some("gemini-4-carbon-high"), false).unwrap(),
            "gemini-4-carbon-high"
        );
        assert!(resolve_model("gpt-4o", None, &cat, None, true).is_err());
        assert!(resolve_model("nonexistent-model-xyz", None, &cat, None, false).is_err());
    }

    #[test]
    fn parses_batch_and_streaming_tool_calls() {
        let raw = "Let me check.\n<tool_call>{\"name\":\"get_weather\",\"arguments\":{\"city\":\"Tokyo\"}}</tool_call>";
        let (content, calls) = parse_tool_calls_batch(raw);
        assert_eq!(content.as_deref(), Some("Let me check."));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(calls[0].function.arguments, "{\"city\":\"Tokyo\"}");

        let mut sp = ToolStreamParser::default();
        let mut texts = String::new();
        let mut tool_names = Vec::new();
        for piece in [
            "Hello ",
            "<tool_",
            "call>{\"name\": \"calc\", \"arguments\": {\"x\": 42}}</tool_",
            "call>",
        ] {
            for item in sp.push(piece) {
                match item {
                    StreamParsedItem::Text(t) => texts.push_str(&t),
                    StreamParsedItem::ToolCall(tc) => {
                        tool_names.push(tc.function.unwrap().name.unwrap())
                    }
                }
            }
        }
        for item in sp.finish() {
            if let StreamParsedItem::Text(t) = item {
                texts.push_str(&t);
            }
        }
        assert_eq!(texts, "Hello ");
        assert_eq!(tool_names, vec!["calc"]);
        assert!(sp.has_tool_calls());
    }

    #[test]
    fn prepares_single_and_multimodal_prompts() {
        let msgs = vec![
            ChatMessage {
                role: "system".to_string(),
                content: Some(MessageContent::Text("Be terse.".to_string())),
                name: None,
                tool_calls: None,
                tool_call_id: None,
            },
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Parts(vec![
                    ContentPart::Text {
                        text: "What is in this image?".to_string(),
                    },
                    ContentPart::ImageUrl {
                        image_url: crate::openai::ImageUrlValue::Object {
                            url: "data:image/png;base64,aGVsbG8=".to_string(),
                        },
                    },
                ])),
                name: None,
                tool_calls: None,
                tool_call_id: None,
            },
        ];
        let tools = vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "lookup".to_string(),
                description: Some("Lookup info".to_string()),
                parameters: None,
            },
        }];

        let prepared = prepare_chat_prompt(&msgs, None, Some(&tools), None, None).unwrap();
        assert!(prepared.tools_enabled);
        assert!(
            prepared
                .system_prompt
                .as_deref()
                .unwrap()
                .contains("Be terse.")
        );
        assert_eq!(
            prepared.blocks,
            vec![
                AcpContentBlock::Text {
                    text: "What is in this image?".to_string()
                },
                AcpContentBlock::Image {
                    data: "aGVsbG8=".to_string(),
                    mime_type: "image/png".to_string()
                }
            ]
        );
    }

    #[test]
    fn preserves_tool_calls_in_the_latest_assistant_turn() {
        let messages: Vec<ChatMessage> = serde_json::from_value(json!([
            {"role":"user","content":"Read the note"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"call_tail","type":"function","function":{"name":"read_note","arguments":"{\"path\":\"note.md\"}"}}]}
        ])).unwrap();
        let prepared = prepare_chat_prompt(&messages, None, None, None, None).unwrap();
        let text: String = prepared
            .blocks
            .iter()
            .filter_map(|block| match block {
                AcpContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        for marker in ["call_tail", "read_note", "note.md"] {
            assert!(text.contains(marker));
        }
    }
}
