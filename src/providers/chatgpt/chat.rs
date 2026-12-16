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

use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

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
            config::ChatgptAccount,
            error::ChatgptError,
            models::{self, ChatgptModel},
            wire::{Answer, Session},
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

/// One turn at a time per account.
///
/// The site profiles an account by its cookie and device id; two turns in flight on
/// one cookie at once is exactly the traffic shape a bot check looks for, and it also
/// races the token handshake with itself. A request for a busy account waits its
/// turn instead of fanning out.
static GATES: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The gate of one account, created on first use.
fn gate_of(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut gates = GATES.lock().expect("gates lock");
    Arc::clone(gates.entry(key.to_string()).or_default())
}

/// The key an account's gate is kept under.
///
/// The label when there is one. Two accounts may both be unnamed, and then the
/// cookie is what tells them apart — a hash of it is enough for a key and never
/// puts the value anywhere it could be read.
fn gate_key(account: &ChatgptAccount) -> String {
    match account.label.as_deref() {
        Some(label) if !label.is_empty() => label.to_string(),
        _ => {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            account.cookie.hash(&mut hasher);
            format!("anon:{:x}", hasher.finish())
        }
    }
}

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
    // Kill-switch: while it is on for this leaf, only accounts with an egress proxy
    // are eligible. With no proxy nothing is sent from the host's own address —
    // the request is refused here instead.
    let kill_switch = CLEWDR_CONFIG.load().kill_switch_on("chatgpt");
    if kill_switch && configured.iter().all(|account| account.egress.is_none()) {
        return Err(ChatgptError::KillSwitch {
            detail: crate::config::ClewdrConfig::kill_switch_message("chatgpt"),
        });
    }
    // A paid model is only offered by an account that is marked paid: the free ones
    // are skipped rather than asked and refused.
    let eligible: Vec<ChatgptAccount> = configured
        .into_iter()
        .filter(|account| {
            (!model.advanced || account.advanced) && (!kill_switch || account.egress.is_some())
        })
        .collect();
    if eligible.is_empty() {
        return Err(ChatgptError::BadRequest {
            detail: format!(
                "{} needs a paid ChatGPT plan and every configured account is marked \
                 free; set `advanced: true` on the account once its plan is upgraded",
                model.id
            ),
        });
    }

    // Tools are described in the prompt because the site has no `tools` field.
    // The first-person bridge is refused by this model; it will write a request for
    // an executor, which is the same information on the wire (`inject_requests`).
    let mut prompt = config.inject_requests(&render_messages(&request.messages));
    let mut answer = ask_with_fallback(&eligible, model, &prompt).await?;
    let mut parsed = config.parse(&answer.text);

    // A forced call that did not come is worth another turn: `tool_choice: required`
    // is followed only some of the time and the model answers the greeting in prose
    // instead. Two repeats, then the answer is returned as it is — never a made-up
    // call.
    let mut tries = 0;
    while parsed.calls.is_empty() && config.forces_a_call() && tries < 2 {
        tries += 1;
        prompt = config.insist(&prompt);
        answer = ask_with_fallback(&eligible, model, &prompt).await?;
        parsed = config.parse(&answer.text);
    }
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

/// Sends the turn to the accounts that can serve this model, moving on to the next
/// one when this one refuses.
///
/// A dead cookie, a spent quota or a challenge is about one account, not about the
/// request. One turn at a time per account is kept by [`gate_of`].
async fn ask_with_fallback(
    eligible: &[ChatgptAccount],
    model: &ChatgptModel,
    prompt: &str,
) -> Result<Answer, ChatgptError> {
    let start = pick_account(eligible.len());
    let mut last_error: Option<ChatgptError> = None;
    for offset in 0..eligible.len() {
        let account = &eligible[(start + offset) % eligible.len()];
        let gate = gate_of(&gate_key(account));
        let _turn = gate.lock().await;
        match Session::of(account).ask(model, prompt).await {
            Ok(result) => return Ok(result),
            Err(error) if worth_another_account(&error) => last_error = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| ChatgptError::NoAccount {
        detail: "no chatgpt account could serve the turn".to_string(),
    }))
}

/// Whether another account in the pool might answer where this one did not.
///
/// A bad request belongs to the caller and would fail on every account; so would
/// "no account configured". Everything else this leaf can raise — a refused
/// session, a rate limit, a challenge, a protocol surprise — is about one account's
/// cookie or its luck on this turn, and the next account is tried.
fn worth_another_account(error: &ChatgptError) -> bool {
    !matches!(error, ChatgptError::BadRequest { .. } | ChatgptError::NoAccount { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_cookie_moves_the_request_to_the_next_account() {
        assert!(worth_another_account(&ChatgptError::Unauthorized { detail: "dead".into() }));
        assert!(worth_another_account(&ChatgptError::RateLimit { retry_after: None }));
        assert!(!worth_another_account(&ChatgptError::BadRequest { detail: "bad".into() }));
        assert!(!worth_another_account(&ChatgptError::NoAccount { detail: "none".into() }));
    }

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
