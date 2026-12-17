//! chatgpt.com accounts.
//!
//! An account is a cookie header plus the device id the site ties it to. The cookie
//! holds `__Secure-next-auth.session-token` (and its chunked siblings) and is the
//! whole secret: nothing here may put a value into a log, an error or a dump.
//!
//! The access token the backend wants is *not* stored: it is minted from the cookie
//! through `/api/auth/session` and cached briefly, so a rotated token never becomes
//! a stale field somebody forgets to update.

use std::fmt;

use serde::{Deserialize, Serialize};

/// One chatgpt.com account.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatgptAccount {
    /// Name used in logs, `/healthz` and the account API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The whole cookie header, as pasted from a signed-in browser.
    #[serde(default)]
    pub cookie: String,
    /// `oai-device-id`. The site remembers a session against it, so it is part of
    /// the account's identity and is kept rather than generated per request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// Egress for this account, as a proxy URL. Part of its identity, like Grok's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<String>,
    /// Does this account have a paid plan? Reasoning models are refused before the
    /// round trip when it does not.
    #[serde(default)]
    pub advanced: bool,
}

impl fmt::Debug for ChatgptAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatgptAccount")
            .field("label", &self.label)
            .field("cookie", &"<redacted>")
            .field(
                "device_id",
                &self.device_id.as_ref().map(|_| "<configured>"),
            )
            .field("egress", &self.egress.as_ref().map(|_| "<configured>"))
            .field("advanced", &self.advanced)
            .finish()
    }
}

impl ChatgptAccount {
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
        let account = ChatgptAccount {
            label: Some("gpt1".into()),
            cookie: "__Secure-next-auth.session-token=super-secret".into(),
            device_id: Some("11111111-2222-3333-4444-555555555555".into()),
            egress: Some("http://user:pass@host:8080".into()),
            advanced: true,
        };
        let rendered = format!("{account:?}");
        assert!(!rendered.contains("super-secret"), "{rendered}");
        assert!(!rendered.contains("pass"), "{rendered}");
        assert!(rendered.contains("gpt1"), "{rendered}");
    }

    #[test]
    fn an_account_without_a_label_is_named_rather_than_empty() {
        assert_eq!(ChatgptAccount::default().display_name(), "unnamed");
    }
}
