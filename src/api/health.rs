//! Liveness and readiness in one place.
//!
//! The engine is a gateway in front of several sites, so "is it up?" is two
//! questions: is the process answering, and does it have an account that can
//! actually serve the model a caller is about to ask for? A monitor that only
//! checks the socket cannot tell those apart, and a pool with every account
//! exhausted answers every request with `429` while looking perfectly healthy.
//!
//! `/healthz` is public on purpose: it carries no secrets, only aggregate counts and
//! readiness flags, so an uptime check does not need the admin password.

use axum::{Json, extract::State};
use serde_json::{Value, json};

use crate::{config::CLEWDR_CONFIG, services::cookie_pool::CookiePool};

/// Health of every leaf.
pub async fn api_health(State(pool): State<CookiePool>) -> Json<Value> {
    use crate::providers::{grok, shared::availability as health};
    let config = CLEWDR_CONFIG.load();
    let eligible = |name: &str, proxy: bool, credential: &str| {
        (!config.kill_switch_on(name) || proxy) && health::ready(&health::key(name, credential))
    };
    let claude = pool.status();
    let rows = [
        (
            "claude",
            claude.valid.len() + claude.exhausted.len(),
            (!config.kill_switch_on("claude") || config.wreq_proxy.is_some())
                && !pool.active_keys("claude").is_empty(),
        ),
        (
            "chatgpt",
            config.chatgpt_accounts.len(),
            config
                .chatgpt_accounts
                .iter()
                .any(|a| eligible("chatgpt", a.egress.is_some(), &a.cookie)),
        ),
        (
            "gemini",
            config.gemini_accounts.len(),
            config
                .gemini_accounts
                .iter()
                .any(|a| eligible("gemini", a.egress.is_some(), &a.cookie)),
        ),
        (
            "grok",
            config.grok_accounts.len(),
            !config.disabled_off("grok") && grok::chat::ready_plan().is_some(),
        ),
    ];
    let mut leaves = json!({});
    let mut all = true;
    let mut any = false;
    for (name, count, available) in rows {
        let enabled = !config.disabled_off(name);
        let wait = health::wait_for(name);
        let ready = available && enabled && wait.is_none();
        leaves[name] = json!({"ready":ready,"accounts":count,"enabled":enabled});
        if let Some(wait) = wait {
            leaves[name]["retry_after"] = json!(wait.as_secs());
        }
        if enabled && count > 0 {
            all &= ready;
        }
        any |= ready;
    }
    leaves["claude"]["wasted"] = json!(claude.invalid.len());
    Json(
        json!({"status":if all&&any {"ok"}else{"degraded"},"version":env!("CARGO_PKG_VERSION"),"leaves":leaves}),
    )
}
