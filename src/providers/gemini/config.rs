//! gemini.google.com accounts.
//!
//! A Gemini web session is two cookies: `__Secure-1PSID` is the identity and
//! `__Secure-1PSIDTS` is a rotating token the site refreshes on its own. Both are
//! secrets; nothing here may put them in a log, an error message or a debug dump.

use std::fmt;

use serde::{Deserialize, Serialize};

/// One gemini.google.com account.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeminiAccount {
    /// Name used in logs, `/healthz` and the account API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `__Secure-1PSID` — the session itself.
    pub psid: String,
    /// `__Secure-1PSIDTS` — rotated by the site; a stale value is normal and the
    /// client refreshes it, so an empty one is not fatal.
    #[serde(default)]
    pub psidts: String,
    /// Egress for this account, as a proxy URL. Part of its identity, like Grok's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<String>,
    /// Does this account have Google AI Pro/Ultra? Advanced models are refused
    /// before the round trip when it does not.
    #[serde(default)]
    pub advanced: bool,
}

impl GeminiAccount {
    /// Name to show, never the cookie.
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.label.as_deref().unwrap_or("unnamed")
    }

    /// Rejects an account that cannot possibly work.
    ///
    /// # Errors
    /// Returns a human sentence naming the missing piece, because this string goes
    /// straight into the `POST /api/accounts` answer.
    pub fn validate(&self) -> Result<(), String> {
        if self.psid.trim().is_empty() {
            return Err(format!(
                "gemini account {} has no __Secure-1PSID",
                self.display_name()
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for GeminiAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiAccount")
            .field("label", &self.label)
            .field("psid", &"<redacted>")
            .field("psidts", &"<redacted>")
            .field("egress", &self.egress.as_ref().map(|_| "<configured>"))
            .field("advanced", &self.advanced)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_without_a_session_cookie_is_refused() {
        let account = GeminiAccount::default();
        let error = account.validate().expect_err("must not validate");
        assert!(error.contains("__Secure-1PSID"), "{error}");
    }

    #[test]
    fn a_session_cookie_alone_is_enough_to_try() {
        // The rotating token is refreshed by the client, so requiring it would
        // reject accounts that work.
        let account = GeminiAccount { psid: "abc".into(), ..Default::default() };
        assert!(account.validate().is_ok());
    }

    #[test]
    fn debug_output_never_carries_a_secret() {
        let account = GeminiAccount {
            label: Some("g1".into()),
            psid: "super-secret-psid".into(),
            psidts: "super-secret-psidts".into(),
            egress: Some("http://user:pass@host:8080".into()),
            advanced: true,
        };
        let rendered = format!("{account:?}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(!rendered.contains("pass"), "{rendered}");
        assert!(rendered.contains("g1"), "{rendered}");
    }
}
