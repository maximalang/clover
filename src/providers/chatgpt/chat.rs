//! `/v1/chat/completions` against chatgpt.com.
//!
//! The site has no function calling, so this leaf works the way every web endpoint
//! does: the message list is flattened into one prompt, the tool instructions are
//! appended to it, and calls are read back out of the answer by the shared bridge.
//!
//! Emit upstream text incrementally. Tool syntax is parsed after the full
//! answer, before any potentially executable content is returned.

use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    http::header,
    response::{IntoResponse, Response},
};
use futures::StreamExt;

use crate::{
    config::CLEWDR_CONFIG,
    providers::{
        chatgpt::{
            config::ChatgptAccount,
            error::ChatgptError,
            models::{self, ChatgptModel},
            wire::{self, Answer, Session},
        },
        shared::{
            availability as health,
            completion::{Piece, Turn},
            toolbridge::{ToolConfig, render_messages},
        },
    },
    types::openai::ChatCompletionRequest,
};

/// Which account serves the next request, so a pool is used rather than the first
/// entry being hammered while the rest sit idle.
static NEXT_ACCOUNT: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn gate_key(account: &ChatgptAccount) -> String {
    health::key("chatgpt", &account.cookie)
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
    let account = eligible
        .iter()
        .find(|account| gate_key(account) == stored.account)?;
    Some(Resume {
        account: account.clone(),
        conversation_id: stored.conversation_id,
        message_id: stored.message_id,
    })
}

