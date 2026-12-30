//! Frame parsing for the mgw stream, and the OpenAI view of it.
//!
//! The socket carries JSON text frames, one event per frame — an envelope
//! `{"session_id": …, "event": {"type": …}}` where only a handful of types mean
//! anything to us. Two jobs live here, kept apart on purpose:
//!
//! * [`parse_frame`] turns one frame into a [`Frame`]. It knows the site's field
//!   names and nothing else, so a rename upstream is a change to this function
//!   and to the fixtures, not to the handler.
//! * [`Assembler`] turns a sequence of frames into the pieces of an OpenAI
//!   answer. It owns the state a stream needs — accumulated text, whether the
//!   role prefix has gone out, the tool sieve — and is deliberately synchronous:
//!   the socket loop stays a loop, and the mapping is testable without a socket,
//!   a clock or a runtime.
//!
//! The `channel` field deserves a note. grok.com multiplexes several outputs
//! over one response: the assistant's answer, a reasoning channel, and
//! side-by-side variants. We forward the first two and drop everything else;
//! forwarding a variant would interleave two answers into one.

use serde_json::Value;
use uuid::Uuid;

use crate::{
    providers::{
        grok::{error::GrokError, tools::ToolConfig},
        shared::completion::{remaining_after, stream_hazard},
    },
    types::openai::{ChatCompletionChunk, ChunkChoice, ChunkDelta, ToolCall},
};

/// One classified server frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// The session exists. `client_event_id` is echoed back from our
    /// `session.create`, which is how we tell our session from a stray one.
    SessionCreated {
        /// Session id from the envelope; equals the conversation id.
        session_id: Option<String>,
        /// Id of the create event this answers.
        client_event_id: Option<String>,
    },
    /// The conversation is bound and the prompt may be sent.
    ConversationAttached {
        /// Conversation id, which must equal the session id.
        conversation_id: String,
    },
    /// Visible answer delta.
    Text(String),
    /// Reasoning delta.
    Reasoning(String),
    /// Whole-answer text sent after the fact. Used only when no delta arrived,
    /// otherwise every answer would be doubled.
    Aggregate(String),
    /// The response finished. `response_id` is the parent id for the next turn.
    Done {
        /// Response id.
        response_id: Option<String>,
        /// Terminal status, normally `completed`.
        status: Option<String>,
    },
    /// A web source used by the answer.
    Source {
        /// Result URL.
        url: String,
        /// Result title, when present.
        title: Option<String>,
    },
    /// Upstream reported a failure inside the stream.
    Failed(GrokError),
    /// A frame we have no use for.
    Ignored,
}

