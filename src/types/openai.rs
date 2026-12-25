//! Provider-neutral OpenAI chat types.
//!
//! `types::oai` already exists and looks like the right place for these, but it
//! is not: it is the *inbound* OpenAI shape that is immediately converted into
//! Anthropic's `CreateMessageParams`, and the conversion drops fields OpenAI
//! clients legitimately send (`frequency_penalty`, `logit_bias`) and reshapes
//! messages into Anthropic roles. Tool calls in particular cannot survive it —
//! Anthropic models `tool_use`/`tool_result` content blocks, while a Grok web
//! conversation needs OpenAI's assistant `tool_calls` + `role: "tool"` pair
//! preserved verbatim, because that pair is what the site's own client sends.
//!
//! So this module is the contract between a `/v1/chat/completions` caller and a
//! provider that answers in OpenAI terms, with no Anthropic type in between. It
//! is deliberately permissive: unknown fields are ignored rather than rejected,
//! since every client ships its own extras (`stream_options`, `metadata`,
//! `reasoning_effort`, vendor extensions) and a gateway that 400s on them is
//! useless.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Content of a chat message: either a plain string or a list of typed parts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum MessageContent {
    /// The common case, and what `role: "tool"` always uses.
    Text(String),
    /// Multimodal form. Only text parts are forwarded upstream today; an image
    /// part is rejected with a clear error instead of being silently dropped,
    /// because a client that sent an image expects the model to have seen it.
    Parts(Vec<ContentPart>),
}

impl MessageContent {
    /// All text, parts joined in order. `None` when the message carries no text
    /// at all (an assistant message that only called tools).
    #[must_use]
    pub fn as_text(&self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text.clone()),
            Self::Parts(parts) => {
                let joined: Vec<&str> = parts
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                if joined.is_empty() {
                    None
                } else {
                    Some(joined.join("\n"))
                }
            }
        }
    }

    /// Whether anything in the message is not plain text.
    #[must_use]
    pub fn has_non_text_parts(&self) -> bool {
        matches!(self, Self::Parts(parts) if parts.iter().any(|p| !matches!(p, ContentPart::Text { .. })))
    }
}

/// One part of a multimodal message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Plain text.
    Text {
        /// The text itself.
        text: String,
    },
    /// An image, by URL or inline data URI.
    ImageUrl {
        /// Wrapper holding the URL and optional detail hint.
        image_url: ImageUrl,
    },
    /// Any other part type a client may send (`input_audio`, `file`, ...).
    #[serde(other)]
    Unknown,
}

/// Image reference in a message part.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ImageUrl {
    /// `https://...` or `data:image/png;base64,...`.
    pub url: String,
    /// `low` / `high` / `auto`, ignored by this leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Role of a chat message, kept as a string so an unknown role survives instead
/// of failing deserialization.
pub type Role = String;

/// One message in the conversation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    /// `system` / `user` / `assistant` / `tool` / `developer`.
    pub role: Role,
    /// Body. Absent on an assistant message that only calls tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContent>,
    /// Author name, forwarded as part of the transcript when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Tool calls the assistant made, preserved so a continuation can quote them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Which call a `role: "tool"` message answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    /// Convenience constructor used by tests and by synthesized transcript turns.
    pub fn text(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: Some(MessageContent::Text(content.into())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

/// A function call emitted by the model or quoted back to it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    /// Upstream-issued id, quoted back by the `tool` message that answers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Always `function` today; kept as a field to round-trip other kinds.
    #[serde(default = "default_tool_type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    /// The call body.
    pub function: FunctionCall,
    /// Position in the assistant turn; OpenAI requires it in streaming deltas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "a serde `default` function must return the field's own type"
)]
fn default_tool_type() -> Option<String> {
    Some("function".to_string())
}

/// Name plus JSON-encoded arguments of a call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    /// Function name.
    #[serde(default)]
    pub name: String,
    /// Arguments as a JSON *string*, which is the OpenAI wire format.
    #[serde(default)]
    pub arguments: String,
}

/// A tool made available to the model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tool {
    /// Always `function` today.
    #[serde(default = "default_tool_type", skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    /// The function definition.
    ///
    /// Optional in the wire format because a tool of another type
    /// (`web_search`, `code_interpreter`) has no `function` at all, and the
    /// useful error for it is "that type is not supported" — not "missing field
    /// `function`".
    #[serde(default)]
    pub function: FunctionDefinition,
}

/// JSON-schema description of a function.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FunctionDefinition {
    /// Function name the model must call.
    pub name: String,
    /// What the function does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for the arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
}

