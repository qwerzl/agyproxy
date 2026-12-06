use std::collections::HashSet;

use serde::Serialize;

use crate::acp::AcpContentBlock;
use crate::openai::{ChatMessage, ContentPart, MessageContent};
use crate::translate::PreparedPrompt;

/// Counts and sizes only. Never log message contents, arguments, names, or credentials.
#[derive(Debug, Serialize)]
pub struct ConversationSummary {
    messages: usize,
    user_messages: usize,
    assistant_messages: usize,
    tool_calls: usize,
    tool_results: usize,
    unmatched_tool_results: usize,
    unsupported_content_parts: usize,
    incoming_text_bytes: usize,
    prepared_text_bytes: usize,
    system_text_bytes: usize,
}

impl ConversationSummary {
    pub fn new(messages: &[ChatMessage], prompt: &PreparedPrompt) -> Self {
        let calls: HashSet<_> = messages
            .iter()
            .flat_map(|message| {
                message
                    .tool_calls
                    .iter()
                    .flatten()
                    .map(|call| call.id.as_str())
            })
            .collect();
        let mut summary = Self {
            messages: messages.len(),
            user_messages: 0,
            assistant_messages: 0,
            tool_calls: 0,
            tool_results: 0,
            unmatched_tool_results: 0,
            unsupported_content_parts: 0,
            incoming_text_bytes: 0,
            prepared_text_bytes: prompt
                .blocks
                .iter()
                .map(|block| match block {
                    AcpContentBlock::Text { text } => text.len(),
                    _ => 0,
                })
                .sum(),
            system_text_bytes: prompt.system_prompt.as_ref().map_or(0, String::len),
        };
        for message in messages {
            summary.user_messages += usize::from(message.role == "user");
            summary.assistant_messages += usize::from(message.role == "assistant");
            summary.tool_calls += message.tool_calls.as_ref().map_or(0, Vec::len);
            if message.role == "tool" {
                summary.tool_results += 1;
                summary.unmatched_tool_results += usize::from(
                    !message
                        .tool_call_id
                        .as_deref()
                        .is_some_and(|id| calls.contains(id)),
                );
            }
            match &message.content {
                Some(MessageContent::Text(text)) => summary.incoming_text_bytes += text.len(),
                Some(MessageContent::Parts(parts)) => {
                    for part in parts {
                        match part {
                            ContentPart::Text { text } => summary.incoming_text_bytes += text.len(),
                            ContentPart::Unsupported => summary.unsupported_content_parts += 1,
                            _ => {}
                        }
                    }
                }
                None => {}
            }
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate::prepare_chat_prompt;
    use serde_json::json;

    #[test]
    fn summarizes_complete_and_incomplete_history_without_logging_contents() {
        let messages: Vec<ChatMessage> = serde_json::from_value(json!([
            {"role":"user","content":"private task"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"call_private","type":"function","function":{"name":"private_function","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call_private","content":"private file"},
            {"role":"tool","tool_call_id":"unknown","content":"other output"}
        ])).unwrap();
        let prepared = prepare_chat_prompt(&messages, None, None, None, None).unwrap();
        let summary = ConversationSummary::new(&messages, &prepared);
        assert_eq!(summary.messages, 4);
        assert_eq!(summary.tool_calls, 1);
        assert_eq!(summary.tool_results, 2);
        assert_eq!(summary.unmatched_tool_results, 1);
        assert!(summary.prepared_text_bytes > summary.incoming_text_bytes);
        assert!(!serde_json::to_string(&summary).unwrap().contains("private"));
    }
}
