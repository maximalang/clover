//! The gemini.google.com wire: what the page's own client sends, and nothing else.
//!
//! Everything here was taken from the live contract of maintained web clients
//! (`gemini-web2api`, MIT) rather than guessed:
//!
//! - `bl` is scraped from the app page and matches
//!   `boq_(gemini-web-uiserver|assistant-bard-web-server)_NNNN.NN_pN`. The prefix
//!   changed from `assistant-bard-web-server` to `gemini-web-uiserver`; a hardcoded
//!   old value is what makes a stale client answer 400 forever.
//! - the request carries `SAPISIDHASH`, built from the `SAPISID` cookie.
//! - a signed-in account with several Google logins needs `/u/<n>` in the path and
//!   `X-Goog-AuthUser`.
//! - the model is not a name in the request: it is a ticket header
//!   (`x-goog-ext-525001261-jspb`) plus a numeric mode in the payload.
//!
//! The response is a stream of length-prefixed JSON lines; the answer text lives in
//! the `wrb.fr` frames and is read here, so no response parser is borrowed from
//! anywhere.

use std::{
    collections::HashMap,
    sync::{LazyLock, RwLock},
    time::{Duration, Instant},
};

use regex::Regex;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use uuid::Uuid;

use crate::{
    providers::{
        gemini::{error::GeminiError, models::GeminiModel},
        shared::{availability, completion::Piece},
    },
    services::account_profile,
};

/// The site root.
const SITE: &str = "https://gemini.google.com";

/// Where a turn is posted.
const GENERATE_PATH: &str = "/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate";

/// How long a scraped `bl`/`at` pair is reused. They drift with deployments, so a
/// stale pair costs one wasted round trip; they expire faster than a request lives.
const PARAMS_TTL: Duration = Duration::from_mins(20);

/// The browser we claim to be. The site serves different markup to a bare client.
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

/// Slots in the payload array. The site's contract is positional.
const SLOTS: usize = 102;

/// A scraped pair, with the moment it was read.
#[derive(Clone)]
struct Params {
    bl: String,
    at: String,
    read_at: Instant,
}

