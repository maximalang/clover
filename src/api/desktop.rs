//! Bounded, process-local window commands. The renderer never makes network
//! requests, holds an administrator token or owns a second copy of the pool.
use std::sync::{Mutex, OnceLock};

use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::Value;
use tokio::sync::mpsc;

use super::{
    accounts::{AddAccount, PatchAccount},
    state::{EnabledBody, KillBody},
};
use crate::services::cookie_pool::CookiePool;

/// User actions. A refresh is read-only and never generates a provider request.
pub enum Command {
    Refresh,
    Enabled(String, bool),
    Kill(String, bool),
    Proxy(String, Option<String>),
    Rename(String, String, String),
    Delete(String, String),
    /// A fresh cookie header picked up from the browser login window.
    Add {
        provider: String,
        cookie: String,
    },
}
static SENDER: OnceLock<mpsc::Sender<Command>> = OnceLock::new();
static LATEST: Mutex<Option<Value>> = Mutex::new(None);

/// The UI polls only while visible. Size is independent of request volume.
pub fn take() -> Option<Value> {
    LATEST.lock().ok()?.take()
}
/// A full queue is backpressure, not success.
#[must_use]
pub fn submit(command: Command) -> bool {
    SENDER.get().is_some_and(|s| s.try_send(command).is_ok())
}

pub(crate) fn start(pool: CookiePool) {
    let (tx, mut rx) = mpsc::channel(8);
    if SENDER.set(tx).is_err() {
        return;
    }
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            let state = State(pool.clone());
            let ok = match command {
                Command::Refresh => true,
                Command::Enabled(name, enabled) => {
                    super::api_leaf_enabled(state, Path(name), Json(EnabledBody { enabled }))
                        .await
                        .is_ok()
                }
                Command::Kill(name, on) => {
                    super::api_leaf_kill(state, Path(name), Json(KillBody { on }))
                        .await
                        .is_ok()
                }
                Command::Proxy(name, server) => update_proxy(&pool, &name, server).await,
                Command::Rename(name, id, new) => super::api_patch_account(
                    state,
                    Path((name, id)),
                    Json(PatchAccount {
                        label: Some(new),
                        egress: None,
                    }),
                )
                .await
                .is_ok(),
                Command::Delete(name, id) => super::api_delete_account(state, Path((name, id)))
                    .await
                    .is_ok(),
                Command::Add { provider, cookie } => add_account(state, provider, cookie).await,
            };
            if let Ok(Json(mut value)) = super::api_get_state(State(pool.clone())).await {
                if let Some(fields) = value.as_object_mut() {
                    fields.remove("api");
                }
                if let Some(accounts) = value.get_mut("accounts").and_then(Value::as_object_mut) {
                    for row in accounts
                        .values_mut()
                        .filter_map(Value::as_array_mut)
                        .flatten()
                    {
                        if let Some(obj) = row.as_object_mut() {
                            obj.remove("egress");
                        }
                    }
                }
                let cfg = crate::config::CLEWDR_CONFIG.load();
                let mut routes = serde_json::Map::new();
                let mut summarize = |name: &str, items: Vec<Option<&str>>| {
                    let same = items.first().copied().flatten();
                    let route = if items.iter().all(Option::is_none) {
                        None
                    } else if items.iter().all(|v| *v == same) {
                        Some(
                            same.and_then(public_proxy)
                                .unwrap_or_else(|| "configured".into()),
                        )
                    } else {
                        Some("mixed".into())
                    };
                    routes.insert(name.to_string(), serde_json::json!(route));
                };
                summarize("claude", vec![cfg.proxy.as_deref()]);
                summarize(
                    "chatgpt",
                    cfg.chatgpt_accounts
                        .iter()
                        .map(|a| a.egress.as_deref())
                        .collect(),
                );
                summarize(
                    "gemini",
                    cfg.gemini_accounts
                        .iter()
                        .map(|a| a.egress.as_deref())
                        .collect(),
                );
                summarize(
                    "grok",
                    cfg.grok_accounts
                        .iter()
                        .map(|a| a.egress.as_deref())
                        .collect(),
                );
                value["routes"] = Value::Object(routes);
                if let Ok(mut latest) = LATEST.lock() {
                    value["action_ok"] = Value::Bool(
                        ok && latest.as_ref().is_none_or(|old| old["action_ok"] != false),
                    );
                    *latest = Some(value);
                }
            }
        }
    });
}
/// Only explicit, credential-free servers can be entered or displayed. Existing
/// per-account custom routes cannot be overwritten by the leaf-wide switch.
#[must_use]
pub fn public_proxy(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port_or_known_default().is_none()
    {
        return None;
    }
    wreq::Proxy::all(url.as_str()).ok()?;
    Some(url.as_str().trim_end_matches('/').to_owned())
}
/// Добавить аккаунт, забранный из окна браузера: со свежим именем, чтобы он не
/// затёр ранее добавленный «unnamed».
async fn add_account(state: State<CookiePool>, provider: String, cookie: String) -> bool {
    let label = fresh_label(&provider);
    let body = AddAccount {
        provider,
        label,
        cookie,
        ..AddAccount::default()
    };
    super::api_post_account(state, Json(body)).await.is_ok()
}

