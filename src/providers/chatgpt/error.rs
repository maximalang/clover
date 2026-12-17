//! What can go wrong on the chatgpt.com leaf, and what the caller is told.
//!
//! The rule from the other leaves holds here: an account problem and a site problem
//! are different answers. A dead cookie is `401` and the caller retries with another
//! account; a congested site is `503` and nothing about the account is at fault.

use std::time::Duration;

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

/// Everything this leaf can fail with.
#[derive(Debug, Clone)]
pub enum ChatgptError {
    /// The request, not the site, is wrong.
    BadRequest { detail: String },
    /// No account is configured, so no round trip is worth making.
    NoAccount { detail: String },
    /// The kill-switch is on for this leaf and no eligible account has an egress
    /// proxy: refused here rather than sent out from the host's own address.
    KillSwitch { detail: String },
    /// The cookie is dead or the session token is refused.
    Unauthorized { detail: String },
    /// The access token was refused on the turn itself. The wire drops the cached
    /// token and does the handshake once more before calling the cookie dead, so
    /// this never reaches a client: it is the internal half of that retry.
    SessionRefused { detail: String },
    /// Local admission refused a turn before it was submitted.
    Capacity { wait: Duration },
    /// The site asked us to slow down, with its own wait when it says so.
    RateLimit { retry_after: Option<Duration> },
    /// The site is under load for everyone.
    Congestion { retry_after: Option<Duration> },
    /// The challenge changed in a way this build cannot answer.
    Challenge { detail: String },
    /// The site answered something we did not understand.
    Protocol { detail: String },
    /// Transport, TLS, DNS, proxy.
    Upstream { detail: String },
}

impl ChatgptError {
    /// Is retrying the same request plausibly useful?
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Capacity { .. }
                | Self::RateLimit { .. }
                | Self::Congestion { .. }
                | Self::Upstream { .. }
                | Self::Challenge { .. }
        )
    }

    /// The HTTP status this leaf answers with.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest { .. } => StatusCode::BAD_REQUEST,
            // A site that is busy, a challenge we cannot answer, and no account at all
            // are all "not now, and not the caller's fault".
            Self::NoAccount { .. }
            | Self::KillSwitch { .. }
            | Self::Congestion { .. }
            | Self::Challenge { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::Unauthorized { .. } | Self::SessionRefused { .. } => StatusCode::UNAUTHORIZED,
            Self::Capacity { .. } | Self::RateLimit { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::Protocol { .. } | Self::Upstream { .. } => StatusCode::BAD_GATEWAY,
        }
    }

    /// The OpenAI-shaped `code`, for a client that switches on it.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest { .. } => "invalid_request",
            Self::NoAccount { .. } => "no_account",
            Self::KillSwitch { .. } => "kill_switch_blocked",
            Self::Unauthorized { .. } => "invalid_account",
            Self::SessionRefused { .. } => "session_refused",
            Self::Capacity { .. } => "account_cooldown",
            Self::RateLimit { .. } => "upstream_rate_limited",
            Self::Congestion { .. } => "upstream_congested",
            Self::Challenge { .. } => "challenge_unsupported",
            Self::Protocol { .. } => "upstream_protocol",
            Self::Upstream { .. } => "upstream_unavailable",
        }
    }

    /// The message. Never carries a cookie or a token.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::BadRequest { detail }
            | Self::NoAccount { detail }
            | Self::KillSwitch { detail }
            | Self::SessionRefused { detail } => detail.clone(),
            Self::Unauthorized { detail } => {
                format!(
                    "chatgpt account refused: {detail}; refresh the cookie with POST /api/accounts"
                )
            }
            Self::Capacity { wait } => format!("No eligible slot; retry in {}s", wait.as_secs()),
            Self::RateLimit { retry_after } => match retry_after {
                Some(wait) => format!("chatgpt.com asked to retry in {}s", wait.as_secs().max(1)),
                None => "chatgpt.com asked to retry later".to_string(),
            },
            Self::Congestion { retry_after } => match retry_after {
                Some(wait) => format!(
                    "chatgpt.com is under load for every account; retry in {}s",
                    wait.as_secs().max(1)
                ),
                None => "chatgpt.com is under load for every account; retry later".to_string(),
            },
            Self::Challenge { detail } | Self::Protocol { detail } | Self::Upstream { detail } => {
                detail.clone()
            }
        }
    }
}

impl IntoResponse for ChatgptError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = json!({
            "error": {
                "message": self.message(),
                "type": "chatgpt_error",
                "code": self.code(),
            }
        });
        let mut response = (status, Json(body)).into_response();
        let wait = match &self {
            ChatgptError::Capacity { wait } => Some(*wait),
            ChatgptError::RateLimit { retry_after } | ChatgptError::Congestion { retry_after } => {
                *retry_after
            }
            _ => None,
        };
        if let Some(wait) = wait
            && let Ok(value) = header::HeaderValue::from_str(&wait.as_secs().max(1).to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_capacity_has_a_retry_header_but_does_not_blame_the_site() {
        let error = ChatgptError::Capacity {
            wait: Duration::from_secs(2),
        };
        assert_eq!(error.code(), "account_cooldown");
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
    }

    #[test]
    fn a_dead_cookie_and_a_busy_site_are_different_answers() {
        let dead = ChatgptError::Unauthorized {
            detail: "no session".into(),
        };
        let busy = ChatgptError::Congestion { retry_after: None };
        assert_eq!(dead.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!dead.is_retryable(), "another account, not another try");
        assert!(busy.is_retryable(), "site load is worth retrying");
    }

    #[test]
    fn the_message_never_invents_a_token() {
        let error = ChatgptError::Unauthorized {
            detail: "cookie expired".into(),
        };
        let text = error.message();
        assert!(text.contains("cookie expired"), "{text}");
        assert!(text.contains("POST /api/accounts"), "{text}");
    }
}