/// How the caller wants tools used.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ToolChoice {
    /// `"auto"`, `"none"`, `"required"`.
    Mode(String),
    /// `{"type":"function","function":{"name":"..."}}`.
    Named {
        /// `function`.
        r#type: String,
        /// Must name the function to call.
        function: NamedFunction,
    },
}

/// Name wrapper inside a named tool choice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NamedFunction {
    /// Function that must be called.
    pub name: String,
}

/// Optional OpenAI usage event. Omitted unless a streaming client requests it.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamOptions {
    /// Append usage in a final chunk with an empty choices array.
    #[serde(default)]
    pub include_usage: bool,
}

/// Inbound `/v1/chat/completions` body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionRequest {
    /// Client streaming options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    /// Model id the caller picked.
    pub model: String,
    /// Conversation so far.
    pub messages: Vec<ChatMessage>,
    /// Whether to stream. Absent means `false`.
    #[serde(default)]
    pub stream: Option<bool>,
    /// Tools offered to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    /// Tool selection policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// Whether the model may answer with several calls in one turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Sampling knobs. Accepted and ignored: grok.com's web endpoint has no
    /// field for them, and refusing a request over a knob we cannot honour
    /// would be less useful than answering it with the site's own defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// See [`Self::temperature`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// Accepted for compatibility; the web leaves do not enforce a token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Newer spelling of [`Self::max_tokens`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
}

impl ChatCompletionRequest {
    /// Whether to send a separate usage event.
    #[must_use]
    pub fn include_usage(&self) -> bool {
        self.stream_options
            .as_ref()
            .is_some_and(|o| o.include_usage)
    }
    /// Whether the response should be an SSE stream.
    #[must_use]
    pub fn wants_stream(&self) -> bool {
        self.stream.unwrap_or(false)
    }

    /// The cap the caller asked for, whichever spelling it used.
    #[must_use]
    pub fn token_limit(&self) -> Option<u32> {
        self.max_completion_tokens.or(self.max_tokens)
    }

    /// Every non-text part anywhere in the conversation.
    pub fn has_non_text_content(&self) -> bool {
        self.messages
            .iter()
            .filter_map(|m| m.content.as_ref())
            .any(MessageContent::has_non_text_parts)
    }
}

/// Why generation stopped, in OpenAI's vocabulary.
pub type FinishReason = Option<String>;

/// One choice in a non-streaming completion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatChoice {
    /// Position in `choices`.
    pub index: u32,
    /// The assistant turn.
    pub message: ChatMessage,
    /// Terminal reason.
    #[serde(default)]
    pub finish_reason: FinishReason,
}

/// Token accounting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Usage {
    /// Prompt tokens.
    pub prompt_tokens: u32,
    /// Completion tokens.
    pub completion_tokens: u32,
    /// Sum of the two.
    pub total_tokens: u32,
}

/// Non-streaming response body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatCompletionResponse {
    /// Response id.
    pub id: String,
    /// `chat.completion`.
    pub object: String,
    /// Unix seconds.
    pub created: u64,
    /// Model that produced it.
    pub model: String,
    /// One entry per candidate.
    pub choices: Vec<ChatChoice>,
    /// Token counts, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// Incremental assistant state in a streamed chunk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ChunkDelta {
    /// Role, set on the first chunk only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Text appended by this chunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Reasoning text, for clients that understand `reasoning_content`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Tool-call fragments appended by this chunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

/// One choice in a streamed chunk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChunkChoice {
    /// Position in `choices`.
    pub index: u32,
    /// What changed in this chunk.
    pub delta: ChunkDelta,
    /// Set on the final chunk for a choice.
    #[serde(default)]
    pub finish_reason: FinishReason,
}

/// One SSE `data:` payload of a streamed completion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatCompletionChunk {
    /// Same id for every chunk of one response.
    pub id: String,
    /// `chat.completion.chunk`.
    pub object: String,
    /// Unix seconds.
    pub created: u64,
    /// Model that produced it.
    pub model: String,
    /// One entry per candidate.
    pub choices: Vec<ChunkChoice>,
    /// Token counts, sent on the final chunk when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// Error envelope, shaped the way OpenAI clients expect to parse it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorResponse {
    /// The error itself.
    pub error: ErrorBody,
}

/// Body of [`ErrorResponse`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorBody {
    /// Human-readable message.
    pub message: String,
    /// Coarse class, e.g. `invalid_request_error`, `rate_limit_error`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Machine-readable code, e.g. `model_not_found`, `upstream_auth_failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Which parameter was wrong, when it is the caller's fault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
}

