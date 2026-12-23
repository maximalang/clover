//! The mgw WebSocket call itself: one function per direction, one state machine.
//!
//! The site's chat transport is a WebSocket at `wss://grok.com/ws/mgw/?uid=<id>`,
//! carrying JSON text frames. A turn is a small protocol, not a single request:
//! create the session, wait until the conversation is attached, post the prompt,
//! ask for a response, then read until `response.done`. Each of those steps is a
//! separate frame, and skipping one does not fail — it hangs — so the state
//! machine below is deliberately explicit about what it has sent and what it has
//! seen.
//!
//! Two design choices worth naming:
//!
//! * The socket is driven by the caller (`next()` per frame) rather than by a
//!   spawned task feeding a channel. A channel would add a task per request that
//!   has to be cancelled correctly on client disconnect; a pull loop ends when
//!   the caller stops pulling.
//! * The browser fingerprint comes from `wreq`'s emulation on the *handshake*,
//!   which is the only place it matters: JA3/JA4, HTTP/2 settings and header case
//!   are negotiated once, at upgrade time.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;
use wreq::{
    Client,
    ws::{
        WebSocket,
        message::{CloseCode, Message},
    },
};
use wreq_util::Profile;

use crate::{
    providers::grok::{
        error::GrokError,
        state::AccountSlot,
        stream::{Frame, parse_frame},
    },
    services::account_profile,
};

/// Origin sent with the handshake.
const ORIGIN: &str = "https://grok.com";
/// Socket path; the account id goes in the query.
const SOCKET_PATH: &str = "/ws/mgw/";
/// How often the client pings while waiting. The reference uses 25s, which is
/// short enough that an idle socket does not look abandoned and long enough not
/// to look like a poller.
const HEARTBEAT: Duration = Duration::from_secs(25);
/// Bounds on the individual protocol steps, so a silent socket cannot hold a
/// request until the overall deadline without a clear error.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const ATTACH_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for one frame. The reference caps at 16 MiB; a bigger frame is
/// either a mis-parse or an attack, and either way not something to buffer.
const MAX_FRAME: usize = 16 << 20;

fn next_io_deadline(overall: Instant, started: Instant, created: bool) -> Instant {
    if created {
        overall
    } else {
        overall.min(started + ATTACH_TIMEOUT)
    }
}

/// The previous turn of a conversation, when continuing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousTurn {
    /// Conversation id, which is also the next session id.
    pub conversation_id: String,
    /// Response id our next prompt hangs off.
    pub parent_response_id: Option<String>,
}

/// What to ask for.
#[derive(Debug, Clone)]
pub struct TurnRequest {
    /// Flattened prompt, tool instructions already injected.
    pub prompt: String,
    /// `fast` / `auto` / `expert` / `heavy` — the site's own vocabulary.
    pub model_mode: String,
    /// Set to continue an existing conversation.
    pub previous: Option<PreviousTurn>,
    /// Overall deadline for the turn.
    pub timeout: Duration,
}

impl TurnRequest {
    /// Builds a fresh-conversation request.
    pub fn new(
        prompt: impl Into<String>,
        model_mode: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            prompt: prompt.into(),
            model_mode: model_mode.into(),
            previous: None,
            timeout,
        }
    }

    /// Continues an existing conversation.
    #[must_use]
    pub fn continuing(mut self, previous: PreviousTurn) -> Self {
        self.previous = Some(previous);
        self
    }
}

/// A live turn: the socket plus what the state machine has done so far.
pub struct Turn {
    ws: WebSocket,
    request: TurnRequest,
    create_event_id: String,
    session_id: Option<String>,
    conversation_id: Option<String>,
    parent_response_id: Option<String>,
    created: bool,
    prompt_sent: bool,
    done: bool,
    deadline: Instant,
    next_ping: Instant,
    started: Instant,
}