/// Parses one text frame.
///
/// Unknown types and malformed JSON are [`Frame::Ignored`] rather than errors:
/// the site adds event types regularly, and a frame we cannot read is not a
/// reason to fail a request that is otherwise streaming fine.
pub fn parse_frame(raw: &str) -> Frame {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return Frame::Ignored;
    };
    // The event normally sits in `event`, but the older HTTP-style frames put
    // the fields at the top level, so accept both.
    let event = root.get("event").unwrap_or(&root);
    let Some(kind) = event.get("type").and_then(Value::as_str) else {
        return Frame::Ignored;
    };
    match kind {
        "session.created" => session_created(&root, event),
        "conversation.attached" => Frame::ConversationAttached {
            conversation_id: event
                .get("conversation")
                .and_then(|c| c.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        },
        "response.chunk" => {
            let Some(chunk) = event.get("chunk") else {
                return Frame::Ignored;
            };
            let text = chunk.get("text");
            let delta = text
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let channel = text
                .and_then(|t| t.get("channel"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            classify(channel, delta)
        }
        "response.output_text.delta" => classify(
            "CHANNEL_ASSISTANT_RESPONSE",
            event
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        // Only useful when no deltas arrived at all; the assembler decides.
        "response.output_text.done" => Frame::Aggregate(
            event
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        "response.done" => {
            let response = event.get("response");
            Frame::Done {
                response_id: response
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                status: response
                    .and_then(|r| r.get("status"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }
        }
        "response.search.result" => {
            let result = event.get("result");
            let url = result
                .and_then(|r| r.get("url"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if url.is_empty() {
                return Frame::Ignored;
            }
            Frame::Source {
                url: url.to_string(),
                title: result
                    .and_then(|r| r.get("title"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }
        }
        "response.grok.output" => match event.get("output").and_then(|o| o.get("stream_error")) {
            Some(error) => Frame::Failed(classify_error(error)),
            None => Frame::Ignored,
        },
        "error" => match event.get("error") {
            Some(error) => Frame::Failed(classify_error(error)),
            // An error frame with no body is still an error; guessing "unknown"
            // beats streaming on and reporting a truncated answer as complete.
            None => Frame::Failed(GrokError::Upstream {
                message: "upstream error frame without a body".to_string(),
                code: None,
            }),
        },
        "session.ended" => Frame::Failed(GrokError::Transport {
            detail: "session ended before the response finished".to_string(),
        }),
        _ => Frame::Ignored,
    }
}

/// Routes a delta by its channel.
fn classify(channel: &str, delta: &str) -> Frame {
    if delta.is_empty() {
        return Frame::Ignored;
    }
    let channel = channel.trim().to_ascii_uppercase();
    if channel.contains("ANALYSIS") || channel.contains("REASONING") {
        return Frame::Reasoning(delta.to_string());
    }
    if channel.is_empty() || channel == "CHANNEL_ASSISTANT_RESPONSE" {
        return Frame::Text(delta.to_string());
    }
    // Side-by-side variants and tool chatter: not the answer we are streaming.
    Frame::Ignored
}

/// Maps an upstream error object onto our taxonomy.
///
/// The two special cases are the ones a naive gateway gets wrong: an anti-bot
/// rejection looks like any other error frame, and retrying it is what gets the
/// account flagged harder; and a quota error is per account, so the account
/// must be parked rather than the request retried.
pub fn classify_error(error: &Value) -> GrokError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("upstream error without a message")
        .to_string();
    let code = error.get("code").and_then(|c| {
        c.as_i64()
            .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
    });
    let lower = message.to_ascii_lowercase();
    // `global_rate_limit` is the site's own congestion signal: it is about the
    // whole free tier, not this account, so it must not be read as a personal
    // rate limit or the pool gets parked for nothing.
    let kind = error
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind == "global_rate_limit"
        || lower.contains("temporarily unavailable")
        || lower.contains("high load")
        || lower.contains("overloaded")
    {
        return GrokError::Congestion { retry_after: None };
    }
    if code == Some(7) || lower.contains("anti-bot") || lower.contains("anti bot") {
        return GrokError::AntiBot;
    }
    if lower.contains("usage limit")
        || lower.contains("usage quota")
        || lower.contains("quota exceeded")
        || lower.contains("out of credits")
    {
        return GrokError::Quota {
            account: String::new(),
        };
    }
    if lower.contains("rate limit") || lower.contains("too many requests") || code == Some(429) {
        return GrokError::RateLimit { retry_after: None };
    }
    if lower.contains("unauthorized") || lower.contains("forbidden") || lower.contains("sign in") {
        return GrokError::Auth {
            account: String::new(),
        };
    }
    GrokError::Upstream { message, code }
}

/// One thing to emit downstream.
#[derive(Debug, Clone, PartialEq)]
pub enum Emission {
    /// The first chunk, which carries the role.
    Role,
    /// Answer text.
    Text(String),
    /// Reasoning text.
    Reasoning(String),
    /// A completed, validated set of calls.
    Calls(Vec<ToolCall>),
    /// Terminal chunk, with the finish reason.
    Finish(&'static str),
}

/// Builds an OpenAI answer out of frames.
///
/// The booleans are independent facts about the stream, not a state enum:
/// they can be true at once, so folding them into one value would only make the
/// questions harder to ask.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags of one stream, not a state machine"
)]
pub struct Assembler {
    id: String,
    model: String,
    created: u64,
    tools: Option<ToolConfig>,
    raw_tool_text: String,
    confirmed: bool,
    failure: Option<&'static str>,
    text: String,
    reasoning: String,
    /// Set once the role chunk has been emitted.
    started: bool,
    /// Set once a terminal emission has been produced.
    finished: bool,
    /// Whether any text delta arrived, which decides whether the
    /// `output_text.done` aggregate may be used.
    saw_delta: bool,
    /// Bytes of offered-tool text already streamed as ordinary prose.
    emitted: usize,
}

impl Assembler {
    /// Builds an assembler; offered tools require terminal validation.
    pub fn new(model: impl Into<String>, tools: &ToolConfig) -> Self {
        let has_tools = !tools.is_empty() && !tools.disabled();
        Self {
            id: format!("chatcmpl-{}", Uuid::new_v4().simple()),
            model: model.into(),
            created: now_unix(),
            tools: has_tools.then(|| tools.clone()),
            raw_tool_text: String::new(),
            confirmed: false,
            failure: None,
            text: String::new(),
            reasoning: String::new(),
            started: false,
            finished: false,
            saw_delta: false,
            emitted: 0,
        }
    }

    /// Response id used in every chunk.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Model id reported in every chunk.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Creation timestamp used in every chunk.
    #[must_use]
    pub fn created(&self) -> u64 {
        self.created
    }

    /// The answer as the client should see it, tool blocks removed.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Reasoning text, for clients that understand it.
    #[must_use]
    pub fn reasoning(&self) -> &str {
        &self.reasoning
    }

    /// Estimated output includes the validated tool request, not just visible prose.
    #[must_use]
    pub fn completion_tokens(&self) -> u32 {
        estimate_tokens(if self.tools.is_some() {
            &self.raw_tool_text
        } else {
            &self.text
        })
    }

    /// Feeds one frame, returning what to emit.
    pub fn feed(&mut self, frame: Frame) -> Vec<Emission> {
        let mut out = Vec::new();
        if self.finished || self.confirmed || self.failure.is_some() {
            return out;
        }
        match frame {
            Frame::Text(delta) => {
                self.saw_delta = true;
                self.push_text(&delta, &mut out);
            }
            Frame::Reasoning(delta) => {
                if !self.started {
                    self.started = true;
                    out.push(Emission::Role);
                }
                if delta.len()
                    > crate::providers::shared::completion::MAX_ANSWER
                        .saturating_sub(self.reasoning.len())
                {
                    self.failure = Some("response exceeded the text limit");
                    return out;
                }
                self.reasoning.push_str(&delta);
                out.push(Emission::Reasoning(delta));
            }
            // The aggregate arrives after the deltas; using it too would double
            // every answer, so it is only a fallback for a stream that produced
            // no deltas at all (some responses come back in one piece).
            Frame::Aggregate(text) => {
                if !self.saw_delta && !text.is_empty() {
                    self.saw_delta = true;
                    self.push_text(&text, &mut out);
                }
            }
            Frame::Done { status, .. } => {
                if status.as_deref() == Some("completed") {
                    self.confirmed = true;
                } else {
                    self.failure = Some("upstream stream ended without a complete answer");
                }
            }
            // Protocol frames, sources and failures are the driver's business; a
            // failure is reported by the driver, not folded into the answer.
            Frame::SessionCreated { .. }
            | Frame::ConversationAttached { .. }
            | Frame::Ignored
            | Frame::Source { .. } => {}
            Frame::Failed(_) => self.failure = Some("upstream stream error"),
        }
        out
    }

    // Text-only turns stream immediately. With optional tools, prose streams
    // until a byte could start tool syntax (split tags/JSON stay whole for the
    // terminal parse); forced/named calls buffer the answer until the confirmed
    // terminal frame so a partial model answer is never mistaken for a call.
    fn push_text(&mut self, delta: &str, out: &mut Vec<Emission>) {
        if !self.started {
            self.started = true;
            out.push(Emission::Role);
        }
        let limit = crate::providers::shared::completion::MAX_ANSWER;
        if self.tools.is_some() {
            if delta.len() > limit.saturating_sub(self.raw_tool_text.len()) {
                self.failure = Some("response exceeded the text limit");
                return;
            }
            self.raw_tool_text.push_str(delta);
            if self.optional_tools() {
                let visible_end = self.emitted + stream_hazard(&self.raw_tool_text[self.emitted..]);
                if visible_end > self.emitted {
                    let fresh = self.raw_tool_text[self.emitted..visible_end].to_string();
                    self.emitted = visible_end;
                    out.push(Emission::Text(fresh));
                }
            }
        } else {
            if delta.len() > limit.saturating_sub(self.text.len()) {
                self.failure = Some("response exceeded the text limit");
                return;
            }
            self.text.push_str(delta);
            out.push(Emission::Text(delta.to_string()));
        }
    }

    /// Whether offered tools leave the model free to answer in prose.
    fn optional_tools(&self) -> bool {
        match &self.tools {
            Some(tools) => !tools.forces_a_call(),
            None => true,
        }
    }

    /// Finalize once, only after an explicit successful upstream terminal event.
    pub fn finish(&mut self) -> Vec<Emission> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        if !self.confirmed {
            self.failure
                .get_or_insert("upstream stream ended without a complete answer");
        }
        if self.failure.is_some() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(tools) = &self.tools {
            let parsed = match tools.resolve_answer(&self.raw_tool_text) {
                Ok(parsed) => parsed,
                Err(error) => {
                    self.failure = Some(error);
                    return out;
                }
            };
            self.text = parsed.text;
            // Preserve a previously visible prose delimiter, without leaking a control block.
            if !parsed.calls.is_empty()
                && !self.text.is_empty()
                && let Some(tail) = self.raw_tool_text.strip_prefix(self.text.as_str())
            {
                self.text
                    .push_str(&tail[..tail.len() - tail.trim_start().len()]);
            }
            let remainder = if self.optional_tools() {
                remaining_after(&self.raw_tool_text[..self.emitted], &self.text)
            } else {
                self.text.clone()
            };
            if !remainder.is_empty() {
                out.push(Emission::Text(remainder));
            }
            if !parsed.calls.is_empty() {
                out.push(Emission::Calls(parsed.calls));
                out.push(Emission::Finish("tool_calls"));
                return out;
            }
        }
        if self.text.trim().is_empty() {
            self.failure = Some("upstream returned no usable text or tool call");
            return out;
        }
        out.push(Emission::Finish("stop"));
        out
    }

    /// Failure discovered while assembling an upstream response.
    #[must_use]
    pub fn failure(&self) -> Option<&'static str> {
        self.failure
    }

    /// Whether a terminal emission has been produced.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Whether the answer used the aggregate `output_text.done` fallback path.
    #[must_use]
    pub fn saw_delta(&self) -> bool {
        self.saw_delta
    }
}

/// Builds one SSE-ready chunk.
pub fn chunk(
    id: &str,
    model: &str,
    created: u64,
    delta: ChunkDelta,
    finish_reason: Option<&str>,
) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: id.to_string(),
        object: "chat.completion.chunk".to_string(),
        created,
        model: model.to_string(),
        choices: vec![ChunkChoice {
            index: 0,
            delta,
            finish_reason: finish_reason.map(str::to_string),
        }],
        usage: None,
    }
}

/// Rough token count for `usage`, using the same estimate as the reference:
/// four characters per token. Documented as an estimate because it is one —
/// clients use it for budgeting, not accounting.
#[must_use]
pub fn estimate_tokens(text: &str) -> u32 {
    let chars = text.chars().count();
    if chars == 0 {
        return 0;
    }
    u32::try_from(chars.div_ceil(4)).unwrap_or(u32::MAX)
}

/// Seconds since the epoch, saturating instead of panicking before 1970.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn session_created(root: &Value, event: &Value) -> Frame {
    Frame::SessionCreated {
        session_id: root
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        client_event_id: event
            .get("client_event_id")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::openai::{FunctionDefinition, Tool};

    fn frame(json: &str) -> Frame {
        parse_frame(json)
    }

    fn done_frame() -> Frame {
        Frame::Done {
            response_id: Some("fixture-response".into()),
            status: Some("completed".into()),
        }
    }
    fn tool_config() -> ToolConfig {
        ToolConfig::from_request(
            Some(&vec![Tool {
                r#type: Some("function".into()),
                function: FunctionDefinition {
                    name: "get_weather".into(),
                    description: None,
                    parameters: None,
                },
            }]),
            None,
            None,
        )
        .expect("valid tools")
    }

    #[test]
    fn session_and_attach_frames_are_classified() {
        assert_eq!(
            frame(
                r#"{"session_id":"abc","event":{"type":"session.created","client_event_id":"evt_init_1"}}"#
            ),
            Frame::SessionCreated {
                session_id: Some("abc".into()),
                client_event_id: Some("evt_init_1".into())
            }
        );
        assert_eq!(
            frame(r#"{"event":{"type":"conversation.attached","conversation":{"id":"abc"}}}"#),
            Frame::ConversationAttached {
                conversation_id: "abc".into()
            }
        );
    }

    #[test]
    fn global_congestion_is_not_a_personal_rate_limit() {
        // The site marks free-tier congestion with `kind`, and treating it as a
        // per-account rate limit parks every account for a site-wide problem.
        let error = frame(
            r#"{"session_id":"s","event":{"type":"response.grok.output","output":{"stream_error":{"kind":"global_rate_limit","message":"Service temporarily unavailable. Please try again later.","severity":"normal"}}}}"#,
        );
        match error {
            Frame::Failed(GrokError::Congestion { .. }) => {}
            other => panic!("expected congestion, got {other:?}"),
        }
    }

    #[test]
    fn response_done_without_explicit_completed_status_is_incomplete() {
        for status in [None, Some(String::new())] {
            let mut assembler = Assembler::new("grok-chat-fast", &ToolConfig::default());
            assembler.feed(Frame::Text("partial answer".into()));
            let terminal = assembler.feed(Frame::Done {
                response_id: Some("fixture-response".into()),
                status,
            });
            assert!(terminal.is_empty());
            assert!(assembler.finish().is_empty());
            assert_eq!(
                assembler.failure(),
                Some("upstream stream ended without a complete answer")
            );
        }
    }

    #[test]
    fn chunk_frames_are_routed_by_channel() {
        assert_eq!(
            frame(
                r#"{"event":{"type":"response.chunk","chunk":{"text":{"text":"hi","channel":"CHANNEL_ASSISTANT_RESPONSE"}}}}"#
            ),
            Frame::Text("hi".into())
        );
        assert_eq!(
            frame(
                r#"{"event":{"type":"response.chunk","chunk":{"text":{"text":"hmm","channel":"CHANNEL_ANALYSIS"}}}}"#
            ),
            Frame::Reasoning("hmm".into())
        );
        assert_eq!(
            frame(
                r#"{"event":{"type":"response.chunk","chunk":{"text":{"text":"variant","channel":"CHANNEL_SIDE_BY_SIDE_2"}}}}"#
            ),
            Frame::Ignored
        );
        // Empty channel is the assistant's own answer.
        assert_eq!(
            frame(
                r#"{"event":{"type":"response.chunk","chunk":{"text":{"text":"x","channel":""}}}}"#
            ),
            Frame::Text("x".into())
        );
    }

    #[test]
    fn done_and_search_frames_carry_state() {
        assert_eq!(
            frame(
                r#"{"event":{"type":"response.done","response":{"id":"resp_1","status":"completed"}}}"#
            ),
            Frame::Done {
                response_id: Some("resp_1".into()),
                status: Some("completed".into())
            }
        );
        assert_eq!(
            frame(
                r#"{"event":{"type":"response.search.result","result":{"url":"https://example.com","title":"T"}}}"#
            ),
            Frame::Source {
                url: "https://example.com".into(),
                title: Some("T".into())
            }
        );
    }

    #[test]
    fn error_frames_are_classified_not_flattened() {
        let Frame::Failed(GrokError::AntiBot) = frame(
            r#"{"event":{"type":"error","error":{"message":"anti-bot check failed","code":7}}}"#,
        ) else {
            panic!("expected AntiBot");
        };
        let Frame::Failed(GrokError::Quota { .. }) =
            frame(r#"{"event":{"type":"error","error":{"message":"usage limit reached"}}}"#)
        else {
            panic!("expected Quota");
        };
        let Frame::Failed(GrokError::Upstream { message, .. }) =
            frame(r#"{"event":{"type":"error","error":{"message":"boom","code":502}}}"#)
        else {
            panic!("expected Upstream");
        };
        assert_eq!(message, "boom");
    }

    #[test]
    fn junk_frames_are_ignored_without_failing_the_stream() {
        assert_eq!(frame("not json"), Frame::Ignored);
        assert_eq!(
            frame(r#"{"event":{"type":"some.new.event"}}"#),
            Frame::Ignored
        );
        assert_eq!(
            frame(r#"{"event":{"type":"response.chunk","chunk":{"tool_usage_card":{"id":"1"}}}}"#),
            Frame::Ignored
        );
    }

    #[test]
    fn assembler_streams_text_with_a_role_prefix_chunk() {
        let mut asm = Assembler::new("grok-chat-fast", &ToolConfig::default());
        assert_eq!(
            asm.feed(Frame::Text("Hel".into())),
            vec![Emission::Role, Emission::Text("Hel".into())]
        );
        assert_eq!(
            asm.feed(Frame::Text("lo".into())),
            vec![Emission::Text("lo".into())]
        );
        asm.feed(done_frame());
        let tail = asm.finish();
        assert_eq!(tail, vec![Emission::Finish("stop")]);
        assert_eq!(asm.text(), "Hello");
    }

    #[test]
    fn assembler_reports_tool_calls_as_finish_reason() {
        let mut asm = Assembler::new("grok-chat-fast", &tool_config());
        let mut emitted = Vec::new();
        emitted.extend(asm.feed(Frame::Text("checking ".into())));
        emitted.extend(asm.feed(Frame::Text(
            "<tool_calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call></tool_calls>".into(),
        )));
        assert!(
            !emitted.iter().any(|e| matches!(e, Emission::Calls(_))),
            "tool call before terminal"
        );
        emitted.extend(asm.feed(done_frame()));
        emitted.extend(asm.finish());
        assert!(emitted.contains(&Emission::Text("checking ".to_string())));
        let calls: Vec<&ToolCall> = emitted
            .iter()
            .filter_map(|e| match e {
                Emission::Calls(c) => Some(c.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "get_weather");
        assert!(matches!(
            emitted.last(),
            Some(Emission::Finish("tool_calls"))
        ));
        assert_eq!(asm.text(), "checking ");
    }

    #[test]
    fn optional_tools_stream_prose_and_hold_split_tool_markup_until_validation() {
        let mut asm = Assembler::new("fixture", &tool_config());
        assert_eq!(
            asm.feed(Frame::Text("Drafting ".into())),
            vec![Emission::Role, Emission::Text("Drafting ".to_string())]
        );
        assert!(asm.feed(Frame::Text("<tool_".into())).is_empty());
        assert!(
            asm.feed(Frame::Text(
                "calls><tool_call><tool_name>get_weather</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call></tool_calls>".into()
            ))
            .is_empty()
        );
        asm.feed(done_frame());
        let tail = asm.finish();
        let calls: Vec<&ToolCall> = tail
            .iter()
            .filter_map(|e| match e {
                Emission::Calls(calls) => Some(calls.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.name, "get_weather");
        assert!(
            !tail.iter().any(|e| matches!(e, Emission::Text(_))),
            "prose or markup was repeated after the call: {tail:?}"
        );
        assert!(matches!(tail.last(), Some(Emission::Finish("tool_calls"))));
        assert_eq!(asm.text(), "Drafting ");
    }

    #[test]
    fn optional_tools_braced_prose_streams_prefix_and_finishes_with_tail_once() {
        let mut asm = Assembler::new("fixture", &tool_config());
        assert_eq!(
            asm.feed(Frame::Text("Use {x}".into())),
            vec![Emission::Role, Emission::Text("Use ".to_string())]
        );
        assert!(asm.feed(Frame::Text(" and more.".into())).is_empty());
        asm.feed(done_frame());
        let tail = asm.finish();
        assert_eq!(
            tail,
            vec![
                Emission::Text("{x} and more.".to_string()),
                Emission::Finish("stop")
            ]
        );
        assert_eq!(asm.text(), "Use {x} and more.");
    }

    #[test]
    fn required_tools_hold_all_content_until_the_call_is_validated() {
        let tools = ToolConfig::from_request(
            Some(&vec![Tool {
                r#type: Some("function".into()),
                function: FunctionDefinition {
                    name: "get_weather".into(),
                    description: None,
                    parameters: None,
                },
            }]),
            Some(&crate::types::openai::ToolChoice::Mode("required".into())),
            None,
        )
        .expect("valid tools");
        let mut asm = Assembler::new("fixture", &tools);
        assert_eq!(
            asm.feed(Frame::Text(
                r#"{"name":"get_weather","arguments":{"city":"Perm"}}"#.into()
            )),
            vec![Emission::Role]
        );
        asm.feed(done_frame());
        let tail = asm.finish();
        assert!(
            tail.iter().any(|e| matches!(e, Emission::Calls(_))),
            "{tail:?}"
        );
        assert!(matches!(tail.last(), Some(Emission::Finish("tool_calls"))));
    }

    #[test]
    fn assembler_forwards_reasoning_separately() {
        let mut asm = Assembler::new("grok-chat-fast", &ToolConfig::default());
        let emitted = asm.feed(Frame::Reasoning("thinking".into()));
        assert_eq!(
            emitted,
            vec![Emission::Role, Emission::Reasoning("thinking".into())]
        );
        assert_eq!(asm.reasoning(), "thinking");
        assert!(asm.text().is_empty());
    }

    #[test]
    fn assembler_finishes_once() {
        let mut asm = Assembler::new("grok-chat-fast", &ToolConfig::default());
        asm.feed(Frame::Text("x".into()));
        asm.feed(done_frame());
        assert!(!asm.finish().is_empty());
        assert!(asm.finish().is_empty());
        assert!(asm.is_finished());
    }

    #[test]
    fn estimated_tokens_follow_the_reference_heuristic() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("привет"), 2);
    }

    #[test]
    fn chunk_shape_matches_openai() {
        let chunk = chunk(
            "id",
            "grok-chat-fast",
            1,
            ChunkDelta {
                role: Some("assistant".into()),
                ..Default::default()
            },
            None,
        );
        let json = serde_json::to_value(&chunk).expect("serialize");
        assert_eq!(json["object"], "chat.completion.chunk");
        assert_eq!(json["choices"][0]["delta"]["role"], "assistant");
        assert!(json["choices"][0]["finish_reason"].is_null());
    }

    #[test]
    fn truncated_or_failed_tool_turn_never_emits_an_executable_call() {
        for terminal in [
            None,
            Some(Frame::Done {
                response_id: Some("fixture".into()),
                status: Some("failed".into()),
            }),
        ] {
            let mut a = Assembler::new("fixture", &tool_config());
            let text = r#"{"name":"get_weather","arguments":{"city":"Perm"}}"#;
            let early = a.feed(Frame::Text(text.into()));
            assert_eq!(early, vec![Emission::Role]);
            if let Some(frame) = terminal {
                assert!(a.feed(frame).is_empty());
            }
            assert!(a.finish().is_empty());
            assert!(a.failure().is_some());
        }
    }

    #[test]
    fn successful_tool_turn_preserves_id_index_arguments_and_single_finish() {
        let mut a = Assembler::new("fixture", &tool_config());
        let id = a.id().to_owned();
        assert_eq!(
            a.feed(Frame::Text(
                r#"{"name":"get_weather","arguments":{"city":"#.into()
            )),
            vec![Emission::Role]
        );
        assert!(a.feed(Frame::Text(r#""Perm"}}"#.into())).is_empty());
        a.feed(done_frame());
        let tail = a.finish();
        let [Emission::Calls(calls), Emission::Finish("tool_calls")] = tail.as_slice() else {
            panic!("{tail:?}")
        };
        assert_eq!(calls.len(), 1);
        assert!(calls[0].id.as_ref().unwrap().starts_with("call_"));
        assert_eq!(calls[0].index, Some(0));
        assert_eq!(calls[0].function.arguments, r#"{"city":"Perm"}"#);
        assert_eq!(a.id(), id);
        assert!(a.finish().is_empty());
        assert!(a.completion_tokens() > 0);
    }
}
