//! Bounded, process-local window commands. The renderer never makes network
//! requests, holds an administrator token or owns a second copy of the pool.
use std::{
    ops::Deref,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::{
    accounts::{AddAccount, PatchAccount},
    error::ApiError,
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
    /// Re-ask the sites what each account of one leaf is (email, plan, pause).
    Check(String),
    /// A fresh cookie header picked up from the browser login window.
    ///
    /// `label` replaces an account of that name (re-login keeps its name and
    /// egress); `replace_id` is the claude identifier whose dead cookie the new
    /// login supersedes. `reply` belongs only to this accepted request.
    Add {
        provider: String,
        cookie: String,
        label: Option<String>,
        replace_id: Option<String>,
        reply: std::sync::mpsc::Sender<Result<String, String>>,
    },
}
static SENDER: OnceLock<mpsc::Sender<Command>> = OnceLock::new();
static LATEST: Mutex<Option<Value>> = Mutex::new(None);
/// Last command's sequence number, so the window can tell a fresh outcome from
/// an old one without keeping a sticky flag.
static SEQ: AtomicU64 = AtomicU64::new(0);

/// The UI polls only while visible. Size is independent of request volume.
pub fn take() -> Option<Value> {
    LATEST.lock().ok()?.take()
}
/// A full queue is backpressure, not success.
#[must_use]
pub fn submit(command: Command) -> bool {
    SENDER.get().is_some_and(|s| s.try_send(command).is_ok())
}

fn error_text(error: &ApiError) -> String {
    let message = error
        .body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("ошибка")
        .trim();
    if message.is_empty() {
        "ошибка".to_string()
    } else {
        message.to_string()
    }
}

pub(crate) fn start(pool: CookiePool) {
    let (tx, mut rx) = mpsc::channel(8);
    if SENDER.set(tx).is_err() {
        return;
    }
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            let (ok, message, leaf) = run_command(&pool, command).await;
            let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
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
                    routes.insert(name.to_string(), json!(route));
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
                value["action"] = json!({
                    "seq": seq,
                    "ok": ok,
                    "msg": message,
                    "leaf": leaf,
                });
                value["action_ok"] = Value::Bool(ok);
                if let Ok(mut latest) = LATEST.lock() {
                    *latest = Some(value);
                }
            }
        }
    });
}

/// Runs one command and reports `(ok, message, leaf)` for the window.
async fn run_command(pool: &CookiePool, command: Command) -> (bool, String, Option<String>) {
    let state = State(pool.clone());
    match command {
        Command::Refresh => (true, String::new(), None),
        Command::Enabled(name, enabled) => {
            let leaf = Some(name.clone());
            match super::api_leaf_enabled(state, Path(name), Json(EnabledBody { enabled })).await {
                Ok(_) => (true, String::new(), leaf),
                Err(error) => (false, error_text(&error), leaf),
            }
        }
        Command::Kill(name, on) => {
            let leaf = Some(name.clone());
            match super::api_leaf_kill(state, Path(name), Json(KillBody { on })).await {
                Ok(_) => (true, String::new(), leaf),
                Err(error) => (false, error_text(&error), leaf),
            }
        }
        Command::Proxy(name, server) => {
            let leaf = Some(name.clone());
            if update_proxy(pool, &name, server).await {
                (true, String::new(), leaf)
            } else {
                (false, "маршрут не принят".to_string(), leaf)
            }
        }
        Command::Rename(name, id, new) => {
            let leaf = Some(name.clone());
            match super::api_patch_account(
                state,
                Path((name, id)),
                Json(PatchAccount {
                    label: Some(new),
                    egress: None,
                }),
            )
            .await
            {
                Ok(_) => (true, String::new(), leaf),
                Err(error) => (false, error_text(&error), leaf),
            }
        }
        Command::Delete(name, id) => {
            let leaf = Some(name.clone());
            match super::api_delete_account(state, Path((name, id))).await {
                Ok(_) => (true, String::new(), leaf),
                Err(error) => (false, error_text(&error), leaf),
            }
        }
        Command::Check(name) => {
            let leaf = Some(name.clone());
            let (ok, message) = check_accounts(pool, &name).await;
            (ok, message, leaf)
        }
        Command::Add {
            provider,
            cookie,
            label,
            replace_id,
            reply,
        } => {
            let leaf = Some(provider.clone());
            let outcome = add_account(pool, &provider, &cookie, label, replace_id).await;
            let _ = reply.send(outcome.clone());
            match outcome {
                Ok(message) => (true, message, leaf),
                Err(error) => (false, error, leaf),
            }
        }
    }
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
        || !matches!(url.port_or_known_default(), Some(1..))
    {
        return None;
    }
    wreq::Proxy::all(url.as_str()).ok()?;
    Some(url.as_str().trim_end_matches('/').to_owned())
}

