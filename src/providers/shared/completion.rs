//! A bounded response adapter for text sites. A turn is never restarted by the
//! SSE writer. Only text known to be append-only may cross the socket early.
use std::{
    convert::Infallible,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json,
    http::{HeaderValue, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::{Stream, StreamExt};
use serde_json::{Value, json};

use super::toolbridge::ToolConfig;

pub(crate) enum Piece {
    Append(String),
    Snapshot(String),
    End,
    Stopped(&'static str),
    Fault(&'static str),
    RateLimited {
        quota: bool,
        retry_after: Option<u64>,
    },
}

pub(crate) const MAX_ANSWER: usize = 16 * 1024 * 1024;
#[derive(Clone, Copy)]
struct Failure {
    message: &'static str,
    kind: &'static str,
    code: &'static str,
    status: StatusCode,
    retry_after: Option<u64>,
}
impl From<&'static str> for Failure {
    fn from(message: &'static str) -> Self {
        Self {
            message,
            kind: "upstream_error",
            code: "incomplete_response",
            status: StatusCode::BAD_GATEWAY,
            retry_after: None,
        }
    }
}
impl Failure {
    fn limited(quota: bool, retry_after: Option<u64>) -> Self {
        Self {
            message: if quota {
                "upstream quota exhausted; wait for its reset"
            } else {
                "upstream rate limited this turn; retry later"
            },
            kind: "rate_limit_error",
            code: if quota {
                "upstream_quota_exhausted"
            } else {
                "upstream_rate_limited"
            },
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after,
        }
    }
    fn json(self) -> Value {
        let mut data = json!({"error":{"message":self.message,"type":self.kind,"code":self.code}});
        if let Some(wait) = self.retry_after {
            data["error"]["retry_after"] = json!(wait);
        }
        data
    }
    fn response(self) -> Response {
        let mut response = (self.status, Json(self.json())).into_response();
        if let Some(wait) = self.retry_after {
            response
                .headers_mut()
                .insert(http::header::RETRY_AFTER, wait.into());
        }
        response
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Disclosure {
    Plain,
    Hidden,
    Sifted,
}

impl Disclosure {
    fn for_tools(tools: &ToolConfig) -> Self {
        if tools.disabled() || tools.is_empty() {
            Self::Plain
        } else if tools.forces_a_call() {
            Self::Hidden
        } else {
            Self::Sifted
        }
    }
}

#[derive(Default)]
struct Text {
    body: String,
    done: bool,
    reason: Option<&'static str>,
    emitted: usize,
}

const CONTROL_TAGS: [&str; 6] = [
    "<tool_calls",
    "<tool_call",
    "<function_call",
    "<invoke",
    "<escape",
    "</escape",
];

/// Whether text starting at `<` can still become a tool/escape tag.
///
/// The matcher covers the spellings `toolbridge` may parse or strip: tool root
/// and call tags, `<function_call>`, `<invoke ` (rejected as an incomplete
/// control block), and the site's `<escape>` wrapper. A partial tag at the end
/// is held until the next delta decides it.
fn starts_control(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let lower: Vec<u8> = bytes[..bytes.len().min(16)]
        .iter()
        .map(u8::to_ascii_lowercase)
        .collect();
    for tag in CONTROL_TAGS {
        let expected = tag.as_bytes();
        if lower.len() < expected.len() {
            if bytes.len() == lower.len() && lower == expected[..lower.len()] {
                return true;
            }
            continue;
        }
        if lower[..expected.len()] != *expected {
            continue;
        }
        match tag {
            "<escape" | "</escape" => match lower.get(expected.len()) {
                Some(b'>') | None => return true,
                Some(_) => {}
            },
            "<invoke" => match lower.get(expected.len()) {
                Some(byte) if byte.is_ascii_whitespace() => return true,
                None => return true,
                Some(_) => {}
            },
            _ => return true,
        }
    }
    false
}

// No supported JSON call can begin with a non-string key. Hold a split
// key, or an escape wrapper that the terminal parser may remove first.
fn possible_object(after_brace: &str) -> bool {
    let next = after_brace.trim_start();
    next.is_empty() || next.starts_with(['"', '<'])
}

// A language label by itself is not enough to decide: a fenced call can
// still follow it. Release ordinary Markdown as soon as the body is clear.
fn possible_fenced_call(after_ticks: &str) -> bool {
    let body = after_ticks
        .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || "_+.-".contains(c))
        .trim_start();
    body.is_empty()
        || (body.starts_with('<') && starts_control(body))
        || body.strip_prefix('{').is_some_and(possible_object)
}

/// First possible control byte. Only the still-ambiguous suffix is held;
/// ordinary code, templates and non-JSON braces resume on disambiguation.
pub(crate) fn stream_hazard(body: &str) -> usize {
    let bytes = body.as_bytes();
    let mut index = 0;
    while index < body.len() {
        match bytes[index] {
            b'{' if possible_object(&body[index + 1..]) => return index,
            b'`' => {
                if body[index..]
                    .strip_prefix("```")
                    .is_some_and(possible_fenced_call)
                    || (body.len() - index <= 2 && bytes[index..].iter().all(|byte| *byte == b'`'))
                {
                    return index;
                }
                index += 1;
            }
            b'<' => {
                if starts_control(&body[index..]) {
                    return index;
                }
                index += 1;
            }
            _ => index += body[index..].chars().next().map_or(1, char::len_utf8),
        }
    }
    body.len()
}

/// Part of `full` not already sent as `emitted`.
///
/// Parsing may trim whitespace around a removed block, so the final text is not
/// always an extension of what streamed; after the longest common prefix the
/// remainder is new text, while any extra emitted suffix (a trailing newline or
/// closing fence) stays as already shown instead of being repeated.
pub(crate) fn remaining_after(emitted: &str, full: &str) -> String {
    if let Some(rest) = full.strip_prefix(emitted) {
        return rest.to_owned();
    }
    // The full tool parser trims the start of the entire answer, including
    // indentation sent before a call. Compare in the same coordinate system.
    let emitted = emitted.trim_start();
    let mut common = 0;
    for (left, right) in emitted.bytes().zip(full.bytes()) {
        if left != right {
            break;
        }
        common += 1;
    }
    while common > 0 && !full.is_char_boundary(common) {
        common -= 1;
    }
    full[common..].to_owned()
}

impl Text {
    fn push(&mut self, part: Piece, disclosure: Disclosure) -> Result<&str, Failure> {
        let before = self.body.len();
        let from = self.emitted;
        match part {
            Piece::Fault(e) => return Err(e.into()),
            Piece::RateLimited { quota, retry_after } => {
                return Err(Failure::limited(quota, retry_after));
            }
            Piece::End => self.done = true,
            Piece::Stopped(reason) => {
                self.reason = Some(reason);
                self.done = true;
            }
            Piece::Append(s) => {
                if s.len() > MAX_ANSWER.saturating_sub(before) {
                    return Err("response exceeded the text limit".into());
                }
                self.body.push_str(&s);
            }
            Piece::Snapshot(s) => {
                if s.len() > MAX_ANSWER {
                    return Err("response exceeded the text limit".into());
                }
                if disclosure == Disclosure::Plain && !s.starts_with(&self.body) {
                    return Err("upstream rewrote emitted text".into());
                }
                if disclosure == Disclosure::Sifted
                    && self.emitted > 0
                    && !s.starts_with(&self.body[..self.emitted])
                {
                    return Err("upstream rewrote emitted text".into());
                }
                self.body = s;
            }
        }
        if disclosure == Disclosure::Hidden {
            return Ok("");
        }
        let visible_end = match disclosure {
            Disclosure::Plain => self.body.len(),
            // Do not rescan all already-emitted prose for each token. A
            // possible split tag or fence is always in the retained suffix.
            Disclosure::Sifted => self.emitted + stream_hazard(&self.body[self.emitted..]),
            Disclosure::Hidden => unreachable!(),
        };
        if visible_end < self.emitted {
            return Err("upstream rewrote emitted text".into());
        }
        if visible_end == self.emitted {
            return Ok("");
        }
        let fresh = &self.body[from..visible_end];
        self.emitted = visible_end;
        Ok(fresh)
    }
}

fn estimate(s: &str) -> u32 {
    u32::try_from(s.chars().count().div_ceil(4)).unwrap_or(u32::MAX)
}

pub(crate) struct Turn {
    pub id: String,
    pub model: String,
    pub tools: ToolConfig,
    pub prompt_tokens: u32,
    pub include_usage: bool,
    pub streaming: bool,
    pub continue_header: bool,
}
impl Turn {
    pub fn new(
        model: &str,
        tools: ToolConfig,
        prompt: &str,
        request: &crate::types::openai::ChatCompletionRequest,
    ) -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            model: model.to_owned(),
            tools,
            prompt_tokens: estimate(prompt),
            include_usage: request.include_usage(),
            streaming: request.wants_stream(),
            continue_header: false,
        }
    }
    fn finish(
        &self,
        text: Text,
        sifted: bool,
    ) -> Result<(Value, &'static str, Value), &'static str> {
        if !text.done || (text.reason.is_none() && text.body.trim().is_empty()) {
            return Err("upstream stream ended without a complete answer");
        }
        let output = estimate(&text.body);
        let usage = json!({"prompt_tokens":self.prompt_tokens,"completion_tokens":output,"total_tokens":self.prompt_tokens.saturating_add(output)});
        let emitted = if sifted {
            text.body[..text.emitted].to_owned()
        } else {
            String::new()
        };
        let mut msg = json!({"role":"assistant"});
        if let Some(reason) = text.reason {
            // A cutoff is not a request to execute a tool, even if its partial
            // output looks like one. Keep ordinary text/refusal text visible.
            if !text.body.is_empty() && (reason == "content_filter" || !self.tools.forces_a_call())
            {
                let content = if !self.tools.disabled() && !self.tools.is_empty() {
                    // A truncated turn is never allowed to execute a call. Keep
                    // only prose that was safe to stream before control syntax.
                    let safe = &text.body[..stream_hazard(&text.body)];
                    if sifted {
                        remaining_after(&emitted, safe)
                    } else {
                        safe.to_owned()
                    }
                } else if sifted {
                    remaining_after(&emitted, &text.body)
                } else {
                    text.body
                };
                msg["content"] = Value::String(content);
            } else {
                msg["content"] = Value::Null;
            }
            return Ok((msg, reason, usage));
        }
        if self.tools.disabled() || self.tools.is_empty() {
            msg["content"] = Value::String(if sifted {
                remaining_after(&emitted, &text.body)
            } else {
                text.body
            });
            return Ok((msg, "stop", usage));
        }
        let parsed = self.tools.resolve_answer(&text.body)?;
        let content = if sifted {
            remaining_after(&emitted, &parsed.text)
        } else {
            parsed.text
        };
        if parsed.calls.is_empty() {
            msg["content"] = Value::String(content);
            return Ok((msg, "stop", usage));
        }
        msg["content"] = if content.is_empty() {
            Value::Null
        } else {
            Value::String(content)
        };
        msg["tool_calls"] = json!(parsed.calls);
        Ok((msg, "tool_calls", usage))
    }

    pub async fn reply(
        self,
        parts: impl Stream<Item = Piece> + Send + 'static,
        on_success: impl FnOnce(&str) + Send + 'static,
    ) -> Response {
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let header = self
            .continue_header
            .then(|| HeaderValue::from_str(&self.id).ok())
            .flatten();
        let disclosure = Disclosure::for_tools(&self.tools);
        let sifted = disclosure == Disclosure::Sifted;
        let mut parts = Box::pin(parts);
        let mut text = Text::default();
        let mut response = if self.streaming {
            let events = async_stream::stream! {
                let chunk=|choices:Value,usage:Option<Value>|{
                    let mut data=json!({"id":self.id,"model":self.model,"object":"chat.completion.chunk","created":created,"choices":choices});
                    if self.include_usage {data["usage"]=usage.unwrap_or(Value::Null);}
                    Event::default().data(data.to_string())
                };
                let delta=|d:Value,reason:Option<&str>|chunk(json!([{"index":0,"delta":d,"finish_reason":reason}]),None);
                yield Ok::<_,Infallible>(delta(json!({"role":"assistant"}),None));
                // Tool syntax is not user text. Ordinary prose streams while no
                // control spelling is possible; a forced/named call stays fully
                // hidden until the terminal parse validates it.
                let mut fault=None;
                while let Some(part)=parts.next().await {
                    match text.push(part,disclosure) {
                        Ok("")=>{},
                        Ok(s)=>yield Ok(delta(json!({"content":s}),None)),
                        Err(e)=>{fault=Some(e);break;}
                    }
                    if text.done {break;}
                }
                match fault.map_or_else(||self.finish(text,sifted).map_err(Failure::from),Err) {
                    Err(e)=>yield Ok(Event::default().data(e.json().to_string())),
                    Ok((mut msg,reason,usage))=>{
                        if disclosure != Disclosure::Plain {
                            if let Some(obj)=msg.as_object_mut(){obj.remove("role");}
                            yield Ok(delta(msg,None));
                        }
                        if matches!(reason, "stop" | "tool_calls") { on_success(&self.id); }
                        yield Ok(delta(json!({}),Some(reason)));
                        if self.include_usage {yield Ok(chunk(json!([]),Some(usage)));}
                    }
                }
                yield Ok(Event::default().data("[DONE]"));
            };
            Sse::new(events)
                .keep_alive(KeepAlive::default())
                .into_response()
        } else {
            while let Some(part) = parts.next().await {
                if let Err(e) = text.push(part, Disclosure::Hidden) {
                    return e.response();
                }
                if text.done {
                    break;
                }
            }
            let (mut message, reason, usage) = match self.finish(text, false) {
                Ok(x) => x,
                Err(e) => return Failure::from(e).response(),
            };
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls {
                    if let Some(obj) = call.as_object_mut() {
                        obj.remove("index");
                    }
                }
            }
            if matches!(reason, "stop" | "tool_calls") {
                on_success(&self.id);
            }
            Json(json!({"id":self.id,"model":self.model,"created":created,"object":"chat.completion","usage":usage,"choices":[{"index":0,"message":message,"finish_reason":reason}]})).into_response()
        };
        if let Some(h) = header {
            response.headers_mut().insert("x-clover-conversation", h);
        }
        response
            .headers_mut()
            .insert("x-clover-usage", HeaderValue::from_static("estimated"));
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_turn() -> Turn {
        Turn {
            id: "test".into(),
            model: "fixture".into(),
            tools: ToolConfig::from_request(None, None, None).unwrap(),
            streaming: true,
            prompt_tokens: 8,
            include_usage: true,
            continue_header: false,
        }
    }
    async fn frames(items: Vec<Piece>) -> String {
        let r = test_turn()
            .reply(futures::stream::iter(items), |_| {})
            .await;
        String::from_utf8(
            axum::body::to_bytes(r.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }
    #[tokio::test]
    async fn stream_contract_unicode_one_finish_one_usage_one_done() {
        let raw = frames(vec![
            Piece::Snapshot("ко".into()),
            Piece::Snapshot("кот".into()),
            Piece::Append("🍀".into()),
            Piece::End,
        ])
        .await;
        let events: Vec<Value> = raw
            .lines()
            .filter_map(|s| serde_json::from_str(s.strip_prefix("data: ")?).ok())
            .collect();
        assert_eq!(
            events
                .iter()
                .filter_map(|v| v.pointer("/choices/0/delta/content")?.as_str())
                .collect::<String>(),
            "кот🍀"
        );
        assert_eq!(
            events
                .iter()
                .filter(|v| v["choices"][0]["finish_reason"] == "stop")
                .count(),
            1
        );
        assert_eq!(events.last().unwrap()["choices"], json!([]));
        assert_eq!(events.last().unwrap()["usage"]["total_tokens"], 9);
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }
    #[tokio::test]
    async fn no_false_finish_after_failure_or_truncation() {
        for parts in [
            vec![Piece::Append("a".into())],
            vec![
                Piece::Snapshot("a".into()),
                Piece::Snapshot("b".into()),
                Piece::End,
            ],
            vec![Piece::Fault("upstream error")],
        ] {
            let raw = frames(parts).await;
            assert!(raw.contains("incomplete_response"));
            assert!(!raw.contains("\"stop\""));
        }
    }
    #[tokio::test]
    async fn agent_call_is_structured_without_copying_json_into_content() {
        let req:crate::types::openai::ChatCompletionRequest=serde_json::from_value(json!({"model":"fixture","messages":[{"role":"user","content":"test"}],"tools":[{"type":"function","function":{"name":"temperature","parameters":{"type":"object"}}}],"tool_choice":"required"})).unwrap();
        let tools =
            ToolConfig::from_request(req.tools.as_ref(), req.tool_choice.as_ref(), None).unwrap();
        let turn = Turn::new("fixture", tools, "test", &req);
        let input = r#"<tool_calls><tool_call><tool_name>temperature</tool_name><parameters>{"city":"Kazan"}</parameters></tool_call></tool_calls>"#;
        let reply = turn
            .reply(
                futures::stream::iter([Piece::Append(input.into()), Piece::End]),
                |_| {},
            )
            .await;
        let v: Value =
            serde_json::from_slice(&axum::body::to_bytes(reply.into_body(), 8192).await.unwrap())
                .unwrap();
        let choice = &v["choices"][0];
        assert_eq!(choice["finish_reason"], "tool_calls", "{v}");
        let call = &choice["message"]["tool_calls"][0];
        assert!(call.get("index").is_none());
        assert_eq!(call["function"]["name"], "temperature");
        assert_eq!(
            serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap()).unwrap()
                ["city"],
            "Kazan"
        );
    }

    fn with_optional_tools(streaming: bool) -> Turn {
        let req: crate::types::openai::ChatCompletionRequest = serde_json::from_value(json!({
            "model":"fixture","stream":streaming,"messages":[{"role":"user","content":"research"}],
            "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]
        })).unwrap();
        let tools =
            ToolConfig::from_request(req.tools.as_ref(), req.tool_choice.as_ref(), None).unwrap();
        Turn::new("fixture", tools, "research", &req)
    }

    #[tokio::test]
    async fn optional_tool_sse_opens_while_report_is_pending() {
        let (send, recv) = futures::channel::oneshot::channel::<String>();
        let parts = futures::stream::once(async move { Piece::Append(recv.await.unwrap()) })
            .chain(futures::stream::iter([Piece::End]));
        let mut events = with_optional_tools(true)
            .reply(parts, |_| {})
            .await
            .into_body()
            .into_data_stream();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            std::str::from_utf8(&first)
                .unwrap()
                .contains("\"role\":\"assistant\"")
        );
        let report = "The two sources agree; I cannot access the 2021 appendix.";
        send.send(report.into()).unwrap();
        let mut rest = Vec::new();
        while let Some(frame) = events.next().await {
            rest.extend_from_slice(&frame.unwrap());
        }
        let rest = String::from_utf8(rest).unwrap();
        assert_eq!(rest.matches(report).count(), 1);
        assert!(rest.contains("\"finish_reason\":\"stop\""));
    }

    fn sse_events(raw: &str) -> Vec<Value> {
        raw.lines()
            .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
            .collect()
    }

    fn sse_content(raw: &str) -> String {
        sse_events(raw)
            .iter()
            .filter_map(|v| v.pointer("/choices/0/delta/content")?.as_str())
            .collect()
    }

    fn optional_turn(choice: Option<Value>, streaming: bool) -> Turn {
        let mut request = json!({
            "model":"fixture","stream":streaming,"messages":[{"role":"user","content":"research"}],
            "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]
        });
        if let Some(choice) = choice {
            request["tool_choice"] = choice;
        }
        let req: crate::types::openai::ChatCompletionRequest =
            serde_json::from_value(request).unwrap();
        let tools =
            ToolConfig::from_request(req.tools.as_ref(), req.tool_choice.as_ref(), None).unwrap();
        Turn::new("fixture", tools, "research", &req)
    }

    #[tokio::test]
    async fn content_filter_does_not_emit_withheld_optional_tool_markup() {
        let unsafe_suffix = "<tool_calls><tool_call><tool_name>lookup</tool_name><parameters>{\"q\":\"private query\"}</parameters></tool_call></tool_calls>";
        let raw = String::from_utf8(
            axum::body::to_bytes(
                optional_turn(None, true)
                    .reply(
                        futures::stream::iter([
                            Piece::Append(format!("I can only share this prefix. {unsafe_suffix}")),
                            Piece::Stopped("content_filter"),
                        ]),
                        |_| {},
                    )
                    .await
                    .into_body(),
                65536,
            )
            .await
            .unwrap()
            .to_vec(),
        )
        .unwrap();
        assert_eq!(sse_content(&raw), "I can only share this prefix. ");
        assert!(
            !raw.contains("<tool_"),
            "withheld control markup leaked: {raw}"
        );
        assert!(
            !raw.contains("private query"),
            "tool arguments leaked: {raw}"
        );
        assert!(raw.contains("\"finish_reason\":\"content_filter\""));
        assert!(!raw.contains("\"finish_reason\":\"tool_calls\""));
    }

    #[tokio::test]
    async fn chat_quality_ordinary_code_arrives_while_the_source_is_open() {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();
        let parts = async_stream::stream! {
            while let Some(part) = rx.next().await {
                yield Piece::Append(part);
            }
            yield Piece::End;
        };
        let response = optional_turn(Some(json!("auto")), true)
            .reply(parts, |_| {})
            .await;
        let mut body = response.into_body().into_data_stream();
        let _role = body.next().await.unwrap().unwrap();
        let code = "```rust\nfn main() { println!(\"Привет 🍀\"); }\n";
        tx.unbounded_send(code.into()).unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), body.next())
            .await
            .expect("code must not stall until End")
            .unwrap()
            .unwrap();
        let mut raw = String::from_utf8(first.to_vec()).unwrap();
        assert_eq!(sse_content(&raw), code);
        tx.unbounded_send("```\nГотово".into()).unwrap();
        drop(tx);
        while let Some(frame) = body.next().await {
            raw.push_str(std::str::from_utf8(&frame.unwrap()).unwrap());
        }
        assert_eq!(sse_content(&raw), format!("{code}```\nГотово"));
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }

    #[tokio::test]
    async fn chat_quality_indented_prose_is_not_replayed_before_a_call() {
        let prefix = "\n  Проверяю… ";
        let parts = futures::stream::iter([
            Piece::Append(prefix.into()),
            Piece::Append("```xml\n<tool_".into()),
            Piece::Append(
                "calls><tool_call><tool_name>lookup</tool_name></tool_call></tool_calls>\n```"
                    .into(),
            ),
            Piece::End,
        ]);
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let raw = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(sse_content(raw), prefix);
        assert_eq!(raw.matches("\"finish_reason\":\"tool_calls\"").count(), 1);
    }

    #[tokio::test]
    async fn chat_quality_fenced_json_is_only_a_structured_call() {
        for block in [
            "```\n{\"name\":\"lookup\",\"arguments\":{}}\n```",
            "```json\n{\"tool_calls\":[{\"name\":\"lookup\",\"arguments\":{}}]}\n```",
        ] {
            let prefix = "  Ответ 🍀: ";
            let parts = futures::stream::iter(
                prefix
                    .chars()
                    .chain(block.chars())
                    .map(|c| Piece::Append(c.to_string()))
                    .chain([Piece::End]),
            );
            let response = optional_turn(None, true).reply(parts, |_| {}).await;
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let raw = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(sse_content(raw), prefix);
            assert_eq!(raw.matches("\"finish_reason\":\"tool_calls\"").count(), 1);
            assert_eq!(raw.matches("\"name\":\"lookup\"").count(), 1);
        }
    }

    #[tokio::test]
    async fn chat_quality_escape_wrapper_is_not_user_content() {
        let parts = futures::stream::iter([
            Piece::Append("  Пример: <esc".into()),
            Piece::Append("ape>{x}</escape>\n".into()),
            Piece::End,
        ]);
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(
            sse_content(std::str::from_utf8(&bytes).unwrap()),
            "  Пример: {x}\n"
        );
    }

    #[test]
    fn chat_quality_every_prefix_of_a_fenced_call_stays_hidden() {
        for block in [
            "```json\n{ \"name\":\"lookup\",\"arguments\":{}}\n```",
            "```xml\n<tool_calls><tool_call><tool_name>lookup</tool_name></tool_call></tool_calls>\n```",
            "```\n<function_call><name>lookup</name><arguments>{}</arguments></function_call>\n```",
        ] {
            for i in 1..=block.len() {
                assert_eq!(stream_hazard(&block[..i]), 0, "prefix length {i}");
            }
        }
    }

    #[test]
    fn chat_quality_length_keeps_safe_prose_without_executing_a_partial_call() {
        let mut text = Text::default();
        assert!(
            text.push(
                Piece::Append("Полезный ответ <tool_calls>".into()),
                Disclosure::Hidden
            )
            .is_ok()
        );
        assert!(
            text.push(Piece::Stopped("length"), Disclosure::Hidden)
                .is_ok()
        );
        let (msg, reason, _) = optional_turn(None, false).finish(text, false).unwrap();
        assert_eq!(reason, "length");
        assert_eq!(msg["content"], "Полезный ответ ");
        assert!(msg.get("tool_calls").is_none());
    }

    #[tokio::test]
    async fn optional_tool_prose_is_delivered_incrementally_without_duplication() {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();
        let parts = async_stream::stream! {
            while let Some(part) = rx.next().await {
                yield Piece::Append(part);
            }
            yield Piece::End;
        };
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let mut body = response.into_body().into_data_stream();
        let role = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        assert!(role.contains("\"role\":\"assistant\""));
        tx.unbounded_send("The two sources agree; ".into()).unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), body.next())
            .await
            .expect("ordinary prose must not wait for the end of generation")
            .unwrap()
            .unwrap();
        let first = String::from_utf8(first.to_vec()).unwrap();
        assert_eq!(sse_content(&first), "The two sources agree; ", "{first}");
        tx.unbounded_send("I cannot access the 2021 appendix.".into())
            .unwrap();
        let second = tokio::time::timeout(std::time::Duration::from_secs(2), body.next())
            .await
            .expect("the next prose delta must stream too")
            .unwrap()
            .unwrap();
        let second = String::from_utf8(second.to_vec()).unwrap();
        assert_eq!(sse_content(&second), "I cannot access the 2021 appendix.");
        drop(tx);
        let mut raw = format!("{first}{second}");
        while let Some(frame) = body.next().await {
            raw.push_str(std::str::from_utf8(&frame.unwrap()).unwrap());
        }
        assert_eq!(
            sse_content(&raw),
            "The two sources agree; I cannot access the 2021 appendix.",
            "text was duplicated or reordered: {raw}"
        );
        assert!(raw.contains("\"finish_reason\":\"stop\""));
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }

    #[tokio::test]
    async fn optional_tool_markup_split_across_deltas_never_streams_and_prose_stays_once() {
        let chunks = [
            "Let me check. ",
            "<tool_",
            "calls>\n<tool_call><tool_name>look",
            "up</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call></tool_calls>",
        ];
        let parts = futures::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Piece::Append(chunk.into()))
                .chain(std::iter::once(Piece::End)),
        );
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let raw = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        let content = sse_content(&raw);
        assert_eq!(
            content, "Let me check. ",
            "markup leaked or duplicated: {content:?}"
        );
        assert!(
            !raw.contains("<tool_"),
            "tool markup reached the stream: {raw}"
        );
        let events = sse_events(&raw);
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|v| v.pointer("/choices/0/delta/tool_calls/0"))
            .collect();
        assert_eq!(calls.len(), 1, "{raw}");
        assert_eq!(calls[0]["function"]["name"], "lookup");
        assert_eq!(
            serde_json::from_str::<Value>(calls[0]["function"]["arguments"].as_str().unwrap())
                .unwrap()["city"],
            "Perm"
        );
        assert_eq!(
            events
                .iter()
                .filter(|v| v["choices"][0]["finish_reason"] == "tool_calls")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn optional_tool_json_call_split_across_deltas_is_parsed_without_leaking_json() {
        let chunks = [
            "Checking now. ",
            "{\"name\":\"look",
            "up\",\"arguments\":{\"city\":\"Perm\"}}",
        ];
        let parts = futures::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Piece::Append(chunk.into()))
                .chain(std::iter::once(Piece::End)),
        );
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let raw = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(sse_content(&raw), "Checking now. ", "{raw}");
        assert!(
            !sse_content(&raw).contains("lookup"),
            "call JSON reached content: {raw}"
        );
        let events = sse_events(&raw);
        let calls: Vec<&Value> = events
            .iter()
            .filter_map(|v| v.pointer("/choices/0/delta/tool_calls/0"))
            .collect();
        assert_eq!(calls.len(), 1, "{raw}");
        assert_eq!(calls[0]["function"]["name"], "lookup");
        assert_eq!(
            serde_json::from_str::<Value>(calls[0]["function"]["arguments"].as_str().unwrap())
                .unwrap()["city"],
            "Perm"
        );
    }

    #[tokio::test]
    async fn required_and_named_tool_calls_never_emit_content_before_validation() {
        for choice in [
            json!("required"),
            json!({"type":"function","function":{"name":"lookup"}}),
        ] {
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();
            let parts = async_stream::stream! {
                while let Some(part) = rx.next().await {
                    yield Piece::Append(part);
                }
                yield Piece::End;
            };
            let response = optional_turn(Some(choice), true).reply(parts, |_| {}).await;
            let mut body = response.into_body().into_data_stream();
            let role = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
            assert!(role.contains("\"role\":\"assistant\""));
            tx.unbounded_send("<tool_calls><tool_call><tool_name>look".into())
                .unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(80), body.next())
                    .await
                    .is_err(),
                "a forced call leaked content or markup before completion"
            );
            tx.unbounded_send(
                "up</tool_name><parameters>{\"city\":\"Perm\"}</parameters></tool_call></tool_calls>"
                    .into(),
            )
            .unwrap();
            drop(tx);
            let mut raw = String::new();
            while let Some(frame) = body.next().await {
                raw.push_str(std::str::from_utf8(&frame.unwrap()).unwrap());
            }
            assert_eq!(sse_content(&raw), "", "forced call leaked text: {raw}");
            let events = sse_events(&raw);
            let calls: Vec<&Value> = events
                .iter()
                .filter_map(|v| v.pointer("/choices/0/delta/tool_calls/0"))
                .collect();
            assert_eq!(calls.len(), 1, "{raw}");
            assert_eq!(calls[0]["function"]["name"], "lookup");
            assert_eq!(
                events
                    .iter()
                    .filter(|v| v["choices"][0]["finish_reason"] == "tool_calls")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn optional_tool_braced_prose_streams_safe_prefix_and_finishes_with_remainder_once() {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();
        let parts = async_stream::stream! {
            while let Some(part) = rx.next().await {
                yield Piece::Append(part);
            }
            yield Piece::End;
        };
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let mut body = response.into_body().into_data_stream();
        let role = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        assert!(role.contains("\"role\":\"assistant\""));
        tx.unbounded_send("Use {".into()).unwrap();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), body.next())
            .await
            .expect("the prefix before a brace is ordinary prose")
            .unwrap()
            .unwrap();
        let first = String::from_utf8(first.to_vec()).unwrap();
        assert_eq!(
            sse_content(&first),
            "Use ",
            "a brace must hold the JSON-risk tail"
        );
        tx.unbounded_send("x} and more.".into()).unwrap();
        let next = tokio::time::timeout(std::time::Duration::from_secs(2), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let next = std::str::from_utf8(&next).unwrap();
        assert_eq!(sse_content(next), "{x} and more.");
        drop(tx);
        let mut raw = first + next;
        while let Some(frame) = body.next().await {
            raw.push_str(std::str::from_utf8(&frame.unwrap()).unwrap());
        }
        let content = sse_content(&raw);
        assert_eq!(content, "Use {x} and more.", "duplicated: {content:?}");
        assert_eq!(content.matches("{x}").count(), 1);
        assert!(raw.contains("\"finish_reason\":\"stop\""));
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }

    #[tokio::test]
    async fn optional_tool_failure_after_partial_text_reports_error_without_false_finish() {
        let parts = futures::stream::iter(vec![
            Piece::Append("Partial answer. ".into()),
            Piece::Append("<tool_".into()),
            Piece::Fault("upstream error"),
        ]);
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let raw = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(sse_content(&raw), "Partial answer. ", "{raw}");
        assert!(raw.contains("upstream error") || raw.contains("incomplete_response"));
        assert!(!raw.contains("\"finish_reason\":\""));
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }

    #[tokio::test]
    async fn optional_tool_snapshot_cannot_rewrite_text_already_streamed() {
        let parts = futures::stream::iter(vec![
            Piece::Append("hello ".into()),
            Piece::Snapshot("help ".into()),
            Piece::End,
        ]);
        let response = optional_turn(None, true).reply(parts, |_| {}).await;
        let raw = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(sse_content(&raw), "hello ", "{raw}");
        assert!(
            raw.contains("upstream rewrote emitted text"),
            "rewrite of already streamed prose must fail: {raw}"
        );
        assert!(!raw.contains("\"finish_reason\":\"stop\""));
    }

    #[tokio::test]
    async fn optional_tool_nonstream_plain_prose_returns_the_whole_message() {
        let response = optional_turn(None, false)
            .reply(
                futures::stream::iter([Piece::Append("Plain answer.".into()), Piece::End]),
                |_| {},
            )
            .await;
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(value["choices"][0]["message"]["content"], "Plain answer.");
        assert_eq!(value["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn invalid_control_block_does_not_replace_prose_with_markup_or_empty_success() {
        let turn = with_optional_tools(false);
        let block = "<tool_calls><tool_call><tool_name>unknown</tool_name><parameters>{}</parameters></tool_call></tool_calls>";
        let text = |s: String| Text {
            body: s,
            done: true,
            reason: None,
            emitted: 0,
        };
        let (msg, _, _) = turn
            .finish(text(format!("Useful summary.\n{block}")), false)
            .unwrap();
        assert_eq!(msg["content"], "Useful summary.");
        assert!(turn.finish(text(block.into()), false).is_err());
    }

    #[tokio::test]
    async fn downstream_receives_text_before_upstream_finishes() {
        let source = futures::stream::iter([Piece::Append("early".into())])
            .chain(futures::stream::pending());
        let mut out = test_turn()
            .reply(source, |_| panic!("unfinished"))
            .await
            .into_body()
            .into_data_stream();
        let _role = out.next().await;
        let data = tokio::time::timeout(std::time::Duration::from_secs(2), out.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(std::str::from_utf8(&data).unwrap().contains("early"));
    }

    #[tokio::test]
    async fn stream_rate_limit_is_not_a_success_and_nonstream_returns_429() {
        let raw = frames(vec![
            Piece::Append("partial".into()),
            Piece::RateLimited {
                quota: false,
                retry_after: Some(73),
            },
        ])
        .await;
        assert!(raw.contains("upstream_rate_limited"));
        assert!(raw.contains("rate_limit_error"));
        assert!(raw.contains("\"retry_after\":73"));
        assert!(!raw.contains("\"finish_reason\":\"stop\""));
        assert_eq!(raw.matches("[DONE]").count(), 1);
        let mut turn = test_turn();
        turn.streaming = false;
        let response = turn
            .reply(
                futures::stream::iter([Piece::RateLimited {
                    quota: true,
                    retry_after: Some(91),
                }]),
                |_| panic!("not success"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[http::header::RETRY_AFTER], "91");
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "upstream_quota_exhausted");
    }

    #[tokio::test]
    async fn downstream_cancellation_drops_upstream_without_committing_the_turn() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Guard(dropped.clone());
        let source = async_stream::stream! {
            let _guard=guard;
            yield Piece::Append("partial".into());
            futures::future::pending::<()>().await;
        };
        let mut body = test_turn()
            .reply(source, |_| panic!("cancelled response committed"))
            .await
            .into_body()
            .into_data_stream();
        assert!(body.next().await.is_some());
        assert!(body.next().await.is_some());
        drop(body);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn agent_tool_turn_releases_only_validated_complete_calls_then_one_finish() {
        let (send, recv) = futures::channel::oneshot::channel::<()>();
        let response = with_optional_tools(true)
            .reply(
                async_stream::stream! {
                    yield Piece::Append(r#"{"name":"lookup","arguments":{"x":1}}"#.into());
                    recv.await.unwrap();
                    yield Piece::End;
                },
                |_| {},
            )
            .await;
        let mut body = response.into_body().into_data_stream();
        let role = body.next().await.unwrap().unwrap();
        assert!(
            std::str::from_utf8(&role)
                .unwrap()
                .contains("\"role\":\"assistant\"")
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), body.next())
                .await
                .is_err()
        );
        send.send(()).unwrap();
        let mut rest = Vec::new();
        while let Some(frame) = body.next().await {
            rest.extend_from_slice(&frame.unwrap());
        }
        let raw = std::str::from_utf8(&rest).unwrap();
        let values: Vec<Value> = raw
            .lines()
            .filter_map(|s| serde_json::from_str(s.strip_prefix("data: ")?).ok())
            .collect();
        let call = &values[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(call["index"], 0);
        assert_eq!(call["function"]["arguments"], r#"{"x":1}"#);
        assert!(call["id"].as_str().unwrap().starts_with("call_"));
        assert_eq!(
            values
                .iter()
                .filter(|v| v["choices"][0]["finish_reason"] == "tool_calls")
                .count(),
            1
        );
        assert_eq!(raw.matches("[DONE]").count(), 1);
    }
    #[tokio::test]
    async fn two_tool_turns_replay_the_exact_previous_ids_and_results() {
        let call_answer =
            |name: &str, n: u32| format!(r#"{{"name":"{name}","arguments":{{"n":{n}}}}}"#);
        let mut history = vec![json!({"role":"user","content":"Find two sequential measurements"})];
        for n in [1, 2] {
            let turn = with_optional_tools(true);
            let r = turn
                .reply(
                    futures::stream::iter([Piece::Append(call_answer("lookup", n)), Piece::End]),
                    |_| {},
                )
                .await;
            let bytes = axum::body::to_bytes(r.into_body(), 8192).await.unwrap();
            let raw = std::str::from_utf8(&bytes).unwrap();
            let frames: Vec<Value> = raw
                .lines()
                .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
                .collect();
            let mut call = frames
                .iter()
                .find_map(|f| f.pointer("/choices/0/delta/tool_calls/0"))
                .unwrap()
                .clone();
            call.as_object_mut().unwrap().remove("index");
            let id = call["id"].as_str().unwrap().to_owned();
            history.push(json!({"role":"assistant","content":null,"tool_calls":[call]}));
            history.push(
                json!({"role":"tool","tool_call_id":id,"content":format!("measurement {n}")}),
            );
            let messages: Vec<crate::types::openai::ChatMessage> =
                serde_json::from_value(json!(history)).unwrap();
            let prompt = crate::providers::shared::toolbridge::render_messages(&messages);
            assert!(prompt.contains(&id));
            assert!(prompt.contains(&format!("measurement {n}")));
            if n == 2 {
                assert!(prompt.contains("measurement 1"));
            }
        }
        let raw = frames(vec![
            Piece::Append("Both measurements received.".into()),
            Piece::End,
        ])
        .await;
        assert!(raw.contains("Both measurements received."));
        assert!(raw.contains("\"finish_reason\":\"stop\""));
    }
}
