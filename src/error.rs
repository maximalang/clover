use std::fmt::Display;

use anthropic_wire::{ContentBlock, Message, Role};
use axum::{
    Json,
    extract::rejection::{JsonRejection, PathRejection, QueryRejection},
    response::IntoResponse,
};
use chrono::Utc;
use colored::Colorize;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use snafu::Location;
use strum::IntoStaticStr;
use tokio::sync::oneshot;
use tracing::debug;
use wreq::{Response, StatusCode, header::InvalidHeaderValue};

use crate::config::Reason;

#[derive(Debug, IntoStaticStr, snafu::Snafu)]
#[snafu(visibility(pub(crate)))]
#[strum(serialize_all = "snake_case")]
pub enum ClewdrError {
    #[snafu(display("HTTP error: {}, at: {}", source, loc))]
    #[snafu(context(false))]
    HttpError {
        #[snafu(implicit)]
        loc: Location,
        source: http::Error,
    },
    #[snafu(display("Error requesting token: {}, at: {}", msg, loc))]
    RequestTokenError {
        #[snafu(implicit)]
        loc: Location,
        msg: String,
    },
    #[snafu(display("URL parse error: {}, at: {}", source, loc))]
    UrlError {
        #[snafu(implicit)]
        loc: Location,
        url: String,
        source: url::ParseError,
    },
    #[snafu(display("Parse cookie error: {}, at: {}", msg, loc))]
    ParseCookieError {
        #[snafu(implicit)]
        loc: Location,
        msg: &'static str,
    },
    #[snafu(display("Invalid URI: {}", uri))]
    InvalidUri {
        uri: String,
        source: http::uri::InvalidUri,
    },
    #[snafu(display("Empty choices"))]
    EmptyChoices,
    #[snafu(display("JSON error: {}", source))]
    #[snafu(context(false))]
    JsonError { source: serde_json::Error },
    #[snafu(transparent)]
    PathRejection { source: PathRejection },
    #[snafu(transparent)]
    QueryRejection { source: QueryRejection },
    #[snafu(display("Test Message"))]
    TestMessage,
    #[snafu(display("FmtError: {}", source))]
    #[snafu(context(false))]
    FmtError {
        #[snafu(implicit)]
        loc: Location,
        source: std::fmt::Error,
    },
    #[snafu(display("Invalid header value: {}", source))]
    #[snafu(context(false))]
    InvalidHeaderValue { source: InvalidHeaderValue },
    #[snafu(display("Bad request: {}", msg))]
    BadRequest { msg: &'static str },
    #[snafu(display("{}", detail))]
    KillSwitch { detail: String },
    #[snafu(display("Retries exceeded"))]
    TooManyRetries,
    #[snafu(display("EventSource error: {}", source))]
    #[snafu(context(false))]
    EventSourceAxumError {
        source: eventsource_stream::EventStreamError<axum::Error>,
    },
    #[snafu(context(false))]
    EventSourceRquestError {
        source: eventsource_stream::EventStreamError<wreq::Error>,
    },
    #[snafu(display("Asset Error: {}", msg))]
    AssetError { msg: String },
    #[snafu(display("Invalid version: {}", version))]
    InvalidVersion { version: String },
    #[snafu(display("ParseInt error: {}", source))]
    #[snafu(context(false))]
    ParseIntError { source: std::num::ParseIntError },
    #[snafu(display("Cookie dispatch error: {}", source))]
    #[snafu(context(false))]
    CookieDispatchError { source: oneshot::error::RecvError },
    #[snafu(display("No cookie available"))]
    NoCookieAvailable,
    #[snafu(display("Invalid Cookie: {}", reason))]
    #[snafu(context(false))]
    InvalidCookie {
        #[snafu(source)]
        reason: Reason,
    },
    #[snafu(display("Failed to parse TOML: {}", source))]
    #[snafu(context(false))]
    TomlDeError { source: toml::de::Error },
    #[snafu(transparent)]
    TomlSeError { source: toml::ser::Error },
    #[snafu(transparent)]
    JsonRejection { source: JsonRejection },
    #[snafu(display("Rquest error: {}, source: {}", msg, source))]
    WreqError {
        msg: &'static str,
        source: wreq::Error,
    },
    #[snafu(display("UTF-8 error: {}", source))]
    #[snafu(context(false))]
    UTF8Error {
        #[snafu(implicit)]
        loc: Location,
        source: std::string::FromUtf8Error,
    },
    #[snafu(display("Http error: code: {}, body: {}", code.to_string().red(), inner.to_string()))]
    ClaudeHttpError {
        code: StatusCode,
        inner: ClaudeErrorBody,
    },
    #[snafu(display("Unexpected None: {}", msg))]
    UnexpectedNone { msg: &'static str },
    #[snafu(display("IO error: {}", source))]
    #[snafu(context(false))]
    IoError {
        #[snafu(implicit)]
        loc: Location,
        source: std::io::Error,
    },
    #[snafu(display("{}", msg))]
    PathNotFound { msg: String },
    #[snafu(display("Invalid timestamp: {}", timestamp))]
    TimestampError { timestamp: i64 },
    #[snafu(display("Key/Password Invalid"))]
    InvalidAuth,
    #[snafu(whatever, display("{}: {}", message, source.as_ref().map_or_else(|| "Unknown error".into(), std::string::ToString::to_string)))]
    Whatever {
        message: String,
        #[snafu(source(from(Box<dyn std::error::Error + Send>, Some)))]
        source: Option<Box<dyn std::error::Error + Send>>,
    },
}

impl IntoResponse for ClewdrError {
    fn into_response(self) -> axum::response::Response {
        let (status, msg) = match self {
            ClewdrError::UrlError {
                loc,
                source,
                ref url,
            } => (
                StatusCode::BAD_REQUEST,
                json!(format!("{}: {} (URL: {})", loc, source, url)),
            ),
            ClewdrError::PathRejection { ref source } => {
                (source.status(), json!(source.body_text()))
            }
            ClewdrError::QueryRejection { ref source } => {
                (source.status(), json!(source.body_text()))
            }
            ClewdrError::ClaudeHttpError { code, inner } => {
                return (code, Json(ClaudeError { error: inner })).into_response();
            }
            ClewdrError::TestMessage => {
                return (
                    StatusCode::OK,
                    Json(Message::new_blocks(
                        Role::Assistant,
                        vec![ContentBlock::text(
                            "Claude Reverse Proxy is working, please send a real message.",
                        )],
                    )),
                )
                    .into_response();
            }
            ClewdrError::JsonRejection { ref source } => {
                (source.status(), json!(source.body_text()))
            }
            ClewdrError::NoCookieAvailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!("No usable Claude account"),
            ),
            ClewdrError::InvalidCookie {
                reason: Reason::TooManyRequest(ts) | Reason::Restricted(ts),
            } => {
                let seconds = ts.saturating_sub(Utc::now().timestamp()).max(1);
                let mut response=(StatusCode::TOO_MANY_REQUESTS,Json(json!({"error":{"type":"rate_limit_error","message":"Claude account on cooldown"}}))).into_response();
                if let Ok(value) = seconds.to_string().parse() {
                    response
                        .headers_mut()
                        .insert(http::header::RETRY_AFTER, value);
                }
                return response;
            }
            ClewdrError::InvalidCookie {
                reason: Reason::Null | Reason::Disabled,
            } => (
                StatusCode::FORBIDDEN,
                json!("Claude requires sign-in or verification"),
            ),
            ClewdrError::TooManyRetries => (StatusCode::GATEWAY_TIMEOUT, json!(self.to_string())),
            ClewdrError::KillSwitch { .. } => {
                (StatusCode::SERVICE_UNAVAILABLE, json!(self.to_string()))
            }
            ClewdrError::PathNotFound { .. } => (StatusCode::NOT_FOUND, json!(self.to_string())),
            ClewdrError::InvalidAuth => (StatusCode::UNAUTHORIZED, json!(self.to_string())),
            ClewdrError::ParseCookieError { .. }
            | ClewdrError::InvalidUri { .. }
            | ClewdrError::InvalidCookie { .. }
            | ClewdrError::BadRequest { .. }
            | ClewdrError::InvalidHeaderValue { .. } => {
                (StatusCode::BAD_REQUEST, json!(self.to_string()))
            }
            ClewdrError::EmptyChoices => (StatusCode::NO_CONTENT, json!(self.to_string())),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, json!(self.to_string())),
        };
        let err = ClaudeError {
            error: ClaudeErrorBody {
                message: msg,
                r#type: <&str>::from(self).into(),
                code: Some(status.as_u16()),
            },
        };
        (status, Json(err)).into_response()
    }
}