/// Добавить аккаунт, забранный из окна браузера: со свежим именем, чтобы он не
/// затёр ранее добавленный «unnamed»; при повторном входе — по тому же имени.
async fn add_account(
    pool: &CookiePool,
    provider: &str,
    cookie: &str,
    label: Option<String>,
    replace_id: Option<String>,
) -> Result<String, String> {
    let provider = provider.trim().to_ascii_lowercase();
    let cookie = cookie.trim().to_string();
    if cookie.is_empty() {
        return Err("пустой cookie".to_string());
    }
    if let Some(existing) = duplicate_of(pool, &provider, &cookie) {
        return Ok(format!("{existing} уже подключён"));
    }
    let egress = {
        let cfg = crate::config::CLEWDR_CONFIG.load();
        let target = label.as_deref();
        match provider.as_str() {
            "chatgpt" => login_route(
                target,
                cfg.chatgpt_accounts
                    .iter()
                    .map(|a| (a.display_name(), a.egress.as_deref())),
            )?,
            "gemini" => login_route(
                target,
                cfg.gemini_accounts
                    .iter()
                    .map(|a| (a.display_name(), a.egress.as_deref())),
            )?,
            "grok" => login_route(
                target,
                cfg.grok_accounts
                    .iter()
                    .map(|a| (a.display_name(), a.egress.as_deref())),
            )?,
            _ => None,
        }
    };
    let label = label
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| fresh_label(&provider));
    let shown = label.clone().unwrap_or_else(|| provider.clone());
    let body = AddAccount {
        provider: provider.clone(),
        label,
        cookie,
        egress,
        ..AddAccount::default()
    };
    let _ = super::api_post_account(State(pool.clone()), Json(body))
        .await
        .map_err(|error| error_text(&error))?;
    // A claude re-login has no label to replace by: the old identifier is the
    // same account with a dead session, so it goes once the new one is in.
    if let Some(old) = replace_id
        && provider == "claude"
        && let Err(error) =
            super::api_delete_account(State(pool.clone()), Path(("claude".to_string(), old))).await
    {
        tracing::warn!(
            "old claude account was not removed after re-login: {}",
            error_text(&error)
        );
    }
    Ok(format!("{shown} добавлен"))
}

/// Is this cookie already configured for that leaf? Returns the name to show.
fn duplicate_of(pool: &CookiePool, provider: &str, cookie: &str) -> Option<String> {
    let config = crate::config::CLEWDR_CONFIG.load();
    match provider {
        "claude" => {
            let value = cookie
                .split("sessionKey=")
                .nth(1)
                .unwrap_or(cookie)
                .split(';')
                .next()
                .unwrap_or(cookie)
                .trim()
                .to_string();
            let matches = |stored: &crate::config::ClewdrCookie| {
                let text = stored.to_string();
                text.strip_prefix("sessionKey=").unwrap_or(&text) == value
            };
            let snapshot = pool.snapshot();
            if let Some(status) = snapshot.cookies.iter().find(|c| matches(&c.cookie)) {
                return Some(status.cookie.redacted());
            }
            snapshot
                .wasted
                .iter()
                .find(|wasted| matches(&wasted.cookie))
                .map(|wasted| wasted.cookie.redacted())
        }
        "gemini" => config
            .gemini_accounts
            .iter()
            .find(|account| account.cookie.trim() == cookie)
            .map(|account| account.display_name().to_string()),
        "chatgpt" => config
            .chatgpt_accounts
            .iter()
            .find(|account| account.cookie.trim() == cookie)
            .map(|account| account.display_name().to_string()),
        "grok" => config
            .grok_accounts
            .iter()
            .find(|account| account.cookie.trim() == cookie)
            .map(|account| account.display_name().to_string()),
        _ => None,
    }
}

