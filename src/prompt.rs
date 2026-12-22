use crate::openai::{ChatMessage, FunctionCall, ToolCall, ToolDefinition};
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedTurn {
    Message(String),
    ToolCalls {
        content: Option<String>,
        calls: Vec<ToolCall>,
    },
}

pub fn tools_are_active(tools: Option<&[ToolDefinition]>, tool_choice: Option<&Value>) -> bool {
    let has_tools = tools.map(|t| !t.is_empty()).unwrap_or(false);
    if !has_tools {
        return false;
    }
    !matches!(tool_choice, Some(Value::String(s)) if s == "none")
}

fn append_tool_choice_directive(out: &mut String, tool_choice: Option<&Value>) {
    if let Some(choice) = tool_choice {
        match choice {
            Value::String(s) if s == "required" => {
                out.push_str("You MUST invoke at least one tool in this turn.\n");
            }
            Value::Object(map) => {
                if let Some(name) = map
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    out.push_str(&format!(
                        "You MUST invoke the tool named \"{name}\" in this turn.\n"
                    ));
                }
            }
            _ => {}
        }
    }
}

fn format_message_block(out: &mut String, msg: &ChatMessage) {
    let role = msg.role.to_ascii_uppercase();
    if let Some(name) = msg.name.as_deref() {
        out.push_str(&format!("[{role} name={name}]"));
    } else {
        out.push_str(&format!("[{role}]"));
    }
    if let Some(id) = msg.tool_call_id.as_deref() {
        out.push_str(&format!(" (tool_call_id={id})"));
    }
    out.push('\n');

    if let Some(content) = &msg.content {
        let text = content.as_text();
        if !text.is_empty() {
            out.push_str(&text);
            out.push('\n');
        }
    }

    if let Some(calls) = &msg.tool_calls {
        if !calls.is_empty() {
            out.push_str("Tool calls requested:\n");
            for call in calls {
                out.push_str(&format!(
                    "- id={} name={} arguments={}\n",
                    call.id, call.function.name, call.function.arguments
                ));
            }
        }
    }
    out.push('\n');
}

pub fn flatten_messages(
    messages: &[ChatMessage],
    tools: Option<&[ToolDefinition]>,
    tool_choice: Option<&Value>,
) -> String {
    let mut out = String::new();
    out.push_str(
        "You are serving as a chat-only language model behind an OpenAI-compatible API.\n\
         Respond directly to the conversation below. Do NOT invoke any local CLI tools, shell commands, or file operations.\n\n",
    );

    let active_tools = tools_are_active(tools, tool_choice);
    if active_tools {
        let defs = tools.unwrap_or(&[]);
        out.push_str("=== AVAILABLE TOOLS (JSON) ===\n");
        out.push_str(&serde_json::to_string_pretty(defs).unwrap_or_else(|_| "[]".to_string()));
        out.push_str("\n\n=== TOOL CALLING PROTOCOL ===\n");
        out.push_str(
            "Respond STRICTLY with a JSON object matching the provided schema:\n\
             - To answer the user normally: {\"type\":\"message\",\"content\":\"...\"}\n\
             - To request tool calls: {\"type\":\"tool_calls\",\"content\":null,\"tool_calls\":[{\"name\":\"<tool_name>\",\"arguments\":{...}}]}\n\
             Only call tools listed above. Put tool arguments as a JSON object under \"arguments\".\n",
        );
        append_tool_choice_directive(&mut out, tool_choice);
        out.push('\n');
    }

    out.push_str("=== CONVERSATION ===\n");
    for msg in messages {
        format_message_block(&mut out, msg);
    }

    out.push_str("[ASSISTANT]\n");
    out
}

/// Formats only the newly appended messages for a resumed/warm session turn.
pub fn flatten_delta_messages(
    delta_messages: &[ChatMessage],
    tools: Option<&[ToolDefinition]>,
    tool_choice: Option<&Value>,
) -> String {
    let mut out = String::new();
    if tools_are_active(tools, tool_choice) {
        out.push_str(
            "Continue the conversation. Do NOT invoke local CLI tools; respond STRICTLY with the JSON tool/message envelope schema.\n",
        );
        append_tool_choice_directive(&mut out, tool_choice);
        out.push('\n');
    }

    for msg in delta_messages {
        format_message_block(&mut out, msg);
    }

    out.push_str("[ASSISTANT]\n");
    out
}

pub fn tool_response_json_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "type": {
                "type": "string",
                "enum": ["message", "tool_calls"]
            },
            "content": {
                "type": ["string", "null"]
            },
            "tool_calls": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "arguments": { "type": "object" }
                    },
                    "required": ["name", "arguments"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["type"],
        "additionalProperties": false
    })
}

pub fn parse_tool_envelope(structured_output: Option<&Value>, raw_text: &str) -> ParsedTurn {
    if let Some(val) = structured_output {
        if let Some(parsed) = parse_envelope_value(val) {
            return parsed;
        }
    }

    if let Ok(val) = serde_json::from_str::<Value>(raw_text.trim()) {
        if let Some(parsed) = parse_envelope_value(&val) {
            return parsed;
        }
    }

    ParsedTurn::Message(raw_text.to_string())
}

