use std::collections::HashMap;
use std::future::poll_fn;
use std::pin::Pin;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_core::Stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::error::ApiError;
use crate::openai::{
    ChatCompletionRequest, ChatMessage, FunctionCall, MessageContent, ResponsesInput,
    ResponsesRequest, ToolCall,
};
use crate::server::{AppState, MpscEventStream, chat_completion};
use crate::translate::generate_id;

fn message(role: &str, content: Option<MessageContent>) -> ChatMessage {
    ChatMessage {
        role: role.into(),
        content,
        name: None,
        tool_calls: None,
        tool_call_id: None,
    }
}

fn into_chat(req: ResponsesRequest) -> Result<ChatCompletionRequest, ApiError> {
    if req.previous_response_id.is_some() {
        return Err(ApiError::bad_request(
            "This proxy does not store Responses conversations. Send the complete input history instead of previous_response_id.",
        ));
    }
    let mut messages = Vec::new();
    if let Some(instructions) = req.instructions {
        messages.push(message("system", Some(MessageContent::Text(instructions))));
    }
    match req.input {
        ResponsesInput::Text(text) => {
            messages.push(message("user", Some(MessageContent::Text(text))))
        }
        ResponsesInput::Items(items) => {
            for item in items {
                match item.item_type.as_deref().unwrap_or("message") {
                    "message" => messages.push(message(&item.role, item.content)),
                    "function_call" => {
                        let mut turn = message("assistant", None);
                        turn.tool_calls = Some(vec![ToolCall {
                            id: item.call_id.ok_or_else(|| {
                                ApiError::bad_request("function_call requires call_id")
                            })?,
                            call_type: "function".into(),
                            function: FunctionCall {
                                name: item.name.ok_or_else(|| {
                                    ApiError::bad_request("function_call requires name")
                                })?,
                                arguments: item.arguments.ok_or_else(|| {
                                    ApiError::bad_request("function_call requires arguments")
                                })?,
                            },
                        }]);
                        messages.push(turn);
                    }
                    "function_call_output" => {
                        let output = item.output.ok_or_else(|| {
                            ApiError::bad_request("function_call_output requires output")
                        })?;
                        let content = match output {
                            Value::String(text) => MessageContent::Text(text),
                            Value::Array(_) => serde_json::from_value(output).map_err(|error| {
                                ApiError::bad_request(format!(
                                    "Invalid tool output content: {error}"
                                ))
                            })?,
                            other => MessageContent::Text(other.to_string()),
                        };
                        let mut turn = message("tool", Some(content));
                        turn.tool_call_id = Some(item.call_id.ok_or_else(|| {
                            ApiError::bad_request("function_call_output requires call_id")
                        })?);
                        messages.push(turn);
                    }
                    "reasoning" => {
                        let summary = item
                            .summary
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !summary.is_empty() {
                            messages
                                .push(message("assistant", Some(MessageContent::Text(summary))));
                        }
                    }
                    other => {
                        return Err(ApiError::bad_request(format!(
                            "Unsupported Responses input item: {other}"
                        )));
                    }
                }
            }
        }
    }
    let mut tools = Vec::new();
    for tool in req.tools {
        if tool["type"] != "function" {
            return Err(ApiError::bad_request(
                "Only client-executed function tools are supported",
            ));
        }
        tools.push(
            serde_json::from_value(json!({"type":"function", "function":tool})).map_err(
                |error| {
                    ApiError::bad_request(format!("Invalid Responses function definition: {error}"))
                },
            )?,
        );
    }
    let tool_choice = req.tool_choice.map(|choice| {
        if choice["type"] == "function" {
            json!({"type":"function","function":{"name":choice["name"]}})
        } else {
            choice
        }
    });
    Ok(ChatCompletionRequest {
        model: req.model,
        messages,
        stream: req.stream,
        stream_options: Some(crate::openai::StreamOptions {
            include_usage: true,
        }),
        reasoning_effort: req.reasoning.and_then(|reasoning| reasoning.effort),
        response_format: None,
        tools: Some(tools),
        tool_choice,
        stop: None,
        max_tokens: None,
        max_completion_tokens: req.max_output_tokens,
    })
}