impl std::fmt::Debug for Turn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Turn")
            .field("session_id", &self.session_id)
            .field("conversation_id", &self.conversation_id)
            .field("created", &self.created)
            .field("prompt_sent", &self.prompt_sent)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl Turn {
    /// Opens the socket and sends `session.create`.
    ///
    /// # Errors
    /// [`GrokError::Auth`] or [`GrokError::AntiBot`] when the site refuses the
    /// session, [`GrokError::Timeout`] when the handshake stalls, and
    /// [`GrokError::Transport`] for socket-level failures.
    pub async fn open(
        client: &Client,
        account: &AccountSlot,
        user_id: &str,
        request: TurnRequest,
    ) -> Result<Self, GrokError> {
        let emulation = emulation_for(&account.profile)?;
        let url = format!("wss://grok.com{SOCKET_PATH}?uid={user_id}");
        // The account id has to be in the cookie too: the query gets the session
        // routed, the cookie is what the session looks like once it is open.
        let cookie = format!("{}; x-userid={}", account.account.cookie_header(), user_id);

        let builder = client
            .websocket(url)
            .emulation(emulation)
            .header(http::header::ORIGIN, ORIGIN)
            .header(http::header::COOKIE, cookie)
            .header(http::header::CACHE_CONTROL, "no-cache")
            .header(http::header::PRAGMA, "no-cache");

        let response = tokio::time::timeout(HANDSHAKE_TIMEOUT, builder.send())
            .await
            .map_err(|_| GrokError::Timeout)?
            .map_err(|error| GrokError::Transport {
                detail: format!("websocket handshake: {error}"),
            })?;

        let status = response.status();
        if !status.is_success() && status != http::StatusCode::SWITCHING_PROTOCOLS {
            return Err(status_to_error(status, response.headers()));
        }

        let ws = response
            .into_websocket()
            .await
            .map_err(|error| GrokError::Transport {
                detail: format!("websocket upgrade: {error}"),
            })?;

        let now = Instant::now();
        let mut turn = Self {
            ws,
            create_event_id: format!("evt_init_{}", Uuid::new_v4().simple()),
            session_id: None,
            conversation_id: None,
            parent_response_id: None,
            created: false,
            prompt_sent: false,
            done: false,
            deadline: now + request.timeout,
            next_ping: now + HEARTBEAT,
            started: now,
            request,
        };
        turn.send_session_create().await?;
        Ok(turn)
    }

    /// Conversation id, once the site has attached one.
    pub fn conversation_id(&self) -> Option<&str> {
        self.conversation_id.as_deref()
    }

    /// Response id of the finished turn, once it has one.
    pub fn parent_response_id(&self) -> Option<&str> {
        self.parent_response_id.as_deref()
    }

    /// How long the turn has been running.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Reads frames until one is worth reporting.
    ///
    /// # Errors
    /// Surfaces the upstream failure that ended the turn: a classified site
    /// error, a timeout, or a socket failure. Returning `None` means the response
    /// finished normally.
    #[expect(
        clippy::too_many_lines,
        reason = "one protocol state machine; splitting it would scatter the ordering rules that are the whole point"
    )]
    ///
    /// Returns `None` after the response has finished. Protocol frames
    /// (`session.created`, `conversation.attached`) drive the state machine and
    /// are not returned; they carry no content for the client.
    pub async fn next(&mut self) -> Option<Result<Frame, GrokError>> {
        if self.done {
            return None;
        }
        loop {
            if Instant::now() >= self.deadline {
                self.done = true;
                return Some(Err(GrokError::Timeout));
            }
            if !self.created && self.started.elapsed() >= ATTACH_TIMEOUT {
                self.done = true;
                return Some(Err(GrokError::Transport {
                    detail: "session was not created before the deadline".to_string(),
                }));
            }
            let deadline = next_io_deadline(self.deadline, self.started, self.created);
            if Instant::now() >= self.next_ping {
                let left = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(left, self.send_ping()).await {
                    Err(_) => continue, // The loop classifies the expired deadline.
                    Ok(Err(error)) => {
                        self.done = true;
                        return Some(Err(error));
                    }
                    Ok(Ok(())) => {}
                }
                self.next_ping = Instant::now() + HEARTBEAT;
            }

            let wait = self
                .next_ping
                .min(deadline)
                .saturating_duration_since(Instant::now());
            let message = match tokio::time::timeout(wait, self.ws.recv()).await {
                Err(_elapsed) => continue,
                Ok(None) => {
                    self.done = true;
                    return Some(Err(GrokError::Transport {
                        detail: "socket closed before the response finished".to_string(),
                    }));
                }
                Ok(Some(Err(error))) => {
                    self.done = true;
                    return Some(Err(GrokError::Transport {
                        detail: format!("socket read: {error}"),
                    }));
                }
                Ok(Some(Ok(message))) => message,
            };

            let text = match message {
                Message::Text(text) => text.as_str().to_string(),
                Message::Binary(bytes) => {
                    if bytes.len() > MAX_FRAME {
                        self.done = true;
                        return Some(Err(GrokError::Transport {
                            detail: "frame exceeded the size limit".to_string(),
                        }));
                    }
                    String::from_utf8_lossy(&bytes).into_owned()
                }
                Message::Close(_) => {
                    self.done = true;
                    let detail = if self.parent_response_id.is_some() {
                        // A close after `response.done` is the normal ending of a
                        // temporary session; the caller has already been told the
                        // response finished, so this is not an error.
                        return None;
                    } else {
                        "socket closed by grok.com".to_string()
                    };
                    return Some(Err(GrokError::Transport { detail }));
                }
                // Pings are answered by the transport, pongs need no handling.
                Message::Ping(_) | Message::Pong(_) => continue,
            };

            if text.len() > MAX_FRAME {
                self.done = true;
                return Some(Err(GrokError::Transport {
                    detail: "frame exceeded the size limit".to_string(),
                }));
            }

            let frame = parse_frame(&text);
            match &frame {
                Frame::SessionCreated {
                    session_id,
                    client_event_id,
                } => {
                    // A stray session (another tab, a retry) must not hijack the
                    // prompt: only the create event we sent counts.
                    if client_event_id
                        .as_deref()
                        .is_some_and(|id| id != self.create_event_id)
                    {
                        continue;
                    }
                    self.created = true;
                    if self.session_id.is_none() {
                        self.session_id.clone_from(session_id);
                    }
                }
                Frame::ConversationAttached { conversation_id } => {
                    if conversation_id.is_empty() {
                        continue;
                    }
                    if self.conversation_id.is_none() {
                        self.conversation_id = Some(conversation_id.clone());
                    }
                    // The site must agree with the session it gave us; a mismatch
                    // means the prompt would land in a conversation we do not know.
                    if self.session_id.as_deref() != Some(conversation_id.as_str()) {
                        self.done = true;
                        return Some(Err(GrokError::Upstream {
                            message: "conversation id does not match the session id".to_string(),
                            code: None,
                        }));
                    }
                    if self.created && !self.prompt_sent {
                        if let Err(error) = self.send_turn().await {
                            self.done = true;
                            return Some(Err(error));
                        }
                        self.prompt_sent = true;
                    }
                }
                Frame::Done {
                    response_id,
                    status,
                } => {
                    self.done = true;
                    self.parent_response_id.clone_from(response_id);
                    if let Some(status) = status
                        && !status.is_empty()
                        && status != "completed"
                    {
                        return Some(Err(GrokError::Upstream {
                            message: format!("response ended with status {status}"),
                            code: None,
                        }));
                    }
                    return Some(Ok(frame));
                }
                Frame::Failed(error) => {
                    self.done = true;
                    return Some(Err(error.clone()));
                }
                Frame::Text(_)
                | Frame::Reasoning(_)
                | Frame::Aggregate(_)
                | Frame::Source { .. } => {
                    return Some(Ok(frame));
                }
                // Nothing to report: keep reading.
                Frame::Ignored => {}
            }
        }
    }

    /// Closes the socket, ignoring failures: the answer is already delivered.
    pub async fn close(self) {
        let _ = tokio::time::timeout(CLOSE_BUDGET, self.ws.close(CloseCode::NORMAL, "")).await;
    }

    /// Sends `session.create`.
    async fn send_session_create(&mut self) -> Result<(), GrokError> {
        let frame = session_create_frame(
            &self.request.model_mode,
            self.request.previous.as_ref(),
            &self.create_event_id,
        );
        self.send_json(&frame).await
    }

    /// Sends the prompt and the response request.
    async fn send_turn(&mut self) -> Result<(), GrokError> {
        let session_id = self
            .session_id
            .clone()
            .ok_or_else(|| GrokError::Transport {
                detail: "no session id before the turn".to_string(),
            })?;
        let parent = self
            .request
            .previous
            .as_ref()
            .and_then(|p| p.parent_response_id.clone());
        let (item_event, response_event) =
            turn_frames(&session_id, &self.request.prompt, parent, millis());
        self.send_json(&item_event).await?;
        self.send_json(&response_event).await
    }

    /// Sends a keepalive.
    async fn send_ping(&mut self) -> Result<(), GrokError> {
        let frame = ping_frame(millis());
        self.send_json(&frame).await
    }

    /// Serialises and sends one client frame.
    async fn send_json(&mut self, frame: &Value) -> Result<(), GrokError> {
        let text = serde_json::to_string(frame).map_err(|error| GrokError::Transport {
            detail: format!("frame encode: {error}"),
        })?;
        tokio::time::timeout(HANDSHAKE_TIMEOUT, self.ws.send(Message::text(text)))
            .await
            .map_err(|_| GrokError::Timeout)?
            .map_err(|error| GrokError::Transport {
                detail: format!("socket write: {error}"),
            })
    }
}

