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
#[derive(Default)]
struct Text {
    body: String,
    done: bool,
    reason: Option<&'static str>,
}
impl Text {
    fn push(&mut self, part: Piece, visible: bool) -> Result<&str, Failure> {
        let before = self.body.len();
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
                if visible && !s.starts_with(&self.body) {
                    return Err("upstream rewrote emitted text".into());
                }
                self.body = s;
            }
        }
        Ok(if visible { &self.body[before..] } else { "" })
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
    fn finish(&self, text: Text) -> Result<(Value, &'static str, Value), &'static str> {
        if !text.done || (text.reason.is_none() && text.body.trim().is_empty()) {
            return Err("upstream stream ended without a complete answer");
        }
        let output = estimate(&text.body);
        let usage = json!({"prompt_tokens":self.prompt_tokens,"completion_tokens":output,"total_tokens":self.prompt_tokens.saturating_add(output)});
        let mut msg = json!({"role":"assistant"});
        if let Some(reason) = text.reason {
            // A cutoff is not a request to execute a tool, even if its partial
            // output looks like one. Keep ordinary text/refusal text visible.
            if !text.body.is_empty()
                && (reason == "content_filter" || self.tools.disabled() || self.tools.is_empty())
            {
                msg["content"] = Value::String(text.body);
            } else {
                msg["content"] = Value::Null;
            }
            return Ok((msg, reason, usage));
        }
        if self.tools.disabled() || self.tools.is_empty() {
            msg["content"] = Value::String(text.body);
            return Ok((msg, "stop", usage));
        }
        let parsed = self.tools.resolve_answer(&text.body)?;
        if parsed.calls.is_empty() {
            msg["content"] = Value::String(parsed.text);
            return Ok((msg, "stop", usage));
        }
        msg["content"] = if parsed.text.is_empty() {
            Value::Null
        } else {
            Value::String(parsed.text)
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
                // Tool syntax is not user text. Validate a whole tool turn before emitting any part of it.
                let visible=self.tools.disabled() || self.tools.is_empty();
                let mut fault=None;
                while let Some(part)=parts.next().await {
                    match text.push(part,visible) {
                        Ok("")=>{},
                        Ok(s)=>yield Ok(delta(json!({"content":s}),None)),
                        Err(e)=>{fault=Some(e);break;}
                    }
                    if text.done {break;}
                }
                match fault.map_or_else(||self.finish(text).map_err(Failure::from),Err) {
                    Err(e)=>yield Ok(Event::default().data(e.json().to_string())),
                    Ok((mut msg,reason,usage))=>{
                        if !visible {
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
                if let Err(e) = text.push(part, false) {
                    return e.response();
                }
                if text.done {
                    break;
                }
            }
            let (mut message, reason, usage) = match self.finish(text) {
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

    #[test]
    fn invalid_control_block_does_not_replace_prose_with_markup_or_empty_success() {
        let turn = with_optional_tools(false);
        let block = "<tool_calls><tool_call><tool_name>unknown</tool_name><parameters>{}</parameters></tool_call></tool_calls>";
        let text = |s: String| Text {
            body: s,
            done: true,
            reason: None,
        };
        let (msg, _, _) = turn
            .finish(text(format!("Useful summary.\n{block}")))
            .unwrap();
        assert_eq!(msg["content"], "Useful summary.");
        assert!(turn.finish(text(block.into())).is_err());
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