impl ErrorResponse {
    /// Builds an error envelope.
    pub fn new(kind: impl Into<String>, code: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            error: ErrorBody {
                message: message.into(),
                kind: kind.into(),
                code: code.map(str::to_string),
                param: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_tool_bearing_request_from_a_real_client_shape() {
        let body = serde_json::json!({
            "model": "grok-chat-fast",
            "stream": true,
            "parallel_tool_calls": false,
            "stream_options": {"include_usage": true},
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": "what is the weather in Perm?"}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "get_weather",
                    "description": "Weather for a city",
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}
                }
            }],
            "tool_choice": "auto",
            "temperature": 0.2
        });
        let req: ChatCompletionRequest = serde_json::from_value(body).expect("must parse");
        assert!(req.wants_stream());
        assert_eq!(req.messages.len(), 2);
        assert_eq!(
            req.messages[1]
                .content
                .as_ref()
                .and_then(super::MessageContent::as_text)
                .as_deref(),
            Some("what is the weather in Perm?")
        );
        let tools = req.tools.as_ref().expect("tools kept");
        assert_eq!(tools[0].function.name, "get_weather");
        assert_eq!(req.tool_choice, Some(ToolChoice::Mode("auto".into())));
        assert_eq!(req.parallel_tool_calls, Some(false));
        assert!(!req.has_non_text_content());
    }

    #[test]
    fn tool_continuation_round_trips_tool_calls_and_tool_role() {
        let body = serde_json::json!({
            "model": "grok-chat-fast",
            "messages": [
                {"role": "user", "content": "weather?"},
                {"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"Perm\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"temp\":-12}"}
            ]
        });
        let req: ChatCompletionRequest = serde_json::from_value(body).expect("must parse");
        let assistant = &req.messages[1];
        assert!(assistant.content.is_none());
        let calls = assistant.tool_calls.as_ref().expect("tool calls kept");
        assert_eq!(calls[0].id.as_deref(), Some("call_1"));
        assert_eq!(calls[0].function.name, "get_weather");
        assert_eq!(calls[0].r#type.as_deref(), Some("function"));
        assert_eq!(req.messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(req.messages[2].role, "tool");
    }

    #[test]
    fn multimodal_content_is_detected_not_silently_flattened() {
        let body = serde_json::json!({
            "model": "grok-chat-fast",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]}]
        });
        let req: ChatCompletionRequest = serde_json::from_value(body).expect("must parse");
        assert!(req.has_non_text_content());
        assert_eq!(
            req.messages[0]
                .content
                .as_ref()
                .and_then(super::MessageContent::as_text)
                .as_deref(),
            Some("look")
        );
    }

    #[test]
    fn named_tool_choice_parses() {
        let choice: ToolChoice = serde_json::from_value(serde_json::json!({
            "type": "function", "function": {"name": "get_weather"}
        }))
        .expect("must parse");
        let ToolChoice::Named { r#type, function } = choice else {
            panic!("wrong variant: {choice:?}");
        };
        assert_eq!(r#type, "function");
        assert_eq!(function.name, "get_weather");
    }

    #[test]
    fn chunk_serializes_delta_fields_only_when_present() {
        let chunk = ChatCompletionChunk {
            id: "c1".into(),
            object: "chat.completion.chunk".into(),
            created: 1,
            model: "grok-chat-fast".into(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: ChunkDelta {
                    role: Some("assistant".into()),
                    ..Default::default()
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let json = serde_json::to_value(&chunk).expect("serialize");
        assert_eq!(json["choices"][0]["delta"]["role"], "assistant");
        assert!(json["choices"][0]["delta"].get("content").is_none());
        assert!(json["choices"][0].get("finish_reason").is_some());
        assert!(json.get("usage").is_none());
    }

    #[test]
    fn tool_call_index_survives_serialization() {
        let call = ToolCall {
            id: Some("call_1".into()),
            r#type: default_tool_type(),
            function: FunctionCall {
                name: "get_weather".into(),
                arguments: "{\"ci".into(),
            },
            index: Some(0),
        };
        let json = serde_json::to_value(&call).expect("serialize");
        assert_eq!(json["index"], 0);
        assert_eq!(json["type"], "function");
        assert_eq!(json["function"]["arguments"], "{\"ci");
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let body = serde_json::json!({
            "model": "grok-chat-fast",
            "messages": [],
            "reasoning_effort": "high",
            "metadata": {"a": 1},
            "user": "u-1"
        });
        assert!(serde_json::from_value::<ChatCompletionRequest>(body).is_ok());
    }
}
