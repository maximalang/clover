//! Provider dispatch for `/v1/chat/completions`.
//!
//! Clewdr's OpenAI endpoint was hard-wired to the Claude web provider: the
//! handler took a `ClaudeWebPreprocess` extractor, which converts the body into
//! Anthropic parameters before anything else could look at it. Routing a second
//! upstream in means deciding *before* that conversion, on the only field that
//! names a provider: `model`.
//!
//! The body is therefore read once, inspected, and — for the Claude branch —
//! handed back to the original extractor as if nothing had happened. That keeps
//! the Claude path byte-identical to what it was, which matters: a mistyped
//! header in a re-serialized body would break every existing client.
//!
//! Two things happen around every branch: a leaf switched off from the clover
//! window is refused before any account is touched, and the answer is timed and
//! metered on the way out (`services::stats`).

use std::{sync::Arc, time::Instant};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{FromRequest, State},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
/// Same ceiling the router applies to every request body.
use eventsource_stream::Eventsource;
use futures::StreamExt;

use crate::{
    config::CLEWDR_CONFIG,
    middleware::claude::ClaudeWebPreprocess,
    providers::{
        LLMProvider,
        claude::{ClaudeInvocation, ClaudeProviderResponse, ClaudeWebProvider},
        grok::chat,
        leaf_for,
    },
    services::stats,
    types::openai::{ChatCompletionRequest, ErrorResponse},
};
#[derive(serde::Deserialize)]
struct StreamMeta {
    model: String,
    stream_options: Option<crate::types::openai::StreamOptions>,
}

const MAX_BODY: usize = 32 * 1024 * 1024;

/// Never replay work or select another account during a site-wide wait.
fn provider_cooldown(leaf: &str) -> Option<Response> {
    let delay = crate::providers::shared::availability::wait_for(leaf)?.as_secs();
    let error = ErrorResponse::new(
        "rate_limit_error",
        Some("provider_cooldown"),
        format!("{leaf} is on cooldown; retry after {delay} seconds"),
    );
    Some(
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(http::header::RETRY_AFTER, delay.to_string())],
            Json(error),
        )
            .into_response(),
    )
}

