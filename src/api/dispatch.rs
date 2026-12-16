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

use std::sync::Arc;
use std::time::Instant;

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{FromRequest, State},
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};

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

/// Same ceiling the router applies to every request body.
const MAX_BODY: usize = 32 * 1024 * 1024;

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
            return bad_request("invalid_request", format!("could not read the request body: {error}"));
        }
    };

    // Which leaf claims this model? The table lives in `providers`, so a new site
    // is a new module plus one entry there, not an edit here.
    let claimed = claimed_leaf(&bytes);
    let leaf_name = claimed.unwrap_or("claude");
    if CLEWDR_CONFIG.load().disabled_off(leaf_name) {
        return leaf_disabled(leaf_name);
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
    let req = Request::from_parts(parts, Body::from(bytes));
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
    // `to_oai` and `add_usage_info` look for this extension; without it they pass
    // the response through untouched, which is what an unwrapped response needs.
    let mut response = response;
    response.extensions_mut().insert(context);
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
        Json(ErrorResponse::new("invalid_request_error", Some(code), message)),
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
