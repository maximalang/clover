//! Liveness and readiness in one place.
//!
//! The engine is a gateway in front of several sites, so "is it up?" is two
//! questions: is the process answering, and does it have an account that can
//! actually serve the model a caller is about to ask for? A monitor that only
//! checks the socket cannot tell those apart, and a pool with every account
//! exhausted answers every request with `429` while looking perfectly healthy.
//!
//! `/healthz` is public on purpose: it carries no secrets, only counts and
//! labels, so an uptime check does not need the admin password.

use axum::{Json, extract::State};
use serde_json::{Value, json};

use crate::{config::CLEWDR_CONFIG, services::cookie_pool::CookiePool};

/// Health of every leaf.
pub async fn api_health(State(pool): State<CookiePool>) -> Json<Value> {
    let snapshot = pool.snapshot();
    let usable_claude = snapshot.cookies.len();
    let wasted_claude = snapshot.wasted.len();

    let config = CLEWDR_CONFIG.load();
    let grok: Vec<String> = config
        .grok_accounts
        .iter()
        .map(|account| account.display_name().to_string())
        .collect();
    let gemini: Vec<String> = config
        .gemini_accounts
        .iter()
        .map(|account| account.display_name().to_string())
        .collect();
    let chatgpt: Vec<String> = config
        .chatgpt_accounts
        .iter()
        .map(|account| account.display_name().to_string())
        .collect();
    drop(config);

    // Degraded means "answering, but at least one leaf has nothing to answer
    // with". That is the state worth alerting on: the process is fine, the pool
    // is not.
    let claude_ready = usable_claude > 0;
    let grok_ready = !grok.is_empty();

    Json(json!({
        "status": if claude_ready && grok_ready { "ok" } else { "degraded" },
        "version": env!("CARGO_PKG_VERSION"),
        "leaves": {
            "claude": {
                "ready": claude_ready,
                "accounts": usable_claude,
                "wasted": wasted_claude,
            },
            "grok": {
                "ready": grok_ready,
                "accounts": grok.len(),
                "labels": grok,
            },
            "gemini": {
                "ready": !gemini.is_empty(),
                "accounts": gemini.len(),
                "labels": gemini,
            },
            "chatgpt": {
                "ready": !chatgpt.is_empty(),
                "accounts": chatgpt.len(),
                "labels": chatgpt,
            },
        },
    }))
}