/// Axum handler for `/v1/chat/completions`.
///
/// Always returns a [`Response`]: a rejected body, an unknown model and an
/// upstream failure each reach the client with their own status and shape, and
/// none of them has to be squeezed through the Claude error type.
pub async fn api_oai_chat(
    State(provider): State<Arc<ClaudeWebProvider>>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = match to_bytes(body, MAX_BODY).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return bad_request(
                "invalid_request",
                format!("could not read the request body: {error}"),
            );
        }
    };

    // Which leaf claims this model? The table lives in `providers`, so a new site
    // is a new module plus one entry there, not an edit here.
    let claimed = claimed_leaf(&bytes);
    let leaf_name = claimed.unwrap_or("claude");
    if CLEWDR_CONFIG.load().disabled_off(leaf_name) {
        return leaf_disabled(leaf_name);
    }
    if let Some(response) = provider_cooldown(leaf_name) {
        return response;
    }
    if claimed == Some("gemini") {
        let started = Instant::now();
        let response = match serde_json::from_slice::<ChatCompletionRequest>(&bytes) {
            Ok(request) => crate::providers::gemini::chat::dispatch(request).await,
            Err(error) => bad_request(
                "invalid_json",
                format!("request body is not a chat completion: {error}"),
            ),
        };
        return stats::track("gemini", started, response);
    }
    if claimed == Some("chatgpt") {
        // Opt-in continuation: same contract as the grok leaf below.
        let continue_from = parts
            .headers
            .get(crate::providers::chatgpt::chat::CONVERSATION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let started = Instant::now();
        let response = match serde_json::from_slice::<ChatCompletionRequest>(&bytes) {
            Ok(request) => crate::providers::chatgpt::chat::dispatch(request, continue_from).await,
            Err(error) => bad_request(
                "invalid_json",
                format!("request body is not a chat completion: {error}"),
            ),
        };
        return stats::track("chatgpt", started, response);
    }
    if claimed == Some("grok") {
        // Opt-in continuation: a client that echoes the key from a previous
        // response resumes that conversation on the site.
        let continue_from = parts
            .headers
            .get(chat::CONVERSATION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let started = Instant::now();
        let response = match serde_json::from_slice::<ChatCompletionRequest>(&bytes) {
            Ok(request) => chat::dispatch(request, continue_from).await,
            Err(error) => bad_request(
                "invalid_json",
                format!("request body is not a chat completion: {error}"),
            ),
        };
        return stats::track("grok", started, response);
    }

    // Not ours: rebuild the request and let the Claude path do exactly what it
    // always did, including its own body limits and validation.
    let started = Instant::now();
    let meta = match claude_meta(&bytes) {
        Ok(m) => m,
        Err(response) => return *response,
    };
    let (body, tool_turn) = match prepare_claude(&bytes) {
        Ok(Some((body, turn))) => (Body::from(body), Some(turn)),
        Ok(None) => (Body::from(bytes), None),
        Err(detail) => return bad_request("invalid_tools", detail),
    };
    let req = Request::from_parts(parts, body);
    let preprocessed = ClaudeWebPreprocess::from_request(req, &provider).await;
    let ClaudeWebPreprocess(params, context) = match preprocessed {
        Ok(value) => value,
        Err(error) => return stats::track("claude", started, error.into_response()),
    };
    let invoked = provider
        .invoke(ClaudeInvocation::messages(params, context.clone()))
        .await;
    let ClaudeProviderResponse { context, response } = match invoked {
        Ok(value) => value,
        Err(error) => return stats::track("claude", started, error.into_response()),
    };
    if let Some(turn) = tool_turn {
        return stats::track("claude", started, finish_claude_turn(turn, response).await);
    }
    // `to_oai` and `add_usage_info` look for this extension; without it they pass
    // the response through untouched, which is what an unwrapped response needs.
    let mut response = response;
    response.extensions_mut().insert(context);
    response.extensions_mut().insert((
        meta.model,
        meta.stream_options.is_some_and(|o| o.include_usage),
    ));
    stats::track("claude", started, response)
}

/// The leaf that claims the model named in this body.
///
/// A body that is not JSON, or carries no `model`, claims nothing: the Claude path
/// then answers exactly as it always did, which is what a malformed request
/// deserves.
fn claimed_leaf(bytes: &[u8]) -> Option<&'static str> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let model = value.get("model")?.as_str()?;
    leaf_for(model).map(|leaf| leaf.name)
}

/// OpenAI-shaped `400` for a body this gateway cannot accept.
fn bad_request(code: &str, message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::new(
            "invalid_request_error",
            Some(code),
            message,
        )),
    )
        .into_response()
}

/// `503` for a leaf someone turned off in the clover window: accounts stay
/// stored, the leaf simply answers nothing until it is switched back on.
fn leaf_disabled(leaf: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(ErrorResponse::new(
            "invalid_request_error",
            Some("leaf_disabled"),
            format!("the {leaf} leaf is switched off in the clover window"),
        )),
    )
        .into_response()
}
use crate::providers::shared::{
    completion::{Piece, Turn},
    toolbridge::{ToolConfig, render_messages},
};

