//! The chatgpt.com wire: session token, the sentinel handshake, and the turn.
//!
//! Everything here was taken from the live contract of a maintained web client
//! (`xtekky/gpt4free`, MIT) and replayed against our own account before it was
//! written down — see `docs/gemini-chatgpt-leaves.md` for the probe that proved the
//! whole path works with no browser at all.
//!
//! The shape of a turn:
//!
//! 1. `GET /api/auth/session` turns the cookie into an access token. The cookie is
//!    the secret we keep; the token is minted and cached, never stored.
//! 2. `POST /backend-api/sentinel/chat-requirements` with a requirements token `p`
//!    answers the chat token plus the challenges the site wants solved.
//! 3. The proof-of-work is solved locally (`pow`). Turnstile is asked for on this
//!    account and *not enforced on the turn*, which is why this leaf needs no
//!    browser; if a site ever enforces it, `Challenge` says so plainly instead of
//!    pretending.
//! 4. `POST /backend-api/f/conversation` streams the answer as SSE.

use std::{
    collections::HashMap,
    sync::{LazyLock, RwLock},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::providers::chatgpt::{
    config::ChatgptAccount, error::ChatgptError, models::ChatgptModel, pow,
};

/// The site root.
const SITE: &str = "https://chatgpt.com";

/// The browser we claim to be. The site serves different markup and a different
/// challenge to a bare client.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

/// How long a minted access token is reused. It is cheap to mint and expensive to
/// get wrong, so the window is short.
const TOKEN_TTL: Duration = Duration::from_secs(600);

/// One HTTP client per egress string, so accounts that leave differently do not
/// share a connection pool. Empty key is the host's own network.
static CLIENTS: LazyLock<RwLock<HashMap<String, wreq::Client>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Access tokens by account label, with the moment they were minted.
static TOKENS: LazyLock<RwLock<HashMap<String, (String, Instant)>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Drops the cached access token of one account.
fn forget_token(label: &str) {
    TOKENS.write().expect("tokens lock").remove(label);
}

/// The client for an egress, built on first use.
fn client_for(egress: Option<&str>) -> Result<wreq::Client, ChatgptError> {
    let key = egress.unwrap_or_default().to_string();
    if let Some(client) = CLIENTS.read().expect("clients lock").get(&key) {
        return Ok(client.clone());
    }
    // The site refuses a handshake that does not look like a browser; the emulation
    // is what makes the same request that works from a page work from here.
    let emulation = crate::providers::grok::client::emulation_for("chrome131").map_err(|error| {
        ChatgptError::Upstream { detail: format!("cannot pin the chatgpt fingerprint: {error}") }
    })?;
    let mut builder = wreq::Client::builder()
        .cookie_store(false)
        .emulation(emulation)
        .timeout(Duration::from_secs(180));
    if let Some(egress) = egress {
        builder = builder.proxy(wreq::Proxy::all(egress).map_err(|error| {
            ChatgptError::BadRequest {
                detail: format!("chatgpt account egress is not a usable proxy: {error}"),
            }
        })?);
    }
    let client = builder
        .build()
        .map_err(|error| ChatgptError::Upstream { detail: format!("cannot build the chatgpt client: {error}") })?;
    CLIENTS.write().expect("clients lock").insert(key, client.clone());
    Ok(client)
}

/// A signed-in account, ready to send a turn.
#[derive(Clone)]
pub struct Session {
    /// Account label; used for the token cache and in messages, never in URLs.
    pub label: String,
    /// The whole cookie header, as pasted.
    pub cookie: String,
    /// `oai-device-id`, or one derived from the label when the account has none.
    pub device_id: Option<String>,
    /// Proxy URL, when this account leaves through one.
    pub egress: Option<String>,
}

impl Session {
    /// Build the session for a configured account.
    #[must_use]
    pub fn of(account: &ChatgptAccount) -> Self {
        Self {
            label: account.display_name().to_string(),
            cookie: account.cookie.clone(),
            device_id: account.device_id.clone(),
            egress: account.egress.clone(),
        }
    }

    /// The device id to send: the account's own, or a stable one derived from the
    /// label so the site sees the same client across restarts.
    #[must_use]
    pub fn device_id(&self) -> String {
        if let Some(device) = self
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|device| !device.is_empty())
        {
            return device.to_string();
        }
        let digest = <sha2::Sha256 as sha2::Digest>::digest(self.label.as_bytes());
        let hex = hex::encode(digest);
        format!(
            "{}-{}-4{}-8{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[13..16],
            &hex[17..20],
            &hex[20..32]
        )
    }

    /// Rejects an account that cannot possibly work, before any round trip.
    ///
    /// # Errors
    /// Names the missing cookie piece: a person pasting a header needs to know which
    /// part is absent, and "invalid cookie" teaches them nothing.
    pub fn validate(&self) -> Result<(), ChatgptError> {
        if self.cookie.trim().is_empty() {
            return Err(ChatgptError::BadRequest {
                detail: format!("chatgpt account {} has no cookie", self.label),
            });
        }
        if !self.cookie.contains("session-token") {
            return Err(ChatgptError::BadRequest {
                detail: format!(
                    "chatgpt account {} has no `__Secure-next-auth.session-token` cookie; \
                     copy the whole Cookie header from a signed-in tab",
                    self.label
                ),
            });
        }
        Ok(())
    }

    /// Ask the site who we are, to prove a pasted cookie works.
    ///
    /// # Errors
    /// [`ChatgptError::Unauthorized`] when the site will not mint a token.
    pub async fn probe(&self) -> Result<Probe, ChatgptError> {
        self.validate()?;
        let client = client_for(self.egress.as_deref())?;
        let body = self.session_body(&client).await?;
        Ok(Probe {
            email: body
                .pointer("/user/email")
                .and_then(Value::as_str)
                .map(str::to_string),
            paid: plan_is_paid(&body),
        })
    }

    /// `GET /api/auth/session`, raw.
    async fn session_body(&self, client: &wreq::Client) -> Result<Value, ChatgptError> {
        let response = client
            .get(format!("{SITE}/api/auth/session"))
            .header("user-agent", USER_AGENT)
            .header("cookie", &self.cookie)
            .header("oai-device-id", self.device_id())
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|error| transport(&error))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|error| transport(&error))?;
        if status == 401 || status == 403 {
            return Err(ChatgptError::Unauthorized {
                detail: format!("the site answered {status} to the session request"),
            });
        }
        if status != 200 {
            return Err(ChatgptError::Upstream {
                detail: format!("session request answered {status}: {}", clip(&text)),
            });
        }
        serde_json::from_str(&text).map_err(|error| ChatgptError::Protocol {
            detail: format!("session answer is not JSON: {error}"),
        })
    }

    /// The access token for this account, minted and cached.
    async fn access_token(&self, client: &wreq::Client) -> Result<String, ChatgptError> {
        if let Some((token, minted)) = TOKENS.read().expect("tokens lock").get(&self.label)
            && minted.elapsed() < TOKEN_TTL
        {
            return Ok(token.clone());
        }
        let body = self.session_body(client).await?;
        let token = body
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| ChatgptError::Unauthorized {
                detail: "the site answered a session without an access token".to_string(),
            })?
            .to_string();
        TOKENS
            .write()
            .expect("tokens lock")
            .insert(self.label.clone(), (token.clone(), Instant::now()));
        Ok(token)
    }

    /// Run one turn and return what the assistant said.
    ///
    /// # Errors
    /// See [`ChatgptError`]; a refused challenge is [`ChatgptError::Challenge`].
    pub async fn ask(
        &self,
        model: &ChatgptModel,
        prompt: &str,
        parent: Option<(&str, &str)>,
    ) -> Result<Answer, ChatgptError> {
        match self.ask_once(model, prompt, parent).await {
            // A token minted seconds ago can still be refused before its TTL runs out.
            // Dropping it and repeating the handshake is the whole recovery; only the
            // second refusal means the cookie itself is dead.
            Err(ChatgptError::SessionRefused { detail }) => {
                forget_token(&self.label);
                match self.ask_once(model, prompt, parent).await {
                    Err(ChatgptError::SessionRefused { detail: again }) => {
                        Err(ChatgptError::Unauthorized {
                            detail: format!("{detail}; a second attempt was refused too: {again}"),
                        })
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    /// One attempt: mint or reuse the token, run the handshake and the turn.
    async fn ask_once(
        &self,
        model: &ChatgptModel,
        prompt: &str,
        parent: Option<(&str, &str)>,
    ) -> Result<Answer, ChatgptError> {
        self.validate()?;
        let client = client_for(self.egress.as_deref())?;
        let token = self.access_token(&client).await?;
        let auth = format!("Bearer {token}");

        // The fingerprint and `p` are one pair: `p` is also the key the challenge is
        // XORed with, so it must be the value this request sends.
        let config = pow::Config::fresh(USER_AGENT);
        let requirements_token = pow::requirements_token(&config).ok_or_else(|| {
            ChatgptError::Challenge {
                detail: "could not compute the requirements token".to_string(),
            }
        })?;
        let requirements = self.requirements(&client, &auth, &requirements_token).await?;

        let mut sentinel = vec![(
            "openai-sentinel-chat-requirements-token".to_string(),
            requirements.chat_token.clone(),
        )];
        if let Some(proof) = requirements.proof {
            sentinel.push(("openai-sentinel-proof-token".to_string(), proof));
        }
        if requirements.needs_turnstile {
            // Not a guess: the site asks for it in the handshake and has not enforced
            // it on a turn for this account. If that changes, this is the branch that
            // has to grow a solver, and it says so instead of hanging.
            tracing::debug!(
                "chatgpt {} was offered a turnstile challenge and is sending the turn without it",
                self.label
            );
        }

        let mut request = client
            .post(format!("{SITE}/backend-api/f/conversation"))
            .header("user-agent", USER_AGENT)
            .header("cookie", &self.cookie)
            .header("oai-device-id", self.device_id())
            .header("oai-language", "en-US")
            .header("authorization", &auth)
            .header("origin", SITE)
            .header("referer", format!("{SITE}/"))
            .header("accept", "text/event-stream")
            .header("content-type", "application/json");
        for (name, value) in &sentinel {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request
            .json(&turn_body(model, prompt, parent))
            .send()
            .await
            .map_err(|error| transport(&error))?;

        let status = response.status().as_u16();
        // The site says how long to wait when it throttles; passing that on is the
        // difference between a client backing off correctly and hammering us again.
        let wait = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|text| text.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let text = response.text().await.map_err(|error| transport(&error))?;
        if status == 401 || status == 403 {
            return Err(ChatgptError::SessionRefused {
                detail: format!(
                    "the site refused the turn with {status}; the sentinel handshake was not \
                     accepted: {}",
                    clip(&text)
                ),
            });
        }
        if status == 429 {
            return Err(ChatgptError::RateLimit { retry_after: wait });
        }
        if status >= 500 {
            return Err(ChatgptError::Congestion { retry_after: wait });
        }
        if status != 200 {
            return Err(ChatgptError::Upstream {
                detail: format!("the turn answered {status}: {}", clip(&text)),
            });
        }
        parse_stream(&text)
    }

    /// The sentinel handshake: chat token plus whichever challenges come with it.
    async fn requirements(
        &self,
        client: &wreq::Client,
        auth: &str,
        p: &str,
    ) -> Result<Requirements, ChatgptError> {
        let response = client
            .post(format!("{SITE}/backend-api/sentinel/chat-requirements"))
            .header("user-agent", USER_AGENT)
            .header("cookie", &self.cookie)
            .header("oai-device-id", self.device_id())
            .header("oai-language", "en-US")
            .header("authorization", auth)
            .header("origin", SITE)
            .header("referer", format!("{SITE}/"))
            .json(&json!({ "p": p }))
            .send()
            .await
            .map_err(|error| transport(&error))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|error| transport(&error))?;
        if status == 401 || status == 403 {
            return Err(ChatgptError::Unauthorized {
                detail: format!("sentinel answered {status}"),
            });
        }
        if status != 200 {
            return Err(ChatgptError::Upstream {
                detail: format!("sentinel answered {status}: {}", clip(&text)),
            });
        }
        let body: Value = serde_json::from_str(&text).map_err(|error| ChatgptError::Protocol {
            detail: format!("sentinel answer is not JSON: {error}"),
        })?;
        let chat_token = body
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| ChatgptError::Protocol {
                detail: "sentinel answer has no chat token".to_string(),
            })?
            .to_string();
        let needs_turnstile = body
            .pointer("/turnstile/required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let proof = {
            let required = body
                .pointer("/proofofwork/required")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if required {
                let seed = body
                    .pointer("/proofofwork/seed")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let difficulty = body
                    .pointer("/proofofwork/difficulty")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                // The fingerprint has to be the same one `p` was built from.
                let config = pow::Config::fresh(USER_AGENT);
                Some(pow::answer_token(&config, seed, difficulty).ok_or_else(|| {
                    ChatgptError::Challenge {
                        detail: format!("could not solve the proof-of-work at {difficulty}"),
                    }
                })?)
            } else {
                None
            }
        };
        Ok(Requirements { chat_token, proof, needs_turnstile })
    }
}

/// What the session answer says about the plan.
///
/// The site moved the plan out of `user.plan_type` (snake-case) into
/// `account.planType` (camel-case) — a plus account was being read as free because
/// only the old path was checked. Both are accepted, plus the `snake_case` twin.
fn plan_is_paid(body: &Value) -> bool {
    body.pointer("/account/planType")
        .or_else(|| body.pointer("/account/plan_type"))
        .or_else(|| body.pointer("/user/plan_type"))
        .or_else(|| body.pointer("/user/planType"))
        .and_then(Value::as_str)
        .is_some_and(|plan| !plan.eq_ignore_ascii_case("free"))
}

/// What a session probe learned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// The account's email, when the site says it.
    pub email: Option<String>,
    /// Does the plan include the paid models?
    pub paid: bool,
}

/// What the handshake produced.
#[derive(Debug, Clone)]
struct Requirements {
    /// The sentinel chat token, sent with the turn.
    chat_token: String,
    /// The solved proof-of-work, when one was demanded.
    proof: Option<String>,
    /// Did the site offer a Turnstile challenge?
    needs_turnstile: bool,
}

/// One answer.
#[derive(Debug, Clone, Default)]
pub struct Answer {
    /// What the assistant said.
    pub text: String,
    /// The site conversation the stream named: the handle a next turn resumes.
    pub conversation_id: Option<String>,
    /// Id of the assistant's text message — the parent a following turn quotes.
    pub message_id: Option<String>,
}

/// The turn body the site's own page sends, trimmed to what a text turn needs.
///
/// `parent` is `(conversation_id, parent_message_id)` when the turn resumes a
/// conversation the site already keeps; a fresh chat leaves both to the site.
fn turn_body(model: &ChatgptModel, prompt: &str, parent: Option<(&str, &str)>) -> Value {
    let mut body = json!({
        "action": "next",
        "messages": [{
            "id": uuid::Uuid::new_v4().to_string(),
            "author": { "role": "user" },
            "content": { "content_type": "text", "parts": [prompt] },
            "metadata": {},
        }],
        "parent_message_id": uuid::Uuid::new_v4().to_string(),
        "model": model.slug,
        "timezone_offset_min": 180,
        "timezone": "Europe/Moscow",
        "conversation_mode": { "kind": "primary_assistant" },
        "enable_message_followups": true,
        "system_hints": [],
        "supports_buffering": true,
        "supported_encodings": ["v1"],
        "client_contextual_info": {
            "is_dark_mode": false,
            "time_since_loaded": 120,
            "page_height": 900,
            "page_width": 1400,
            "pixel_ratio": 1,
            "screen_height": 1080,
            "screen_width": 1920,
        },
        "paragen_cot_summary_display_override": "allow",
    });
    if let Some((conversation_id, parent_message_id)) = parent {
        body["conversation_id"] = json!(conversation_id);
        body["parent_message_id"] = json!(parent_message_id);
    }
    body
}

/// Read an SSE body to its end and return the assistant's text.
///
/// The stream is a sequence of snapshots and patch operations over one message:
///
/// - `{"v":{"message":{…"parts":["од"]…}}}` — a snapshot, replace what we have;
/// - `{"o":"patch","v":[{"p":"/message/content/parts/0","o":"append","v":"ин два"}]}`
///   — a list of operations, and `parts/0` is the only one that carries text;
/// - `{"p":"/message/content/parts/0","o":"replace","v":"…"}` — a single operation.
///
/// Treating an append as a snapshot is what makes a client answer `кл` where the
/// model said `клевер`, so both forms are handled and both are pinned by tests.
///
/// # Errors
/// [`ChatgptError::Protocol`] when the stream itself reports an error frame or
/// carries no assistant text at all.
fn parse_stream(body: &str) -> Result<Answer, ChatgptError> {
    /// The one path that carries the answer's text.
    const PARTS: &str = "/message/content/parts/0";

    fn apply(text: &mut String, path: Option<&str>, op: Option<&str>, value: Option<&Value>) {
        if path != Some(PARTS) {
            return;
        }
        let Some(value) = value else { return };
        match op {
            Some("append") => {
                if let Some(chunk) = value.as_str() {
                    text.push_str(chunk);
                }
            }
            // A replace is what a snapshot is called when it arrives as an operation.
            _ => {
                if let Some(full) = value.as_str() {
                    *text = full.to_string();
                }
            }
        }
    }

    let mut text = String::new();
    let mut seen = false;
    // Where the site says this turn lives: the conversation id and the id of the
    // assistant's text message a following turn quotes as its parent.
    let mut conversation_id: Option<String> = None;
    let mut message_id: Option<String> = None;

    for line in body.lines() {
        let Some(payload) = line.strip_prefix("data: ") else { continue };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(payload) else { continue };

        if frame.get("type").and_then(Value::as_str) == Some("error") {
            return Err(ChatgptError::Protocol {
                detail: format!(
                    "the stream reported an error: {}",
                    frame
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("no message")
                ),
            });
        }

        if conversation_id.is_none() {
            conversation_id = frame
                .get("conversation_id")
                .or_else(|| frame.pointer("/v/conversation_id"))
                .and_then(Value::as_str)
                .map(str::to_string);
        }

        // Form 1: a message snapshot.
        if let Some(message) = frame.pointer("/v/message") {
            let assistant = message.pointer("/author/role").and_then(Value::as_str) == Some("assistant");
            // Only the assistant's text message is a parent a next turn can hang
            // off: the system and editable-context snapshots carry ids of their own.
            if assistant
                && message.pointer("/content/content_type").and_then(Value::as_str) == Some("text")
            {
                message_id = message.get("id").and_then(Value::as_str).map(str::to_string);
            }
            if assistant
                && let Some(part) = message.pointer("/content/parts/0").and_then(Value::as_str)
                && !part.is_empty()
            {
                text = part.to_string();
                seen = true;
            }
            continue;
        }

        // Form 2: a batch of operations under `v`.
        if let Some(operations) = frame.get("v").and_then(Value::as_array) {
            for operation in operations {
                apply(
                    &mut text,
                    operation.get("p").and_then(Value::as_str),
                    operation.get("o").and_then(Value::as_str),
                    operation.get("v"),
                );
                seen = true;
            }
            continue;
        }

        // Form 3: one operation at the top level.
        if frame.get("p").is_some() {
            apply(
                &mut text,
                frame.get("p").and_then(Value::as_str),
                frame.get("o").and_then(Value::as_str),
                frame.get("v"),
            );
            seen = true;
        }
    }

    if !seen || text.trim().is_empty() {
        return Err(ChatgptError::Protocol {
            detail: "the stream carried no assistant text".to_string(),
        });
    }
    Ok(Answer { text, conversation_id, message_id })
}

/// Map a transport failure.
fn transport(error: &wreq::Error) -> ChatgptError {
    ChatgptError::Upstream { detail: format!("transport: {error}") }
}

/// The first few characters of an upstream body, for a message.
fn clip(text: &str) -> String {
    let flat = text.replace(['\n', '\r'], " ");
    flat.chars().take(180).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cookie_without_a_session_token_is_refused_before_any_round_trip() {
        let session = Session {
            label: "gpt1".into(),
            cookie: "oai-sc=abc".into(),
            device_id: None,
            egress: None,
        };
        let error = session.validate().expect_err("must refuse");
        assert!(error.message().contains("__Secure-next-auth.session-token"), "{}", error.message());
    }

    #[test]
    fn an_account_without_a_device_id_gets_a_stable_one() {
        let mut session = Session {
            label: "gpt1".into(),
            cookie: "x".into(),
            device_id: None,
            egress: None,
        };
        let first = session.device_id();
        assert_eq!(first, session.device_id(), "must not change between calls");
        assert_eq!(first.len(), 36, "{first}");
        assert_eq!(first.matches('-').count(), 4, "{first}");
        session.label = "gpt2".into();
        assert_ne!(first, session.device_id(), "different accounts differ");
    }

    #[test]
    fn a_snapshot_followed_by_an_append_batch_reads_as_one_answer() {
        // Frame shapes recorded from the live stream on 2026-12-15.
        let body = concat!(
            "data: {\"v\":{\"message\":{\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"од\"]},\"status\":\"in_progress\"}}}\n\n",
            "data: {\"o\":\"patch\",\"v\":[{\"p\":\"/message/content/parts/0\",\"o\":\"append\",\"v\":\"ин два три четыре пять\"},{\"p\":\"/message/metadata/x\",\"o\":\"replace\",\"v\":null}]}\n\n",
            "data: {\"type\":\"message_stream_complete\"}\n\n"
        );
        assert_eq!(parse_stream(body).expect("answer").text, "один два три четыре пять");
    }

    #[test]
    fn appends_without_a_snapshot_still_accumulate() {
        let body = concat!(
            "data: {\"p\":\"/message/content/parts/0\",\"o\":\"append\",\"v\":\"кле\"}\n\n",
            "data: {\"v\":[{\"p\":\"/message/content/parts/0\",\"o\":\"append\",\"v\":\"вер\"}]}\n\n"
        );
        assert_eq!(parse_stream(body).expect("answer").text, "клевер");
    }

    #[test]
    fn a_replace_operation_overwrites_rather_than_appends() {
        let body = concat!(
            "data: {\"p\":\"/message/content/parts/0\",\"o\":\"append\",\"v\":\"черновик\"}\n\n",
            "data: {\"o\":\"patch\",\"v\":[{\"p\":\"/message/content/parts/0\",\"o\":\"replace\",\"v\":\"итог\"}]}\n\n"
        );
        assert_eq!(parse_stream(body).expect("answer").text, "итог");
    }

    #[test]
    fn markers_titles_and_metadata_are_not_the_answer() {
        let body = concat!(
            "data: {\"type\":\"message_marker\",\"marker\":\"x\",\"event\":\"y\"}\n\n",
            "data: {\"type\":\"title_generation\",\"title\":\"Сказать числа\"}\n\n",
            "data: {\"type\":\"server_ste_metadata\",\"metadata\":{}}\n\n",
            "data: {\"v\":{\"message\":{\"author\":{\"role\":\"assistant\"},\"content\":{\"parts\":[\"ответ\"]}}}}\n\n"
        );
        assert_eq!(parse_stream(body).expect("answer").text, "ответ");
    }

    #[test]
    fn an_assistant_snapshot_without_text_does_not_erase_what_came_before() {
        let body = concat!(
            "data: {\"v\":{\"message\":{\"author\":{\"role\":\"assistant\"},\"content\":{\"parts\":[\"готово\"]}}}}\n\n",
            "data: {\"v\":{\"message\":{\"author\":{\"role\":\"assistant\"},\"content\":{\"parts\":[null]},\"status\":\"finished_successfully\"}}}\n\n"
        );
        assert_eq!(parse_stream(body).expect("answer").text, "готово");
    }

    #[test]
    fn a_user_message_in_the_stream_is_not_mistaken_for_the_answer() {
        let body = concat!(
            "data: {\"v\":{\"message\":{\"author\":{\"role\":\"user\"},\"content\":{\"parts\":[\"вопрос\"]}}}}\n\n",
            "data: {\"v\":{\"message\":{\"author\":{\"role\":\"assistant\"},\"content\":{\"parts\":[\"ответ\"]}}}}\n\n"
        );
        assert_eq!(parse_stream(body).expect("answer").text, "ответ");
    }

    #[test]
    fn an_error_frame_is_an_error_and_not_an_empty_answer() {
        let body = "data: {\"type\":\"error\",\"error\":{\"message\":\"too many requests\"}}\n\n";
        let error = parse_stream(body).expect_err("must fail");
        assert!(error.message().contains("too many requests"), "{}", error.message());
    }

    #[test]
    fn a_stream_without_an_assistant_turn_says_so() {
        let error = parse_stream("data: {\"type\":\"message_stream_complete\"}\n\n").expect_err("must fail");
        assert!(error.message().contains("no assistant text"), "{}", error.message());
    }

    #[test]
    fn the_plan_is_read_from_the_account_where_the_site_put_it() {
        let plus: serde_json::Value =
            serde_json::from_str(r#"{"user":{"email":"a@b"},"account":{"planType":"plus"}}"#)
                .expect("json");
        assert!(plan_is_paid(&plus), "account.planType is where the site says plus now");
        let free: serde_json::Value =
            serde_json::from_str(r#"{"account":{"planType":"free"}}"#).expect("json");
        assert!(!plan_is_paid(&free));
        let old: serde_json::Value =
            serde_json::from_str(r#"{"user":{"plan_type":"plus"}}"#).expect("json");
        assert!(plan_is_paid(&old), "the old snake_case path still counts");
        let none: serde_json::Value = serde_json::from_str("{}").expect("json");
        assert!(!plan_is_paid(&none));
    }

    #[test]
    fn the_turn_body_carries_the_site_slug_and_the_prompt() {
        let model = crate::providers::chatgpt::models::resolve("gpt-5.6-terra").expect("model");
        let body = turn_body(model, "привет", None);
        assert_eq!(body["action"], "next");
        assert_eq!(body["model"], "gpt-5.6-terra-wm");
        assert_eq!(body["messages"][0]["content"]["parts"][0], "привет");
        assert_eq!(body["conversation_mode"]["kind"], "primary_assistant");
        assert!(body.get("conversation_id").is_none(), "a fresh chat names no conversation");
    }

    #[test]
    fn a_resumed_turn_names_the_conversation_and_its_parent() {
        let model = crate::providers::chatgpt::models::resolve("gpt-5.6-terra").expect("model");
        let body = turn_body(model, "ещё", Some(("c-1", "m-answer")));
        assert_eq!(body["conversation_id"], "c-1");
        assert_eq!(body["parent_message_id"], "m-answer");
        assert_eq!(body["messages"][0]["content"]["parts"][0], "ещё");
    }

    #[test]
    fn the_stream_names_the_conversation_and_the_parent_of_the_next_turn() {
        // Frames shaped like the live stream of 2026-12-16.
        let body = concat!(
            "data: {\"type\":\"resume_conversation_token\",\"conversation_id\":\"c-1\"}\n\n",
            "data: {\"v\":{\"message\":{\"id\":\"m-user\",\"author\":{\"role\":\"user\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"вопрос\"]}},\"conversation_id\":\"c-1\"}}\n\n",
            "data: {\"v\":{\"message\":{\"id\":\"m-ctx\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"model_editable_context\"}},\"conversation_id\":\"c-1\"}}\n\n",
            "data: {\"v\":{\"message\":{\"id\":\"m-answer\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"ответ\"]}},\"conversation_id\":\"c-1\"}}\n\n"
        );
        let answer = parse_stream(body).expect("answer");
        assert_eq!(answer.text, "ответ");
        assert_eq!(answer.conversation_id.as_deref(), Some("c-1"));
        assert_eq!(
            answer.message_id.as_deref(),
            Some("m-answer"),
            "the text message, not the context snapshot"
        );
    }
}
