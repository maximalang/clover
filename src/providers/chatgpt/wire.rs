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
//! 3. If Turnstile is required, stop before constructing or sending a turn.
//! 4. `POST /backend-api/f/conversation` streams the answer as SSE.

use std::{
    collections::HashMap,
    sync::{LazyLock, RwLock},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    providers::{
        chatgpt::{config::ChatgptAccount, error::ChatgptError, models::ChatgptModel, pow},
        shared::{availability, completion::Piece},
    },
    services::account_profile,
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
    let emulation =
        crate::providers::grok::client::emulation_for("chrome131").map_err(|error| {
            ChatgptError::Upstream {
                detail: format!("cannot pin the chatgpt fingerprint: {error}"),
            }
        })?;
    let mut builder = wreq::Client::builder()
        .cookie_store(false)
        .emulation(emulation)
        .timeout(Duration::from_secs(180));
    if let Some(egress) = egress {
        builder =
            builder.proxy(
                wreq::Proxy::all(egress).map_err(|error| ChatgptError::BadRequest {
                    detail: format!("chatgpt account egress is not a usable proxy: {error}"),
                })?,
            );
    }
    let client = builder.build().map_err(|error| ChatgptError::Upstream {
        detail: format!("cannot build the chatgpt client: {error}"),
    })?;
    CLIENTS
        .write()
        .expect("clients lock")
        .insert(key, client.clone());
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
        self.remember(&body);
        Ok(Probe {
            email: session_email(&body),
            plan: session_plan(&body).map(str::to_string),
            paid: plan_is_paid(&body),
        })
    }

    /// Hands what the session answer says about the account to the profile book,
    /// so the accounts panel can show it without asking the site again.
    fn remember(&self, body: &Value) {
        let plan = session_plan(body).map(plan_label);
        account_profile::record(
            "chatgpt",
            &self.cookie,
            session_email(body).as_deref(),
            plan.as_deref(),
        );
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
        if status == 429 {
            return Err(ChatgptError::RateLimit {
                retry_after: availability::retry_after(response.headers()),
            });
        }
        let text = response.text().await.map_err(|error| transport(&error))?;
        if status == 401 || status == 403 {
            return Err(ChatgptError::Unauthorized {
                detail: format!("the site answered {status} to the session request"),
            });
        }
        if status != 200 {
            return Err(ChatgptError::Upstream {
                detail: format!("session request answered {status}"),
            });
        }
        serde_json::from_str(&text).map_err(|error| ChatgptError::Protocol {
            detail: format!("session answer is not JSON: {error}"),
        })
    }

    /// The access token for this account, minted and cached.
    async fn access_token(&self, client: &wreq::Client) -> Result<String, ChatgptError> {
        if let Some((token, minted)) = TOKENS
            .read()
            .expect("tokens lock")
            .get(&availability::key("chatgpt", &self.cookie))
            && minted.elapsed() < TOKEN_TTL
        {
            return Ok(token.clone());
        }
        let body = self.session_body(client).await?;
        self.remember(&body);
        let token = body
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| ChatgptError::Unauthorized {
                detail: "the site answered a session without an access token".to_string(),
            })?
            .to_string();
        TOKENS.write().expect("tokens lock").insert(
            availability::key("chatgpt", &self.cookie),
            (token.clone(), Instant::now()),
        );
        Ok(token)
    }

    /// Opens a single upstream turn. Do not retry a refused request.
    pub(crate) async fn ask(
        &self,
        model: &ChatgptModel,
        prompt: &str,
        parent: Option<(&str, &str)>,
    ) -> Result<wreq::Response, ChatgptError> {
        self.validate()?;
        let client = client_for(self.egress.as_deref())?;
        let token = self.access_token(&client).await?;
        let auth = format!("Bearer {token}");

        // The fingerprint and `p` are one pair: `p` is also the key the challenge is
        // XORed with, so it must be the value this request sends.
        let config = pow::Config::fresh(USER_AGENT);
        let requirements_token =
            pow::requirements_token(&config).ok_or_else(|| ChatgptError::Challenge {
                detail: "could not compute the requirements token".to_string(),
            })?;
        let requirements = self
            .requirements(&client, &auth, &requirements_token)
            .await?;

        let response = send_if_turnstile_supported(requirements.needs_turnstile, || async {
            let mut sentinel = vec![(
                "openai-sentinel-chat-requirements-token".to_string(),
                requirements.chat_token.clone(),
            )];
            if let Some(proof) = requirements.proof.clone() {
                sentinel.push(("openai-sentinel-proof-token".to_string(), proof));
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
            request
                .json(&turn_body(model, prompt, parent))
                .send()
                .await
                .map_err(|error| transport(&error))
        })
        .await?;

        let status = response.status().as_u16();
        let wait = availability::retry_after(response.headers());
        match status {
            200 => Ok(response),
            401 | 403 => {
                forget_token(&availability::key("chatgpt", &self.cookie));
                Err(ChatgptError::Unauthorized {
                    detail: format!("turn refused ({status}); check sign-in and access"),
                })
            }
            429 => Err(ChatgptError::RateLimit { retry_after: wait }),
            500..=599 => Err(ChatgptError::Congestion { retry_after: wait }),
            _ => Err(ChatgptError::Upstream {
                detail: format!("the turn answered {status}"),
            }),
        }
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
        if status == 429 {
            return Err(ChatgptError::RateLimit {
                retry_after: availability::retry_after(response.headers()),
            });
        }
        let text = response.text().await.map_err(|error| transport(&error))?;
        if status == 401 || status == 403 {
            return Err(ChatgptError::Unauthorized {
                detail: format!("sentinel answered {status}"),
            });
        }
        if status != 200 {
            return Err(ChatgptError::Upstream {
                detail: format!("sentinel answered {status}"),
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
        Ok(Requirements {
            chat_token,
            proof,
            needs_turnstile,
        })
    }
}

/// The plan the session answer names, wherever the site put it.
///
/// The site moved the plan out of `user.plan_type` (snake-case) into
/// `account.planType` (camel-case) — a plus account was being read as free because
/// only the old path was checked. Both are accepted, plus the `snake_case` twin.
fn session_plan(body: &Value) -> Option<&str> {
    body.pointer("/account/planType")
        .or_else(|| body.pointer("/account/plan_type"))
        .or_else(|| body.pointer("/user/plan_type"))
        .or_else(|| body.pointer("/user/planType"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
}

/// The address the session answer names for the signed-in account.
fn session_email(body: &Value) -> Option<String> {
    body.pointer("/user/email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|email| !email.is_empty())
        .map(str::to_string)
}

/// The plan as a person reads it: the site's own word for the plan, with the
/// first letter raised (`plus` → `Plus`, `pro` → `Pro`, `free` → `Free`). A plan
/// this build has never seen keeps the site's spelling rather than a guess.
#[must_use]
pub fn plan_label(plan: &str) -> String {
    let raw = plan.trim();
    let mut chars = raw.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

fn plan_is_paid(body: &Value) -> bool {
    session_plan(body).is_some_and(|plan| !plan.eq_ignore_ascii_case("free"))
}

/// What a session probe learned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// The account's email, when the site says it.
    pub email: Option<String>,
    /// The plan the site names (`plus`, `pro`, `free`), when it says it.
    pub plan: Option<String>,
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
    #[cfg(test)]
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

/// Decode either a complete snapshot or an ordered operation batch. Metadata
/// never enters the emitted text. A truncated socket is not a successful End.
fn decode(payload: &str, answer: &mut Answer) -> Vec<Piece> {
    let payload = payload.trim();
    if payload == "[DONE]" {
        return vec![Piece::End];
    }
    if payload.is_empty() {
        return vec![];
    }
    let Ok(frame) = serde_json::from_str::<Value>(payload) else {
        return vec![Piece::Fault("invalid SSE payload")];
    };
    if frame["type"] == "error" || !frame["error"].is_null() {
        // The site's own word for a used-up plan quota: "You've hit your limit.
        // Please try again later." (error_code usage_limit) is a limit on this
        // account for this model, not a broken stream — say so.
        if frame["error_code"] == "usage_limit" || frame["error"]["code"] == "usage_limit" {
            return vec![Piece::RateLimited {
                quota: true,
                retry_after: frame["error"]["retry_after"].as_u64(),
            }];
        }
        let limited = frame
            .pointer("/error/message")
            .and_then(Value::as_str)
            .is_some_and(|s| s.to_ascii_lowercase().contains("too many requests"))
            || frame["error"]["code"] == 429
            || frame["error"]["code"] == "429"
            || frame["error"]["type"] == "rate_limit_error";
        return if limited {
            vec![Piece::RateLimited {
                quota: false,
                retry_after: frame["error"]["retry_after"].as_u64(),
            }]
        } else {
            vec![Piece::Fault("upstream stream error")]
        };
    }
    if frame["type"] == "message_stream_complete" {
        return vec![Piece::End];
    }
    if answer.conversation_id.is_none() {
        answer.conversation_id = frame
            .get("conversation_id")
            .or_else(|| frame.pointer("/v/conversation_id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if let Some(message) = frame.pointer("/v/message") {
        if message["author"]["role"] != "assistant"
            || message["content"]["content_type"]
                .as_str()
                .is_some_and(|kind| kind != "text")
        {
            return vec![];
        }
        if let Some(id) = message["id"].as_str() {
            answer.message_id = Some(id.to_owned());
        }
        if let Some(text) = message["content"]["parts"][0]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            return vec![Piece::Snapshot(text.to_owned())];
        }
        return vec![];
    }
    let ops = frame["v"]
        .as_array()
        .map_or_else(|| std::slice::from_ref(&frame), Vec::as_slice);
    ops.iter()
        .filter_map(|op| {
            if op["p"] != "/message/content/parts/0" {
                return None;
            }
            let text = op["v"].as_str()?.to_owned();
            Some(match op["o"].as_str() {
                Some("append") => Piece::Append(text),
                Some("replace" | "add") | None => Piece::Snapshot(text),
                _ => Piece::Fault("unsupported upstream text operation"),
            })
        })
        .collect()
}

pub(crate) fn pieces(
    response: wreq::Response,
    meta: std::sync::Arc<std::sync::Mutex<Answer>>,
) -> impl futures::Stream<Item = Piece> + Send {
    use eventsource_stream::Eventsource;
    use futures::StreamExt;
    async_stream::stream! {
        let mut events=Box::pin(response.bytes_stream().eventsource());
        while let Some(event)=events.next().await {
            let Ok(event)=event else {yield Piece::Fault("interrupted event stream");break;};
            let parts=decode(&event.data,&mut meta.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
            for part in parts {
                if let Piece::RateLimited { quota: false, retry_after } = &part {
                    availability::pause_site("chatgpt", retry_after.map(std::time::Duration::from_secs));
                }
                yield part;
            }
        }
    }
}

#[cfg(test)]
fn parse_stream(body: &str) -> Result<Answer, ChatgptError> {
    let mut answer = Answer::default();
    for payload in body.lines().filter_map(|s| s.strip_prefix("data:")) {
        for part in decode(payload, &mut answer) {
            match part {
                Piece::Append(s) => answer.text.push_str(&s),
                Piece::Snapshot(s) => answer.text = s,
                Piece::End | Piece::Stopped(_) => {}
                Piece::Fault(e) => return Err(ChatgptError::Protocol { detail: e.into() }),
                Piece::RateLimited { .. } => {
                    return Err(ChatgptError::RateLimit { retry_after: None });
                }
            }
        }
    }
    if answer.text.is_empty() {
        return Err(ChatgptError::Protocol {
            detail: "no assistant text".into(),
        });
    }
    Ok(answer)
}

/// Refuse to submit a turn when the site requires an unsupported challenge.
fn ensure_turnstile_supported(required: bool) -> Result<(), ChatgptError> {
    if required {
        return Err(ChatgptError::Challenge {
            detail:
                "the site requires a Turnstile token, but no supported challenge flow is available"
                    .to_string(),
        });
    }
    Ok(())
}

async fn send_if_turnstile_supported<T, F, Fut>(required: bool, send: F) -> Result<T, ChatgptError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, ChatgptError>>,
{
    ensure_turnstile_supported(required)?;
    send().await
}

/// Map a transport failure.
fn transport(error: &wreq::Error) -> ChatgptError {
    ChatgptError::Upstream {
        detail: format!("transport: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn required_turnstile_stops_before_the_conversation_request_sender() {
        use std::cell::Cell;

        let sends = Cell::new(0);
        let error = send_if_turnstile_supported(true, || async {
            sends.set(sends.get() + 1);
            Ok(())
        })
        .await
        .expect_err("must not submit without token");
        assert!(matches!(error, ChatgptError::Challenge { .. }));
        assert_eq!(sends.get(), 0, "conversation sender must not run");

        send_if_turnstile_supported(false, || async {
            sends.set(sends.get() + 1);
            Ok(())
        })
        .await
        .expect("non-challenged request is sent");
        assert_eq!(sends.get(), 1, "normal path should invoke sender");
    }

    #[test]
    fn a_cookie_without_a_session_token_is_refused_before_any_round_trip() {
        let session = Session {
            label: "gpt1".into(),
            cookie: "oai-sc=abc".into(),
            device_id: None,
            egress: None,
        };
        let error = session.validate().expect_err("must refuse");
        assert!(
            error.message().contains("__Secure-next-auth.session-token"),
            "{}",
            error.message()
        );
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
        assert_eq!(
            parse_stream(body).expect("answer").text,
            "один два три четыре пять"
        );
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
        assert!(
            matches!(error, ChatgptError::RateLimit { .. }),
            "{}",
            error.message()
        );
    }

    #[test]
    fn a_stream_without_an_assistant_turn_says_so() {
        let error = parse_stream("data: {\"type\":\"message_stream_complete\"}\n\n")
            .expect_err("must fail");
        assert!(
            error.message().contains("no assistant text"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn the_plan_is_read_from_the_account_where_the_site_put_it() {
        let plus: serde_json::Value =
            serde_json::from_str(r#"{"user":{"email":"a@b"},"account":{"planType":"plus"}}"#)
                .expect("json");
        assert!(
            plan_is_paid(&plus),
            "account.planType is where the site says plus now"
        );
        assert_eq!(session_plan(&plus), Some("plus"));
        assert_eq!(session_email(&plus).as_deref(), Some("a@b"));
        let free: serde_json::Value =
            serde_json::from_str(r#"{"account":{"planType":"free"}}"#).expect("json");
        assert!(!plan_is_paid(&free));
        assert_eq!(session_plan(&free), Some("free"));
        assert_eq!(session_email(&free), None, "no address in this answer");
        let old: serde_json::Value =
            serde_json::from_str(r#"{"user":{"plan_type":"plus"}}"#).expect("json");
        assert!(plan_is_paid(&old), "the old snake_case path still counts");
        let none: serde_json::Value = serde_json::from_str("{}").expect("json");
        assert!(!plan_is_paid(&none));
        assert_eq!(session_plan(&none), None);
    }

    #[test]
    fn the_plan_reads_as_the_site_names_it() {
        assert_eq!(plan_label("plus"), "Plus");
        assert_eq!(plan_label("pro"), "Pro");
        assert_eq!(plan_label("free"), "Free");
        assert_eq!(plan_label(" team "), "Team");
        assert_eq!(plan_label(""), "");
    }

    #[test]
    fn the_turn_body_carries_the_site_slug_and_the_prompt() {
        let model = crate::providers::chatgpt::models::resolve("gpt-6").expect("model");
        let body = turn_body(model, "привет", None);
        assert_eq!(body["action"], "next");
        assert_eq!(body["model"], "gpt-6");
        assert_eq!(body["messages"][0]["content"]["parts"][0], "привет");
        assert_eq!(body["conversation_mode"]["kind"], "primary_assistant");
        assert!(
            body.get("conversation_id").is_none(),
            "a fresh chat names no conversation"
        );
    }

    #[test]
    fn a_resumed_turn_names_the_conversation_and_its_parent() {
        let model = crate::providers::chatgpt::models::resolve("gpt-6").expect("model");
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