pub async fn endpoint(
    State(state): State<AppState>,
    Json(req): Json<ResponsesRequest>,
) -> Result<Response, ApiError> {
    let stream = req.stream;
    // Both APIs use the same history translation, tool parser, cancellation and account routing.
    let response = chat_completion(state, into_chat(req)?, "/v1/responses").await?;
    if !stream {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let chat: Value = serde_json::from_slice(&bytes)
            .map_err(|error| ApiError::internal(error.to_string()))?;
        let mut output = Vec::new();
        if let Some(text) = chat["choices"][0]["message"]["content"]
            .as_str()
            .filter(|text| !text.is_empty())
        {
            output.push(text_item(text, "completed"));
        }
        if let Some(calls) = chat["choices"][0]["message"]["tool_calls"].as_array() {
            for call in calls {
                output.push(function_item(call, "completed"));
            }
        }
        let incomplete = chat["choices"][0]["finish_reason"] == "length";
        return Ok(Json(response_object(
            &chat,
            output,
            &chat["usage"],
            if incomplete {
                "incomplete"
            } else {
                "completed"
            },
        ))
        .into_response());
    }
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut events = Events {
            tx: tx.clone(),
            sequence: 0,
        };
        let result = tokio::select! {
            _ = tx.closed() => return,
            result = forward_stream(response, &mut events) => result,
        };
        if let Err(error) = result {
            let _ = events.send(json!({"type":"error", "code":error.code, "message":error.message, "param":null})).await;
        }
    });
    Ok(Sse::new(MpscEventStream(rx))
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response())
}

fn text_item(text: &str, status: &str) -> Value {
    json!({"type":"message", "id":generate_id("msg"), "role":"assistant", "status":status,
        "content":[{"type":"output_text", "text":text, "annotations":[], "logprobs":[]}]})
}

fn function_item(call: &Value, status: &str) -> Value {
    json!({"type":"function_call", "id":generate_id("fc"), "call_id":call["id"],
        "name":call["function"]["name"], "arguments":call["function"]["arguments"].as_str().unwrap_or(""), "status":status})
}