/// Budget for a courteous close; the socket is not worth waiting for.
const CLOSE_BUDGET: Duration = Duration::from_secs(5);

/// Builds the `session.create` frame.
///
/// Kept pure and separate from the socket so the shapes the site depends on are
/// pinned by tests: these field names are the part of the protocol that breaks
/// silently — a renamed key does not error, the turn simply never starts.
#[must_use]
pub fn session_create_frame(
    model_mode: &str,
    previous: Option<&PreviousTurn>,
    event_id: &str,
) -> Value {
    let mut x_grok = serde_json::Map::new();
    x_grok.insert(
        "protocol_capabilities".to_string(),
        json!([
            "conversation_attached",
            "custom_methods_v1",
            "workspace_servers_v1"
        ]),
    );
    x_grok.insert("use_chunk".to_string(), json!(true));
    // The site's own front end asks for these two, and without them the turn is
    // served as a legacy one: a single visible answer with no reasoning and no
    // tool phases, which is exactly the "answers but does nothing" behaviour.
    x_grok.insert("accept_interleaved_phases".to_string(), json!(true));
    x_grok.insert(
        "client_side_toolsets".to_string(),
        json!(["connectors-v3", "location"]),
    );
    x_grok.insert("enable_side_by_side".to_string(), json!(true));
    x_grok.insert("force_side_by_side".to_string(), json!(false));
    x_grok.insert("enable_image_generation".to_string(), json!(true));
    x_grok.insert("image_generation_count".to_string(), json!(2));
    x_grok.insert("disable_text_follow_ups".to_string(), json!(false));
    x_grok.insert("disable_artifact".to_string(), json!(true));
    x_grok.insert("force_concise".to_string(), json!(false));
    if let Some(previous) = previous {
        // Continuing: reuse the conversation and let the site keep the history
        // instead of replaying the transcript, which is what makes a resumed turn
        // cheaper than a fresh one.
        x_grok.insert(
            "conversation_id".to_string(),
            json!(previous.conversation_id),
        );
        x_grok.insert("load_existing".to_string(), json!(true));
        x_grok.insert("needs_history".to_string(), json!(false));
    } else {
        x_grok.insert("keep_context".to_string(), json!(false));
        x_grok.insert("is_temporary".to_string(), json!(true));
        x_grok.insert("disable_memory".to_string(), json!(true));
    }
    let mut frame = json!({
        "event": {
            "type": "session.create",
            "event_id": event_id,
            "session": {"model": model_mode, "x_grok": Value::Object(x_grok)},
        }
    });
    if let Some(previous) = previous {
        frame["session_id"] = json!(previous.conversation_id);
    }
    frame
}

