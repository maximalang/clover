//! `/v1/chat/completions` against gemini.google.com.
//!
//! The site has no function calling and no way to resume a conversation from an id
//! we choose, so this leaf works the way every web endpoint has to: the message
//! list is flattened into one prompt, the tool instructions are appended to it, and
//! calls are read back out of the answer by the shared bridge.
//!
//! Streaming is honest about its limits: the crate returns a finished answer, so a
//! streaming client receives it in one frame plus `[DONE]`. That is a real
//! difference from Grok, not an oversight — chunked delivery would mean porting the
//! `StreamGenerate` reader into this leaf, which is the same change as dropping the
//! dependency.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Json,
    response::{IntoResponse, Response, sse::{Event, Sse}},
};
use gemini_chat_api::AsyncChatbot;

use crate::{
    config::CLEWDR_CONFIG,
    providers::{
        gemini::{
            config::GeminiAccount,
            error::GeminiError,
            models::{self, GeminiModel},
        },
        shared::toolbridge::{ToolConfig, render_messages},
    },
    types::openai::{
        ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, MessageContent,
        Usage,
    },
};

/// How long one turn may take. Gemini answers in seconds; a request still open
/// after two minutes is a hung connection, not a slow model.
const TIMEOUT_SECONDS: u64 = 120;

/// Which account serves the next request, so a pool is used rather than the first
/// entry being hammered while the rest sit idle.
static NEXT_ACCOUNT: AtomicUsize = AtomicUsize::new(0);

/// Axum-facing entry: resolves, calls, and turns any failure into an OpenAI error.
pub async fn dispatch(request: ChatCompletionRequest) -> Response {
    match serve(request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// The model this request names, or the list of what is served.
fn resolve_model(requested: &str) -> Result<&'static GeminiModel, GeminiError> {
    models::resolve(requested).ok_or_else(|| GeminiError::BadRequest {
        detail: format!(
            "{} is not served by the gemini leaf; try one of: {}",
            requested,
            models::MODELS
                .iter()
                .map(|model| model.id)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    })
}

/// Picks the account for this request.
///
/// The pool is a rotating counter over the configured accounts: no health tracking
/// yet, because a Gemini account that fails is a dead cookie rather than a rate
/// limit, and retrying it on every request would only hide that.
fn pick_account(account_count: usize) -> usize {
    NEXT_ACCOUNT.fetch_add(1, Ordering::Relaxed) % account_count
}

/// The accounts this engine is configured with.
fn accounts() -> Vec<GeminiAccount> {
    CLEWDR_CONFIG.load().gemini_accounts.clone()
}

async fn serve(request: ChatCompletionRequest) -> Result<Response, GeminiError> {
    let model = resolve_model(&request.model)?;
    let config = ToolConfig::from_request(
        request.tools.as_ref(),
        request.tool_choice.as_ref(),
        request.parallel_tool_calls,
    )
    .map_err(|error| GeminiError::BadRequest { detail: error.to_string() })?;

    let configured = accounts();
    if configured.is_empty() {
        return Err(GeminiError::NoAccount {
            detail: "no gemini account is configured; add one with POST /api/accounts"
                .to_string(),
        });
    }
    let index = pick_account(configured.len());
    let account = &configured[index];

    if model.advanced && !account.advanced {
        return Err(GeminiError::PlanRequired { model: model.id.to_string() });
    }

    // Tools are described in the prompt because the site has no `tools` field.
    let prompt = config.inject(&render_messages(&request.messages));
    let mut bot = AsyncChatbot::new(
        &account.psid,
        &account.psidts,
        model.upstream.clone(),
        account.egress.as_deref(),
        TIMEOUT_SECONDS,
    )
    .await
    // Same conversion as below: the constructor is where a signed-out cookie is
    // usually caught, because it fetches the page carrying `SNlM0e`.
    .map_err(GeminiError::from)
    .map_err(|error| match error {
        GeminiError::Auth { .. } => GeminiError::Auth {
            account: account.display_name().to_string(),
        },
        other => other,
    })?;

    // One mapping for every failure the crate can raise, so a signed-out cookie
    // answers 401 wherever it is noticed.
    let answer = bot
        .ask(&prompt, None)
        .await
        .map_err(GeminiError::from)
        .map_err(|error| match error {
            GeminiError::Auth { .. } => GeminiError::Auth {
                account: account.display_name().to_string(),
            },
            other => other,
        })?;

    let parsed = config.parse(&answer.content);
    let text = parsed.text;
    let content = (!text.is_empty()).then_some(MessageContent::Text(text.clone()));
    let message = ChatMessage {
        role: "assistant".to_string(),
        content,
        name: None,
        tool_calls: (!parsed.calls.is_empty()).then_some(parsed.calls),
        tool_call_id: None,
    };
    let finish = if message.tool_calls.is_some() { "tool_calls" } else { "stop" };
    let prompt_tokens = crate::providers::grok::stream::estimate_tokens(&prompt);
    let completion_tokens = crate::providers::grok::stream::estimate_tokens(&text);
    let body = ChatCompletionResponse {
        id: format!("chatcmpl-gemini-{}", answer.response_id),
        object: "chat.completion".to_string(),
        created: now_seconds(),
        model: model.id.to_string(),
        choices: vec![ChatChoice {
            index: 0,
            message: message.clone(),
            finish_reason: Some(finish.to_string()),
        }],
        usage: Some(Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        }),
    };

    if request.stream.unwrap_or(false) {
        return Ok(streamed(&body));
    }
    Ok(Json(body).into_response())
}

/// Unix seconds, for the `created` field.
fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Emits the finished answer as a single SSE frame.
///
/// A client that asked for a stream gets a stream; it just arrives at once. The
/// alternative — pretending the leaf streams by slicing the text — would put words
/// in the model\'s mouth in a different order than it said them.
fn streamed(body: &ChatCompletionResponse) -> Response {
    let Some(choice) = body.choices.first() else {
        return GeminiError::Upstream { detail: "no choices in the answer".to_string() }
            .into_response();
    };
    let chunk = serde_json::json!({
        "id": body.id,
        "object": "chat.completion.chunk",
        "created": body.created,
        "model": body.model,
        "choices": [{ "index": 0, "delta": choice.message, "finish_reason": choice.finish_reason }],
    });
    let done = serde_json::json!({
        "id": body.id,
        "object": "chat.completion.chunk",
        "created": body.created,
        "model": body.model,
        "choices": [{ "index": 0, "delta": {}, "finish_reason": choice.finish_reason }],
    });
    let frames: Vec<Result<Event, std::convert::Infallible>> = vec![
        Ok(Event::default().data(chunk.to_string())),
        Ok(Event::default().data(done.to_string())),
        Ok(Event::default().data("[DONE]")),
    ];
    Sse::new(futures::stream::iter(frames)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_model_is_refused_with_the_list_of_served_ones() {
        let error = resolve_model("gemini-9.9-imaginary").expect_err("must refuse");
        let text = error.to_string();
        assert!(text.contains("gemini-2.5-flash"), "{text}");
    }

    #[test]
    fn a_served_model_resolves_to_its_upstream_selector() {
        let model = resolve_model("gemini-3.0-pro").expect("served");
        assert_eq!(model.id, "gemini-3.0-pro");
        assert!(!model.advanced);
    }

    #[test]
    fn accounts_rotate_so_a_pool_is_used() {
        assert_eq!(pick_account(1), 0);
        let first = pick_account(3);
        let second = pick_account(3);
        assert_ne!(first, second, "a pool of three must not always pick the same one");
    }
}
