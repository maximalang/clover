//! gemini.google.com accounts.
//!
//! An account is a cookie header, not a token: the site authenticates with
//! `__Secure-1PSID` (the session) and `SAPISID` (what the request signature is
//! built from), and rotates `__Secure-1PSIDTS` on its own. All of it is a secret;
//! nothing here may put a value in a log, an error message or a debug dump.

use std::fmt;

use serde::{Deserialize, Serialize};

/// One gemini.google.com account.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeminiAccount {
    /// Name used in logs, `/healthz` and the account API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The whole cookie header, as pasted from a browser.
    #[serde(default)]
    pub cookie: String,
    /// Which Google login under `/u/<n>`. Empty is the primary one, which is right
    /// for most accounts and wrong for one with several logins open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_user: Option<String>,
    /// Egress for this account, as a proxy URL. Part of its identity, like Grok's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<String>,
    /// Does this account have Google AI Pro/Ultra? Paid models are refused before
    /// the round trip when it does not.
    #[serde(default)]
    pub advanced: bool,
}

impl fmt::Debug for GeminiAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiAccount")
            .field("label", &self.label)
            .field("cookie", &"<redacted>")
            .field("auth_user", &self.auth_user)
            .field("egress", &self.egress.as_ref().map(|_| "<configured>"))
            .field("advanced", &self.advanced)
            .finish()
    }
}

impl GeminiAccount {
    /// Name to show, never a cookie.
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.label.as_deref().unwrap_or("unnamed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_carries_a_secret() {
        let account = GeminiAccount {
            label: Some("g1".into()),
            cookie: "__Secure-1PSID=super-secret; SAPISID=also-secret".into(),
            auth_user: Some("0".into()),
            egress: Some("http://user:pass@host:8080".into()),
            advanced: true,
        };
        let rendered = format!("{account:?}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(!rendered.contains("also-secret"), "{rendered}");
        assert!(!rendered.contains("pass"), "{rendered}");
        assert!(rendered.contains("g1"), "{rendered}");
    }

    #[test]
    fn an_account_without_a_label_is_named_rather_than_empty() {
        assert_eq!(GeminiAccount::default().display_name(), "unnamed");
    }
}