/// Cached params per account label, so a burst of requests scrapes the page once.
static PARAMS: LazyLock<RwLock<HashMap<String, Params>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// One HTTP client per egress string, so accounts that leave differently do not
/// share a connection pool. Empty key is the host's own network.
static CLIENTS: LazyLock<RwLock<HashMap<String, wreq::Client>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// The client for an egress, built on first use.
fn client_for(egress: Option<&str>) -> Result<wreq::Client, GeminiError> {
    let key = egress.unwrap_or_default().to_string();
    if let Some(client) = CLIENTS.read().expect("clients lock").get(&key) {
        return Ok(client.clone());
    }
    // Google refuses a handshake that does not look like a browser; the emulation is
    // what makes the same request that works from a page work from here. The UA above
    // names the same Chrome version, so the two do not contradict each other.
    let emulation =
        crate::providers::grok::client::emulation_for("chrome131").map_err(|error| {
            GeminiError::Upstream {
                detail: format!("cannot pin the gemini fingerprint: {error}"),
            }
        })?;
    let mut builder = wreq::Client::builder()
        .cookie_store(false)
        .emulation(emulation);
    if let Some(egress) = egress {
        builder =
            builder.proxy(
                wreq::Proxy::all(egress).map_err(|error| GeminiError::BadRequest {
                    detail: format!("gemini account egress is not a usable proxy: {error}"),
                })?,
            );
    }
    let client = builder.build().map_err(|error| GeminiError::Upstream {
        detail: format!("cannot build the gemini client: {error}"),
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
    /// Account label, used only for the params cache.
    pub label: String,
    /// The whole cookie header, as pasted.
    pub cookie: String,
    /// Which Google login under `/u/<n>`, when the account says so.
    pub auth_user: Option<String>,
    /// Proxy URL, when this account leaves through one.
    pub egress: Option<String>,
}

impl Session {
    /// The `/u/<n>` path prefix, empty for the primary login.
    fn prefix(&self) -> String {
        match self.auth_user.as_deref().map(str::trim) {
            Some(user) if !user.is_empty() => format!("/u/{user}"),
            _ => String::new(),
        }
    }

    /// The `SAPISID` value, which the auth header is derived from.
    fn sapisid(&self) -> Option<String> {
        cookie_value(&self.cookie, "SAPISID")
            .or_else(|| cookie_value(&self.cookie, "__Secure-3PAPISID"))
    }

    /// Rejects an account that cannot possibly work, before any round trip.
    ///
    /// # Errors
    /// Names the missing cookie: a person pasting a header needs to know which
    /// piece is absent, and "invalid cookie" teaches them nothing.
    pub fn validate(&self) -> Result<(), GeminiError> {
        if cookie_value(&self.cookie, "__Secure-1PSID").is_none() {
            return Err(GeminiError::BadRequest {
                detail: format!("gemini account {} has no __Secure-1PSID cookie", self.label),
            });
        }
        if self.sapisid().is_none() {
            return Err(GeminiError::BadRequest {
                detail: format!(
                    "gemini account {} has no SAPISID cookie; the site will not accept a \
                     request without it",
                    self.label
                ),
            });
        }
        Ok(())
    }

    /// The `SAPISIDHASH` auth header for right now.
    fn authorization(&self) -> Option<String> {
        let sapisid = self.sapisid()?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        // The site's own scheme: sha1("<unix> <sapisid> https://gemini.google.com")
        // hex, prefixed with the same stamp.
        let mut hasher = Sha1::new();
        hasher.update(format!("{stamp} {sapisid} {SITE}").as_bytes());
        Some(format!("SAPISIDHASH {stamp}_{:x}", hasher.finalize()))
    }

    /// Scrapes `bl` and `at` from the app page, reusing a fresh pair.
    async fn params(&self, client: &wreq::Client, force: bool) -> Result<Params, GeminiError> {
        if !force
            && let Some(cached) = PARAMS
                .read()
                .expect("params lock")
                .get(&availability::key("gemini", &self.cookie))
            && cached.read_at.elapsed() < PARAMS_TTL
        {
            return Ok(cached.clone());
        }
        let url = format!("{SITE}{}/app?hl=en", self.prefix());
        let mut request = client.get(&url).header("user-agent", USER_AGENT);
        if let Some(auth) = self.authorization() {
            request = request.header("authorization", auth);
        }
        let response = request
            .header("cookie", self.cookie.as_str())
            .send()
            .await
            .map_err(|error| GeminiError::Upstream {
                detail: format!("cannot read the gemini page: {error}"),
            })?;
        let status = response.status();
        if status.as_u16() == 429 {
            return Err(GeminiError::RateLimited {
                detail: "Gemini asked to wait".into(),
                retry_after: availability::retry_after(response.headers()),
            });
        }
        if status.is_redirection() || matches!(status.as_u16(), 401 | 403) {
            return Err(GeminiError::Auth {
                account: self.label.clone(),
            });
        }
        let page = response
            .text()
            .await
            .map_err(|error| GeminiError::Upstream {
                detail: format!("cannot read the gemini page body: {error}"),
            })?;

        // The page names the signed-in address; that is the only identity signal
        // the site gives without an extra RPC, so the panel's email comes from here.
        account_profile::record("gemini", &self.cookie, page_email(&page).as_deref(), None);

        let bl = bl_pattern()
            .find(&page)
            .map(|found| found.as_str().to_string());
        let at = at_pattern()
            .captures(&page)
            .and_then(|caps| caps.get(1))
            .map(|found| found.as_str().to_string());

        match (bl, at) {
            (Some(bl), Some(at)) => {
                let params = Params {
                    bl,
                    at,
                    read_at: Instant::now(),
                };
                PARAMS
                    .write()
                    .expect("params lock")
                    .insert(availability::key("gemini", &self.cookie), params.clone());
                Ok(params)
            }
            // A page without the token is the anonymous one: the cookie is dead,
            // not the site.
            _ => Err(GeminiError::Auth {
                account: self.label.clone(),
            }),
        }
    }

    /// Drops the cached `bl`/`at` for a label.
    ///
    /// Called when an account's cookies are replaced: the previous `at` belongs to a
    /// session that no longer exists, and with it every turn answers 401 until the
    /// cache expires on its own.
    ///
    /// # Panics
    ///
    /// Panics if the cache lock was poisoned by a panic while it was held.
    pub fn forget_params(label: &str) {
        PARAMS.write().expect("params lock").remove(label);
    }

    /// Reads who the account is from the same app page a turn uses.
    ///
    /// Called when an account is added: the page names the signed-in address and
    /// [`Self::params`] records it, so the panel has it before the first turn. A
    /// dead cookie or a site error leaves the account exactly as it was.
    pub async fn probe(&self) {
        if self.validate().is_err() {
            return;
        }
        let Ok(client) = client_for(self.egress.as_deref()) else {
            return;
        };
        let _ = self.params(&client, false).await;
    }

    /// The same app-page request with Google's verdict kept, for the account-add
    /// path that must not save a dead cookie.
    ///
    /// # Errors
    /// [`GeminiError::Auth`] when the page came back anonymous, or the site or
    /// transport failure.
    pub async fn verify(&self) -> Result<(), GeminiError> {
        self.validate()?;
        let client = client_for(self.egress.as_deref())?;
        self.params(&client, false).await.map(|_| ())
    }

    /// Sends one prompt and returns the finished answer.
    ///
    /// # Errors
    /// A dead cookie is [`GeminiError::Auth`]; a rejected build is retried once with
    /// a freshly scraped `bl`, because that is the single most common cause of a
    /// `400` on this endpoint.
    pub(crate) async fn ask(
        &self,
        model: &GeminiModel,
        prompt: &str,
    ) -> Result<wreq::Response, GeminiError> {
        self.validate()?;
        let client = client_for(self.egress.as_deref())?;
        let mut params = self.params(&client, false).await?;

        for attempt in 0..2 {
            let response = self.post(&client, &params, model, prompt).await?;
            let status = response.status();
            if status.as_u16() == 429 {
                return Err(GeminiError::RateLimited {
                    detail: "Gemini asked to wait".into(),
                    retry_after: availability::retry_after(response.headers()),
                });
            }
            if status.is_success() {
                return Ok(response);
            }
            let code = status.as_u16();
            // Refresh an obsolete build label, never a refused session.
            if attempt == 0 && matches!(code, 400 | 405) {
                params = self.params(&client, true).await?;
                continue;
            }
            return Err(match code {
                401 | 403 => GeminiError::Auth {
                    account: self.label.clone(),
                },
                other => GeminiError::Upstream {
                    detail: format!("gemini answered {other}"),
                },
            });
        }
        Err(GeminiError::Upstream {
            detail: "gemini rejected the request twice with a fresh build label".to_string(),
        })
    }

    /// One POST of the payload.
    async fn post(
        &self,
        client: &wreq::Client,
        params: &Params,
        model: &GeminiModel,
        prompt: &str,
    ) -> Result<wreq::Response, GeminiError> {
        let uuid = Uuid::new_v4().to_string().to_uppercase();
        let url = format!(
            "{SITE}{}{GENERATE_PATH}?bl={}&hl=en&_reqid={}&rt=c",
            self.prefix(),
            params.bl,
            // The site expects a request id that advances within a session; any
            // increasing number works and a clock is the cheapest increasing number.
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.subsec_micros() % 1_000_000)
                .unwrap_or_default()
        );
        let body = build_body(prompt, model, &uuid, &params.at);

        let mut request = client
            .post(&url)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", SITE)
            .header("referer", format!("{SITE}{}/app", self.prefix()))
            .header("x-same-domain", "1")
            .header("user-agent", USER_AGENT)
            .header("cookie", self.cookie.as_str())
            // Fresh UUID per request, as the site's own client sends.
            .header("x-goog-ext-525005358-jspb", format!("[\"{uuid}\",1]"))
            .body(body);
        if let Some(user) = self
            .auth_user
            .as_deref()
            .filter(|user| !user.trim().is_empty())
        {
            request = request.header("x-goog-authuser", user.trim());
        }
        if let Some(auth) = self.authorization() {
            request = request.header("authorization", auth);
        }
        if let Some(ticket) = model.ticket {
            request = request
                .header(
                    "x-goog-ext-525001261-jspb",
                    model_ticket_header(ticket, model.think),
                )
                .header("x-goog-ext-73010989-jspb", "[0]")
                .header("x-goog-ext-73010990-jspb", "[0,0,0]");
        }
        request.send().await.map_err(|error| GeminiError::Upstream {
            detail: format!("gemini request failed: {error}"),
        })
    }
}

/// The model ticket header, in the shape the site parses.
fn model_ticket_header(ticket: &str, think: i64) -> String {
    format!("[1,null,null,null,\"{ticket}\",null,null,0,[{think}]]")
}

/// Builds the form body: a 102-slot positional array wrapped as `[null, "<json>"]`.
fn build_body(prompt: &str, model: &GeminiModel, uuid: &str, at: &str) -> String {
    let mut inner = vec![Value::Null; SLOTS];
    inner[0] = json!([prompt, 0, null, null, null, null, 0]);
    inner[1] = json!(["en"]);
    // [conversation id, response id, choice id, ...] — empty means "new thread".
    inner[2] = json!(["", "", "", null, null, null, null, null, null, ""]);
    inner[6] = json!([0]);
    inner[7] = json!(1);
    inner[10] = json!(1);
    inner[11] = json!(0);
    inner[17] = json!([[model.think]]);
    inner[18] = json!(0);
    inner[27] = json!(1);
    inner[30] = json!([4]);
    // [2] keeps the turn out of the account's history.
    inner[41] = json!([2]);
    inner[53] = json!(0);
    inner[59] = json!(uuid);
    inner[61] = json!([]);
    inner[68] = json!(1);
    inner[79] = json!(model.mode);

    let inner_json = serde_json::to_string(&inner).unwrap_or_default();
    let outer = serde_json::to_string(&json!([null, inner_json])).unwrap_or_default();
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("f.req", &outer);
    form.append_pair("at", at);
    form.finish()
}

/// Decode complete lines only, so network splits cannot break UTF-8 or JSON.
pub(crate) fn pieces(
    response: wreq::Response,
    id: String,
    model: &'static str,
) -> impl futures::Stream<Item = Piece> + Send {
    use futures::StreamExt;
    async_stream::stream! {
        let mut incoming=Box::pin(response.bytes_stream());
        let mut buf=Vec::new();

        while let Some(bytes)=incoming.next().await {
            let Ok(bytes)=bytes else {yield Piece::Fault("interrupted Gemini stream");return;};
            for segment in bytes.split_inclusive(|b|*b==b'\n') {
                buf.extend_from_slice(segment);
                if buf.len()>16*1024*1024 {yield Piece::Fault("Gemini frame too large");return;}
                if !buf.ends_with(b"\n") {continue;}
                let Ok(line)=std::str::from_utf8(&buf) else{yield Piece::Fault("invalid UTF-8");return;};
                if let Some(code) = bard_error(line) {
                    availability::invalidate(&id,model);
                    if code == "429" {
                        availability::pause_site("gemini", None);
                        yield Piece::RateLimited { quota: false,retry_after:None };
                    } else {
                        yield Piece::Fault("Gemini refused this turn");
                    }
                    return;
                }
                if line.contains("\"wrb.fr\"") {
                    if serde_json::from_str::<serde_json::Value>(line).is_err(){yield Piece::Fault("invalid Gemini frame");return;}
                    if let Ok(snapshot)=parse_answer(line) {yield Piece::Snapshot(snapshot);}
                }
                buf.clear();
            }
        }
        if !buf.iter().all(u8::is_ascii_whitespace) {
            if std::str::from_utf8(&buf).ok().and_then(bard_error).as_deref() == Some("429") {
                availability::pause_site("gemini", None);
                availability::invalidate(&id,model);
                yield Piece::RateLimited { quota: false,retry_after:None };
                return;
            }
            match std::str::from_utf8(&buf).ok().and_then(|line|parse_answer(line).ok()) {
                Some(s)=>yield Piece::Snapshot(s),None=>{yield Piece::Fault("incomplete Gemini frame");return;}
            }
        }
        yield Piece::End;
    }
}

/// Reads the answer out of the length-prefixed frame stream.
fn parse_answer(raw: &str) -> Result<String, GeminiError> {
    if let Some(code) = bard_error(raw) {
        // 1060 is the site's "Gemini isn't available in your region yet": the account
        // is fine and the cookie is fine, the *egress* is not, so the answer names the
        // only thing that can fix it.
        if code == "1060" {
            return Err(GeminiError::RegionBlocked {
                detail: "gemini answers 1060: \"Gemini isn't available in your region yet\" — \
                         the site refuses this host's network, so the leaf needs a different \
                         egress (an account cookie cannot fix it)"
                    .to_string(),
            });
        }
        return Err(GeminiError::Upstream {
            detail: format!("gemini refused the turn with error {code}"),
        });
    }
    let mut best = String::new();
    for line in raw.lines() {
        if !line.contains("\"wrb.fr\"") {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(inner_text) = frame
            .get(0)
            .and_then(|first| first.get(2))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Ok(inner) = serde_json::from_str::<Value>(inner_text) else {
            continue;
        };
        let Some(parts) = inner.get(4).and_then(Value::as_array) else {
            continue;
        };
        let mut text = String::new();
        for part in parts {
            let Some(chunks) = part.get(1).and_then(Value::as_array) else {
                continue;
            };
            for chunk in chunks {
                if let Some(piece) = chunk.as_str() {
                    text.push_str(piece);
                }
            }
        }
        // The stream repeats the answer as it grows; the longest one is the final.
        if text.len() > best.len() {
            best = text;
        }
    }
    if best.trim().is_empty() {
        return Err(GeminiError::Upstream {
            detail: "gemini answered without any text".to_string(),
        });
    }
    Ok(clean_text(&best))
}

/// Strips the scaffolding the site injects into an answer.
fn clean_text(text: &str) -> String {
    let card = card_pattern();
    let cleaned = card.replace_all(text, "");
    cleaned.trim().to_string()
}

/// `[N]` from a `BardErrorInfo [N]` marker, when the site refused the turn.
fn bard_error(raw: &str) -> Option<String> {
    bard_error_pattern()
        .captures(raw)
        .and_then(|caps| caps.get(1))
        .map(|found| found.as_str().to_string())
}

/// A cookie value by name, from a header string.
fn cookie_value(header: &str, name: &str) -> Option<String> {
    header.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == name).then(|| value.trim().trim_matches('"').to_string())
    })
}

