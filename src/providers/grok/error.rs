//! Errors of the Grok leaf, and how each one reaches the client.
//!
//! The mapping is the interesting part. grok.com reports almost everything as a
//! generic error frame, so the classification here is what decides whether a
//! caller sees a retryable `429`, a terminal `401` to re-import a cookie, or a
//! `400` that is actually their own mistake. Getting it wrong in the retryable
//! direction is the expensive one: an anti-bot rejection retried five times gets
//! the account quarantined faster.

use std::time::Duration;

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::types::openai::ErrorResponse;

/// Everything this leaf can refuse to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrokError {
    /// The caller's request cannot be expressed on the wire (bad tools, image
    /// parts, an unknown model).
    BadRequest {
        /// What to tell the caller.
        message: String,
        /// Machine-readable code for the error envelope.
        code: &'static str,
    },
    /// No usable account: none configured, or all of them are quarantined.
    NoAccount {
        /// Why, briefly.
        detail: String,
    },
    /// The kill-switch is on for this leaf and no account has an egress proxy.
    KillSwitch {
        /// Why, briefly.
        detail: String,
    },
    /// The account's cookie is dead. Terminal for that account, not for the fleet.
    Auth {
        /// Which account, by label only.
        account: String,
    },
    /// The account is out of quota. Not retryable today, retryable tomorrow.
    Quota {
        /// Which account.
        account: String,
    },
    /// Upstream asked us to slow down.
    RateLimit {
        /// How long to wait, when the site said so.
        retry_after: Option<Duration>,
    },
    /// The whole site is under load, not this account. Every account gets the
    /// same refusal, so parking one and trying the next only burns the pool.
    Congestion {
        /// How long to wait, when the site said so.
        retry_after: Option<Duration>,
    },
    /// The site believes this client is a bot. Retrying cannot help: something
    /// in the fingerprint, egress or UA is inconsistent with the account.
    AntiBot,
    /// Upstream said something we do not understand.
    Upstream {
        /// Message as received.
        message: String,
        /// Numeric code, when present.
        code: Option<i64>,
    },
    /// Connection-level failure: DNS, TLS, WS handshake, closed socket.
    Transport {
        /// Underlying reason, already free of secrets.
        detail: String,
    },
    /// The response did not finish inside the deadline.
    Timeout,
}

impl GrokError {
    /// Builds a `400` with a stable code.
    pub fn bad_request(message: impl Into<String>, code: &'static str) -> Self {
        Self::BadRequest {
            message: message.into(),
            code,
        }
    }