/// Builds the prompt frame and the response request that must follow it.
#[must_use]
pub fn turn_frames(
    session_id: &str,
    prompt: &str,
    parent_response_id: Option<String>,
    now_ms: u64,
) -> (Value, Value) {
    let mut item_event = json!({
        "session_id": session_id,
        "event": {
            "type": "conversation.item.create",
            "event_id": format!("evt_msg_{now_ms}"),
            "item": {
                "type": "message",
                "role": "user",
                "x_grok": {
                    "client_message_id": Uuid::new_v4().simple().to_string(),
                    "input_chunks": [{"text": {"text": prompt}}],
                }
            }
        }
    });
    if let Some(parent) = parent_response_id {
        item_event["event"]["parent_response_id"] = json!(parent);
    }
    let response_event = json!({
        "session_id": session_id,
        "event": {"type": "response.create", "event_id": format!("evt_resp_{now_ms}")},
    });
    (item_event, response_event)
}

/// Builds a keepalive frame.
#[must_use]
pub fn ping_frame(now_ms: u64) -> Value {
    json!({"event": {"type": "ping", "event_id": format!("evt_hb_{now_ms}")}})
}

/// Resolves the account's own site id.
///
/// # Errors
/// [`GrokError::Auth`] when the cookie is not a live session, and
/// [`GrokError::Transport`] when the site cannot be reached.
///
///
/// Needed twice per turn (socket path and cookie), and stable per account, so it
/// is fetched once and remembered. `/api/auth/session` is the same endpoint the
/// site's own front end uses to decide whether it is signed in.
pub async fn resolve_user_id(
    client: &Client,
    cookie: &str,
    profile: &str,
) -> Result<String, GrokError> {
    let emulation = emulation_for(profile)?;
    let response = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        client
            .get("https://grok.com/api/auth/session")
            .emulation(emulation)
            .header(http::header::ORIGIN, ORIGIN)
            .header(http::header::COOKIE, cookie)
            .send(),
    )
    .await
    .map_err(|_| GrokError::Timeout)?
    .map_err(|error| GrokError::Transport {
        detail: format!("auth session: {error}"),
    })?;

    let status = response.status();
    if status == http::StatusCode::UNAUTHORIZED || status == http::StatusCode::FORBIDDEN {
        return Err(GrokError::Auth {
            account: String::new(),
        });
    }
    if !status.is_success() {
        return Err(status_to_error(status, response.headers()));
    }
    let body = response
        .text()
        .await
        .map_err(|error| GrokError::Transport {
            detail: format!("auth session body: {error}"),
        })?;
    let id = parse_user_id(&body)?;
    // The same answer names the signed-in address, so the accounts panel has it
    // without a request of its own.
    account_profile::record("grok", cookie, session_email(&body).as_deref(), None);
    Ok(id)
}