/// Имя для аккаунта, добавленного входом из браузера: свой «gpt3» вместо
/// второго «unnamed», чтобы новый вход не затирал прежний аккаунт.
fn fresh_label(provider: &str) -> Option<String> {
    use crate::providers::{
        chatgpt::config::ChatgptAccount, gemini::config::GeminiAccount, grok::config::GrokAccount,
    };
    let config = crate::config::CLEWDR_CONFIG.load();
    let (prefix, taken): (&str, Vec<&str>) = match provider {
        "grok" => (
            "grok",
            config
                .grok_accounts
                .iter()
                .map(GrokAccount::display_name)
                .collect(),
        ),
        "gemini" => (
            "gemini",
            config
                .gemini_accounts
                .iter()
                .map(GeminiAccount::display_name)
                .collect(),
        ),
        "chatgpt" => (
            "gpt",
            config
                .chatgpt_accounts
                .iter()
                .map(ChatgptAccount::display_name)
                .collect(),
        ),
        _ => return None,
    };
    (1..=taken.len() + 1)
        .map(|n| format!("{prefix}{n}"))
        .find(|name| !taken.contains(&name.as_str()))
}

async fn update_proxy(pool: &CookiePool, name: &str, raw: Option<String>) -> bool {
    let mut next = crate::config::CLEWDR_CONFIG.load_full().as_ref().clone();
    let route = if let Some(raw) = raw {
        let Some(v) = public_proxy(&raw) else {
            return false;
        };
        Some(v)
    } else {
        None
    };
    let fields: Vec<&mut Option<String>> = match name {
        "claude" => vec![&mut next.proxy],
        "chatgpt" => next
            .chatgpt_accounts
            .iter_mut()
            .map(|a| &mut a.egress)
            .collect(),
        "gemini" => next
            .gemini_accounts
            .iter_mut()
            .map(|a| &mut a.egress)
            .collect(),
        "grok" => next
            .grok_accounts
            .iter_mut()
            .map(|a| &mut a.egress)
            .collect(),
        _ => return false,
    };
    let Some(first) = fields.first() else {
        return false;
    };
    if fields.iter().any(|field| field != first)
        || first.as_deref().is_some_and(|s| public_proxy(s).is_none())
    {
        return false;
    }
    for field in fields {
        field.clone_from(&route);
    }
    super::state::store_and_save(pool, next).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_secret_query_or_path_may_enter_server_list() {
        assert_eq!(
            public_proxy("http://127.0.0.1:8080/").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        for v in [
            "file:///c:/",
            "http://example.test/secret",
            "http://example.test?auth=a",
            "http://test@example.test:88",
            "127.0.0.1:80",
        ] {
            assert!(public_proxy(v).is_none(), "{v}");
        }
    }
}
