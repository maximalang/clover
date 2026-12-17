//! Accounts and per-account fingerprint pins for the Grok leaf.
//!
//! Two rules from the project plan are enforced here, and both are cheap to get
//! wrong in a way that only shows up weeks later:
//!
//! * **One account, one fingerprint profile, forever.** TLS/JA3/JA4, HTTP/2
//!   settings and header order are part of how the site recognises a browser.
//!   If an account presents `Chrome145` on Monday and `Firefox139` on Tuesday it
//!   has, from grok.com's side, changed browser for no reason — which is exactly
//!   the signal a session invalidation is looking for. The profile is therefore
//!   resolved once and remembered (see [`GrokAccount::pinned_profile`]).
//! * **A cookie comes from a live browser request, and never lands in a log.**
//!   The `Debug` impl below redacts it, the config file is gitignored, and no
//!   error string ever carries the header.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Browser profile used when an account has not been pinned yet.
///
/// Chrome 145 is what the engine already emulates for the Claude leaf
/// (`crate::utils::build_http_client`), so both leaves present the same browser
/// and a shared machine does not look like two different clients on one IP.
pub const DEFAULT_PROFILE: &str = "chrome145";

/// One grok.com account.
///
/// `Default` exists so tests and callers can name only the fields that matter to
/// them; a real account always carries a cookie, which `validate` checks.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GrokAccount {
    /// Free-form name, only used in logs and error messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Either a complete `Cookie:` header (`sso=...; sso-rw=...`) or the bare
    /// value of the `sso` cookie, which is what the browser UI shows and what
    /// people usually have on hand.
    pub cookie: String,
    /// Fingerprint profile. Written back on first use, so a later edit to the
    /// config cannot silently re-brand a live account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Egress for this account, as a proxy URL (`http://user:pass@host:port`).
    ///
    /// Part of the account's identity, not a global setting: the site sees one
    /// session arriving from one address, and a pool where every account leaves
    /// through the same IP looks like one machine cycling cookies. Absent means
    /// "the host's own connection", which is right for a single account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<String>,
    /// What grok.com plan this account is on.
    ///
    /// Defaults to `basic` — a free web account — because that is what an account
    /// with no declared tier almost always is, and because the failure this
    /// prevents is the annoying one: asking for `grok-chat-heavy` from a free
    /// account, waiting out the round trip, and getting an opaque `502`.
    #[serde(default)]
    pub tier: crate::providers::grok::models::GrokTier,
}

impl GrokAccount {
    /// Builds an account from whatever the user had: a full cookie header or a
    /// single `sso` value.
    ///
    /// `sso-rw` is sent whenever the value is available because grok.com's web
    /// client sends both and a request carrying only `sso` is the shape a
    /// hand-rolled scraper has, not a browser.
    #[must_use]
    pub fn cookie_header(&self) -> String {
        let raw = self.cookie.trim();
        if raw.contains('=') {
            return raw.to_string();
        }
        // A bare value is the `sso` cookie. The `-rw` twin is what the site's own
        // client sends alongside it; a session that has rotated only one of the
        // two still authenticates on `sso`, so sending both is safe.
        format!("sso={raw}; sso-rw={raw}")
    }

    /// The profile this account must always present.
    ///
    /// `None` means "not pinned yet" — the caller pins the default (and records
    /// it) rather than choosing per request.
    pub fn pinned_profile(&self) -> Option<&str> {
        self.profile
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
    }

    /// Name for logs and errors. Never includes the cookie.
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.label.as_deref().unwrap_or("unnamed")
    }

    /// Structural check done at load time: an empty cookie can only ever 401,
    /// and finding that out per request wastes a round trip each time.
    ///
    /// # Errors
    /// Returns a message naming the account when its cookie is empty.
    pub fn validate(&self) -> Result<(), String> {
        if self.cookie.trim().is_empty() {
            return Err(format!(
                "grok account {} has an empty cookie",
                self.display_name()
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for GrokAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrokAccount")
            .field("label", &self.label)
            .field("cookie", &"<redacted>")
            .field("profile", &self.profile)
            .field("egress", &self.egress.as_ref().map(|_| "<configured>"))
            .field("tier", &self.tier)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(cookie: &str) -> GrokAccount {
        GrokAccount {
            label: Some("test".into()),
            cookie: cookie.into(),
            profile: None,
            ..Default::default()
        }
    }

    #[test]
    fn bare_sso_value_becomes_a_two_cookie_header() {
        assert_eq!(
            account("abc123").cookie_header(),
            "sso=abc123; sso-rw=abc123"
        );
    }

    #[test]
    fn a_full_header_is_passed_through_untouched() {
        let header = "sso=abc; sso-rw=xyz; other=1";
        assert_eq!(account(header).cookie_header(), header);
        // Surrounding whitespace is the one thing worth touching: it comes from
        // copy-paste and would otherwise become an invalid header value.
        assert_eq!(account("  sso=abc  ").cookie_header(), "sso=abc");
    }

    #[test]
    fn debug_never_prints_the_cookie() {
        let rendered = format!("{:?}", account("sso=super-secret"));
        assert!(
            !rendered.contains("super-secret"),
            "cookie leaked: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn empty_cookie_is_rejected_at_load() {
        assert!(account("   ").validate().is_err());
        assert!(account("sso=1").validate().is_ok());
    }

    #[test]
    fn profile_pin_ignores_blank_values() {
        let mut a = account("sso=1");
        assert_eq!(a.pinned_profile(), None);
        a.profile = Some("  ".into());
        assert_eq!(a.pinned_profile(), None);
        a.profile = Some("chrome145".into());
        assert_eq!(a.pinned_profile(), Some("chrome145"));
    }

    #[test]
    fn round_trips_through_toml() {
        #[derive(Serialize, Deserialize)]
        struct Holder {
            accounts: Vec<GrokAccount>,
        }
        let mut a = account("sso=1");
        a.profile = Some("chrome145".into());
        let text = toml::to_string(&Holder { accounts: vec![a] }).expect("serialize");
        let back: Holder = toml::from_str(&text).expect("deserialize");
        assert_eq!(back.accounts.len(), 1);
        assert_eq!(back.accounts[0].profile.as_deref(), Some("chrome145"));
    }
}
