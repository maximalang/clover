//! Preserve Claude block framing and stable ids across the OpenAI adapter.
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use anthropic_wire::CreateMessageResponse;
use axum::response::sse::Event;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub(crate) fn oai_stop_reason(reason: &Value) -> &'static str {
    match reason.as_str() {
        Some("max_tokens" | "model_context_window_exceeded") => "length",
        Some("tool_use") => "tool_calls",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}
fn usage(u: &Value) -> Value {
    let cached = u["cache_read_input_tokens"].as_u64().unwrap_or_default();
    let input = u["input_tokens"]
        .as_u64()
        .unwrap_or_default()
        .saturating_add(cached)
        .saturating_add(
            u["cache_creation_input_tokens"]
                .as_u64()
                .unwrap_or_default(),
        );
    let output = u["output_tokens"].as_u64().unwrap_or_default();
    json!({"prompt_tokens":input,"completion_tokens":output,"total_tokens":input.saturating_add(output),"prompt_tokens_details":{"cached_tokens":cached}})
}

#[derive(Default)]
struct Adapter {
    id: String,
    model: String,
    created: u64,
    tools: BTreeMap<u64, usize>,
    stop: Value,
    tokens: Value,
    include_usage: bool,
    started: bool,
    done: bool,
}
impl Adapter {
    fn chunk(&self, delta: &Value, finish: Option<&str>) -> Value {
        let mut chunk = json!({"id":self.id,"model":self.model,"object":"chat.completion.chunk","created":self.created,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        if self.include_usage {
            chunk["usage"] = Value::Null;
        }
        chunk
    }
    fn feed(&mut self, v: &Value) -> Result<Vec<Value>, &'static str> {
        let mut out = Vec::new();
        if self.done {
            return Ok(out);
        }
        let kind = v["type"].as_str().unwrap_or_default();
        if kind == "error" || v.get("error").is_some_and(|e| !e.is_null()) {
            return Err("Claude stream error");
        }
        if kind == "ping" {
            return Ok(out);
        }
        if !self.started {
            let start = &v["message"];
            if let Some(id) = start["id"].as_str() {
                id.clone_into(&mut self.id);
            }
            if let Some(model) = start["model"].as_str() {
                model.clone_into(&mut self.model);
            }
            self.tokens = start["usage"].clone();
            self.started = true;
            out.push(self.chunk(&json!({"role":"assistant"}), None));
        }
        let index = v["index"].as_u64().unwrap_or_default();
        let delta = &v["delta"];
        let block = &v["content_block"];
        match kind {
            "content_block_start" if block["type"] == "tool_use" => {
                let slot = self.tools.len();
                self.tools.insert(index, slot);
                let id = block["id"].as_str().ok_or("missing tool id")?;
                let name = block["name"].as_str().ok_or("missing tool name")?;
                let args = block["input"]
                    .as_object()
                    .filter(|o| !o.is_empty())
                    .map(|_| block["input"].to_string())
                    .unwrap_or_default();
                out.push(self.chunk(&json!({"tool_calls":[{"index":slot,"id":id,"type":"function","function":{"name":name,"arguments":args}}]}),None));
            }
            "content_block_start" if block["text"].as_str().is_some_and(|s| !s.is_empty()) => {
                out.push(self.chunk(&json!({"content":block["text"]}), None));
            }
            "content_block_delta" => match delta["type"].as_str() {
                Some("text_delta") => out.push(self.chunk(&json!({"content":delta["text"]}), None)),
                Some("input_json_delta") => {
                    let slot = self.tools.get(&index).ok_or("missing tool start")?;
                    let args = delta["partial_json"]
                        .as_str()
                        .ok_or("missing argument delta")?;
                    out.push(self.chunk(
                        &json!({"tool_calls":[{"index":slot,"function":{"arguments":args}}]}),
                        None,
                    ));
                }
                _ => {}
            },
            "message_delta" => {
                self.stop = delta["stop_reason"].clone();
                if let Some(tokens) = v["usage"].as_object() {
                    for (k, val) in tokens {
                        self.tokens[k] = val.clone();
                    }
                }
            }
            "message_stop" => self.done = true,
            _ if v["completion"].is_string() => {
                out.push(self.chunk(&json!({"content":v["completion"]}), None));
                if v["stop_reason"].is_string() {
                    self.stop = v["stop_reason"].clone();
                    self.done = true;
                }
            }
            _ => {}
        }
        if self.done {
            out.push(self.chunk(&json!({}), Some(oai_stop_reason(&self.stop))));
            if self.include_usage && self.tokens.is_object() {
                let mut tail = self.chunk(&Value::Null, None);
                tail["choices"] = json!([]);
                tail["usage"] = usage(&self.tokens);
                out.push(tail);
            }
        }
        Ok(out)
    }
}

pub fn transform_stream<I, E>(
    s: I,
    model: String,
    include_usage: bool,
) -> impl Stream<Item = Result<Event, E>>
where
    I: Stream<Item = Result<eventsource_stream::Event, E>>,
{
    async_stream::stream! {
        let mut adapter=Adapter{id:format!("chatcmpl-{}",uuid::Uuid::new_v4().simple()),model,include_usage,created:now(),..Default::default()};
        futures::pin_mut!(s);
        while let Some(item)=s.next().await {
            let event=match item {Ok(v)=>v,Err(e)=>{yield Err(e);return;}};
            if event.data.trim().is_empty(){continue;}
            let Ok(value)=serde_json::from_str::<Value>(&event.data)else{break;};
            let Ok(frames)=adapter.feed(&value)else{break;};
            for frame in frames{yield Ok(Event::default().data(frame.to_string()));}
            if adapter.done{break;}
        }
        if !adapter.done {yield Ok(Event::default().data(json!({"error":{"message":"Claude stream interrupted","code":"incomplete_response"}}).to_string()));}
        yield Ok(Event::default().data("[DONE]"));
    }
}

pub fn transforms_json(input: &CreateMessageResponse) -> Value {
    let data = json!(input);
    let mut text = String::new();
    let mut calls = Vec::new();
    for block in data["content"].as_array().into_iter().flatten() {
        if block["type"] == "tool_use" {
            calls.push(json!({"type":"function","id":block["id"],"function":{"name":block["name"],"arguments":block["input"].to_string()}}));
        } else if let Some(s) = block["text"].as_str() {
            text.push_str(s);
        }
    }
    let mut msg = json!({"role":"assistant","content":text});
    if !calls.is_empty() {
        msg["tool_calls"] = Value::Array(calls);
        if text.is_empty() {
            msg["content"] = Value::Null;
        }
    }
    let mut result = json!({"id":input.id,"object":"chat.completion","model":input.model,"created":now(),"choices":[{"index":0,"message":msg,"finish_reason":oai_stop_reason(&data["stop_reason"])}]});
    if data["usage"].is_object() {
        result["usage"] = usage(&data["usage"]);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tool_blocks_use_call_indices_not_mixed_content_indices() {
        let mut a = Adapter {
            include_usage: true,
            ..Default::default()
        };
        a.feed(&json!({"type":"message_start","message":{"id":"test","model":"fixture","usage":{"input_tokens":20,"cache_read_input_tokens":8}}})).unwrap();
        let start=a.feed(&json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"c","name":"weather","input":{}}})).unwrap();
        assert_eq!(start[0]["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        let args=a.feed(&json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"a\":1}"}})).unwrap();
        assert_eq!(
            args[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        a.feed(&json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}})).unwrap();
        let tail = a.feed(&json!({"type":"message_stop"})).unwrap();
        assert_eq!(tail[0]["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(tail[1]["usage"]["total_tokens"], 30);
        assert!(a.feed(&json!({"type":"message_stop"})).unwrap().is_empty());
    }
}
