//! One call for the clover window: what every leaf has, whether it is on, and
//! what the traffic looks like right now.
//!
//! `GET /api/state` needs the admin password (same layer as `/api/config`). It
//! reuses the account list the accounts API already builds, adds the two switches
//! a person flips from the window (leaf on/off, kill-switch) and the telemetry
//! snapshot, and carries the address + user key an OpenAI-compatible client needs
//! so the window can show them without a second request.
//!
//! The two writers, `POST /api/leaves/{provider}/enabled` and `.../kill`, change
//! exactly one list on a clone of the config, validate it, store it and persist
//! it the same way the accounts API does.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, accounts_value};
use crate::{
    config::{CLEWDR_CONFIG, KILL_SWITCH_PROVIDERS},
    services::{cookie_pool::CookiePool, stats},
};

/// `chatgpt` is how the engine names the leaf; `gpt` is how people type it.
fn canonical(raw: &str) -> Result<String, ApiError> {
    let lower = raw.trim().to_ascii_lowercase();
    let name = if lower == "gpt" {
        "chatgpt"
    } else {
        lower.as_str()
    };
    if KILL_SWITCH_PROVIDERS.contains(&name) {
        Ok(name.to_string())
    } else {
        Err(ApiError::bad_request(format!(
            "unknown provider `{raw}`; expected `claude`, `grok`, `gemini` or `chatgpt`"
        )))
    }
}

fn leaf_state(
    name: &str,
    display: &str,
    accounts: usize,
    labels: &[String],
    enabled: bool,
    kill: bool,
) -> Value {
    let status = if !enabled {
        "off"
    } else if accounts == 0 {
        "empty"
    } else {
        "ok"
    };
    json!({
        "name": name,
        "display": display,
        "accounts": accounts,
        "labels": labels,
        "enabled": enabled,
        "kill": kill,
        "ready": enabled && accounts > 0,
        "status": status,
    })
}

/// Everything the window needs, in one answer.
///
/// # Errors
/// [`ApiError::internal`] cannot happen here today, the signature matches the
/// other handlers so the router can hold them together.
pub async fn api_get_state(State(pool): State<CookiePool>) -> Result<Json<Value>, ApiError> {
    let snapshot = pool.snapshot();
    let config = CLEWDR_CONFIG.load();

    let claude_labels: Vec<String> = snapshot
        .cookies
        .iter()
        .map(|cookie| cookie.cookie.redacted())
        .collect();
    let claude_wasted: Vec<String> = snapshot
        .wasted
        .iter()
        .map(|wasted| wasted.cookie.redacted())
        .collect();
    let grok_labels: Vec<String> = config
        .grok_accounts
        .iter()
        .map(|account| account.display_name().to_string())
        .collect();
    let gemini_labels: Vec<String> = config
        .gemini_accounts
        .iter()
        .map(|account| account.display_name().to_string())
        .collect();
    let chatgpt_labels: Vec<String> = config
        .chatgpt_accounts
        .iter()
        .map(|account| account.display_name().to_string())
        .collect();

    let mut leaves = json!({
        "claude": leaf_state(
            "claude", "claude", snapshot.cookies.len(), &claude_labels,
            !config.disabled_off("claude"), config.kill_switch_on("claude"),
        ),
        "grok": leaf_state(
            "grok", "grok", config.grok_accounts.len(), &grok_labels,
            !config.disabled_off("grok"), config.kill_switch_on("grok"),
        ),
        "gemini": leaf_state(
            "gemini", "gemini", config.gemini_accounts.len(), &gemini_labels,
            !config.disabled_off("gemini"), config.kill_switch_on("gemini"),
        ),
        "chatgpt": leaf_state(
            "chatgpt", "gpt", config.chatgpt_accounts.len(), &chatgpt_labels,
            !config.disabled_off("chatgpt"), config.kill_switch_on("chatgpt"),
        ),
    });

    let readiness = super::health::api_health(State(pool.clone())).await.0;
    for key in ["claude", "grok", "gemini", "chatgpt"] {
        let leaf = &mut leaves[key];
        leaf["ready"] = readiness["leaves"][key]["ready"].clone();
        if leaf["enabled"] == true && leaf["ready"] == false {
            if let Some(wait) = readiness["leaves"][key]["retry_after"].as_u64() {
                leaf["status"] = json!("cooldown");
                leaf["retry_after"] = json!(wait);
            } else {
                leaf["status"] = json!("unavailable");
            }
        }
    }
    let accounts = accounts_value(&pool);
    let port = config.port();
    let api_key = config.password().to_string();
    let kill_switch = config.kill_switch.clone();
    let disabled = config.disabled.clone();
    drop(config);

    Ok(Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "leaves": leaves,
        "accounts": accounts,
        "claude_wasted": claude_wasted,
        "kill_switch": kill_switch,
        "disabled": disabled,
        "stats": stats::snapshot(),
        "api": {
            "url": format!("http://127.0.0.1:{port}/v1"),
            "key": api_key,
        },
    })))
}

