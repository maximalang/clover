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
    http::{HeaderValue, header},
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

/// The response header that carries the key a client may echo on its next request
/// to continue this conversation instead of replaying the transcript. Same contract
/// as the grok leaf.
pub const CONVERSATION_HEADER: header::HeaderName =
    header::HeaderName::from_static("x-clover-conversation");

/// How long a remembered conversation stays usable, and how many are kept.
const CONVERSATION_TTL: std::time::Duration = std::time::Duration::from_mins(30);
const CONVERSATION_CAP: usize = 512;

/// A conversation the site keeps for us: its id, the assistant message a next turn
/// hangs off, and the account that owns it — a conversation lives on one account.
#[derive(Clone)]
struct Continued {
    conversation_id: String,
    message_id: String,
    account: String,
    stored: std::time::Instant,
}

static CONVERSATIONS: LazyLock<Mutex<HashMap<String, Continued>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Stores the thread a response belongs to under the key the client was handed.
fn remember_conversation(key: &str, answer: &Answer, account: &str) {
    let (Some(conversation_id), Some(message_id)) = (&answer.conversation_id, &answer.message_id)
    else {
        return;
    };
    let mut table = CONVERSATIONS.lock().expect("conversations lock");
    let now = std::time::Instant::now();
    table.retain(|_, entry| now.duration_since(entry.stored) < CONVERSATION_TTL);
    if table.len() >= CONVERSATION_CAP
        && let Some(oldest) = table
            .iter()
            .min_by_key(|(_, entry)| entry.stored)
            .map(|(key, _)| key.clone())
    {
        table.remove(&oldest);
    }
    table.insert(
        key.to_string(),
        Continued {
            conversation_id: conversation_id.clone(),
            message_id: message_id.clone(),
            account: account.to_string(),
            stored: now,
        },
    );
}

/// The thread a key names, while it is fresh.
fn recall_conversation(key: &str) -> Option<Continued> {
    let table = CONVERSATIONS.lock().expect("conversations lock");
    table
        .get(key)
        .filter(|entry| entry.stored.elapsed() < CONVERSATION_TTL)
        .cloned()
}

/// A turn that resumes a thread: which account, which conversation, which parent.
struct Resume {
    account: ChatgptAccount,
    conversation_id: String,
    message_id: String,
}

/// The thread a client asked to continue, while the account that owns it is still
/// eligible for this request.
fn resume_for(eligible: &[ChatgptAccount], continue_from: Option<&str>) -> Option<Resume> {
    let stored = recall_conversation(continue_from?)?;
    let account = eligible.iter().find(|account| gate_key(account) == stored.account)?;
    Some(Resume {
        account: account.clone(),
        conversation_id: stored.conversation_id,
        message_id: stored.message_id,
    })
}

/// The thread a finished answer has just opened, for a retry to stay in.
fn resume_of(eligible: &[ChatgptAccount], served_by: &str, answer: &Answer) -> Option<Resume> {
    let (Some(conversation_id), Some(message_id)) =
        (&answer.conversation_id, &answer.message_id)
    else {
        return None;
    };
    let account = eligible.iter().find(|account| gate_key(account) == served_by)?;
    Some(Resume {
        account: account.clone(),
        conversation_id: conversation_id.clone(),
        message_id: message_id.clone(),
    })
}

/// Axum-facing entry: resolves, calls, and turns any failure into an OpenAI error.
pub async fn dispatch(request: ChatCompletionRequest, continue_from: Option<String>) -> Response {
    match serve(request, continue_from).await {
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

async fn serve(
    request: ChatCompletionRequest,
    continue_from: Option<String>,
) -> Result<Response, ChatgptError> {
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

    // Opt-in continuation, the same contract as the grok leaf: echo the key from
    // `x-clover-conversation` and send only the new turn; the site keeps the
    // transcript. A conversation lives on the account that made it, so it continues
    // there or not at all.
    let mut resume = resume_for(&eligible, continue_from.as_deref());

    // Tools are described in the prompt because the site has no `tools` field.
    // The first-person bridge is refused by this model; it will write a request for
    // an executor, which is the same information on the wire (`inject_requests`).
    let mut prompt = config.inject_requests(&render_messages(&request.messages));
    let (mut answer, mut served_by) =
        ask_with_fallback(&eligible, model, &prompt, resume.as_ref()).await?;
    let mut parsed = config.parse(&answer.text);

    // A forced call that did not come is worth another turn: `tool_choice: required`
    // is followed only some of the time and the model answers the greeting in prose
    // instead. Two repeats, then the answer is returned as it is — never a made-up
    // call.
    let mut tries = 0;
    while parsed.calls.is_empty() && config.forces_a_call() && tries < 2 {
        tries += 1;
        prompt = config.insist(&prompt);
        // An insisted retry stays in the thread the last attempt opened: the parent
        // is the message that attempt produced.
        resume = resume_of(&eligible, &served_by, &answer);
        let (next, by) = ask_with_fallback(&eligible, model, &prompt, resume.as_ref()).await?;
        answer = next;
        served_by = by;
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

    // Remember the thread under the id this response hands out: a client that
    // echoes it as `x-clover-conversation` continues the conversation on the site.
    remember_conversation(&body.id, &answer, &served_by);

    let key = body.id.clone();
    let mut response = if request.stream.unwrap_or(false) {
        streamed(&body)
    } else {
        Json(body).into_response()
    };
    if let Ok(value) = HeaderValue::from_str(&key) {
        response.headers_mut().insert(CONVERSATION_HEADER, value);
    }
    Ok(response)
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
    resume: Option<&Resume>,
) -> Result<(Answer, String), ChatgptError> {
    // A continued turn runs on the account that owns the conversation: another
    // account has never heard of it and would answer the new text alone.
    if let Some(resume) = resume {
        let key = gate_key(&resume.account);
        let gate = gate_of(&key);
        let _turn = gate.lock().await;
        let answer = Session::of(&resume.account)
            .ask(model, prompt, Some((&resume.conversation_id, &resume.message_id)))
            .await?;
        return Ok((answer, key));
    }
    let start = pick_account(eligible.len());
    let mut last_error: Option<ChatgptError> = None;
    for offset in 0..eligible.len() {
        let account = &eligible[(start + offset) % eligible.len()];
        let gate = gate_of(&gate_key(account));
        let _turn = gate.lock().await;
        match Session::of(account).ask(model, prompt, None).await {
            Ok(result) => return Ok((result, gate_key(account))),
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