fn bl_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"boq_(?:gemini-web-uiserver|assistant-bard-web-server)_\d+\.\d+_p\d+")
            .expect("bl pattern")
    });
    &RE
}

/// The signed-in address the app page carries in its bootstrap data.
fn email_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""oPEP7c":"([^"]+)""#).expect("email pattern"));
    &RE
}

/// The address the app page names, with the page's JavaScript escapes decoded.
///
/// Only something that really looks like an address is taken: a page that
/// carries the key but a placeholder is not a signal about the account.
fn page_email(page: &str) -> Option<String> {
    let found = email_pattern().captures(page)?.get(1)?.as_str();
    let email = decode_js_escapes(found);
    let email = email.trim();
    (email.contains('@')).then(|| email.to_string())
}

/// Decodes the page's `\uXXXX` escapes, leaving every other character alone.
fn decode_js_escapes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("\\u") {
        out.push_str(&rest[..start]);
        let decoded = rest
            .get(start + 2..start + 6)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        if let Some(character) = decoded {
            out.push(character);
            rest = &rest[start + 6..];
        } else {
            out.push_str("\\u");
            rest = &rest[start + 2..];
        }
    }
    out.push_str(rest);
    out
}

fn at_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\"SNlM0e\":\"([^\"]+)\""#).expect("at pattern"));
    &RE
}