/// Extracts the signed-in address from `/api/auth/session`.
///
/// The endpoint has answered with the address at `session.email`, `user.email`
/// and top-level `email`; the first non-empty one is the account's own address.
fn session_email(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    ["/session/email", "/user/email", "/email"]
        .into_iter()
        .filter_map(|path| value.pointer(path).and_then(Value::as_str))
        .map(str::trim)
        .find(|email| !email.is_empty())
        .map(str::to_string)
}

/// Extracts the account id from `/api/auth/session`.
///
/// # Errors
/// [`GrokError::Auth`] when the body says the session is gone or carries no id,
/// [`GrokError::Upstream`] when the body is not JSON at all.
///
///
/// The endpoint has answered in several shapes over time, so the id is taken
/// from whichever of them carries one; `status: "unauthenticated"` means the
/// cookie is dead and is reported as such rather than as "no id found".
pub fn parse_user_id(body: &str) -> Result<String, GrokError> {
    let value: Value = serde_json::from_str(body).map_err(|error| GrokError::Upstream {
        message: format!("auth session is not JSON: {error}"),
        code: None,
    })?;
    if let Some(status) = value.get("status").and_then(Value::as_str) {
        let status = status.trim().to_ascii_lowercase();
        if status == "unauthenticated" || status == "blocked" {
            return Err(GrokError::Auth {
                account: String::new(),
            });
        }
    }
    let candidates = [
        &value["session"]["userId"],
        &value["user"]["id"],
        &value["user"]["userId"],
        &value["user"]["sub"],
        &value["id"],
        &value["userId"],
        &value["sub"],
    ];
    for candidate in candidates {
        if let Some(id) = candidate.as_str()
            && !id.trim().is_empty()
        {
            return Ok(id.trim().to_string());
        }
    }
    Err(GrokError::Auth {
        account: String::new(),
    })
}

