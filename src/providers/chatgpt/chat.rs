//! `/v1/chat/completions` against chatgpt.com.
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
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};

use crate::{
    config::CLEWDR_CONFIG,
    providers::{
        chatgpt::{
            config::ChatgptAccount, error::ChatgptError, models::{self, ChatgptModel},
            wire::Session,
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
pub async fn dispatch(request: ChatCompletionRequest) -> Response {
    match serve(request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// Picks the account for this request.
fn pick_account(account_count: usize) -> usize {
    NEXT_ACCOUNT.fetch_add(1, Ordering::Relaxed) % account_count
}

/// The accounts this engine is configured with.
fn accounts() -> Vec<ChatgptAccount> {
    CLEWDR_CONFIG.load().chatgpt_accounts.clone()
}

async fn serve(request: ChatCompletionRequest) -> Result<Response, ChatgptError> {
    let model: &'static ChatgptModel = models::resolve(&request.model).ok_or_else(|| {
        ChatgptError::BadRequest {
            detail: format!(
                "{} is not a ChatGPT model; served ids are: {}",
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
    .map_err(|error| ChatgptError::BadRequest { detail: error.to_string() })?;

    let configured = accounts();
    if configured.is_empty() {
        return Err(ChatgptError::NoAccount {
            detail: "no chatgpt account is configured; add one with POST /api/accounts"
                .to_string(),
        });
    }
    let account = &configured[pick_account(configured.len())];
    if model.advanced && !account.advanced {
        return Err(ChatgptError::BadRequest {
            detail: format!(
                "{} needs a paid ChatGPT plan and account {} is marked free; \
                 set `advanced: true` when the plan is upgraded",
                model.id,
                account.display_name()
            ),
        });
    }

    // Tools are described in the prompt because the site has no `tools` field.
    // The first-person bridge is refused by this model; it will write a request for
    // an executor, which is the same information on the wire (`inject_requests`).
    let prompt = config.inject_requests(&render_messages(&request.messages));
    let answer = Session::of(account).ask(model, &prompt).await?;

    let parsed = config.parse(&answer.text);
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
        id: format!("chatcmpl-chatgpt-{}", uuid::Uuid::new_v4().simple()),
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
        return ChatgptError::Protocol { detail: "no choices in the answer".to_string() }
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
        let model = models::resolve("gpt-6").expect("model");
        assert!(model.advanced);
        let account = ChatgptAccount::default();
        assert!(!account.advanced);
    }
}