fn response_object(chat: &Value, output: Vec<Value>, usage: &Value, status: &str) -> Value {
    let output_text = output
        .iter()
        .filter(|item| item["type"] == "message")
        .filter_map(|item| item["content"][0]["text"].as_str())
        .collect::<Vec<_>>()
        .join("");
    json!({"id":chat["id"], "object":"response", "created_at":chat["created"], "model":chat["model"],
        "status":status, "output":output, "output_text":output_text, "error":null,
        "incomplete_details":if status == "incomplete" { json!({"reason":"max_output_tokens"}) } else { Value::Null },
        "store":false, "previous_response_id":null,
        "usage":if usage.is_null() { Value::Null } else { json!({
            "input_tokens":usage["prompt_tokens"], "output_tokens":usage["completion_tokens"], "total_tokens":usage["total_tokens"],
            "input_tokens_details":{"cached_tokens":usage["prompt_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0)},
            "output_tokens_details":{"reasoning_tokens":usage["completion_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0)}
        }) }})
}

struct Events {
    tx: mpsc::Sender<Event>,
    sequence: u64,
}
impl Events {
    async fn send(&mut self, mut value: Value) -> Result<(), ApiError> {
        value["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        let event = Event::default()
            .event(value["type"].as_str().unwrap_or("error"))
            .data(value.to_string());
        self.tx
            .send(event)
            .await
            .map_err(|_| ApiError::internal("Downstream disconnected"))
    }
}

async fn forward_stream(response: Response, events: &mut Events) -> Result<(), ApiError> {
    let mut body = response.into_body().into_data_stream();
    let mut buffer = Vec::new();
    let mut metadata = Value::Null;
    let mut usage = Value::Null;
    let mut output: Vec<Value> = Vec::new();
    let mut text_index = None;
    let mut tool_indices = HashMap::new();
    let mut finished = false;
    let mut incomplete = false;
    while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
        buffer.extend_from_slice(&chunk.map_err(|error| ApiError::internal(error.to_string()))?);
        while let Some(end) = buffer.windows(2).position(|bytes| bytes == b"\n\n") {
            let frame: Vec<_> = buffer.drain(..end + 2).collect();
            let frame = std::str::from_utf8(&frame)
                .map_err(|error| ApiError::internal(error.to_string()))?;
            let Some(data) = frame.lines().find_map(|line| line.strip_prefix("data: ")) else {
                continue;
            };
            if data == "[DONE]" {
                continue;
            }
            let chunk: Value = serde_json::from_str(data)
                .map_err(|error| ApiError::internal(error.to_string()))?;
            if let Some(error) = chunk.get("error") {
                events.send(json!({"type":"error", "code":error["code"], "message":error["message"], "param":null})).await?;
                return Ok(());
            }
            if metadata.is_null() {
                metadata = chunk.clone();
                let response = response_object(&metadata, vec![], &Value::Null, "in_progress");
                events
                    .send(json!({"type":"response.created", "response":response}))
                    .await?;
                events
                    .send(json!({"type":"response.in_progress", "response":response}))
                    .await?;
            }
            if chunk.get("usage").is_some_and(|value| !value.is_null()) {
                usage = chunk["usage"].clone();
            }
            if let Some(choices) = chunk["choices"].as_array() {
                for choice in choices {
                    if !choice["finish_reason"].is_null() {
                        finished = true;
                        incomplete = choice["finish_reason"] == "length";
                    }
                    let delta = &choice["delta"];
                    if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
                        let index = match text_index {
                            Some(index) => index,
                            None => {
                                let index = output.len();
                                let mut item = text_item("", "in_progress");
                                item["content"] = json!([]);
                                events.send(json!({"type":"response.output_item.added", "output_index":index, "item":item})).await?;
                                item["content"] = json!([{"type":"output_text", "text":"", "annotations":[], "logprobs":[]}]);
                                events.send(json!({"type":"response.content_part.added", "item_id":item["id"], "output_index":index, "content_index":0, "part":item["content"][0]})).await?;
                                output.push(item);
                                text_index = Some(index);
                                index
                            }
                        };
                        if let Some(Value::String(current)) =
                            output[index]["content"][0].get_mut("text")
                        {
                            current.push_str(text);
                        }
                        events.send(json!({"type":"response.output_text.delta", "item_id":output[index]["id"], "output_index":index, "content_index":0, "delta":text, "logprobs":[]})).await?;
                    }
                    if let Some(calls) = delta["tool_calls"].as_array() {
                        for call in calls {
                            let tool_index = call["index"].as_u64().unwrap_or(0);
                            let index = match tool_indices.get(&tool_index) {
                                Some(&index) => index,
                                None => {
                                    let index = output.len();
                                    let mut item = function_item(call, "in_progress");
                                    item["arguments"] = json!("");
                                    events.send(json!({"type":"response.output_item.added", "output_index":index, "item":item})).await?;
                                    output.push(item);
                                    tool_indices.insert(tool_index, index);
                                    index
                                }
                            };
                            if let Some(arguments) = call["function"]["arguments"].as_str() {
                                if let Some(Value::String(current)) =
                                    output[index].get_mut("arguments")
                                {
                                    current.push_str(arguments);
                                }
                                events.send(json!({"type":"response.function_call_arguments.delta", "item_id":output[index]["id"], "output_index":index, "delta":arguments})).await?;
                            }
                        }
                    }
                }
            }
        }
    }
    if !finished {
        return Err(ApiError::internal("Chat stream ended without a completion"));
    }
    for (index, item) in output.iter_mut().enumerate() {
        if item["type"] == "function_call" {
            events.send(json!({"type":"response.function_call_arguments.done", "item_id":item["id"], "output_index":index, "arguments":item["arguments"], "name":item["name"]})).await?;
        } else {
            events.send(json!({"type":"response.output_text.done", "item_id":item["id"], "output_index":index, "content_index":0, "text":item["content"][0]["text"], "logprobs":[]})).await?;
            events.send(json!({"type":"response.content_part.done", "item_id":item["id"], "output_index":index, "content_index":0, "part":item["content"][0]})).await?;
        }
        item["status"] = json!("completed");
        events
            .send(json!({"type":"response.output_item.done", "output_index":index, "item":item}))
            .await?;
    }
    let status = if incomplete {
        "incomplete"
    } else {
        "completed"
    };
    events.send(json!({"type":format!("response.{status}"), "response":response_object(&metadata, output, &usage, status)})).await
}