/// Maps a non-upgrade HTTP status onto our taxonomy.
fn status_to_error(status: http::StatusCode, headers: &http::HeaderMap) -> GrokError {
    match status.as_u16() {
        401 => GrokError::Auth {
            account: String::new(),
        },
        403 => GrokError::AntiBot,
        429 => GrokError::RateLimit {
            retry_after: crate::providers::shared::availability::retry_after(headers),
        },
        408 | 504 => GrokError::Timeout,
        other => GrokError::Upstream {
            message: format!("grok.com answered HTTP {other}"),
            code: Some(i64::from(other)),
        },
    }
}

/// Resolves a pinned profile name to a `wreq` emulation profile.
///
/// # Errors
/// [`GrokError::BadRequest`] for a profile name this leaf does not emulate.
///
///
/// Only Chrome builds are offered: the profile is part of the account's identity,
/// and a half-supported family would produce a fingerprint nobody has ever seen
/// in the wild, which is worse than the wrong version of a real browser.
pub fn emulation_for(profile: &str) -> Result<Profile, GrokError> {
    let normalized = profile.trim().to_ascii_lowercase();
    let emulation = match normalized.as_str() {
        "chrome" | "chrome145" | "" => Profile::Chrome145,
        "chrome149" => Profile::Chrome149,
        "chrome148" => Profile::Chrome148,
        "chrome147" => Profile::Chrome147,
        "chrome146" => Profile::Chrome146,
        "chrome144" => Profile::Chrome144,
        "chrome143" => Profile::Chrome143,
        "chrome142" => Profile::Chrome142,
        "chrome141" => Profile::Chrome141,
        "chrome140" => Profile::Chrome140,
        "chrome139" => Profile::Chrome139,
        "chrome138" => Profile::Chrome138,
        "chrome137" => Profile::Chrome137,
        "chrome136" => Profile::Chrome136,
        "chrome135" => Profile::Chrome135,
        "chrome134" => Profile::Chrome134,
        "chrome133" => Profile::Chrome133,
        "chrome132" => Profile::Chrome132,
        "chrome131" => Profile::Chrome131,
        "chrome130" => Profile::Chrome130,
        "chrome129" => Profile::Chrome129,
        "chrome128" => Profile::Chrome128,
        "chrome127" => Profile::Chrome127,
        "chrome126" => Profile::Chrome126,
        "chrome124" => Profile::Chrome124,
        "chrome123" => Profile::Chrome123,
        "chrome120" => Profile::Chrome120,
        other => {
            return Err(GrokError::bad_request(
                format!(
                    "unknown browser profile {other:?}; use chrome124..chrome149 (default chrome145)"
                ),
                "unknown_profile",
            ));
        }
    };
    Ok(emulation)
}