// The web interface accepts a single text prompt, not native function tools.
// Retain call IDs and the entire user/assistant/tool history at this boundary.
fn prepare_claude(bytes: &[u8]) -> Result<Option<(Vec<u8>, Turn)>, String> {
    let mut body: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let agent = body["tools"].is_array()
        || body["messages"].as_array().is_some_and(|msgs| {
            msgs.iter().any(|m| {
                m["role"] == "developer" || m["role"] == "tool" || m["tool_calls"].is_array()
            })
        });
    if !agent {
        return Ok(None);
    }
    let request: ChatCompletionRequest =
        serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if request.has_non_text_content() {
        return Err("cannot preserve non-text tool history on a web account".into());
    }
    let tools = ToolConfig::from_request(
        request.tools.as_ref(),
        request.tool_choice.as_ref(),
        request.parallel_tool_calls,
    )
    .map_err(|e| e.to_string())?;
    let prompt = tools.inject(&render_messages(&request.messages));
    let turn = Turn::new(&request.model, tools, &prompt, &request);
    let object = body.as_object_mut().ok_or("expected an object")?;
    for key in ["tools", "tool_choice", "parallel_tool_calls"] {
        object.remove(key);
    }
    body["messages"] = serde_json::json!([{"role":"user","content":prompt}]);
    Ok(Some((
        serde_json::to_vec(&body).map_err(|e| e.to_string())?,
        turn,
    )))
}

async fn finish_claude_turn(turn: Turn, response: Response) -> Response {
    if !response.status().is_success() {
        return response;
    }
    if !turn.streaming {
        let Ok(raw) = to_bytes(response.into_body(), MAX_BODY).await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let Ok(msg) = serde_json::from_slice::<serde_json::Value>(&raw) else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let text = msg["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect::<String>();
        return turn
            .reply(
                futures::stream::iter([Piece::Append(text), Piece::End]),
                |_| {},
            )
            .await;
    }
    let parts = async_stream::stream! {
        let mut source=Box::pin(response.into_body().into_data_stream().eventsource());
        while let Some(item)=source.next().await {
            let Ok(event)=item else {yield Piece::Fault("interrupted Claude stream");break;};
            let Ok(frame)=serde_json::from_str::<serde_json::Value>(&event.data)else{yield Piece::Fault("invalid Claude stream");break;};
            if frame["type"]=="error" || frame.get("error").is_some_and(|e|!e.is_null()){yield Piece::Fault("Claude stream error");break;}
            if let Some(text)=frame["completion"].as_str().or_else(||frame.pointer("/delta/text").and_then(serde_json::Value::as_str)){yield Piece::Append(text.to_owned());}
            if frame["type"]=="message_stop"||frame["stop_reason"].is_string(){yield Piece::End;break;}
        }
    };
    turn.reply(parts, |_| {}).await
}

fn claude_meta(bytes: &[u8]) -> Result<StreamMeta, Box<Response>> {
    let Ok(meta) = serde_json::from_slice::<StreamMeta>(bytes) else {
        return Err(Box::new(bad_request(
            "invalid_request",
            "expected a model and valid streaming options".into(),
        )));
    };
    if !crate::types::model::advertised_models().any(|id| id == meta.model) {
        return Err(Box::new(bad_request(
            "model_not_found",
            "unknown model; see /v1/models?candidates=true".into(),
        )));
    }
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agent_request_keeps_tools_and_history() {
        let body = serde_json::json!({"model":"fixture","stream":true,"stream_options":{"include_usage":true},
            "tools":[{"type":"function","function":{"name":"temperature","parameters":{"type":"object"}}}],
            "messages":[{"role":"developer","content":"answer in Russian"},{"role":"user","content":"city?"},{"role":"assistant","content":null,"tool_calls":[{"type":"function","id":"test-123","function":{"name":"temperature","arguments":"{}"}}]},{"role":"tool","tool_call_id":"test-123","content":"10 degrees"}]});
        let (encoded, turn) = prepare_claude(&serde_json::to_vec(&body).unwrap())
            .unwrap()
            .unwrap();
        let mapped: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert!(turn.include_usage && turn.streaming);
        assert!(mapped.get("tools").is_none());
        for value in [
            "temperature",
            "city?",
            "answer in Russian",
            "10 degrees",
            "test-123",
        ] {
            assert!(
                mapped["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains(value),
                "lost {value}"
            );
        }
    }
}