/// HTTP error response
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ClaudeError {
    pub error: ClaudeErrorBody,
}

/// Inner HTTP error response
#[derive(Debug, Serialize, Clone)]
pub struct ClaudeErrorBody {
    pub message: Value,
    pub r#type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<u16>,
}

/// Raw Inner HTTP error response
#[derive(Debug, Deserialize)]
struct RawBody {
    pub message: String,
    pub r#type: String,
}

impl<'de> Deserialize<'de> for ClaudeErrorBody {
    /// when message is a json string, try parse it as a object
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawBody::deserialize(deserializer)?;
        if let Ok(message) = serde_json::from_str::<Value>(&raw.message) {
            return Ok(ClaudeErrorBody {
                message,
                r#type: raw.r#type,
                code: None,
            });
        }
        Ok(ClaudeErrorBody {
            message: json!(raw.message),
            r#type: raw.r#type,
            code: None,
        })
    }
}

impl Display for ClaudeErrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        serde_json::to_string_pretty(self)
            .map_err(|_| std::fmt::Error)?
            .fmt(f)
    }
}

pub trait CheckClaudeErr
where
    Self: Sized,
{
    fn check_claude(self) -> impl Future<Output = Result<Self, ClewdrError>>;
}

impl CheckClaudeErr for Response {
    /// Checks response from Claude Web API for errors
    /// Validates HTTP status codes and parses error messages from responses
    ///
    /// # Arguments
    /// * `res` - The HTTP response to check
    ///
    /// # Returns
    /// * `Ok(Response)` if the request was successful
    /// * `Err(ClewdrError)` if the request failed, with details about the failure
    async fn check_claude(self) -> Result<Self, ClewdrError> {
        const OAUTH_403_PHRASE: &str =
            "oauth authentication is currently not allowed for this organization";

        let status = self.status();
        if status.is_success() {
            return Ok(self);
        }
        debug!("Error response status: {}", status);
        if status == 302 {
            // blocked by cloudflare
            let error = ClaudeErrorBody {
                message: json!("Blocked, check your IP address"),
                r#type: "error".to_string(),
                code: Some(status.as_u16()),
            };
            return Err(ClewdrError::ClaudeHttpError {
                code: status,
                inner: error,
            });
        }
        if status == 401 {
            return Err(claude_denied(StatusCode::UNAUTHORIZED));
        }
        if status == 429 {
            return Err(claude_wait(self).await);
        }
        let text = match self.text().await {
            Ok(text) => text,
            Err(err) => {
                let error = ClaudeErrorBody {
                    message: json!(err.to_string()),
                    r#type: "error_get_error_body".to_string(),
                    code: Some(status.as_u16()),
                };
                return Err(ClewdrError::ClaudeHttpError {
                    code: status,
                    inner: error,
                });
            }
        };
        if status == 403 {
            // Never proxy a verification page or its query parameters.
            if text.to_ascii_lowercase().contains(OAUTH_403_PHRASE)
                || text.contains("portal.anthropic.com/verify")
            {
                return Err(Reason::Null.into());
            }
            return Err(claude_denied(StatusCode::FORBIDDEN));
        }
        let Ok(err) = serde_json::from_str::<ClaudeError>(&text) else {
            let error = ClaudeErrorBody {
                message: format!("Unknown error: {text}").into(),
                r#type: "error_parse_error_body".to_string(),
                code: Some(status.as_u16()),
            };
            return Err(ClewdrError::ClaudeHttpError {
                code: status,
                inner: error,
            });
        };
        if status == 400 && err.error.message == json!("This organization has been disabled.") {
            // account disabled
            return Err(Reason::Disabled.into());
        }
        let inner_error = err.error;
        Err(ClewdrError::ClaudeHttpError {
            code: status,
            inner: inner_error,
        })
    }
}
fn claude_denied(code: StatusCode) -> ClewdrError {
    let (kind, message) = if code == StatusCode::UNAUTHORIZED {
        ("authentication_error", "Claude requires sign-in")
    } else {
        ("permission_error", "Claude denied access")
    };
    ClewdrError::ClaudeHttpError {
        code,
        inner: ClaudeErrorBody {
            message: json!(message),
            r#type: kind.into(),
            code: Some(code.as_u16()),
        },
    }
}

