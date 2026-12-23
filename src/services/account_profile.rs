//! What the site says about an account: its email and its plan.
//!
//! Every probe that already talks to the site — the session endpoint of
//! chatgpt.com and grok.com, `api/bootstrap` for Claude, the app page for
//! Gemini — hands its answer here. `GET /api/state` reads this book and never
//! calls the network itself, so the accounts panel can show a real address and a
//! real plan without one request per poll.
//!
//! Entries are keyed by the same credential hash the admission book uses
//! ([`availability::key`]), so nothing here stores a secret, a replaced cookie
//! starts with a clean record, and a field the site did not report stays absent
//! instead of being guessed.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{LazyLock, Mutex},
};

use serde::{Deserialize, Serialize};

use crate::providers::shared::availability;

/// One account's email and subscription, as the site last reported them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// The address the site says the account signs in with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// The plan the site says the account is on, readable (e.g. `Plus`, `Pro`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Book {
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
}

fn path() -> PathBuf {
    crate::config::CONFIG_PATH.with_file_name("clover-accounts.json")
}

/// Unit tests and `no_fs` runs keep the book in memory: a test must neither read
/// nor overwrite the machine's real accounts file.
fn persists() -> bool {
    !cfg!(test) && !crate::config::CLEWDR_CONFIG.load().no_fs
}

impl Book {
    fn read() -> Self {
        if !persists() {
            return Self::default();
        }
        match std::fs::read(path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                tracing::warn!("invalid account profile state");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    fn save(&self) {
        if !persists() {
            return;
        }
        let target = path();
        let tmp = target.with_extension(format!("{}.tmp", std::process::id()));
        let result = serde_json::to_vec(self)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(&tmp, bytes))
            .and_then(|()| std::fs::rename(tmp, target));
        if result.is_err() {
            tracing::warn!("account profiles could not be saved");
        }
    }
}

static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(|| Mutex::new(Book::read()));

fn book() -> std::sync::MutexGuard<'static, Book> {
    BOOK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Remembers what a probe learned about one account.
///
/// A field the probe did not name keeps its previous value — a site that stops
/// reporting a plan has not said the plan is gone — while a field it did name
/// replaces it, so an upgrade or a downgrade to `Free` shows up on the next
/// probe.
pub fn record(leaf: &str, credential: &str, email: Option<&str>, subscription: Option<&str>) {
    let (email, subscription) = (clean(email), clean(subscription));
    if email.is_none() && subscription.is_none() {
        return;
    }
    let id = availability::key(leaf, credential);
    let mut book = book();
    let entry = book.profiles.entry(id).or_default();
    let before = entry.clone();
    if email.is_some() {
        entry.email = email;
    }
    if subscription.is_some() {
        entry.subscription = subscription;
    }
    if *entry != before {
        book.save();
    }
}

/// What the last probe learned about one account; empty when no probe ever ran
/// or the site named neither field.
#[must_use]
pub fn of(leaf: &str, credential: &str) -> Profile {
    book()
        .profiles
        .get(&availability::key(leaf, credential))
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_learns_email_and_plan_without_storing_the_credential() {
        record(
            "grok",
            "fixture-credential-grok",
            Some("  a@example.test "),
            Some(" SuperGrok "),
        );
        let got = of("grok", "fixture-credential-grok");
        assert_eq!(got.email.as_deref(), Some("a@example.test"));
        assert_eq!(got.subscription.as_deref(), Some("SuperGrok"));
        // Another credential, or another leaf, is another account.
        assert_eq!(of("grok", "fixture-credential-other"), Profile::default());
        assert_eq!(of("gemini", "fixture-credential-grok"), Profile::default());
        // The record keeps what the site said and no part of the credential.
        let raw = serde_json::to_string(&*book()).expect("json");
        assert!(!raw.contains("fixture-credential"), "{raw}");
    }

    #[test]
    fn a_field_the_site_did_not_name_keeps_its_last_value() {
        record(
            "claude",
            "fixture-credential-claude",
            Some("c@example.test"),
            Some("Pro"),
        );
        record("claude", "fixture-credential-claude", None, Some("Free"));
        let got = of("claude", "fixture-credential-claude");
        assert_eq!(got.email.as_deref(), Some("c@example.test"));
        assert_eq!(got.subscription.as_deref(), Some("Free"));
        record(
            "claude",
            "fixture-credential-claude",
            Some("new@example.test"),
            None,
        );
        let got = of("claude", "fixture-credential-claude");
        assert_eq!(got.email.as_deref(), Some("new@example.test"));
        assert_eq!(got.subscription.as_deref(), Some("Free"));
    }

    #[test]
    fn blank_values_are_not_a_signal() {
        record("chatgpt", "fixture-credential-blank", Some("   "), Some(""));
        assert_eq!(
            of("chatgpt", "fixture-credential-blank"),
            Profile::default()
        );
    }
}