fn bard_error_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(
        ||        // The live body spells it `"…BardErrorInfo",[1060,null,"…"]` — the type name is a
        // JSON string followed by the payload, so a pattern that expects `[` right after
        // the name finds nothing and a refused turn looks like an empty answer.
        Regex::new(r#"BardErrorInfo"?\s*,\s*\[(\d+)"#).expect("error pattern"),
    );
    &RE
}

fn card_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"http://googleusercontent\.com/card_content/\d+\n?").expect("card pattern")
    });
    &RE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame as the site streams it: a JSON array whose third element is the
    /// inner payload *as a string*. Built, not hand-escaped, so it cannot drift
    /// from what the parser is being tested against.
    fn frame(text: &str) -> String {
        // The payload is positional, like the request: slot 1 holds the ids, slot 4
        // the answer parts, each of which is [id, [text chunks], ...].
        let inner = serde_json::json!([
            "c_1234567890_1234567890",
            "r_1234567890",
            null,
            null,
            [["rc_1234567890_abcdef", [text]]],
            null,
            null,
            { "1": [{ "0": "padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding" }] }
        ]);
        // The site nests it: the outer array's first element is the frame, whose
        // third slot holds the payload string. A flat shape is not the wire.
        let line = serde_json::json!([
            [
                "wrb.fr",
                null,
                inner.to_string(),
                null,
                null,
                null,
                "generic"
            ],
            ["di", 21]
        ]);
        line.to_string()
    }

    #[test]
    fn the_build_label_pattern_accepts_both_prefixes_and_rejects_strangers() {
        assert!(bl_pattern().is_match("boq_gemini-web-uiserver_20261208.02_p2"));
        assert!(bl_pattern().is_match("boq_assistant-bard-web-server_20240625.13_p0"));
        // The identity frontend label sits on the same page and must not be taken.
        assert!(!bl_pattern().is_match("boq_identityfrontendauthuiserver_20261208.02_p2"));
    }

    #[test]
    fn cookies_are_read_by_name_and_missing_ones_are_not_invented() {
        let header = "__Secure-1PSID=abc; SAPISID=xyz; NID=1";
        assert_eq!(cookie_value(header, "SAPISID").as_deref(), Some("xyz"));
        assert_eq!(
            cookie_value(header, "__Secure-1PSID").as_deref(),
            Some("abc")
        );
        assert_eq!(cookie_value(header, "SID"), None);
    }

    #[test]
    fn an_account_without_sapisid_is_refused_before_any_request() {
        // Without it no signature can be built, so the account would look configured
        // and fail on every call.
        let session = Session {
            label: "g1".into(),
            cookie: "__Secure-1PSID=abc".into(),
            auth_user: None,
            egress: None,
        };
        let error = session.validate().expect_err("must refuse");
        assert!(error.to_string().contains("SAPISID"), "{error}");
    }

    #[test]
    fn an_account_with_both_cookies_passes_and_a_signed_request_is_built() {
        let session = Session {
            label: "g1".into(),
            cookie: "__Secure-1PSID=abc; SAPISID=xyz".into(),
            auth_user: None,
            egress: None,
        };
        session.validate().expect("usable");
        let header = session.authorization().expect("signature");
        assert!(header.starts_with("SAPISIDHASH "), "{header}");
        let (stamp, digest) = header
            .trim_start_matches("SAPISIDHASH ")
            .split_once('_')
            .expect("stamp_digest");
        assert!(stamp.chars().all(|c| c.is_ascii_digit()), "{stamp}");
        assert_eq!(digest.len(), 40, "sha1 hex");
    }

    #[test]
    fn a_second_google_login_gets_its_own_path_prefix() {
        let mut session = Session {
            label: "g1".into(),
            cookie: "x".into(),
            auth_user: None,
            egress: None,
        };
        assert_eq!(session.prefix(), "");
        session.auth_user = Some("1".into());
        assert_eq!(session.prefix(), "/u/1");
        session.auth_user = Some("  ".into());
        assert_eq!(
            session.prefix(),
            "",
            "blank is the primary login, not a path"
        );
    }

    #[test]
    fn the_payload_puts_the_mode_and_think_where_the_site_expects_them() {
        let model = crate::providers::gemini::models::resolve("gemini-4-argon").expect("model");
        let body = build_body("привет", model, "UUID-1", "at-token");
        let decoded: String = url::form_urlencoded::parse(body.as_bytes())
            .find(|(key, _)| key == "f.req")
            .map(|(_, value)| value.into_owned())
            .expect("f.req present");
        let outer: Value = serde_json::from_str(&decoded).expect("outer json");
        assert!(outer[0].is_null());
        let inner: Value = serde_json::from_str(outer[1].as_str().expect("string")).expect("inner");
        assert_eq!(inner.as_array().expect("array").len(), SLOTS);
        assert_eq!(inner[79], json!(8), "mode");
        assert_eq!(inner[17], json!([[4]]), "think");
        assert_eq!(inner[59], json!("UUID-1"));
        assert_eq!(inner[0][0], json!("привет"));
        assert_eq!(
            inner[41],
            json!([2]),
            "turn must not enter the account history"
        );
    }

    #[test]
    fn a_streamed_answer_is_taken_from_the_longest_frame() {
        // The stream repeats the answer as it grows; a partial frame must not win.
        let raw = format!(")\x27}}\n\n{}\n{}\n", frame("кле"), frame("клевер"));
        assert_eq!(parse_answer(&raw).expect("answer"), "клевер");
    }

    #[test]
    fn a_refusal_is_reported_as_a_refusal_not_as_empty_text() {
        // The body spells the type name as a JSON string, then the payload; the fixture
        // is the live shape, because the older invented `BardErrorInfo [1097]` never
        // appears and made a real refusal look like an empty answer.
        let raw = r#")]}'\n\n[["wrb.fr",null,null,null,null,[9,null,[["type.googleapis.com/x.BardErrorInfo",[1097,null,"refused"]]]]]]"#;
        let error = parse_answer(raw).expect_err("must fail");
        assert!(error.to_string().contains("1097"), "{error}");
    }

    #[test]
    fn the_signed_in_address_is_read_from_the_app_page() {
        let page = r#"<html>WIZ_global_data = {"SNlM0e":"tok","cfb2h":"boq_gemini-web-uiserver_20260101.01_p0","oPEP7c":"owner@example.test"};</html>"#;
        assert_eq!(page_email(page).as_deref(), Some("owner@example.test"));
        // The page escapes the `@` in some builds; the address is the same.
        let escaped = r#"{"oPEP7c":"owner\u0040example.test"}"#;
        assert_eq!(page_email(escaped).as_deref(), Some("owner@example.test"));
        // A page without a real address is not a signal about the account.
        assert_eq!(page_email(r#"{"oPEP7c":""}"#), None);
        assert_eq!(page_email(r#"{"cfb2h":"x"}"#), None);
    }

    #[test]
    fn an_answer_without_text_fails_loudly_instead_of_returning_nothing() {
        let raw = ")]}\x27\n\n".to_string();
        let error = parse_answer(&raw).expect_err("must fail");
        assert!(error.to_string().contains("without any text"), "{error}");
    }

    #[test]
    fn card_links_are_stripped_out_of_the_answer() {
        assert_eq!(
            clean_text("готово\nhttp://googleusercontent.com/card_content/12\nдальше"),
            "готово\nдальше"
        );
    }

    #[test]
    fn the_ticket_header_is_shaped_so_the_site_accepts_it() {
        assert_eq!(
            model_ticket_header("95a4c0abcba24364", 4),
            "[1,null,null,null,\"95a4c0abcba24364\",null,null,0,[4]]"
        );
    }

    #[test]
    fn a_region_refusal_is_read_from_the_real_body_shape() {
        // Recorded from a live turn on 2026-12-15, trimmed to the error frame.
        let raw = r#")]}'\n\n178\n[["wrb.fr",null,null,null,null,[9,null,[["type.googleapis.com/assistant.boq.bard.application.BardErrorInfo",[1060,null,"Gemini isn't available in your region yet. (1060)"]]]]]]"#;
        let error = parse_answer(raw).expect_err("must refuse");
        assert_eq!(error.code_name(), "region_blocked", "{error}");
        assert!(error.to_string().contains("1060"), "{error}");
        assert!(!error.to_string().contains("signed out"), "{error}");
    }

    #[test]
    fn a_different_site_code_is_still_an_upstream_error() {
        let raw = r#"[["wrb.fr",null,null,null,null,[9,null,[["type.googleapis.com/x.BardErrorInfo",[1052,null,"nope"]]]]]]"#;
        let error = parse_answer(raw).expect_err("must refuse");
        assert_eq!(error.code_name(), "upstream_error", "{error}");
        assert!(error.to_string().contains("1052"), "{error}");
    }
}
