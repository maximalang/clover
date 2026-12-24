//! Account-scoped admission; no replay of a submitted turn.
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// A rename must not lose a wait; a new credential must not inherit stale auth.
pub(crate) fn key(leaf: &str, credential: &str) -> String {
    hex::encode(
        Sha256::new()
            .chain_update(leaf)
            .chain_update([0])
            .chain_update(credential.trim())
            .finalize(),
    )
}

pub(crate) fn retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    let value = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let secs = value.parse::<u64>().ok().or_else(|| {
        let then = chrono::DateTime::parse_from_rfc2822(value)
            .ok()?
            .timestamp();
        Some(u64::try_from(then).ok()?.saturating_sub(now()))
    })?;
    Some(Duration::from_secs(secs.max(1)))
}

/// Limit bursts locally even when a client drops a stream immediately.
pub(crate) const MIN_ACCOUNT_INTERVAL: Duration = Duration::from_secs(2);

struct Admission {
    live: Weak<()>,
    next: Instant,
}

#[derive(Default, Serialize, Deserialize)]
struct Book {
    // In-flight requests and monotonic timers are process-local. Only provider
    // deadlines and catalog evidence belong in the persisted state.
    #[serde(skip)]
    admissions: BTreeMap<String, Admission>,
    // None means re-authentication, not "try again in a minute".
    pauses: BTreeMap<String, Option<u64>>,
    #[serde(default)]
    proofs: BTreeMap<String, BTreeMap<String, u64>>,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn path() -> std::path::PathBuf {
    crate::config::CONFIG_PATH.with_file_name("clover-availability.json")
}

impl Book {
    fn ready(&self, id: &str, t: u64) -> bool {
        self.pauses
            .get(id)
            .is_none_or(|until| until.is_some_and(|v| v <= t))
    }
    fn pause(&mut self, id: &str, wait: Option<u64>, t: u64) {
        let next = wait.map(|secs| t.saturating_add(secs.max(1)));
        self.pauses
            .entry(id.into())
            .and_modify(|saved| {
                *saved = match (*saved, next) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                }
            })
            .or_insert(next);
        if wait.is_none() {
            self.proofs.remove(id);
        }
    }
    fn save(&mut self) {
        if cfg!(test) || crate::config::CLEWDR_CONFIG.load().no_fs {
            return;
        }
        let t = now();
        self.pauses.retain(|_, until| until.is_none_or(|u| u > t));
        self.proofs.retain(|_, models| {
            models.retain(|_, expiry| *expiry > t);
            !models.is_empty()
        });
        let target = path();
        let tmp = target.with_extension(format!("{}.tmp", std::process::id()));
        let result = serde_json::to_vec(self)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(tmp, target));
        if result.is_err() {
            tracing::warn!("account cooldowns could not be saved");
        }
    }
}
static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(|| {
    if cfg!(test) || crate::config::CLEWDR_CONFIG.load().no_fs {
        return Mutex::new(Book::default());
    }
    Mutex::new(match std::fs::read(path()) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            tracing::warn!("invalid availability state");
            Book::default()
        }),
        Err(_) => Book::default(),
    })
});
fn book() -> std::sync::MutexGuard<'static, Book> {
    BOOK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn status(leaf: &str, credential: &str, normal: &'static str) -> &'static str {
    let id = key(leaf, credential);
    if ready(&id) {
        normal
    } else if wait_for(&id).is_some() {
        "exhausted"
    } else {
        "invalid"
    }
}
pub(crate) fn ready(id: &str) -> bool {
    book().ready(id, now())
}
impl Book {
    fn remaining(&self, id: &str, t: u64) -> Option<Duration> {
        self.pauses
            .get(id)
            .copied()
            .flatten()
            .and_then(|u| u.checked_sub(t))
            .filter(|s| *s > 0)
            .map(Duration::from_secs)
    }
}

pub(crate) fn wait_for(id: &str) -> Option<Duration> {
    book().remaining(id, now())
}
/// A website's unscoped 429 is not permission to move work to another
/// account. Site names are fixed internal keys, disjoint from account hashes.
/// Only upstream failures set this deadline, never a local capacity refusal.
pub(crate) fn pause_site(leaf: &'static str, delay: Option<Duration>) {
    let delay = delay.unwrap_or(Duration::from_secs(60));
    // Persist whole seconds without rounding the server's delay down.
    let seconds = delay.as_secs().max(1).saturating_add(1);
    pause(leaf, Some(Duration::from_secs(seconds)));
}

pub(crate) fn pause(id: &str, wait: Option<Duration>) {
    let mut b = book();
    b.pause(id, wait.map(|d| d.as_secs()), now());
    b.save();
}

// Never capture messages or model output. At most one persisted refresh per hour.
pub(crate) fn confirmed(id: &str, model: &str) -> bool {
    let b = book();
    let t = now();
    b.ready(id, t)
        && b.proofs
            .get(id)
            .and_then(|p| p.get(model))
            .is_some_and(|expiry| *expiry > t)
}
pub(crate) fn confirm(id: &str, model: &str) {
    let mut b = book();
    let t = now();
    if !b.ready(id, t) {
        return;
    }
    let expiry = b
        .proofs
        .entry(id.into())
        .or_default()
        .entry(model.into())
        .or_default();
    if *expiry <= t + 23 * 3600 {
        *expiry = t + 24 * 3600;
        b.save();
    }
}
pub(crate) fn invalidate(id: &str, model: &str) {
    let mut b = book();
    if b.proofs
        .get_mut(id)
        .is_some_and(|p| p.remove(model).is_some())
    {
        b.save();
    }
}

/// Clears an account pause and its proofs after the credential itself answered
/// again (a check or a fresh sign-in). The next turn is admitted as usual.
pub(crate) fn release(leaf: &str, credential: &str) {
    let id = key(leaf, credential);
    let mut b = book();
    let pauses = b.pauses.remove(&id).is_some();
    let proofs = b.proofs.remove(&id).is_some();
    if pauses || proofs {
        b.save();
    }
}

/// Check the site pause, account deadline and spacing in one critical section.
/// The response owns the lease until completion, error or cancellation. There is
/// no await or disk access under the lock and no second submission of a turn.
pub(crate) fn select<T>(
    site: &str,
    accounts: &[T],
    start: usize,
    pinned: Option<&str>,
    identity: impl Fn(&T) -> String,
) -> Result<(usize, String, Arc<()>), Option<Duration>> {
    let mut b = book();
    let t = now();
    if !b.ready(site, t) {
        return Err(b.remaining(site, t));
    }
    let instant = Instant::now();
    b.admissions
        .retain(|_, slot| slot.next > instant || slot.live.strong_count() > 0);
    let mut wait = None;
    for offset in 0..accounts.len() {
        let i = (start + offset) % accounts.len();
        let id = identity(&accounts[i]);
        if pinned.is_some_and(|expected| expected != id) {
            continue;
        }
        let delay = if !b.ready(&id, t) {
            let Some(delay) = b.remaining(&id, t) else {
                continue;
            };
            delay
        } else if let Some(slot) = b.admissions.get(&id) {
            let left = slot.next.saturating_duration_since(instant);
            let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
            Duration::from_secs(seconds.max(1))
        } else {
            let guard = Arc::new(());
            b.admissions.insert(
                id.clone(),
                Admission {
                    live: Arc::downgrade(&guard),
                    next: instant + MIN_ACCOUNT_INTERVAL,
                },
            );
            return Ok((i, id, guard));
        };
        wait = Some(wait.map_or(delay, |w: Duration| w.min(delay)));
    }
    Err(wait)
}

pub(crate) fn confirm_claude(endpoint: &str, cookie: &crate::config::CookieStatus, model: &str) {
    if crate::types::model::advertised_models().any(|m| m == model) {
        confirm(&key(endpoint, &cookie.cookie), model);
    }
}
/// Update future admission only. A refusal never authorizes a replay.
pub(crate) fn observe_claude(
    endpoint: &str,
    cookie: &crate::config::CookieStatus,
    model: &str,
    result: &Result<axum::response::Response, crate::error::ClewdrError>,
    pool: &crate::services::cookie_pool::CookiePool,
) {
    use crate::error::ClewdrError;
    let id = key(endpoint, &cookie.cookie);
    match result {
        Ok(response) if response.status().is_success() => {
            if !response
                .headers()
                .get(http::header::CONTENT_TYPE)
                .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"))
            {
                confirm_claude(endpoint, cookie, model);
            }
        }
        Err(ClewdrError::InvalidCookie { reason }) => {
            pool.return_cookie(cookie.clone(), Some(reason.clone()));
        }
        Err(ClewdrError::ClaudeHttpError { code, .. }) if code.is_client_error() => {
            invalidate(&id, model);
            // Authentication failures may arrive as plain text, HTML, or an
            // API error. A generic forbidden response need not mean a dead login.
            let reason = match *code {
                http::StatusCode::UNAUTHORIZED => crate::config::Reason::Null,
                http::StatusCode::FORBIDDEN => {
                    crate::config::Reason::Restricted(chrono::Utc::now().timestamp() + 60)
                }
                _ => return,
            };
            pool.return_cookie(cookie.clone(), Some(reason));
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) static CLAUDE_WAIT_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
pub(crate) fn clear_site_for_test(leaf: &str) {
    book().pauses.remove(leaf);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn provider_wait_precedes_account_selection_on_every_chat_route() {
        use axum::{
            body::Body,
            extract::State,
            http::{Request, StatusCode},
        };
        use eventsource_stream::Eventsource;

        use crate::{
            api::{api_health, api_oai_chat},
            providers::claude::build_providers,
            services::cookie_pool::CookiePool,
        };
        let _isolation = CLAUDE_WAIT_TEST.lock().await;
        let pool = CookiePool::start();
        let provider = build_providers(pool.clone()).web();
        for (site, model) in [
            ("chatgpt", "gpt-5-auto"),
            ("gemini", "gemini-2.5-pro"),
            ("grok", "grok-chat-fast"),
            ("claude", "claude-haiku-4-5-20251001"),
        ] {
            // Deliberately omit messages: even a broken guard cannot submit a turn.
            let request = || {
                Request::builder()
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::json!({"model":model}).to_string()))
                    .unwrap()
            };
            if site == "claude" {
                use crate::error::CheckClaudeErr;
                let raw = http::Response::builder()
                    .status(429)
                    .header(http::header::RETRY_AFTER, "300")
                    .body("{}")
                    .unwrap();
                assert!(wreq::Response::from(raw).check_claude().await.is_err());
            } else {
                pause_site(site, Some(Duration::from_secs(300)));
            }
            // Neither a shorter late reply nor a different provider can cancel it.
            pause_site(site, Some(Duration::from_secs(1)));
            assert!(wait_for("unrelated-site").is_none());
            let response = api_oai_chat(State(provider.clone()), request()).await;
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{site}");
            let wait = response.headers()[http::header::RETRY_AFTER]
                .to_str()
                .unwrap()
                .parse::<u64>()
                .unwrap();
            assert!((295..=301).contains(&wait));
            let health = api_health(State(pool.clone())).await.0;
            assert_eq!(health["leaves"][site]["ready"], false);
            assert!(health["leaves"][site]["retry_after"].as_u64().unwrap() > 290);
            if site == "claude" {
                assert!(matches!(
                    pool.request(None),
                    Err(crate::error::ClewdrError::InvalidCookie {
                        reason: crate::config::Reason::TooManyRequest(_)
                    })
                ));
            }
            book().pauses.insert(site.into(), Some(now()));
            let response = api_oai_chat(State(provider.clone()), request()).await;
            assert_ne!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{site}");
            book().pauses.remove(site);
        }
        assert!(
            crate::error::claude_stream_error(r#"{"completion":"rate_limit_error"}"#).is_none()
        );
        assert!(wait_for("claude").is_none());
        // A 200 stream can end with an upstream 429 after partial content.
        let raw = concat!(
            "data: {\"completion\":\"partial\"}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\"}}\n\n"
        );
        let response = wreq::Response::from(http::Response::new(raw));
        let res =
            crate::types::claude_web::response::merge_sse(response.bytes_stream().eventsource())
                .await;
        assert!(res.is_err(), "partial content must not hide a limit");
        assert!(wait_for("claude").is_some());
        book().pauses.remove("claude");
    }

    #[test]
    fn retry_after_header_preserves_long_deadlines_and_http_date() {
        let mut h = http::HeaderMap::new();
        h.insert(http::header::RETRY_AFTER, "21576".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_secs(21576)));
        h.insert(
            http::header::RETRY_AFTER,
            "Sun, 06 Nov 1994 08:49:37 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&h), Some(Duration::from_secs(1)));
    }

    #[test]
    fn local_spacing_survives_early_disconnect_and_never_moves_a_pinned_chat() {
        let ids = ["spacing-a".to_owned(), "spacing-b".to_owned()];
        let pick = |pin: Option<&str>| select("spacing-site", &ids, 0, pin, Clone::clone);
        assert_eq!(pick(None).unwrap().0, 0);
        // Both guards are dropped immediately: no stream is in flight.
        assert_eq!(pick(None).unwrap().0, 1);
        assert!(pick(Some(&ids[0])).unwrap_err().unwrap().as_secs() >= 1);
        assert!(pick(None).unwrap_err().unwrap().as_secs() >= 1);
        assert!(wait_for("spacing-site").is_none());
        book().admissions.get_mut(&ids[0]).unwrap().next = Instant::now();
        pause_site("spacing-site", Some(Duration::from_secs(300)));
        assert!(pick(None).unwrap_err().unwrap().as_secs() > 290);
        book().pauses.remove("spacing-site");
        assert_eq!(pick(Some(&ids[0])).unwrap().0, 0);
    }

    #[test]
    fn next_turn_skips_limited_and_busy_but_never_moves_a_pinned_thread() {
        for leaf in ["chatgpt", "gemini"] {
            let ids = [
                key(leaf, "one-fixture"),
                key(leaf, "two-fixture"),
                key(leaf, "third-fixture"),
            ];
            let pick = |pin: Option<&str>| select("fixture-site", &ids, 0, pin, Clone::clone);
            let (idx, id, guard) = pick(None).unwrap();
            assert_eq!(idx, 0);
            book().pause(&id, Some(300), now());
            drop(guard);
            let (idx, _, second) = pick(None).unwrap();
            assert_eq!(idx, 1);
            // Even after the local interval, a running stream still owns the slot.
            book().admissions.get_mut(&ids[1]).unwrap().next = Instant::now();
            assert_eq!(pick(None).unwrap().0, 2);
            assert!(pick(Some(&id)).unwrap_err().unwrap().as_secs() > 290);
            drop(second);
            book().pause(&ids[1], Some(120), now());
            book().pause(&ids[2], None, now());
            let delay = pick(None).unwrap_err().unwrap().as_secs();
            assert!((118..=120).contains(&delay));
            book().pauses.insert(id.clone(), Some(now()));
            book().admissions.remove(&id);
            assert_eq!(pick(Some(&id)).unwrap().0, 0);
            for id in &ids {
                book().pauses.remove(id);
            }
        }
    }

    #[test]
    fn a_restart_preserves_wait_and_no_secrets_are_saved() {
        let mut book = Book::default();
        let id = key("chatgpt", "fixture-not-a-credential");
        book.pause(&id, Some(21576), 1);
        book.pause(&id, Some(30), 2);
        let raw = serde_json::to_string(&book).unwrap();
        assert!(!raw.contains("fixture"));
        let copy: Book = serde_json::from_str(&raw).unwrap();
        assert!(!copy.ready(&id, 21576));
        assert!(copy.ready(&id, 21577));
    }
}
