//! What can go wrong in a leaf, in OpenAI shapes.
//!
//! The HTTP layer never sees an upstream error type, so changing the wire beneath
//! (a new endpoint, a different cookie) does not touch a single status code.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::types::openai::ErrorResponse;

/// A failure in the Gemini leaf.
#[derive(Debug)]
pub enum GeminiError {
    /// No account is configured.
    NoAccount {
        /// Why, in a sentence a client can act on.
        detail: String,
    },
    /// The kill-switch is on for this leaf and no account has an egress proxy.
    KillSwitch {
        /// Why, in a sentence a client can act on.
        detail: String,
    },
    /// The request itself cannot be served.
    BadRequest {
        /// What is wrong with it.
        detail: String,
    },
    /// The account's cookies are dead.
    Auth {
        /// Which account, by label only.
        account: String,
    },
    /// The model needs a paid plan.
    PlanRequired {
        /// What was asked for.
        model: String,
    },
    /// The site refuses this network: the model is not offered where this host appears
    /// to be. Nothing about the account is wrong, so a new cookie or a retry cannot fix
    /// it, and the message says so instead of sending somebody to paste cookies again.
    RegionBlocked {
        /// The site's own words.
        detail: String,
    },
    /// The account is being throttled by the site.
    RateLimited {
        /// Upstream cooldown.
        retry_after: Option<std::time::Duration>,
        /// What the site said.
        detail: String,
    },
    /// The site answered something we cannot use.
    Upstream {
        /// Message as received, already stripped of anything secret.
        detail: String,
    },
}

impl GeminiError {
    /// The status a client sees.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::NoAccount { .. } | Self::PlanRequired { .. } | Self::BadRequest { .. } => {
                StatusCode::BAD_REQUEST
            }
            Self::Auth { .. } => StatusCode::UNAUTHORIZED,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::RegionBlocked { .. } | Self::KillSwitch { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::Upstream { .. } => StatusCode::BAD_GATEWAY,
        }
    }

    /// OpenAI `type`.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::NoAccount { .. } | Self::PlanRequired { .. } | Self::BadRequest { .. } => {
                "invalid_request_error"
            }
            Self::Auth { .. } => "authentication_error",
            Self::RateLimited { .. } => "rate_limit_error",
            Self::KillSwitch { .. } => "service_unavailable",
            Self::RegionBlocked { .. } | Self::Upstream { .. } => "upstream_error",
        }
    }

    /// OpenAI `code`.
    #[must_use]
    pub fn code_name(&self) -> &'static str {
        match self {
            Self::NoAccount { .. } => "no_account",
            Self::BadRequest { .. } => "invalid_request",
            Self::Auth { .. } => "account_auth",
            Self::PlanRequired { .. } => "plan_required",
            Self::RegionBlocked { .. } => "region_blocked",
            Self::KillSwitch { .. } => "kill_switch_blocked",
            Self::RateLimited { .. } => "rate_limited",
            Self::Upstream { .. } => "upstream_error",
        }
    }
}

impl std::fmt::Display for GeminiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAccount { detail }
            | Self::BadRequest { detail }
            | Self::KillSwitch { detail }
            | Self::RegionBlocked { detail }
            | Self::RateLimited { detail, .. } => write!(f, "{detail}"),
            Self::Auth { account } => write!(
                f,
                "gemini account {account} is signed out; paste its cookies again"
            ),
            Self::PlanRequired { model } => write!(
                f,
                "{model} needs a paid Google plan; the configured accounts are free"
            ),
            Self::Upstream { detail } => write!(f, "gemini upstream: {detail}"),
        }
    }
}

impl std::error::Error for GeminiError {}

impl IntoResponse for GeminiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = ErrorResponse::new(self.kind_name(), Some(self.code_name()), self.to_string());
        let mut response = (status, Json(body)).into_response();
        if let Self::RateLimited {
            retry_after: Some(wait),
            ..
        } = self
        {
            response
                .headers_mut()
                .insert(http::header::RETRY_AFTER, wait.as_secs().into());
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_cookie_is_a_401_and_a_strange_answer_is_a_502() {
        // Collapsing them makes a client retry a request that cannot work.
        assert_eq!(
            GeminiError::Auth {
                account: "g1".into()
            }
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            GeminiError::Upstream {
                detail: "odd".into()
            }
            .status(),
            StatusCode::BAD_GATEWAY
        );
    }

    #[test]
    fn being_throttled_is_429_so_a_client_backs_off() {
        let error = GeminiError::RateLimited {
            detail: "slow down".into(),
            retry_after: None,
        };
        assert_eq!(error.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(error.code_name(), "rate_limited");
    }

    #[test]
    fn a_paid_model_says_so_before_the_round_trip() {
        let error = GeminiError::PlanRequired {
            model: "gemini-4-neon".into(),
        };
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(error.to_string().contains("paid Google plan"), "{error}");
    }

    #[test]
    fn messages_never_carry_cookie_material() {
        let text = GeminiError::Auth {
            account: "g1".into(),
        }
        .to_string();
        assert!(text.contains("g1"), "{text}");
        assert!(!text.contains("PSID="), "{text}");
    }

    #[test]
    fn a_region_block_is_not_reported_as_a_dead_cookie() {
        let error = GeminiError::RegionBlocked {
            detail: "1060".to_string(),
        };
        assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.code_name(), "region_blocked");
        assert!(!error.to_string().contains("signed out"), "{}", error);
    }
}