fn parse_envelope_value(val: &Value) -> Option<ParsedTurn> {
    let obj = val.as_object()?;
    let kind = obj.get("type").and_then(Value::as_str)?;

    match kind {
        "tool_calls" => {
            let arr = obj.get("tool_calls").and_then(Value::as_array)?;
            let mut calls = Vec::with_capacity(arr.len());
            for item in arr {
                let item_obj = item.as_object()?;
                let name = item_obj.get("name").and_then(Value::as_str)?.to_string();
                let args_val = item_obj.get("arguments").cloned().unwrap_or(json!({}));
                let arguments = match args_val {
                    Value::String(s) => s,
                    other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".to_string()),
                };
                let short_id = Uuid::new_v4().simple().to_string();
                calls.push(ToolCall {
                    id: format!("call_{}", &short_id[..12]),
                    call_type: "function".to_string(),
                    function: FunctionCall { name, arguments },
                });
            }
            if calls.is_empty() {
                let content = obj
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return Some(ParsedTurn::Message(content));
            }
            let content = obj
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            Some(ParsedTurn::ToolCalls { content, calls })
        }
        "message" => {
            let content = obj
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(ParsedTurn::Message(content))
        }
        _ => None,
    }
}

impl PartialEq for ToolCall {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.call_type == other.call_type
            && self.function.name == other.function.name
            && self.function.arguments == other.function.arguments
    }
}

impl Eq for ToolCall {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::{ContentPart, FunctionDefinition, MessageContent};

    fn sample_tool() -> ToolDefinition {
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "get_weather".to_string(),
                description: Some("Get weather for a city".to_string()),
                parameters: Some(json!({
                    "type": "object",
                    "properties": { "city": { "type": "string" } },
                    "required": ["city"]
                })),
            },
        }
    }

    #[test]
    fn flattens_messages_with_parts_and_tool_history() {
        let messages = vec![
            ChatMessage {
                role: "system".to_string(),
                content: Some(MessageContent::Text("Be helpful.".to_string())),
                name: None,
                tool_calls: None,
                tool_call_id: None,
            },
            ChatMessage {
                role: "user".to_string(),
                content: Some(MessageContent::Parts(vec![ContentPart {
                    part_type: "text".to_string(),
                    text: Some("Weather in Paris?".to_string()),
                }])),
                name: None,
                tool_calls: None,
                tool_call_id: None,
            },
            ChatMessage {
                role: "assistant".to_string(),
                content: None,
                name: None,
                tool_calls: Some(vec![ToolCall {
                    id: "call_abc".to_string(),
                    call_type: "function".to_string(),
                    function: FunctionCall {
                        name: "get_weather".to_string(),
                        arguments: "{\"city\":\"Paris\"}".to_string(),
                    },
                }]),
                tool_call_id: None,
            },
            ChatMessage {
                role: "tool".to_string(),
                content: Some(MessageContent::Text("{\"temp_c\":18}".to_string())),
                name: Some("get_weather".to_string()),
                tool_calls: None,
                tool_call_id: Some("call_abc".to_string()),
            },
        ];

        let tools = vec![sample_tool()];
        let prompt = flatten_messages(&messages, Some(&tools), Some(&json!("auto")));
        assert!(prompt.contains("chat-only"));
        assert!(prompt.contains("get_weather"));
        assert!(prompt.contains("Weather in Paris?"));
        assert!(prompt.contains("tool_call_id=call_abc"));
        assert!(prompt.contains("{\"temp_c\":18}"));
        assert!(prompt.ends_with("[ASSISTANT]\n"));
    }

    #[test]
    fn flattens_delta_messages_concisely() {
        let delta = vec![ChatMessage {
            role: "tool".to_string(),
            content: Some(MessageContent::Text("{\"temp_c\":21}".to_string())),
            name: Some("get_weather".to_string()),
            tool_calls: None,
            tool_call_id: Some("call_xyz".to_string()),
        }];
        let tools = vec![sample_tool()];
        let prompt = flatten_delta_messages(&delta, Some(&tools), Some(&json!("required")));
        assert!(!prompt.contains("AVAILABLE TOOLS"));
        assert!(prompt.contains("MUST invoke at least one tool"));
        assert!(prompt.contains("tool_call_id=call_xyz"));
        assert!(prompt.contains("{\"temp_c\":21}"));
        assert!(prompt.ends_with("[ASSISTANT]\n"));
    }

    #[test]
    fn tool_choice_none_disables_tool_protocol() {
        let tools = vec![sample_tool()];
        assert!(tools_are_active(Some(&tools), None));
        assert!(!tools_are_active(Some(&tools), Some(&json!("none"))));
        assert!(!tools_are_active(None, None));
    }

    #[test]
    fn parses_structured_tool_call_envelope() {
        let val = json!({
            "type": "tool_calls",
            "content": null,
            "tool_calls": [
                { "name": "get_weather", "arguments": { "city": "Tokyo" } }
            ]
        });
        match parse_tool_envelope(Some(&val), "") {
            ParsedTurn::ToolCalls { content, calls } => {
                assert!(content.is_none());
                assert_eq!(calls.len(), 1);
                assert!(calls[0].id.starts_with("call_"));
                assert_eq!(calls[0].function.name, "get_weather");
                assert_eq!(calls[0].function.arguments, "{\"city\":\"Tokyo\"}");
            }
            other => panic!("expected tool calls, got {other:?}"),
        }
    }

    #[test]
    fn parses_raw_json_message_and_plain_text_fallback() {
        let raw_json = r#"{"type":"message","content":"Hello!"}"#;
        assert_eq!(
            parse_tool_envelope(None, raw_json),
            ParsedTurn::Message("Hello!".to_string())
        );
        assert_eq!(
            parse_tool_envelope(None, "plain fallback text"),
            ParsedTurn::Message("plain fallback text".to_string())
        );
    }
}