/// A re-login retains its exact per-account route. A new login can only
/// inherit a single, public route. Never silently fall back to direct access.
fn login_route<'a>(
    label: Option<&str>,
    routes: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
) -> Result<Option<String>, String> {
    let mut routes = routes.into_iter();
    if let Some(label) = label {
        return routes
            .find(|(name, _)| *name == label)
            .map(|(_, route)| route.map(str::to_owned))
            .ok_or_else(|| "Аккаунт уже изменён".to_owned());
    }
    let Some((_, route)) = routes.next() else {
        return Ok(None);
    };
    if !routes.all(|(_, other)| other == route) || route.is_some_and(|r| public_proxy(r).is_none())
    {
        return Err("Проверьте прокси аккаунтов".into());
    }
    Ok(route.map(str::to_owned))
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

/// Re-asks the sites what each account of one leaf is and clears a stale pause
/// when the credential answers again.
async fn check_accounts(pool: &CookiePool, provider: &str) -> (bool, String) {
    use crate::providers::shared::availability;
    let mut ok = 0usize;
    let mut bad = 0usize;
    match provider {
        "claude" => {
            let cookies: Vec<_> = pool.snapshot().cookies.into_iter().collect();
            for cookie in cookies {
                // The admission book keys claude by the raw `sk-ant-…` value
                // (`Deref<Target = str>`), not by the `Display` wire header.
                let credential = cookie.cookie.deref().to_string();
                let verified = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    crate::claude_web_state::ClaudeWebState::check_cookie(pool.clone(), cookie),
                )
                .await
                .is_ok_and(|verdict| verdict.is_ok());
                if verified {
                    availability::release("claude", &credential);
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
        }
        "gemini" => {
            let accounts = crate::config::CLEWDR_CONFIG.load().gemini_accounts.clone();
            for account in accounts {
                let session = crate::providers::gemini::web::Session {
                    label: account.display_name().to_string(),
                    cookie: account.cookie.clone(),
                    auth_user: account.auth_user.clone(),
                    egress: account.egress.clone(),
                };
                let verified =
                    tokio::time::timeout(std::time::Duration::from_secs(15), session.verify())
                        .await
                        .is_ok_and(|verdict| verdict.is_ok());
                if verified {
                    availability::release("gemini", &account.cookie);
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
        }
        "chatgpt" => {
            let accounts = crate::config::CLEWDR_CONFIG.load().chatgpt_accounts.clone();
            for account in accounts {
                let verified = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    crate::providers::chatgpt::wire::Session::of(&account).probe(),
                )
                .await
                .is_ok_and(|verdict| verdict.is_ok());
                if verified {
                    availability::release("chatgpt", &account.cookie);
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
        }
        "grok" => {
            let accounts = crate::config::CLEWDR_CONFIG.load().grok_accounts.clone();
            for account in accounts {
                crate::providers::grok::chat::refresh_identity(account.display_name().to_string())
                    .await;
                ok += 1;
            }
        }
        other => return (false, format!("неизвестный провайдер {other}")),
    }
    let message = if bad == 0 {
        format!("проверено: {ok}")
    } else {
        format!("проверено: {ok}, не отвечают: {bad}")
    };
    (true, message)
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
    fn login_does_not_replace_an_existing_route_or_bypass_a_custom_route() {
        let routes = [("one", Some("http://host:8123")), ("two", None)];
        assert_eq!(
            login_route(Some("one"), routes).unwrap().as_deref(),
            Some("http://host:8123")
        );
        assert_eq!(login_route(Some("two"), routes).unwrap(), None);
        assert!(login_route(Some("gone"), routes).is_err());
        assert!(login_route(None, routes).is_err());
        assert!(login_route(None, [("one", Some("http://user@example.org:88"))]).is_err());
        assert_eq!(
            login_route(None, [routes[0]]).unwrap().as_deref(),
            Some("http://host:8123")
        );
        assert_eq!(login_route(None, []).unwrap(), None);
    }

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