pub(crate) const CLAUDE_LIMIT_FRAME: &str =
    r#"{"type":"error","error":{"type":"rate_limit_error","message":"Claude is on cooldown"}}"#;

/// Retire or cool the account *before* yielding the terminal frame. Clients
/// can drop the stream immediately; upstream verification details stay local.
pub(crate) fn claude_terminal_frame(
    data: &str,
    pool: &crate::services::cookie_pool::CookiePool,
    cookie: Option<&crate::config::CookieStatus>,
) -> Option<&'static str> {
    let (reason, frame) = match claude_stream_error(data)? {
        ClewdrError::InvalidCookie {
            reason: reason @ Reason::TooManyRequest(_),
        } => (reason, CLAUDE_LIMIT_FRAME),
        ClewdrError::ClaudeHttpError {
            code: StatusCode::UNAUTHORIZED,
            ..
        } => (
            Reason::Null,
            r#"{"type":"error","error":{"type":"authentication_error","message":"Claude requires sign-in"}}"#,
        ),
        error => {
            let reason = match error {
                ClewdrError::InvalidCookie { reason } => reason,
                ClewdrError::ClaudeHttpError {
                    code: StatusCode::FORBIDDEN,
                    ..
                } => Reason::Restricted(Utc::now().timestamp() + 60),
                _ => return None,
            };
            (
                reason,
                r#"{"type":"error","error":{"type":"permission_error","message":"Claude denied access"}}"#,
            )
        }
    };
    if let Some(cookie) = cookie {
        pool.return_cookie(cookie.clone(), Some(reason));
    }
    Some(frame)
}

