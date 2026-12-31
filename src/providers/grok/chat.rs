//! `/v1/chat/completions` for the Grok leaf.
//!
//! This is the only place that knows both sides: OpenAI in, grok.com out. The
//! work is deliberately split into pure functions ([`flatten`], [`build_prompt`],
//! [`collect`]) and one thin async driver, because the drift-prone part of a
//! gateway like this is the translation, not the socket.
//!
//! Request shape: an OpenAI body carries the whole conversation every turn,
//! while the site takes one prompt and keeps history itself. So the transcript is
//! flattened into `[role]`-tagged blocks on every request and the conversation is
//! *not* resumed by default — resumed conversations are opt-in per request via
//! the `x-clover-conversation` header, which keeps unrelated requests from
//! sharing context on the site.

use std::{
    collections::HashMap,
    convert::Infallible,
    hash::{Hash, Hasher},
    sync::{Arc, LazyLock, Mutex, RwLock},
    time::{Duration, Instant},
};

use axum::{
    http::{HeaderValue, header},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use serde_json::{Value, json};
use wreq::Client;

use crate::{
    config::CLEWDR_CONFIG,
    providers::{
        grok::{
            client::{PreviousTurn, Turn, TurnRequest, resolve_user_id},
            error::GrokError,
            models,
            state::{Lease, Registry},
            stream::{Assembler, Emission, chunk, estimate_tokens},
            tools::ToolConfig,
        },
        shared::availability,
    },
    types::openai::{
        ChatChoice, ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse,
        ChatMessage, ChunkChoice, ChunkDelta, MessageContent, ToolCall, Usage,
    },
};

/// Provider state, rebuilt when the configured accounts change.
struct Provider {
    /// Hash of the account configuration the current state was built from.
    fingerprint: u64,
    registry: Arc<Registry>,
    /// The side of the pool that goes out through the host's own connection.
    client: Client,
    /// Per-account clients, for accounts that egress through their own proxy.
    ///
    /// A client per egress rather than per account keeps the shared client shared
    /// (most pools are single-account or have no proxy at all) while still giving
    /// every proxied account an address of its own.
    egress_clients: HashMap<String, Client>,
}

impl Provider {
    /// The client an account must use, honouring its egress.
    fn client_for(&self, slot: &AccountSlot) -> Result<&Client, GrokError> {
        if slot.account.egress.is_none() {
            return Ok(&self.client);
        }
        self.egress_clients
            .get(&slot.identity())
            .ok_or_else(|| GrokError::Transport {
                detail: "selected route is unavailable".into(),
            })
    }
}

use crate::providers::grok::state::AccountSlot;

static PROVIDER: LazyLock<RwLock<Option<Arc<Provider>>>> = LazyLock::new(|| RwLock::new(None));

/// Writes the current breaker state to disk after an outcome.
///
/// Best-effort on purpose: failing to record that an account is cooling is not a
/// reason to fail the request that just succeeded, and the next outcome writes
/// the whole map again.
fn persist_breakers() {
    if let Ok(provider) = provider() {
        provider
            .registry
            .persist_breakers(&crate::providers::grok::state::default_state_path());
    }
}

/// The best grok.com plan any configured account is on.
///
/// `Basic` when nothing is configured: the engine must not advertise or attempt
/// paid products it has no account for, and a request for one is then answered
/// with the reason rather than a mystery.
fn best_plan() -> models::GrokTier {
    CLEWDR_CONFIG
        .load()
        .grok_accounts
        .iter()
        .map(|account| account.tier)
        .max()
        .unwrap_or_default()
}

/// Entry point used by the router.
///
/// `continue_from` is the value of the `x-clover-conversation` header a previous
/// response handed out: with it, the turn resumes that conversation on the site
/// instead of replaying the transcript.
pub async fn dispatch(request: ChatCompletionRequest, continue_from: Option<String>) -> Response {
    match handle(request, continue_from).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// Handles one chat completion.
async fn handle(
    request: ChatCompletionRequest,
    continue_from: Option<String>,
) -> Result<Response, GrokError> {
    let model = models::resolve(&request.model).ok_or_else(|| {
        let available: Vec<&str> = models::all_ids().collect();
        GrokError::bad_request(
            format!(
                "unknown grok model {:?}; available: {}",
                request.model,
                available.join(", ")
            ),
            "model_not_found",
        )
    })?;
    if request.messages.is_empty() {
        return Err(GrokError::bad_request(
            "messages must not be empty",
            "empty_messages",
        ));
    }
    if request.has_non_text_content() {
        return Err(GrokError::bad_request(
            "the grok leaf does not forward images or other non-text content parts yet",
            "unsupported_content",
        ));
    }
    let tools = ToolConfig::from_request(
        request.tools.as_ref(),
        request.tool_choice.as_ref(),
        request.parallel_tool_calls,
    )
    .map_err(|error| GrokError::bad_request(error.to_string(), "invalid_tools"))?;

    // Refuse a product the configured accounts cannot buy into, before spending a
    // round trip on a call that can only fail upstream. The free tier is the
    // normal case, so this is the answer most requests for `auto`/`heavy` get.
    let best_plan = best_plan();
    if model.tier > best_plan {
        return Err(GrokError::bad_request(
            format!(
                "{} needs a grok.com {} plan; the configured accounts are {}",
                model.id,
                model.tier.as_str(),
                best_plan.as_str()
            ),
            "plan_required",
        ));
    }

    let state = provider()?;
    let timeout = Duration::from_secs(CLEWDR_CONFIG.load().grok_timeout_secs.max(10));
    let prompt = build_prompt(&request, &tools);
    match run_once(
        &state,
        model,
        &tools,
        &prompt,
        &request,
        continue_from.as_deref(),
        timeout,
    )
    .await?
    {
        Attempt::Stream(response) => Ok(response),
        Attempt::Complete { response, called } => {
            if tools.forces_a_call() && !called {
                return Err(GrokError::Upstream {
                    code: None,
                    message: "required tool call missing".into(),
                });
            }
            Ok(response)
        }
    }
}

/// What one pass over the account pool produced.
enum Attempt {
    /// A streaming response, whose headers are already on their way.
    Stream(Response),
    /// A finished answer and whether it carried a tool call.
    Complete { response: Response, called: bool },
}

/// One eligible account per new turn. Never replay a rejected or partial turn.
#[allow(clippy::too_many_arguments)] // the turn's inputs, passed through untouched
async fn run_once(
    state: &Provider,
    model: &models::GrokModel,
    tools: &ToolConfig,
    prompt: &str,
    request: &ChatCompletionRequest,
    continue_from: Option<&str>,
    timeout: Duration,
) -> Result<Attempt, GrokError> {
    // Choose before submitting. Never replay a turn after an upstream refusal.
    let previous = continue_from
        .map(|key| {
            recall_conversation(key).ok_or_else(|| {
                GrokError::bad_request(
                    "Conversation expired; submit full history without the continuation header",
                    "invalid_conversation",
                )
            })
        })
        .transpose()?;
    let lease = state
        .registry
        .acquire_for(model.tier, previous.as_ref().map(|(_, id)| id.as_str()))?;
    if let Some(delay) = availability::wait_for("grok") {
        return Err(GrokError::RateLimit {
            retry_after: Some(delay),
        });
    }
    let slot = lease.slot();
    let user_id = if let Some(id) = slot.user_id() {
        id
    } else {
        match resolve_user_id(
            state.client_for(slot)?,
            &slot.account.cookie_header(),
            &slot.profile,
        )
        .await
        {
            Ok(id) => {
                slot.set_user_id(id.clone());
                id
            }
            Err(error) => {
                let named = name_account(error, slot.label());
                charge_failure(slot, &named);
                return Err(named);
            }
        }
    };

    let mut turn_request = TurnRequest::new(prompt.to_string(), model.mode, timeout);
    if let Some((parent, _)) = previous {
        turn_request = turn_request.continuing(parent);
    }
    let turn = match Turn::open(state.client_for(slot)?, slot, &user_id, turn_request).await {
        Ok(turn) => turn,
        Err(error) => {
            let named = name_account(error, slot.label());
            charge_failure(slot, &named);
            return Err(named);
        }
    };

    if request.wants_stream() {
        return Ok(Attempt::Stream(stream_response(
            model.id,
            tools,
            prompt,
            turn,
            lease,
            request.include_usage(),
        )));
    }
    let (response, called) = collect(model.id, tools, prompt.to_string(), turn, lease).await?;
    Ok(Attempt::Complete { response, called })
}

/// A finished transport must not clear the breaker for an incomplete answer.
fn record_complete(
    text: &str,
    called: bool,
    required: bool,
    record: impl FnOnce(),
) -> Result<(), GrokError> {
    if !called && (text.is_empty() || required) {
        return Err(GrokError::Upstream {
            code: None,
            message: "incomplete response".into(),
        });
    }
    record();
    Ok(())
}

fn collect_emissions(
    emissions: Vec<Emission>,
    calls: &mut Vec<ToolCall>,
    finish: &mut &'static str,
) {
    for emission in emissions {
        match emission {
            Emission::Calls(mut parsed) => calls.append(&mut parsed),
            Emission::Finish(reason) => *finish = reason,
            _ => {}
        }
    }
}

/// Runs the turn to completion and answers with one JSON body.
async fn collect(
    model: &str,
    tools: &ToolConfig,
    prompt: String,
    mut turn: Turn,
    lease: Lease,
) -> Result<(Response, bool), GrokError> {
    let mut assembler = Assembler::new(model, tools);
    let mut calls = Vec::new();
    let mut finish = "stop";
    let mut failure = None;
    while let Some(frame) = turn.next().await {
        match frame {
            Ok(frame) => {
                collect_emissions(assembler.feed(frame), &mut calls, &mut finish);
                if let Some(message) = assembler.failure() {
                    failure = Some(GrokError::Upstream {
                        code: None,
                        message: message.into(),
                    });
                    break;
                }
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    if failure.is_none() {
        collect_emissions(assembler.finish(), &mut calls, &mut finish);
    }
    if failure.is_none() {
        failure = assembler.failure().map(|message| GrokError::Upstream {
            code: None,
            message: message.into(),
        });
    }
    let conversation = conversation_key(&turn, &lease);
    turn.close().await;

    if let Some(error) = failure {
        charge_failure(lease.slot(), &error);
        return Err(name_account(error, lease.slot().label()));
    }
    let text = assembler.text().to_string();
    let called = !calls.is_empty();
    for call in &mut calls {
        call.index = None;
    }
    record_complete(&text, called, tools.forces_a_call(), || {
        lease.slot().report_success();
        persist_breakers();
        availability::confirm(&lease.slot().identity(), model);
    })?;
    let content = (!text.is_empty()).then_some(MessageContent::Text(text.clone()));
    let message = ChatMessage {
        role: "assistant".to_string(),
        content,
        name: None,
        tool_calls: called.then_some(calls),
        tool_call_id: None,
    };
    let prompt_tokens = estimate_tokens(&prompt);
    let completion_tokens = assembler.completion_tokens();
    let body = ChatCompletionResponse {
        id: assembler.id().to_string(),
        object: "chat.completion".to_string(),
        created: assembler.created(),
        model: model.to_string(),
        choices: vec![ChatChoice {
            index: 0,
            message,
            finish_reason: Some(finish.to_string()),
        }],
        usage: Some(Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        }),
    };
    let mut body = serde_json::to_value(body).expect("chat response serializes");
    if called && text.is_empty() {
        body["choices"][0]["message"]["content"] = Value::Null;
    }
    let mut response = axum::Json(body).into_response();
    if let Some((conversation_id, response_id)) = conversation {
        let key = assembler.id().to_string();
        remember_conversation(
            &key,
            &conversation_id,
            response_id.as_deref(),
            &lease.slot().identity(),
        );
        if let Ok(value) = HeaderValue::from_str(&key) {
            response.headers_mut().insert(CONVERSATION_HEADER, value);
        }
    }
    response
        .headers_mut()
        .insert("x-clover-usage", HeaderValue::from_static("estimated"));
    Ok((response, called))
}

/// Builds the SSE response. The lease and the socket live inside the stream, so
/// a client that disconnects cancels the turn instead of leaking it.
fn stream_response(
    model: &str,
    tools: &ToolConfig,
    prompt: &str,
    turn: Turn,
    lease: Lease,
    include_usage: bool,
) -> Response {
    let required = tools.forces_a_call();
    let mut assembler = Assembler::new(model, tools);
    let prompt_tokens = estimate_tokens(prompt);
    let conversation_header = HeaderValue::from_str(assembler.id()).ok();
    let stream = async_stream::stream! {
        let mut turn = turn;
        let mut finish = "stop";
        let mut failure: Option<GrokError> = None;
        loop {
            match turn.next().await {
                None => break,
                Some(Ok(frame)) => {
                    for emission in assembler.feed(frame) {
                        match emission {
                            // The terminal chunk is emitted once, after the usage
                            // is known, so it is not sent here.
                            Emission::Finish(reason) => finish = reason,
                            other => {
                                if let Some(event) =
                                    event_for(assembler.model(), assembler.id(), assembler.created(), other, include_usage)
                                {
                                    yield Ok::<Event, Infallible>(event);
                                }
                            }
                        }
                    }
                    if let Some(message)=assembler.failure() {
                        failure=Some(GrokError::Upstream { code:None, message:message.into() });
                        break;
                    }
                }
                Some(Err(error)) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if failure.is_none() {
            for emission in assembler.finish() {
                match emission {
                    Emission::Finish(reason) => finish = reason,
                    other => {
                        if let Some(event) =
                            event_for(assembler.model(), assembler.id(), assembler.created(), other, include_usage)
                        {
                            yield Ok::<Event, Infallible>(event);
                        }
                    }
                }
            }
        }
        if failure.is_none() {
            failure=assembler.failure().map(|message| GrokError::Upstream { code:None, message:message.into() });
        }
        if failure.is_none() && finish!="tool_calls" && (required||assembler.text().is_empty()) {
            failure=Some(GrokError::Upstream{code:None,message:"incomplete upstream response".into()});
        }
        if let Some(error) = failure {
            charge_failure(lease.slot(), &error);
            // Headers are long gone by now, so the error goes out as an SSE
            // frame: a client that only reads `data:` lines still sees it.
            let mut payload = json!({"error": {
                "message": error.message(),
                "type": error.kind_name(),
                "code": error.code_name(),
            }});
            if matches!(error.kind_name(),"rate_limit_error"|"service_unavailable")
                && let Some(wait)=availability::wait_for("grok") {payload["error"]["retry_after"]=json!(wait.as_secs());}
            yield Ok(Event::default().data(payload.to_string()));
        } else {
            lease.slot().report_success();
            persist_breakers();
            // A streaming client learns the response id from the chunks, so
            // remembering it here makes a resumed stream possible without a
            // header the client could only have received before the stream.
            if let Some((conversation_id, response_id)) = conversation_key(&turn, &lease) {
                remember_conversation(
                    assembler.id(),
                    &conversation_id,
                    response_id.as_deref(),
                    &lease.slot().identity(),
                );
            }
            if !assembler.text().is_empty() || finish=="tool_calls" {availability::confirm(&lease.slot().identity(),assembler.model());}
            let completion_tokens = assembler.completion_tokens();
            let mut final_chunk = terminal_chunk(&assembler, finish);
            if let Some(event)=chunk_event(&final_chunk,include_usage) {yield Ok(event);}
            if include_usage {
                final_chunk.choices.clear();
                final_chunk.usage=Some(Usage {prompt_tokens,completion_tokens,total_tokens:prompt_tokens+completion_tokens});
                if let Some(event)=chunk_event(&final_chunk,true) {yield Ok(event);}
            }
        }
        turn.close().await;
        yield Ok(Event::default().data("[DONE]"));
    };
    let mut response = Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response();
    if let Some(value) = conversation_header {
        response.headers_mut().insert(CONVERSATION_HEADER, value);
    }
    response
        .headers_mut()
        .insert("x-clover-usage", HeaderValue::from_static("estimated"));
    response
}

fn terminal_chunk(assembler: &Assembler, finish: &str) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: assembler.id().to_string(),
        object: "chat.completion.chunk".to_string(),
        created: assembler.created(),
        model: assembler.model().to_string(),
        choices: vec![ChunkChoice {
            index: 0,
            delta: ChunkDelta::default(),
            finish_reason: Some(finish.to_string()),
        }],
        usage: None,
    }
}

fn chunk_event(chunk: &ChatCompletionChunk, include_usage: bool) -> Option<Event> {
    let mut data = serde_json::to_value(chunk).ok()?;
    if include_usage && chunk.usage.is_none() {
        data["usage"] = Value::Null;
    }
    Some(Event::default().data(data.to_string()))
}

/// Maps one emission to an SSE event.
fn event_for(
    model: &str,
    id: &str,
    created: u64,
    emission: Emission,
    include_usage: bool,
) -> Option<Event> {
    let chunk = match emission {
        Emission::Role => chunk(
            id,
            model,
            created,
            ChunkDelta {
                role: Some("assistant".into()),
                ..Default::default()
            },
            None,
        ),
        Emission::Text(text) => chunk(
            id,
            model,
            created,
            ChunkDelta {
                content: Some(text),
                ..Default::default()
            },
            None,
        ),
        Emission::Reasoning(text) => chunk(
            id,
            model,
            created,
            ChunkDelta {
                reasoning_content: Some(text),
                ..Default::default()
            },
            None,
        ),
        Emission::Calls(calls) => chunk(
            id,
            model,
            created,
            ChunkDelta {
                tool_calls: Some(calls),
                ..Default::default()
            },
            None,
        ),
        Emission::Finish(reason) => chunk(id, model, created, ChunkDelta::default(), Some(reason)),
    };
    chunk_event(&chunk, include_usage)
}

/// Header a client echoes to resume a conversation: it carries the id of a
/// previous response, which is the key this process stored the site's own
/// conversation under.
pub const CONVERSATION_HEADER: header::HeaderName =
    header::HeaderName::from_static("x-clover-conversation");

/// Flattens the conversation into the one prompt the site accepts.
///
/// The reference implementation does exactly this, and the shape matters: a
/// `[role]` block per message, blank line between turns, tool calls rendered as
/// the XML convention the tool instructions teach, and tool results labelled with
/// The message renderer lives in the shared bridge now; the name stays for this
/// leaf's callers and tests.
pub use crate::providers::shared::toolbridge::render_messages as flatten;

/// Flattens and injects the tool instructions.
///
/// The generator brief ([`ToolConfig::inject_requests`]) is used rather than the
/// first-person one, and that is a measured choice: asked to "call a tool" through
/// the XML bridge, `grok-chat-fast` needed 189 seconds to answer with the call (or
/// ran into the deadline), while the same request phrased as "write the request for
/// an executor" came back correctly in 5.7 seconds. Same JSON on the wire, same
/// parser — the speaker is the only difference.
#[must_use]
pub fn build_prompt(request: &ChatCompletionRequest, tools: &ToolConfig) -> String {
    tools.inject_requests(&flatten(&request.messages))
}

/// The site's conversation id and the response id a later turn hangs off.
///
/// Both are needed to continue: the conversation names the chat, the response id
/// names the point in it. Either one alone resumes nothing.
fn conversation_key(turn: &Turn, _lease: &Lease) -> Option<(String, Option<String>)> {
    let conversation = turn.conversation_id()?;
    Some((
        conversation.to_string(),
        Some(turn.parent_response_id()?.to_string()),
    ))
}

/// One resumable conversation, kept only in memory.
struct Conversation {
    /// The site's own conversation id.
    site_id: String,
    /// Last response id, which the next turn quotes as its parent.
    response_id: Option<String>,
    /// Account that served it: a conversation belongs to one account and cannot
    /// be resumed from another, because the site binds it to the session.
    account: String,
    /// When it was stored, for expiry.
    stored: Instant,
}

/// How long a conversation may be resumed for. Longer than a chat session, short
/// enough that the map cannot grow without bound.
const CONVERSATION_TTL: Duration = Duration::from_mins(30);
/// Hard cap on stored conversations; the oldest entries are dropped first.
const CONVERSATION_CAP: usize = 512;

static CONVERSATIONS: LazyLock<Mutex<HashMap<String, Conversation>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Stores a conversation under the response id we handed to the client.
fn remember_conversation(
    key: &str,
    conversation_id: &str,
    response_id: Option<&str>,
    account: &str,
) {
    let Ok(mut map) = CONVERSATIONS.lock() else {
        return;
    };
    if map.len() >= CONVERSATION_CAP {
        // Drop everything older than the TTL first; if that frees nothing, drop
        // the single oldest entry so a busy process still makes progress.
        let now = Instant::now();
        map.retain(|_, value| now.duration_since(value.stored) < CONVERSATION_TTL);
        if map.len() >= CONVERSATION_CAP
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, value)| value.stored)
                .map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(
        key.to_string(),
        Conversation {
            site_id: conversation_id.to_string(),
            response_id: response_id.map(str::to_string),
            account: account.to_string(),
            stored: Instant::now(),
        },
    );
}

/// Looks a conversation up, refusing anything expired.
///
/// The account comes back with it because a conversation belongs to the account
/// that opened it: the site binds it to that session, so continuing it from a
/// different account is not a small mistake, it is a request the site rejects.
fn recall_conversation(key: &str) -> Option<(PreviousTurn, String)> {
    let map = CONVERSATIONS.lock().ok()?;
    let found = map.get(key)?;
    if found.stored.elapsed() >= CONVERSATION_TTL {
        return None;
    }
    Some((
        PreviousTurn {
            conversation_id: found.site_id.clone(),
            parent_response_id: found.response_id.clone(),
        },
        found.account.clone(),
    ))
}

/// Unscoped limits and congestion pause the site, not a single account.
fn charge_failure(slot: &AccountSlot, error: &GrokError) {
    match error {
        GrokError::Congestion { retry_after } | GrokError::RateLimit { retry_after } => {
            availability::pause_site("grok", *retry_after);
            return;
        }
        GrokError::Quota { .. } => {
            availability::pause_site("grok", Some(super::state::QUOTA_PARK));
            return;
        }
        _ => {}
    }
    let named = name_account(error.clone(), slot.label());
    slot.report_failure(&named, None);
    persist_breakers();
}

/// Fills in the account label on errors that leave it blank.
fn name_account(error: GrokError, label: &str) -> GrokError {
    match error {
        GrokError::Auth { account } if account.is_empty() => GrokError::Auth {
            account: label.to_string(),
        },
        GrokError::Quota { account } if account.is_empty() => GrokError::Quota {
            account: label.to_string(),
        },
        other => other,
    }
}

/// Returns the provider state, rebuilding it when the account configuration
/// changed.
///
/// Rebuilding rather than reloading in place is deliberate: a hot config change
/// must not keep the old accounts' cookies, breakers or resolved ids alive.
fn provider() -> Result<Arc<Provider>, GrokError> {
    let config = CLEWDR_CONFIG.load();
    let fingerprint = fingerprint_of(&config);
    drop(config);
    if let Some(existing) = PROVIDER.read().expect("provider lock").as_ref()
        && existing.fingerprint == fingerprint
    {
        return Ok(Arc::clone(existing));
    }
    let config = CLEWDR_CONFIG.load();
    // Kill-switch: while it is on for this leaf, an account without an egress proxy
    // is not put in the registry at all — the request fails here rather than going
    // out from the host's own address.
    let kill_switch = config.kill_switch_on("grok");
    let accounts: Vec<_> = config
        .grok_accounts
        .iter()
        .filter(|account| !kill_switch || account.egress.is_some())
        .cloned()
        .collect();
    if kill_switch && accounts.is_empty() && !config.grok_accounts.is_empty() {
        return Err(GrokError::KillSwitch {
            detail: crate::config::ClewdrConfig::kill_switch_message("grok"),
        });
    }
    let max_inflight = config.grok_max_inflight.max(1);
    let min_interval = Duration::from_secs(config.grok_min_interval_secs);
    drop(config);
    let registry = Registry::new(accounts, max_inflight, min_interval)
        .map_err(|detail| GrokError::NoAccount { detail })?;
    // Health carries over: a cooldown for the rest of the day must not be forgiven
    // by a restart, and adding an account must not reset the others.
    registry.restore_breakers(&crate::providers::grok::state::default_state_path());
    // No cookie store: the account cookie is sent explicitly per request, and a
    // shared store would let one account's `cf_clearance` ride along with another.
    let client = Client::builder()
        .cookie_store(false)
        .build()
        .map_err(|error| GrokError::Transport {
            detail: format!("tls client: {error}"),
        })?;
    let mut egress_clients = HashMap::new();
    for slot in registry.slots() {
        let Some(egress) = slot.account.egress.as_deref() else {
            continue;
        };
        let proxy = wreq::Proxy::all(egress).map_err(|error| GrokError::Transport {
            detail: format!("account {}: unusable egress: {error}", slot.label()),
        })?;
        let client = Client::builder()
            .cookie_store(false)
            .proxy(proxy)
            .build()
            .map_err(|error| GrokError::Transport {
                detail: format!("account {}: tls client: {error}", slot.label()),
            })?;
        egress_clients.insert(slot.identity(), client);
    }
    let provider = Arc::new(Provider {
        fingerprint,
        registry: Arc::new(registry),
        client,
        egress_clients,
    });
    *PROVIDER.write().expect("provider lock") = Some(Arc::clone(&provider));
    Ok(provider)
}

/// Learns who a configured account is without waiting for its first turn.
///
/// Called when an account is added: the panel shows the account's email, and
/// `/api/auth/session` is the request that knows it (the same one a first turn
/// makes). A failure changes nothing — the account stays configured and the
/// next turn repeats the same call.
pub(crate) async fn refresh_identity(label: String) -> bool {
    let Ok(provider) = provider() else {
        return false;
    };
    let Some(slot) = provider
        .registry
        .slots()
        .iter()
        .find(|slot| slot.label() == label)
    else {
        return false;
    };
    let Ok(client) = provider.client_for(slot) else {
        return false;
    };
    let Ok(user_id) = resolve_user_id(client, &slot.account.cookie_header(), &slot.profile).await
    else {
        return false;
    };
    slot.set_user_id(user_id);
    true
}

pub(crate) fn account_status(credential: &str) -> &'static str {
    use super::state::Availability;
    let Ok(state) = provider() else {
        return "unavailable";
    };
    match state
        .registry
        .slots()
        .iter()
        .find(|s| s.account.cookie == credential)
        .map(|s| s.availability(usize::MAX))
    {
        Some(Availability::Ready | Availability::Busy) => "configured",
        Some(Availability::Cooling { .. }) => "exhausted",
        Some(Availability::Quarantined { .. }) => "invalid",
        None => "unavailable",
    }
}
/// Ready, routable tier, never inferred from an empty or failed registry.
pub(crate) fn ready_plan() -> Option<models::GrokTier> {
    provider().ok()?.registry.ready_plan()
}

/// Hash of everything that requires a rebuilt registry.
fn fingerprint_of(config: &crate::config::ClewdrConfig) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    config.grok_max_inflight.hash(&mut hasher);
    config.grok_min_interval_secs.hash(&mut hasher);
    config.kill_switch.hash(&mut hasher);
    for account in &config.grok_accounts {
        account.label.hash(&mut hasher);
        account.profile.hash(&mut hasher);
        account.tier.as_str().hash(&mut hasher);
        // The cookie itself is hashed, never kept: only a change matters.
        account.cookie.hash(&mut hasher);
        // Egress decides both the client and the kill-switch eligibility, so a
        // change of proxy must rebuild the registry like a cookie change does.
        account.egress.hash(&mut hasher);
    }
    hasher.finish()
}

/// Whether a request body is meant for this leaf.
#[must_use]
pub fn is_grok_body(bytes: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let model = value.get("model")?.as_str()?;
    models::is_grok_name(model).then(|| model.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::grok::models::{GrokModel, GrokTier};

    #[test]
    fn incomplete_collected_turn_does_not_record_success() {
        for (text, called, required, ok) in [
            ("", false, false, false),
            ("no tool", false, true, false),
            ("answer", false, false, true),
            ("", true, true, true),
        ] {
            let mut records = 0;
            assert_eq!(
                record_complete(text, called, required, || records += 1).is_ok(),
                ok
            );
            assert_eq!(records, i32::from(ok));
        }
    }

    fn user(text: &str) -> ChatMessage {
        ChatMessage::text("user", text)
    }

    #[test]
    fn flatten_tags_each_turn_with_its_role() {
        let prompt = flatten(&[ChatMessage::text("system", "be terse"), user("hi")]);
        assert_eq!(prompt, "[system]\nbe terse\n\n[user]\nhi");
    }

    #[test]
    fn flatten_skips_turns_with_nothing_to_say() {
        let mut empty = ChatMessage::text("assistant", "");
        empty.content = None;
        let prompt = flatten(&[user("hi"), empty]);
        assert_eq!(prompt, "[user]\nhi");
    }

    #[test]
    fn flatten_renders_tool_results_with_their_call_id() {
        let message = ChatMessage {
            role: "tool".into(),
            content: Some(MessageContent::Text("{\"temp\":-12}".into())),
            name: None,
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
        };
        assert_eq!(
            flatten(&[message]),
            "[tool]\nTool result (call_1): {\"temp\":-12}"
        );
    }

    #[test]
    fn flatten_renders_previous_calls_into_the_transcript() {
        let message = ChatMessage {
            role: "assistant".into(),
            content: None,
            name: None,
            tool_calls: Some(vec![crate::types::openai::ToolCall {
                id: Some("call_1".into()),
                r#type: Some("function".into()),
                function: crate::types::openai::FunctionCall {
                    name: "get_weather".into(),
                    arguments: "{\"city\":\"Perm\"}".into(),
                },
                index: None,
            }]),
            tool_call_id: None,
        };
        let prompt = flatten(&[message]);
        assert!(prompt.starts_with("[assistant]\n<tool_calls>"));
        assert!(prompt.contains("<tool_name>get_weather</tool_name>"));
    }

    #[test]
    fn build_prompt_injects_tools_once() {
        let request = ChatCompletionRequest {
            model: "grok-chat-fast".into(),
            messages: vec![user("weather?")],
            stream: None,
            stream_options: None,
            tools: Some(vec![crate::types::openai::Tool {
                r#type: Some("function".into()),
                function: crate::types::openai::FunctionDefinition {
                    name: "get_weather".into(),
                    description: None,
                    parameters: None,
                },
            }]),
            tool_choice: None,
            parallel_tool_calls: None,
            temperature: None,
            top_p: None,
            max_tokens: None,
            max_completion_tokens: None,
        };
        let tools = ToolConfig::from_request(
            request.tools.as_ref(),
            request.tool_choice.as_ref(),
            request.parallel_tool_calls,
        )
        .expect("tools");
        let prompt = build_prompt(&request, &tools);
        assert_eq!(prompt.matches("- get_weather").count(), 1);
        assert!(prompt.contains("[user]\nweather?"));
        assert!(prompt.contains("REMINDER:"));
        // The first-person block is the one grok-chat-fast stalls on; it must not
        // come back through this path.
        assert!(!prompt.contains("<tool_calls>"));
        assert!(!prompt.contains("TOOL CALL FORMAT"));
    }

    #[test]
    fn grok_bodies_are_recognised_by_model_name() {
        let body = br#"{"model":"grok-chat-heavy","messages":[]}"#;
        assert_eq!(is_grok_body(body), Some("grok-chat-heavy".to_string()));
        let claude = br#"{"model":"claude-sonnet-5-5-20260514","messages":[]}"#;
        assert_eq!(is_grok_body(claude), None);
        assert_eq!(is_grok_body(b"not json"), None);
    }

    #[test]
    fn catalogue_rows_carry_the_mode_the_site_expects() {
        let model: &GrokModel = models::resolve("grok-chat-expert").expect("row");
        assert_eq!(model.mode, "expert");
        assert_eq!(model.tier, GrokTier::Super);
    }

    #[test]
    fn a_remembered_conversation_can_be_recalled_and_forgotten() {
        remember_conversation("chatcmpl-test-1", "conv-9", Some("resp-9"), "acc");
        let (recalled, account) = recall_conversation("chatcmpl-test-1").expect("must be stored");
        assert_eq!(recalled.conversation_id, "conv-9");
        assert_eq!(recalled.parent_response_id.as_deref(), Some("resp-9"));
        assert_eq!(account, "acc");
        assert!(recall_conversation("chatcmpl-nope").is_none());
    }

    #[test]
    fn the_conversation_store_is_bounded() {
        // The cap is what keeps a long-running proxy from turning this map into a
        // memory leak; the eviction path has to actually run.
        for index in 0..(CONVERSATION_CAP + 8) {
            remember_conversation(&format!("chatcmpl-cap-{index}"), "conv", None, "acc");
        }
        let len = CONVERSATIONS.lock().expect("lock").len();
        assert!(len <= CONVERSATION_CAP, "store grew to {len}");
    }

    #[test]
    fn error_labels_are_filled_from_the_account() {
        let named = name_account(
            GrokError::Auth {
                account: String::new(),
            },
            "acc-1",
        );
        assert!(named.message().contains("acc-1"));
        let untouched = name_account(GrokError::AntiBot, "acc-1");
        assert!(matches!(untouched, GrokError::AntiBot));
    }
}
