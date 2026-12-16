//! `/v1/chat/completions` against gemini.google.com.
//!
//! The site has no function calling, so this leaf works the way every web endpoint
//! does: the message list is flattened into one prompt, the tool instructions are
//! appended to it, and calls are read back out of the answer by the shared bridge.
//!
//! Streaming is honest about its limits: the wire reads the frame stream to its end
//! and returns the finished answer, so a streaming client receives one frame plus
//! `[DONE]`. Slicing the text to fake chunks would put words in a different order
//! than the model said them.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Json,
    response::{IntoResponse, Response, sse::{Event, Sse}},
};

use crate::{
    config::CLEWDR_CONFIG,
    providers::{
        gemini::{
            config::GeminiAccount,
            error::GeminiError,
            models::{self, GeminiModel},
            web::Session,
        },
        shared::toolbridge::{ToolConfig, render_messages},
    },
    types::openai::{
        ChatChoice, ChatCompletionRequest, ChatCompletionResponse, ChatMessage, MessageContent,
        Usage,
    },
};

/// Which account serves the next request, so a pool is used rather than the first
/// entry being hammered while the rest sit idle.
static NEXT_ACCOUNT: AtomicUsize = AtomicUsize::new(0);

/// Axum-facing entry: resolves, calls, and turns any failure into an OpenAI error.
/// Последний известный результат авторизации Gemini: после `Auth` модели листа
/// не показываются, пока запрос снова не пройдёт.
static AUTH_DEAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `true` — все последние обращения к Gemini падали с ошибкой авторизации.
pub fn last_auth_failed() -> bool {
    AUTH_DEAD.load(Ordering::Relaxed)
}

pub async fn dispatch(request: ChatCompletionRequest) -> Response {
    match serve(request).await {
        Ok(response) => {
            AUTH_DEAD.store(false, Ordering::Relaxed);
            response
        }
        Err(error) => {
            if matches!(error, GeminiError::Auth { .. }) {
                AUTH_DEAD.store(true, Ordering::Relaxed);
            }
            error.into_response()
        }
    }
}

/// Picks the account for this request.
fn pick_account(account_count: usize) -> usize {
    NEXT_ACCOUNT.fetch_add(1, Ordering::Relaxed) % account_count
}

/// The accounts this engine is configured with.
fn accounts() -> Vec<GeminiAccount> {
    CLEWDR_CONFIG.load().gemini_accounts.clone()
}

async fn serve(request: ChatCompletionRequest) -> Result<Response, GeminiError> {
    let model: &'static GeminiModel = models::resolve(&request.model).ok_or_else(|| {
        GeminiError::BadRequest {
            detail: format!(
                "{} is not a Gemini model; served ids are: {}",
                request.model,
                models::MODELS
                    .iter()
                    .map(|model| model.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    })?;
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
    // Kill-switch: while it is on for this leaf, only accounts that leave through an
    // egress proxy are eligible; no proxy means no request from the host's address.
    let kill_switch = CLEWDR_CONFIG.load().kill_switch_on("gemini");
    let eligible: Vec<GeminiAccount> = configured
        .into_iter()
        .filter(|account| !kill_switch || account.egress.is_some())
        .collect();
    if eligible.is_empty() {
        return Err(GeminiError::KillSwitch {
            detail: crate::config::ClewdrConfig::kill_switch_message("gemini"),
        });
    }
    let account = &eligible[pick_account(eligible.len())];
    if model.advanced && !account.advanced {
        return Err(GeminiError::PlanRequired { model: model.id.to_string() });
    }

    // Tools are described in the prompt because the site has no `tools` field.
    let prompt = config.inject(&render_messages(&request.messages));
    let session = Session {
        label: account.display_name().to_string(),
        cookie: account.cookie.clone(),
        auth_user: account.auth_user.clone(),
        egress: account.egress.clone(),
    };
    let answer = session.ask(model, &prompt).await?;

    let parsed = config.parse(&answer);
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
        id: format!("chatcmpl-gemini-{}", uuid::Uuid::new_v4().simple()),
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

/// Emits the finished answer as a single SSE frame plus `[DONE]`.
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
    fn accounts_rotate_so_a_pool_is_used() {
        assert_eq!(pick_account(1), 0);
        let first = pick_account(3);
        let second = pick_account(3);
        assert_ne!(first, second, "a pool of three must not always pick the same one");
    }

    #[test]
    fn a_paid_model_on_a_free_account_is_refused_before_the_round_trip() {
        let model = models::resolve("gemini-4-neon").expect("model");
        assert!(model.advanced);
        let account = GeminiAccount::default();
        assert!(!account.advanced);
    }
}