/// Body of `POST /api/leaves/{provider}/enabled`.
#[derive(Debug, Deserialize)]
pub struct EnabledBody {
    pub enabled: bool,
}

/// Body of `POST /api/leaves/{provider}/kill`.
#[derive(Debug, Deserialize)]
pub struct KillBody {
    pub on: bool,
}

// Do not lock across a site probe. Serialize only the compare/save/publish
// region, so that a late login cannot restore a previous route or account.
pub(super) async fn store_and_save(
    pool: &CookiePool,
    original: &Arc<crate::config::ClewdrConfig>,
    next: crate::config::ClewdrConfig,
) -> Result<(), ApiError> {
    let _guard = crate::config::SETTINGS_WRITE.lock().await;
    if !Arc::ptr_eq(original, &CLEWDR_CONFIG.load()) {
        return Err(ApiError::bad_request(
            "Настройки изменились, повторите действие",
        ));
    }
    let next = next.validate();
    next.save(&pool.snapshot())
        .await
        .map_err(|error| ApiError::internal(format!("could not save the config: {error}")))?;
    CLEWDR_CONFIG.store(Arc::new(next));
    Ok(())
}

/// Turns one leaf on or off without touching its accounts.
///
/// # Errors
/// [`ApiError::bad_request`] for an unknown provider, [`ApiError::internal`] when
/// the configuration cannot be saved.
pub async fn api_leaf_enabled(
    State(pool): State<CookiePool>,
    Path(provider): Path<String>,
    Json(body): Json<EnabledBody>,
) -> Result<Json<Value>, ApiError> {
    let name = canonical(&provider)?;
    let original = CLEWDR_CONFIG.load_full();
    let mut next = original.as_ref().clone();
    next.disabled.retain(|item| item != &name);
    if !body.enabled {
        next.disabled.push(name.clone());
    }
    store_and_save(&pool, &original, next).await?;
    Ok(Json(
        json!({ "ok": true, "provider": name, "enabled": body.enabled }),
    ))
}

/// Flips the kill-switch for one leaf (no direct requests while it is on).
///
/// # Errors
/// [`ApiError::bad_request`] for an unknown provider, [`ApiError::internal`] when
/// the configuration cannot be saved.
pub async fn api_leaf_kill(
    State(pool): State<CookiePool>,
    Path(provider): Path<String>,
    Json(body): Json<KillBody>,
) -> Result<Json<Value>, ApiError> {
    let name = canonical(&provider)?;
    let original = CLEWDR_CONFIG.load_full();
    let mut next = original.as_ref().clone();
    next.kill_switch.retain(|item| item != &name);
    if body.on {
        next.kill_switch.push(name.clone());
    }
    store_and_save(&pool, &original, next).await?;
    Ok(Json(
        json!({ "ok": true, "provider": name, "kill": body.on }),
    ))
}