fn record_failure(key: &str, model: &str, error: &ChatgptError) {
    match error {
        ChatgptError::RateLimit { retry_after } => health::pause_site("chatgpt", *retry_after),
        ChatgptError::Congestion {
            retry_after: Some(delay),
        } => health::pause_site("chatgpt", Some(*delay)),
        ChatgptError::Unauthorized { .. }
        | ChatgptError::SessionRefused { .. }
        | ChatgptError::Challenge { .. } => health::pause(key, None),
        ChatgptError::Upstream { .. } => health::invalidate(key, model),
        _ => {}
    }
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

/// Reads a piece stream to the end into the answer text: `(text, fault, ended)`.
///
/// Used only for tool turns, whose text is not user-visible until the call is
/// validated anyway — so the whole answer can be read before anything is sent.
async fn gather(
    parts: impl futures::Stream<Item = Piece> + Send,
) -> (String, Option<&'static str>, bool) {
    let mut parts = Box::pin(parts);
    let mut body = String::new();
    let mut fault = None;
    let mut ended = false;
    while let Some(part) = parts.next().await {
        match part {
            Piece::Append(text) => body.push_str(&text),
            Piece::Snapshot(text) => body = text,
            Piece::End => {
                ended = true;
                break;
            }
            Piece::Fault(error) => {
                fault = Some(error);
                break;
            }
        }
    }
    (body, fault, ended)
}

/// The accounts this engine is configured with.
fn accounts() -> Vec<ChatgptAccount> {
    CLEWDR_CONFIG.load().chatgpt_accounts.clone()
}

/// The accounts a model may be served by: same plan class (a free-plan model goes
/// to free accounts only, a paid one to paid accounts only — the site's free models
/// must never draw on a subscription's limits), and with an egress proxy while the
/// kill-switch is on for this leaf (with none, nothing is sent from the host's own
/// address — the request is refused here instead).
fn eligible_accounts(model: &ChatgptModel) -> Result<Vec<ChatgptAccount>, ChatgptError> {
    let configured = accounts();
    if configured.is_empty() {
        return Err(ChatgptError::NoAccount {
            detail: "no chatgpt account is configured; add one with POST /api/accounts".to_string(),
        });
    }
    let kill_switch = CLEWDR_CONFIG.load().kill_switch_on("chatgpt");
    if kill_switch && configured.iter().all(|account| account.egress.is_none()) {
        return Err(ChatgptError::KillSwitch {
            detail: crate::config::ClewdrConfig::kill_switch_message("chatgpt"),
        });
    }
    let eligible: Vec<ChatgptAccount> = configured
        .into_iter()
        .filter(|account| {
            account.advanced == model.advanced && (!kill_switch || account.egress.is_some())
        })
        .collect();
    if eligible.is_empty() {
        return Err(ChatgptError::BadRequest {
            detail: if model.advanced {
                format!(
                    "{} needs a paid ChatGPT plan and every configured account is marked \
                     free; set `advanced: true` on the account once its plan is upgraded",
                    model.id
                )
            } else {
                format!(
                    "{} is a free-plan model and no configured account is marked free: \
                     a subscription account is not used for it",
                    model.id
                )
            },
        });
    }
    Ok(eligible)
}

async fn serve(
    request: ChatCompletionRequest,
    continue_from: Option<String>,
) -> Result<Response, ChatgptError> {
    let model: &'static ChatgptModel =
        models::resolve(&request.model).ok_or_else(|| ChatgptError::BadRequest {
            detail: format!(
                "{} is not a ChatGPT model; served ids are: {}",
                request.model,
                models::MODELS
                    .iter()
                    .map(|model| model.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })?;
    let config = ToolConfig::from_request(
        request.tools.as_ref(),
        request.tool_choice.as_ref(),
        request.parallel_tool_calls,
    )
    .map_err(|error| ChatgptError::BadRequest {
        detail: error.to_string(),
    })?;

    let eligible = eligible_accounts(model)?;

    if request.has_non_text_content() {
        return Err(ChatgptError::BadRequest {
            detail: "this endpoint only supports text".into(),
        });
    }
    let resume = resume_for(&eligible, continue_from.as_deref());
    if continue_from.is_some() && resume.is_none() {
        return Err(ChatgptError::BadRequest{detail:"Conversation expired or unavailable; resend full history without the continuation header".into()});
    }
    let prompt = config.inject_requests(&render_messages(&request.messages));
    let pinned = resume.as_ref().map(|r| gate_key(&r.account));
    let (index, key, guard) = health::select(
        "chatgpt",
        &eligible,
        pick_account(eligible.len()),
        pinned.as_deref(),
        gate_key,
    )
    .map_err(|wait| match wait {
        Some(wait) => ChatgptError::Capacity { wait },
        None => ChatgptError::NoAccount {
            detail: "No eligible active account; check sign-in".into(),
        },
    })?;
    let account = &eligible[index];
    let parent = resume
        .as_ref()
        .map(|r| (r.conversation_id.as_str(), r.message_id.as_str()));
    let response = Session::of(account)
        .ask(model, &prompt, parent)
        .await
        .inspect_err(|e| record_failure(&key, model.id, e))?;
    let meta = Arc::new(Mutex::new(Answer::default()));
    let mut turn = Turn::new(model.id, config.clone(), &prompt, &request);
    turn.continue_header = true;
    // A tool turn is not shown to the client until the call is validated, so its
    // answer can be read to the end before anything is sent — and a reply that
    // only claimed "I cannot access it" can be retried once. A resumed thread is
    // not retried: the site already holds the first answer in it.
    if !(config.disabled() || config.is_empty()) && resume.is_none() {
        let pieces = guarded_pieces(
            &Session::of(account),
            model,
            &config,
            &prompt,
            response,
            &meta,
            &key,
        )
        .await;
        return Ok(turn
            .reply(futures::stream::iter(pieces), move |id| {
                health::confirm(&key, model.id);
                let answer = meta
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                remember_conversation(id, &answer, &key);
                drop(guard);
            })
            .await);
    }
    let parts = wire::pieces(response, Arc::clone(&meta));
    Ok(turn
        .reply(parts, move |id| {
            health::confirm(&key, model.id);
            let answer = meta
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            remember_conversation(id, &answer, &key);
            drop(guard);
        })
        .await)
}

/// The pieces of a tool turn's answer, after one corrective retry when the first
/// reply only claimed it cannot access what the task needs (see
/// [`ToolConfig::access_retry`]). The shared `meta` is reset before the retry so
/// the conversation remembered is the one that stands.
async fn guarded_pieces(
    session: &Session,
    model: &ChatgptModel,
    config: &ToolConfig,
    prompt: &str,
    response: wreq::Response,
    meta: &Arc<Mutex<Answer>>,
    key: &str,
) -> Vec<Piece> {
    let (mut body, mut fault, mut ended) = gather(wire::pieces(response, Arc::clone(meta))).await;
    if fault.is_none()
        && let Some(again_prompt) = config.access_retry(prompt, &body)
    {
        tracing::info!(
            model = model.id,
            "chatgpt: a tool-turn reply claimed no access; retrying once"
        );
        *meta
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Answer::default();
        match session.ask(model, &again_prompt, None).await {
            Ok(again) => {
                (body, fault, ended) = gather(wire::pieces(again, Arc::clone(meta))).await;
                let parsed = config.parse(&body);
                tracing::info!(
                    model = model.id,
                    calls = parsed.calls.len(),
                    "chatgpt: the retry answered"
                );
            }
            Err(error) => record_failure(key, model.id, &error),
        }
    }
    if let Some(error) = fault {
        vec![Piece::Fault(error)]
    } else if ended {
        vec![Piece::Append(body), Piece::End]
    } else {
        vec![Piece::Append(body)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_credential_is_not_the_previous_conversation_owner() {
        let a = ChatgptAccount {
            cookie: "first".into(),
            ..Default::default()
        };
        let mut b = a.clone();
        b.cookie = "replacement".into();
        assert_ne!(gate_key(&a), gate_key(&b));
    }

    #[test]
    fn accounts_rotate_so_a_pool_is_used() {
        assert_eq!(pick_account(1), 0);
        let first = pick_account(3);
        let second = pick_account(3);
        assert_ne!(
            first, second,
            "a pool of three must not always pick the same one"
        );
    }

    #[test]
    fn free_models_are_served_by_free_accounts_only() {
        let model = models::resolve("gpt-6").expect("model");
        assert!(!model.advanced);
        let free = ChatgptAccount::default();
        assert!(!free.advanced);
        assert_eq!(free.advanced, model.advanced);
    }
}
