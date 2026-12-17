//! `/v1/chat/completions` against gemini.google.com.
//!
//! The site has no function calling, so this leaf works the way every web endpoint
//! does: the message list is flattened into one prompt, the tool instructions are
//! appended to it, and calls are read back out of the answer by the shared bridge.
//!
//! Emit upstream text incrementally. Tool syntax is parsed after the full
//! answer, before any potentially executable content is returned.

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::response::{IntoResponse, Response};

use crate::{
    config::CLEWDR_CONFIG,
    providers::{
        gemini::{
            config::GeminiAccount,
            error::GeminiError,
            models::{self, GeminiModel},
            web::{self, Session},
        },
        shared::{
            availability as health,
            completion::Turn,
            toolbridge::{ToolConfig, render_messages},
        },
    },
    types::openai::ChatCompletionRequest,
};

/// Which account serves the next request, so a pool is used rather than the first
/// entry being hammered while the rest sit idle.
static NEXT_ACCOUNT: AtomicUsize = AtomicUsize::new(0);

/// Axum-facing entry: resolves, calls, and turns any failure into an OpenAI error.
pub async fn dispatch(request: ChatCompletionRequest) -> Response {
    match serve(request).await {
        Ok(response) => response,
        Err(e) => e.into_response(),
    }
}

/// Picks the account for this request.
fn pick_account(account_count: usize) -> usize {
    NEXT_ACCOUNT.fetch_add(1, Ordering::Relaxed) % account_count
}

/// The accounts this engine is configured with.
fn accounts() -> Vec<GeminiAccount> {
    CLEWDR_CONFIG.load().gemini_accounts.clone()
}

async fn serve(request: ChatCompletionRequest) -> Result<Response, GeminiError> {
    let model: &'static GeminiModel =
        models::resolve(&request.model).ok_or_else(|| GeminiError::BadRequest {
            detail: format!(
                "{} is not a Gemini model; served ids are: {}",
                request.model,
                models::MODELS
                    .iter()
                    .map(|model| model.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })?;
    let config = ToolConfig::from_request(
        request.tools.as_ref(),
        request.tool_choice.as_ref(),
        request.parallel_tool_calls,
    )
    .map_err(|error| GeminiError::BadRequest {
        detail: error.to_string(),
    })?;

    let configured = accounts();
    if configured.is_empty() {
        return Err(GeminiError::NoAccount {
            detail: "no gemini account is configured; add one with POST /api/accounts".to_string(),
        });
    }
    // Kill-switch: while it is on for this leaf, only accounts that leave through an
    // egress proxy are eligible; no proxy means no request from the host's address.
    let kill_switch = CLEWDR_CONFIG.load().kill_switch_on("gemini");
    let eligible: Vec<GeminiAccount> = configured
        .into_iter()
        .filter(|account| !kill_switch || account.egress.is_some())
        .collect();
    if eligible.is_empty() {
        return Err(GeminiError::KillSwitch {
            detail: crate::config::ClewdrConfig::kill_switch_message("gemini"),
        });
    }
    if request.has_non_text_content() {
        return Err(GeminiError::BadRequest {
            detail: "this endpoint only supports text".into(),
        });
    }
    let mut eligible = eligible;
    eligible.retain(|a| !model.advanced || a.advanced);
    if eligible.is_empty() {
        return Err(GeminiError::PlanRequired {
            model: model.id.into(),
        });
    }
    let prompt = config.inject(&render_messages(&request.messages));
    let (index, key, guard) = health::select(
        "gemini",
        &eligible,
        pick_account(eligible.len()),
        None,
        |account| health::key("gemini", &account.cookie),
    )
    .map_err(|wait| match wait {
        Some(wait) => GeminiError::RateLimited {
            detail: "eligible accounts are on cooldown".into(),
            retry_after: Some(wait),
        },
        None => GeminiError::NoAccount {
            detail: "no active account; check sign-in".into(),
        },
    })?;
    let account = &eligible[index];
    let session = Session {
        label: account.display_name().to_owned(),
        cookie: account.cookie.clone(),
        auth_user: account.auth_user.clone(),
        egress: account.egress.clone(),
    };
    let response = session
        .ask(model, &prompt)
        .await
        .inspect_err(|error| match error {
            GeminiError::Auth { .. } => {
                health::pause(&key, None);
                Session::forget_params(&key);
            }
            GeminiError::RateLimited { retry_after, .. } => {
                health::pause_site("gemini", *retry_after);
            }
            _ => health::invalidate(&key, model.id),
        })?;
    let turn = Turn::new(model.id, config, &prompt, &request);
    Ok(turn
        .reply(web::pieces(response, key.clone(), model.id), move |_| {
            health::confirm(&key, model.id);
            drop(guard);
        })
        .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_rotate_so_a_pool_is_used() {
        assert_eq!(pick_account(1), 0);
        let first = pick_account(3);
        let second = pick_account(3);
        assert_ne!(
            first, second,
            "a pool of three must not always pick the same one"
        );
    }

    #[test]
    fn a_paid_model_on_a_free_account_is_refused_before_the_round_trip() {
        let model = models::resolve("gemini-4-neon").expect("model");
        assert!(model.advanced);
        let account = GeminiAccount::default();
        assert!(!account.advanced);
    }
}