    /// Whether retrying the same request can plausibly succeed.
    ///
    /// Deliberately excludes [`Self::AntiBot`] and [`Self::Auth`]: those are
    /// states, not hiccups, and the caller-side fix is different.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimit { .. }
            | Self::Congestion { .. }
            | Self::Timeout
            | Self::Transport { .. } => true,
            Self::Upstream { code, .. } => code.is_none_or(|c| (500..600).contains(&c)),
            _ => false,
        }
    }

    /// HTTP status this becomes.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest { .. } => StatusCode::BAD_REQUEST,
            // No account left and site-wide load are both "try later" for the caller.
            Self::NoAccount { .. } | Self::Congestion { .. } | Self::KillSwitch { .. } => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::Auth { .. } => StatusCode::UNAUTHORIZED,
            // Out of quota and rate limited answer the same way: wait, then try.
            Self::Quota { .. } | Self::RateLimit { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::AntiBot => StatusCode::FORBIDDEN,
            // Both mean "the other side broke", which is what a gateway error is.
            Self::Upstream { .. } | Self::Transport { .. } => StatusCode::BAD_GATEWAY,
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
        }
    }

    /// OpenAI error `type`, which is what client libraries switch on.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::BadRequest { .. } => "invalid_request_error",
            Self::NoAccount { .. } | Self::Congestion { .. } | Self::KillSwitch { .. } => {
                "service_unavailable"
            }
            Self::Auth { .. } => "authentication_error",
            Self::Quota { .. } | Self::RateLimit { .. } => "rate_limit_error",
            Self::AntiBot => "permission_error",
            Self::Upstream { .. } | Self::Transport { .. } | Self::Timeout => "upstream_error",
        }
    }

    /// Stable machine-readable code.
    #[must_use]
    pub fn code_name(&self) -> &'static str {
        match self {
            Self::BadRequest { code, .. } => code,
            Self::NoAccount { .. } => "no_account",
            Self::KillSwitch { .. } => "kill_switch_blocked",
            Self::Auth { .. } => "upstream_auth_failed",
            Self::Quota { .. } => "upstream_quota_exhausted",
            Self::RateLimit { .. } => "upstream_rate_limited",
            Self::Congestion { .. } => "upstream_congested",
            Self::AntiBot => "upstream_antibot",
            Self::Upstream { .. } => "upstream_error",
            Self::Transport { .. } => "upstream_transport",
            Self::Timeout => "upstream_timeout",
        }
    }

    /// Client-facing message. Never includes a cookie or an upstream body that
    /// could echo one back.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::BadRequest { message, .. } => message.clone(),
            Self::NoAccount { detail } => format!("no usable grok account: {detail}"),
            Self::KillSwitch { detail } => detail.clone(),
            Self::Auth { account } => format!(
                "grok account {account} was rejected by the site; import a fresh cookie for it"
            ),
            Self::Quota { account } => {
                format!("grok account {account} has no quota left on the site")
            }
            Self::RateLimit { retry_after } => match retry_after {
                Some(wait) => format!("grok.com asked to retry in {}s", wait.as_secs().max(1)),
                None => "grok.com is rate limiting this account".to_string(),
            },
            Self::Congestion { retry_after } => {
                let wait = retry_after.map_or(0, |w| w.as_secs().max(1));
                if wait > 0 {
                    format!(
                        "grok.com is under global load (free tier is deprioritised); retry in {wait}s"
                    )
                } else {
                    "grok.com is under global load (free tier is deprioritised); retry later"
                        .to_string()
                }
            }
            Self::AntiBot => {
                "grok.com rejected the request as automated; the account's browser profile or \
                 egress does not match its session"
                    .to_string()
            }
            Self::Upstream { message, code } => match code {
                Some(code) => format!("grok.com error {code}: {message}"),
                None => format!("grok.com error: {message}"),
            },
            Self::Transport { detail } => format!("could not reach grok.com: {detail}"),
            Self::Timeout => "grok.com did not finish the response in time".to_string(),
        }
    }
}

impl std::fmt::Display for GrokError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for GrokError {}

impl IntoResponse for GrokError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = ErrorResponse::new(self.kind_name(), Some(self.code_name()), self.message());
        let mut response = (status, Json(body)).into_response();
        if let GrokError::RateLimit {
            retry_after: Some(wait),
        }
        | GrokError::Congestion {
            retry_after: Some(wait),
        } = self
        {
            let seconds = wait.as_secs().max(1).to_string();
            if let Ok(value) = HeaderValue::from_str(&seconds) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_and_antibot_are_not_retryable() {
        assert!(
            !GrokError::Auth {
                account: "a".into()
            }
            .is_retryable()
        );
        assert!(!GrokError::AntiBot.is_retryable());
        assert!(
            !GrokError::Quota {
                account: "a".into()
            }
            .is_retryable()
        );
    }

    #[test]
    fn transport_rate_limit_and_5xx_are_retryable() {
        assert!(GrokError::Timeout.is_retryable());
        assert!(
            GrokError::Transport {
                detail: "eof".into()
            }
            .is_retryable()
        );
        assert!(GrokError::RateLimit { retry_after: None }.is_retryable());
        assert!(
            GrokError::Upstream {
                message: "boom".into(),
                code: Some(502)
            }
            .is_retryable()
        );
        assert!(
            !GrokError::Upstream {
                message: "no".into(),
                code: Some(400)
            }
            .is_retryable()
        );
    }

    #[test]
    fn statuses_do_not_collapse_into_500() {
        assert_eq!(
            GrokError::Auth {
                account: "a".into()
            }
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(GrokError::AntiBot.status(), StatusCode::FORBIDDEN);
        assert_eq!(GrokError::Timeout.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(
            GrokError::RateLimit { retry_after: None }.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn messages_never_leak_account_secrets() {
        let message = GrokError::Auth {
            account: "acc-1".into(),
        }
        .message();
        assert!(message.contains("acc-1"));
        assert!(!message.to_lowercase().contains("sso="));
    }
}