/// Only an upstream error envelope, never completion text, can set a pause.
pub(crate) fn claude_stream_error(data: &str) -> Option<ClewdrError> {
    if !data.contains("\"error\"") {
        return None;
    }
    let event: Value = serde_json::from_str(data).ok()?;
    let error = event.get("error")?;
    if error["type"] == "authentication_error" || error["code"] == 401 {
        return Some(claude_denied(StatusCode::UNAUTHORIZED));
    }
    if error["type"] == "permission_error" || error["code"] == 403 {
        let verify = error["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("portal.anthropic.com/verify"));
        return Some(if verify {
            Reason::Null.into()
        } else {
            claude_denied(StatusCode::FORBIDDEN)
        });
    }
    if error["type"] != "rate_limit_error" && error["code"] != 429 {
        return None;
    }
    let seconds = error["retry_after"].as_u64().unwrap_or(60).max(1);
    crate::providers::shared::availability::pause_site(
        "claude",
        Some(std::time::Duration::from_secs(seconds)),
    );
    let until = Utc::now()
        .timestamp()
        .saturating_add(i64::try_from(seconds).unwrap_or(i64::MAX));
    Some(ClewdrError::InvalidCookie {
        reason: Reason::TooManyRequest(until),
    })
}

async fn claude_wait(response: wreq::Response) -> ClewdrError {
    let retry = crate::providers::shared::availability::retry_after(response.headers());
    let reset_header = response
        .headers()
        .get("anthropic-ratelimit-unified-reset")
        .cloned();
    let now = Utc::now().timestamp();
    let header = reset_header
        .as_ref()
        .and_then(|h| h.to_str().ok()?.parse::<i64>().ok());
    let delay = retry.map(|d| now.saturating_add(i64::try_from(d.as_secs()).unwrap_or(i64::MAX)));
    let body = response
        .json::<ClaudeError>()
        .await
        .ok()
        .and_then(|err| err.error.message["resetsAt"].as_i64());
    // A reset time is a deadline, not proof that this quota is private.
    // Web and Code must both respect the longest upstream wait.
    let until = [delay, header, body]
        .into_iter()
        .flatten()
        .filter(|t| *t > now)
        .max()
        .unwrap_or(now + 60);
    let seconds = u64::try_from(until.saturating_sub(now)).unwrap_or(60);
    crate::providers::shared::availability::pause_site(
        "claude",
        Some(std::time::Duration::from_secs(seconds)),
    );
    ClewdrError::InvalidCookie {
        reason: Reason::TooManyRequest(until),
    }
}
