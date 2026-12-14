//! What can go wrong in the Gemini leaf, in OpenAI shapes.
//!
//! The crate beneath has its own error enum; the point of this file is that the
//! HTTP layer never sees it, so swapping the crate for a port onto `wreq` does not
//! touch a single status code.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use gemini_chat_api::Error as UpstreamError;

use crate::types::openai::ErrorResponse;

/// A failure in the Gemini leaf.
#[derive(Debug)]
pub enum GeminiError {
    /// No account is configured, or none can serve this model.
    NoAccount {
        /// Why, in a sentence a client can act on.
        detail: String,
    },
    /// The account's cookies are dead.
    Auth {
        /// Which account, by label only.
        account: String,
    },
    /// The request itself cannot be served — a bad tool surface, for instance.
    BadRequest {
        /// What is wrong with it.
        detail: String,
    },
    /// The model needs a paid plan.
    PlanRequired {
        /// What was asked for.
        model: String,
    },
    /// The site answered something we cannot read.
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
            Self::Upstream { .. } => "upstream_error",
        }
    }

    /// OpenAI `code`.
    #[must_use]
    pub fn code_name(&self) -> &'static str {
        match self {
            Self::NoAccount { .. } => "no_account",
            Self::Auth { .. } => "account_auth",
            Self::PlanRequired { .. } => "plan_required",
            Self::BadRequest { .. } => "invalid_request",
            Self::Upstream { .. } => "upstream_error",
        }
    }
}

impl std::fmt::Display for GeminiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoAccount { detail } | Self::BadRequest { detail } => write!(f, "{detail}"),
            Self::Auth { account } => write!(
                f,
                "gemini account {account} is signed out; paste a fresh __Secure-1PSID"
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

impl From<UpstreamError> for GeminiError {
    fn from(error: UpstreamError) -> Self {
        match error {
            UpstreamError::Authentication(detail) | UpstreamError::Cookie(detail) => {
                Self::Auth { account: detail }
            }
            other => {
                let detail = other.to_string();
                // A signed-out session is served the anonymous page, which has no
                // `SNlM0e` token — the crate then reports a parse error. Retrying
                // that as an upstream fault would tell the person the site is down
                // when the truth is "your cookie expired, paste a new one".
                if detail.contains("SNlM0e") {
                    Self::Auth { account: "expired session".to_string() }
                } else {
                    Self::Upstream { detail }
                }
            }
        }
    }
}

impl IntoResponse for GeminiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = ErrorResponse::new(self.kind_name(), Some(self.code_name()), self.to_string());
        (status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_failures_are_not_reported_as_upstream_failures() {
        // A dead cookie is the account's problem and a 401; a strange reply is ours
        // and a 502. Collapsing them makes a client retry a request that cannot work.
        let dead: GeminiError = UpstreamError::Authentication("expired".into()).into();
        assert_eq!(dead.status(), StatusCode::UNAUTHORIZED);
        let odd: GeminiError = UpstreamError::Parse("odd".into()).into();
        assert_eq!(odd.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn a_paid_model_says_so_before_the_round_trip() {
        let error = GeminiError::PlanRequired { model: "gemini-2.5-exp-advanced".into() };
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(error.to_string().contains("paid Google plan"), "{error}");
    }

    #[test]
    fn a_page_without_the_token_is_a_signed_out_cookie_not_a_site_fault() {
        let error: GeminiError =
            UpstreamError::Parse("Parse error: SNlM0e not found".into()).into();
        assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
        assert!(error.to_string().contains("signed out"), "{error}");
    }

    #[test]
    fn messages_never_carry_cookie_material() {
        let error = GeminiError::Auth { account: "g1".into() };
        let text = error.to_string();
        assert!(text.contains("g1"), "{text}");
        assert!(!text.contains("PSID="), "{text}");
    }
}