/// Milliseconds since the epoch, used for event ids that must be unique per
/// connection.
fn millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_socket_wait_never_extends_a_deadline_to_the_next_ping() {
        let start = Instant::now();
        let short = start + Duration::from_secs(10);
        let long = start + Duration::from_secs(90);
        assert_eq!(
            next_io_deadline(short, start, false).min(start + HEARTBEAT),
            short
        );
        let second_ping = start + HEARTBEAT + HEARTBEAT;
        assert_eq!(
            next_io_deadline(long, start, false).min(second_ping),
            start + ATTACH_TIMEOUT
        );
        assert_eq!(
            next_io_deadline(long, start, true).min(second_ping),
            second_ping
        );
    }

    #[test]
    fn user_id_is_read_from_every_known_shape() {
        assert_eq!(
            parse_user_id(r#"{"session":{"userId":"u-1"},"status":"authenticated"}"#).unwrap(),
            "u-1"
        );
        assert_eq!(parse_user_id(r#"{"user":{"id":"u-2"}}"#).unwrap(), "u-2");
        assert_eq!(parse_user_id(r#"{"userId":"u-3"}"#).unwrap(), "u-3");
        assert_eq!(parse_user_id(r#"{"sub":"u-4"}"#).unwrap(), "u-4");
    }

    #[test]
    fn the_session_names_the_signed_in_address() {
        // The endpoint answers the address at more than one level; any of them
        // is the account's own, and a session without one says nothing.
        assert_eq!(
            session_email(r#"{"session":{"userId":"u-1","email":"one@example.test"}}"#).as_deref(),
            Some("one@example.test")
        );
        assert_eq!(
            session_email(r#"{"user":{"email":" two@example.test "}}"#).as_deref(),
            Some("two@example.test")
        );
        assert_eq!(
            session_email(r#"{"email":"three@example.test"}"#).as_deref(),
            Some("three@example.test")
        );
        assert_eq!(
            session_email(r#"{"session":{"userId":"u-1","email":"  "},"user":{"email":""}}"#),
            None
        );
        assert_eq!(session_email("{}"), None);
        assert_eq!(session_email("<html>"), None);
    }

    #[test]
    fn dead_session_is_an_auth_error_not_a_parse_error() {
        for body in [
            r#"{"status":"unauthenticated"}"#,
            r#"{"status":"blocked"}"#,
            "{}",
        ] {
            match parse_user_id(body) {
                Err(GrokError::Auth { .. }) => {}
                other => panic!("unexpected for {body}: {other:?}"),
            }
        }
    }

    #[test]
    fn non_json_body_is_an_upstream_error() {
        assert!(matches!(
            parse_user_id("<html>"),
            Err(GrokError::Upstream { .. })
        ));
    }

    #[test]
    fn handshake_statuses_map_to_specific_errors() {
        assert!(matches!(
            status_to_error(http::StatusCode::UNAUTHORIZED, &http::HeaderMap::new()),
            GrokError::Auth { .. }
        ));
        assert!(matches!(
            status_to_error(http::StatusCode::FORBIDDEN, &http::HeaderMap::new()),
            GrokError::AntiBot
        ));
        assert!(matches!(
            status_to_error(http::StatusCode::TOO_MANY_REQUESTS, &http::HeaderMap::new()),
            GrokError::RateLimit { .. }
        ));
        assert!(matches!(
            status_to_error(http::StatusCode::BAD_GATEWAY, &http::HeaderMap::new()),
            GrokError::Upstream {
                code: Some(502),
                ..
            }
        ));
    }

    #[test]
    fn profile_names_resolve_and_unknown_ones_are_refused() {
        assert!(matches!(emulation_for("chrome145"), Ok(Profile::Chrome145)));
        assert!(matches!(emulation_for("Chrome131"), Ok(Profile::Chrome131)));
        assert!(matches!(emulation_for(""), Ok(Profile::Chrome145)));
        assert!(emulation_for("netscape").is_err());
        assert!(emulation_for("firefox139").is_err());
    }

    #[test]
    fn a_fresh_session_frame_carries_the_mode_and_temporary_flags() {
        let frame = session_create_frame("fast", None, "evt_init_1");
        assert!(
            frame.get("session_id").is_none(),
            "a new session must not carry one"
        );
        assert_eq!(frame["event"]["type"], "session.create");
        assert_eq!(frame["event"]["event_id"], "evt_init_1");
        assert_eq!(frame["event"]["session"]["model"], "fast");
        let x_grok = &frame["event"]["session"]["x_grok"];
        assert_eq!(x_grok["use_chunk"], true);
        // Without these the site serves a legacy turn: no reasoning phases and
        // no tool phases, which reads as an assistant that only chats.
        assert_eq!(x_grok["accept_interleaved_phases"], true);
        assert_eq!(
            x_grok["client_side_toolsets"],
            json!(["connectors-v3", "location"])
        );
        assert_eq!(x_grok["is_temporary"], true);
        assert_eq!(x_grok["disable_memory"], true);
        assert_eq!(x_grok["load_existing"], Value::Null);
        assert_eq!(
            x_grok["protocol_capabilities"],
            json!([
                "conversation_attached",
                "custom_methods_v1",
                "workspace_servers_v1"
            ]),
        );
    }

    #[test]
    fn a_continued_session_frame_reuses_the_conversation() {
        let previous = PreviousTurn {
            conversation_id: "conv-1".into(),
            parent_response_id: Some("resp-1".into()),
        };
        let frame = session_create_frame("expert", Some(&previous), "evt_init_2");
        assert_eq!(frame["session_id"], "conv-1");
        let x_grok = &frame["event"]["session"]["x_grok"];
        assert_eq!(x_grok["conversation_id"], "conv-1");
        assert_eq!(x_grok["load_existing"], true);
        assert_eq!(x_grok["needs_history"], false);
        // Temporary turn flags belong to a fresh session only.
        assert_eq!(x_grok["is_temporary"], Value::Null);
    }

    #[test]
    fn the_turn_frames_carry_the_prompt_and_its_parent() {
        let (item, response) = turn_frames(
            "conv-1",
            "hi there",
            Some("resp-1".into()),
            1_700_000_000_000,
        );
        assert_eq!(item["session_id"], "conv-1");
        assert_eq!(item["event"]["type"], "conversation.item.create");
        assert_eq!(item["event"]["event_id"], "evt_msg_1700000000000");
        assert_eq!(item["event"]["parent_response_id"], "resp-1");
        assert_eq!(item["event"]["item"]["role"], "user");
        assert_eq!(
            item["event"]["item"]["x_grok"]["input_chunks"][0]["text"]["text"],
            "hi there"
        );
        assert!(
            item["event"]["item"]["x_grok"]["client_message_id"]
                .as_str()
                .is_some_and(|id| id.len() == 32),
            "client message id must be a uuid"
        );
        assert_eq!(response["session_id"], "conv-1");
        assert_eq!(response["event"]["type"], "response.create");
        assert_eq!(response["event"]["event_id"], "evt_resp_1700000000000");
    }

    #[test]
    fn a_fresh_turn_has_no_parent_response() {
        let (item, _) = turn_frames("conv-1", "hi", None, 1);
        assert_eq!(item["event"]["parent_response_id"], Value::Null);
    }

    #[test]
    fn ping_frames_are_valid_json_for_the_site() {
        let frame = ping_frame(42);
        assert_eq!(frame["event"]["type"], "ping");
        assert_eq!(frame["event"]["event_id"], "evt_hb_42");
    }

    #[test]
    fn turn_request_continuation_is_optional() {
        let request = TurnRequest::new("hi", "fast", Duration::from_secs(5));
        assert!(request.previous.is_none());
        let request = request.continuing(PreviousTurn {
            conversation_id: "c-1".into(),
            parent_response_id: Some("r-1".into()),
        });
        assert_eq!(request.previous.expect("previous").conversation_id, "c-1");
    }
}
