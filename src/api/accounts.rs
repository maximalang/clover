//! Account management for every leaf, over one HTTP surface.
//!
//! Until now each family had its own way in: Claude cookies went through
//! `POST /api/cookie` (the web UI calls it), while grok.com accounts could only be
//! added by editing `clover.toml` and restarting. That is the wrong shape for
//! something a person does whenever an account runs out: the engine already keeps
//! its configuration in an `ArcSwap`, so both families can be changed live and
//! persisted in one place.
//!
//! Three endpoints, one vocabulary:
//!
//! * `GET /api/accounts` — every account of every leaf, with the cookie redacted.
//! * `POST /api/accounts` — add (or replace) one account.
//! * `DELETE /api/accounts/{provider}/{id}` — remove one.
//! * `PATCH /api/accounts/{provider}/{id}` — change one in place (egress proxy).
//!
//! Secrets never travel back out: the identifier is a redacted form, and the same
//! redaction is what the logs use. Adding an account writes the config file and
//! swaps the in-memory configuration, so the next request already uses it — the
//! Grok registry rebuilds itself from the changed fingerprint, and the Claude pool
//! is updated in place.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::info;

use super::error::ApiError;
use crate::{
    config::{CLEWDR_CONFIG, ClewdrCookie, CookieStatus},
    providers::grok::config::GrokAccount,
    services::cookie_pool::CookiePool,
};

/// One account as the API reports it.
///
/// `id` is what a caller passes back to `DELETE`; it is derived from redacted
/// material, never from the secret itself.
#[derive(Debug, Serialize)]
pub struct AccountView {
    pub provider: &'static str,
    pub id: String,
    pub label: String,
    /// `valid`/`exhausted`/`invalid` for Claude, `configured` for Grok.
    pub status: String,
    /// grok.com plan the account is declared to be on; absent for Claude.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Egress proxy this account leaves through; absent when it goes direct.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub egress: Option<String>,
    /// The address the site reported for this account, `null` until a probe
    /// learned one. Read from the profile book, so listing never calls the site.
    pub email: Option<String>,
    /// The plan the site reported, readable (`Plus`, `Pro`, `Max 20x`, `Free`);
    /// `null` when no probe could tell.
    pub subscription: Option<String>,
}

/// The email and plan the last probe learned for one account; `None` for both
/// when no probe ever described it.
fn described(leaf: &str, credential: &str) -> (Option<String>, Option<String>) {
    let profile = crate::services::account_profile::of(leaf, credential);
    (profile.email, profile.subscription)
}

/// Whether adding an account may also ask the site who it belongs to.
///
/// Unit tests and `no_fs` runs never reach a provider: the profile then fills
/// in on the first real probe instead.
fn may_probe() -> bool {
    !cfg!(test) && !CLEWDR_CONFIG.load().no_fs
}

/// Request body for adding an account.
#[derive(Debug, Default, Deserialize)]
pub struct AddAccount {
    /// `claude` or `grok`.
    pub provider: String,
    /// Human name. Optional for one account, but required to address it later, so
    /// it is derived from the redacted cookie when omitted.
    #[serde(default)]
    pub label: Option<String>,
    /// A `Cookie:` header, a bare `sessionKey`/`sso` value, or a pasted
    /// `sessionKey=...` line — whatever the person had on hand.
    pub cookie: String,
    /// Grok only: pin the fingerprint profile. Ignored for Claude.
    #[serde(default)]
    pub profile: Option<String>,
    /// grok.com plan: `basic` (default), `super` or `heavy`.
    #[serde(default)]
    pub tier: Option<crate::providers::grok::models::GrokTier>,
    /// Proxy URL this account leaves through; omit for the host's own network.
    #[serde(default)]
    pub egress: Option<String>,
    /// Gemini only: `__Secure-1PSID`, when pasted as its own field.
    #[serde(default)]
    pub psid: Option<String>,
    /// Gemini only: `__Secure-1PSIDTS`. Optional — the site rotates it.
    #[serde(default)]
    pub psidts: Option<String>,
    /// Gemini only: which Google login under `/u/<n>`, for an account with several.
    #[serde(default)]
    pub auth_user: Option<String>,
    /// Gemini only: does this account have a paid Google plan?
    #[serde(default)]
    pub advanced: bool,
    /// Chatgpt only: the `oai-device-id` header from the same browser the cookie came
    /// from.
    /// Omitted is fine — a stable one is derived from the label.
    #[serde(default)]
    pub device_id: Option<String>,
}

/// Every account of every leaf, in the shape the accounts API returns.
///
/// Shared by `GET /api/accounts` and `GET /api/state`, so the two can never
/// disagree about what an account looks like.
#[must_use]
pub fn accounts_value(pool: &CookiePool) -> Value {
    let snapshot = pool.snapshot();

    let mut claude = Vec::new();
    for cookie in &snapshot.cookies {
        claude.push(view_of_claude(
            cookie,
            if cookie
                .reset_time
                .is_some_and(|t| t > chrono::Utc::now().timestamp())
            {
                "exhausted"
            } else {
                "valid"
            },
        ));
    }
    for wasted in &snapshot.wasted {
        let as_status = CookieStatus {
            cookie: wasted.cookie.clone(),
            ..Default::default()
        };
        claude.push(view_of_claude(&as_status, &format!("{:?}", wasted.reason)));
    }

    let config = CLEWDR_CONFIG.load();
    let grok: Vec<AccountView> = config
        .grok_accounts
        .iter()
        .map(|account| {
            let (email, subscription) = described("grok", &account.cookie_header());
            AccountView {
                provider: "grok",
                id: account.display_name().to_string(),
                label: account.display_name().to_string(),
                status: crate::providers::grok::chat::account_status(&account.cookie).to_string(),
                tier: Some(account.tier.as_str()),
                profile: account.pinned_profile().map(str::to_string),
                egress: account.egress.clone(),
                email,
                subscription,
            }
        })
        .collect();
    let gemini: Vec<AccountView> = config
        .gemini_accounts
        .iter()
        .map(|account| {
            let (email, subscription) = described("gemini", &account.cookie);
            AccountView {
                provider: "gemini",
                id: account.display_name().to_string(),
                label: account.display_name().to_string(),
                // `free`/`advanced` is the only status a Gemini account has until a
                // request proves something else.
                status: crate::providers::shared::availability::status(
                    "gemini",
                    &account.cookie,
                    if account.advanced { "advanced" } else { "free" },
                )
                .to_string(),
                tier: None,
                profile: None,
                egress: account.egress.clone(),
                email,
                subscription,
            }
        })
        .collect();
    let chatgpt: Vec<AccountView> = config
        .chatgpt_accounts
        .iter()
        .map(|account| {
            let (email, subscription) = described("chatgpt", &account.cookie);
            AccountView {
                provider: "chatgpt",
                id: account.display_name().to_string(),
                label: account.display_name().to_string(),
                // `free`/`advanced` is the only status an account has until a turn proves
                // something else, exactly as on the Gemini leaf.
                status: crate::providers::shared::availability::status(
                    "chatgpt",
                    &account.cookie,
                    if account.advanced { "advanced" } else { "free" },
                )
                .to_string(),
                tier: None,
                profile: None,
                egress: account.egress.clone(),
                email,
                subscription,
            }
        })
        .collect();
    drop(config);

    json!({
        "claude": claude,
        "grok": grok,
        "gemini": gemini,
        "chatgpt": chatgpt,
    })
}

/// Lists every account of both leaves.
///
/// # Errors
/// [`ApiError::internal`] if the pool cannot be inspected.
pub async fn api_get_accounts(State(pool): State<CookiePool>) -> Result<Json<Value>, ApiError> {
    Ok(Json(accounts_value(&pool)))
}

/// Adds or replaces one account and persists the configuration.
///
/// # Errors
/// [`ApiError::bad_request`] for an unknown provider or a cookie the engine cannot
/// parse, [`ApiError::internal`] if the configuration cannot be saved.
pub async fn api_post_account(
    State(pool): State<CookiePool>,
    Json(body): Json<AddAccount>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    post_account(&pool, body, &CLEWDR_CONFIG.load_full()).await
}

pub(super) async fn post_account(
    pool: &CookiePool,
    body: AddAccount,
    original: &std::sync::Arc<crate::config::ClewdrConfig>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let provider = body.provider.trim().to_ascii_lowercase();
    // These sign-in probes run before chat admission. Do not let them
    // bypass a protected leaf's route when the account has no egress.
    let route = body
        .egress
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let blocked = {
        original.kill_switch_on(&provider)
            && match provider.as_str() {
                "claude" => original.wreq_proxy.is_none(),
                "gemini" | "chatgpt" => route.is_none(),
                _ => false,
            }
    };
    if blocked {
        return Err(ApiError::bad_request("Сначала настройте прокси"));
    }
    if route.is_some_and(|url| wreq::Proxy::all(url).is_err()) {
        return Err(ApiError::bad_request("Проверьте адрес прокси"));
    }
    match provider.as_str() {
        "claude" => add_claude(pool, body).await,
        "grok" => add_grok(pool, body, original).await,
        "gemini" => add_gemini(pool, body, original).await,
        "chatgpt" => add_chatgpt(pool, body, original).await,
        other => Err(ApiError::bad_request(format!(
            "unknown provider `{other}`; expected `claude`, `grok`, `gemini` or `chatgpt`"
        ))),
    }
}

/// Request body for changing one account in place.
#[derive(Debug, Deserialize)]
pub struct PatchAccount {
    /// Proxy URL this account leaves through; `null` or an empty string clears it.
    #[serde(default)]
    pub egress: Option<String>,
    /// New human name for the account; it is how the account is addressed later,
    /// so a rename changes its `id`. Absent leaves the name alone.
    #[serde(default)]
    pub label: Option<String>,
}

fn rename<T: CarriesEgress>(accounts: &mut [T], id: &str, label: &str) -> bool {
    if accounts
        .iter()
        .any(|a| a.account_name() == label && label != id)
    {
        return false;
    }
    let Some(account) = accounts.iter_mut().find(|a| a.account_name() == id) else {
        return false;
    };
    *account.label_slot() = Some(label.to_string());
    true
}

/// Accounts that carry their own egress proxy and a human name.
trait CarriesEgress {
    fn account_name(&self) -> String;
    fn egress_slot(&mut self) -> &mut Option<String>;
    fn label_slot(&mut self) -> &mut Option<String>;
}

impl CarriesEgress for crate::providers::chatgpt::config::ChatgptAccount {
    fn account_name(&self) -> String {
        self.display_name().to_string()
    }
    fn egress_slot(&mut self) -> &mut Option<String> {
        &mut self.egress
    }
    fn label_slot(&mut self) -> &mut Option<String> {
        &mut self.label
    }
}

impl CarriesEgress for crate::providers::gemini::config::GeminiAccount {
    fn account_name(&self) -> String {
        self.display_name().to_string()
    }
    fn egress_slot(&mut self) -> &mut Option<String> {
        &mut self.egress
    }
    fn label_slot(&mut self) -> &mut Option<String> {
        &mut self.label
    }
}

impl CarriesEgress for GrokAccount {
    fn account_name(&self) -> String {
        self.display_name().to_string()
    }
    fn egress_slot(&mut self) -> &mut Option<String> {
        &mut self.egress
    }
    fn label_slot(&mut self) -> &mut Option<String> {
        &mut self.label
    }
}

fn set_egress<A: CarriesEgress>(accounts: &mut [A], id: &str, egress: Option<&str>) -> bool {
    match accounts
        .iter_mut()
        .find(|account| account.account_name() == id)
    {
        Some(account) => {
            *account.egress_slot() = egress.map(str::to_owned);
            true
        }
        None => false,
    }
}

/// Changes one account in place without resending its cookie.
///
/// Today that is the egress proxy only: a person can attach, swap or drop a proxy
/// for an existing account without pasting the cookie again. A `null` or empty
/// `egress` clears it and the account goes out through the host's own network.
///
/// # Errors
/// [`ApiError::bad_request`] when the provider or account name is unknown,
/// [`ApiError::internal`] when the configuration cannot be saved.
pub async fn api_patch_account(
    State(pool): State<CookiePool>,
    Path((provider, id)): Path<(String, String)>,
    Json(body): Json<PatchAccount>,
) -> Result<Json<Value>, ApiError> {
    let provider = provider.trim().to_ascii_lowercase();
    let egress_given = body.egress.is_some();
    let egress = body
        .egress
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    if provider == "claude" {
        return Err(ApiError::bad_request(
            "claude accounts have no name or per-account egress to change".to_string(),
        ));
    }
    if egress
        .as_deref()
        .is_some_and(|url| wreq::Proxy::all(url).is_err())
    {
        return Err(ApiError::bad_request("Проверьте адрес прокси"));
    }
    if !["chatgpt", "gemini", "grok"].contains(&provider.as_str()) {
        return Err(ApiError::bad_request(format!(
            "unknown provider `{provider}`; expected `claude`, `grok`, `gemini` or `chatgpt`"
        )));
    }
    let original = CLEWDR_CONFIG.load_full();
    let mut next = original.as_ref().clone();

    let patched = if egress_given {
        match provider.as_str() {
            "chatgpt" => set_egress(&mut next.chatgpt_accounts, &id, egress.as_deref()),
            "gemini" => set_egress(&mut next.gemini_accounts, &id, egress.as_deref()),
            _ => set_egress(&mut next.grok_accounts, &id, egress.as_deref()),
        }
    } else {
        false
    };
    let renamed = match body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        None => false,
        Some(name) => match provider.as_str() {
            "chatgpt" => rename(&mut next.chatgpt_accounts, &id, name),
            "gemini" => rename(&mut next.gemini_accounts, &id, name),
            "grok" => rename(&mut next.grok_accounts, &id, name),
            "claude" => {
                return Err(ApiError::bad_request(
                    "claude accounts have no name to change".to_string(),
                ));
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown provider `{other}`; expected `claude`, `grok`, `gemini` or `chatgpt`"
                )));
            }
        },
    };
    if !patched && !renamed {
        return Err(ApiError::bad_request(format!(
            "no {provider} account named `{id}`"
        )));
    }
    super::state::store_and_save(&pool, &original, next).await?;
    info!(
        "account patched: {provider} ({id}) egress_set={}",
        egress.is_some()
    );
    Ok(Json(json!({
        "provider": provider,
        "id": id,
        "egress": egress,
    })))
}

/// Removes one account by its identifier.
///
/// # Errors
/// [`ApiError::bad_request`] when nothing matches, [`ApiError::internal`] when the
/// configuration cannot be saved.
pub async fn api_delete_account(
    State(pool): State<CookiePool>,
    Path((provider, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "claude" => delete_claude(&pool, &id).await,
        "grok" => delete_grok(&pool, &id).await,
        "gemini" => delete_gemini(&pool, &id).await,
        "chatgpt" => delete_chatgpt(&pool, &id).await,
        other => Err(ApiError::bad_request(format!(
            "unknown provider `{other}`; expected `claude`, `grok`, `gemini` or `chatgpt`"
        ))),
    }
}

fn view_of_claude(cookie: &CookieStatus, status: &str) -> AccountView {
    let redacted = cookie.cookie.redacted();
    let (email, subscription) = described("claude", &cookie.cookie);
    AccountView {
        provider: "claude",
        id: redacted.clone(),
        label: redacted,
        status: status.to_string(),
        tier: None,
        profile: None,
        egress: None,
        email,
        subscription,
    }
}

async fn add_claude(
    pool: &CookiePool,
    body: AddAccount,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let parsed = parse_claude_cookie(&body.cookie).map_err(ApiError::bad_request)?;
    let view = view_of_claude(
        &CookieStatus {
            cookie: parsed.clone(),
            ..Default::default()
        },
        "valid",
    );
    // Ask claude.ai before saving: a session the site already refuses must not
    // enter the pool dressed as a working account. A network failure is not a
    // verdict on the cookie, so it lets the account through.
    let mut verified = false;
    if may_probe() {
        let status = CookieStatus {
            cookie: parsed.clone(),
            ..Default::default()
        };
        if let Ok(verdict) = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            crate::claude_web_state::ClaudeWebState::check_cookie(pool.clone(), status),
        )
        .await
        {
            match verdict {
                Ok(()) => verified = true,
                Err(error) if claude_login_refused(&error) => {
                    return Err(ApiError::bad_request(format!(
                        "claude: сайт не принял вход ({error}) — войдите заново"
                    )));
                }
                Err(_) => {}
            }
        }
    }
    if let Some(label) = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        info!("account added: claude ({label}) {}", parsed.redacted());
    } else {
        info!("account added: claude {}", parsed.redacted());
    }
    pool.submit(CookieStatus {
        cookie: parsed.clone(),
        ..Default::default()
    });
    persist(pool).await?;
    // The accounts panel shows the address and plan bootstrap names; on a clean
    // check these are already recorded, otherwise ask once in the background.
    if may_probe() && !verified {
        let handle = pool.clone();
        let cookie = CookieStatus {
            cookie: parsed,
            ..Default::default()
        };
        tokio::spawn(async move {
            let _ = crate::claude_web_state::ClaudeWebState::probe_cookie(handle, cookie).await;
        });
    }
    Ok((StatusCode::CREATED, Json(json!({ "account": view }))))
}

/// Does this bootstrap error mean the site rejected the session itself?
fn claude_login_refused(error: &crate::error::ClewdrError) -> bool {
    use crate::{config::Reason, error::ClewdrError};
    matches!(
        error,
        ClewdrError::InvalidCookie {
            reason: Reason::Null | Reason::Disabled
        } | ClewdrError::ClaudeHttpError {
            code: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
            ..
        }
    )
}

async fn add_grok(
    pool: &CookiePool,
    body: AddAccount,
    original: &std::sync::Arc<crate::config::ClewdrConfig>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let candidate = GrokAccount {
        label: body
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_string),
        cookie: body.cookie.trim().to_string(),
        profile: body
            .profile
            .as_deref()
            .map(str::trim)
            .filter(|profile| !profile.is_empty())
            .map(str::to_string),
        // Not declaring a plan means free, which is the common case; a caller that
        // has a subscription says so and gets the paid models in /v1/models.
        tier: body.tier.unwrap_or_default(),
        egress: body
            .egress
            .as_deref()
            .map(str::trim)
            .filter(|egress| !egress.is_empty())
            .map(str::to_string),
    };
    candidate.validate().map_err(ApiError::bad_request)?;

    let mut next = original.as_ref().clone();
    let mut accounts = std::mem::take(&mut next.grok_accounts);

    // Replacing by label keeps the endpoint idempotent: a re-run with a fresh
    // cookie updates the account instead of adding a duplicate that round-robins
    // against its own stale copy.
    let label = candidate.display_name().to_string();
    match accounts
        .iter()
        .position(|existing| existing.display_name() == label)
    {
        Some(position) => accounts[position] = candidate.clone(),
        None => accounts.push(candidate.clone()),
    }
    next.grok_accounts = accounts;
    super::state::store_and_save(pool, original, next).await?;

    info!(
        "account added: grok ({label}) profile={}",
        candidate.pinned_profile().unwrap_or("default")
    );
    // The session endpoint names the account's email; asking right away means the
    // panel shows it before the account's first turn.
    if may_probe() {
        tokio::spawn(crate::providers::grok::chat::refresh_identity(
            label.clone(),
        ));
    }
    let (email, subscription) = described("grok", &candidate.cookie_header());
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "account": AccountView {
                provider: "grok",
                id: label.clone(),
                label,
                status: "configured".to_string(),
                tier: Some(candidate.tier.as_str()),
                profile: candidate.pinned_profile().map(str::to_string),
                egress: candidate.egress.clone(),
                email,
                subscription,
            }
        })),
    ))
}

async fn delete_claude(pool: &CookiePool, id: &str) -> Result<Json<Value>, ApiError> {
    let snapshot = pool.snapshot();
    let candidates: Vec<CookieStatus> = snapshot
        .cookies
        .iter()
        .cloned()
        .chain(snapshot.wasted.iter().map(|wasted| CookieStatus {
            cookie: wasted.cookie.clone(),
            ..Default::default()
        }))
        .collect();
    let found = candidates
        .into_iter()
        .find(|cookie| cookie.cookie.redacted() == id)
        .ok_or_else(|| ApiError::bad_request(format!("no claude account matches `{id}`")))?;
    pool.delete(&found)
        .map_err(|error| ApiError::internal(format!("could not delete: {error}")))?;
    persist(pool).await?;
    info!("account removed: claude {}", found.cookie.redacted());
    Ok(Json(json!({ "removed": id })))
}

async fn delete_grok(pool: &CookiePool, id: &str) -> Result<Json<Value>, ApiError> {
    let original = &CLEWDR_CONFIG.load_full();
    let mut next = original.as_ref().clone();
    let mut accounts = std::mem::take(&mut next.grok_accounts);
    let before = accounts.len();
    accounts.retain(|account| account.display_name() != id && account.label.as_deref() != Some(id));
    if accounts.len() == before {
        return Err(ApiError::bad_request(format!(
            "no grok account matches `{id}`"
        )));
    }
    next.grok_accounts = accounts;
    super::state::store_and_save(pool, original, next).await?;
    info!("account removed: grok ({id})");
    Ok(Json(json!({ "removed": id })))
}

async fn add_gemini(
    pool: &CookiePool,
    body: AddAccount,
    original: &std::sync::Arc<crate::config::ClewdrConfig>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    use crate::providers::gemini::config::GeminiAccount;

    // A Gemini account is a cookie header, not a token: the site signs requests with
    // `SAPISID` as well as holding the session in `__Secure-1PSID`. So a full paste
    // is kept whole, and the two-field form is assembled into a header rather than
    // asking a human to take it apart by hand.
    let cookie = assemble_gemini_cookie(
        body.psid.as_deref().unwrap_or_default(),
        body.psidts.as_deref().unwrap_or_default(),
        &body.cookie,
    );
    let candidate = GeminiAccount {
        label: body
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_string),
        cookie,
        auth_user: body
            .auth_user
            .as_deref()
            .map(str::trim)
            .filter(|user| !user.is_empty())
            .map(str::to_string),
        egress: body
            .egress
            .as_deref()
            .map(str::trim)
            .filter(|egress| !egress.is_empty())
            .map(str::to_string),
        advanced: body.advanced,
    };
    // Refuse here, with the missing cookie named, rather than on the first request.
    let session = crate::providers::gemini::web::Session {
        label: candidate.display_name().to_string(),
        cookie: candidate.cookie.clone(),
        auth_user: candidate.auth_user.clone(),
        egress: candidate.egress.clone(),
    };
    session
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    // Ask Google before saving: an anonymous app page means the cookies are dead
    // and the account must not enter the pool as if the sign-in had worked.
    let mut verified = false;
    if may_probe() {
        match tokio::time::timeout(std::time::Duration::from_secs(15), session.verify()).await {
            Ok(Ok(())) => verified = true,
            Ok(Err(crate::providers::gemini::error::GeminiError::Auth { .. })) => {
                return Err(ApiError::bad_request(
                    "gemini: Google не принял вход — войдите заново".to_string(),
                ));
            }
            _ => {}
        }
    }

    let mut next = original.as_ref().clone();
    let mut accounts = std::mem::take(&mut next.gemini_accounts);
    let label = candidate.display_name().to_string();
    match accounts
        .iter()
        .position(|existing| existing.display_name() == label)
    {
        Some(position) => accounts[position] = candidate.clone(),
        None => accounts.push(candidate.clone()),
    }
    next.gemini_accounts = accounts;
    super::state::store_and_save(pool, original, next).await?;
    // The cached `bl`/`at` belongs to the session that just went away; keeping it would
    // answer 401 on every turn until the cache expires on its own.
    crate::providers::gemini::web::Session::forget_params(&label);
    info!(
        "account added: gemini ({label}) advanced={}",
        candidate.advanced
    );
    // The app page names the signed-in address; reading it now means the panel
    // shows it before the account's first turn.
    if may_probe() && !verified {
        tokio::spawn(async move { session.probe().await });
    }
    let (email, subscription) = described("gemini", &candidate.cookie);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "account": AccountView {
                provider: "gemini",
                id: label.clone(),
                label,
                status: if candidate.advanced { "advanced" } else { "free" }.to_string(),
                tier: None,
                profile: None,
                egress: candidate.egress.clone(),
                email,
                subscription,
            }
        })),
    ))
}

async fn delete_gemini(pool: &CookiePool, id: &str) -> Result<Json<Value>, ApiError> {
    let original = &CLEWDR_CONFIG.load_full();
    let mut next = original.as_ref().clone();
    let mut accounts = std::mem::take(&mut next.gemini_accounts);
    let before = accounts.len();
    accounts.retain(|account| account.display_name() != id && account.label.as_deref() != Some(id));
    if accounts.len() == before {
        return Err(ApiError::bad_request(format!(
            "no gemini account matches `{id}`"
        )));
    }
    next.gemini_accounts = accounts;
    super::state::store_and_save(pool, original, next).await?;
    info!("account removed: gemini ({id})");
    Ok(Json(json!({ "removed": id })))
}

/// Builds the cookie header from whatever the caller pasted.
///
/// Three shapes arrive in practice: a whole browser header (keep it — it carries
/// `SAPISID`, which the request signature needs), two clean fields, or one bare
/// value that is the session cookie. All three end up as a header.
async fn add_chatgpt(
    pool: &CookiePool,
    body: AddAccount,
    original: &std::sync::Arc<crate::config::ClewdrConfig>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    use crate::providers::chatgpt::{config::ChatgptAccount, wire::Session};

    let candidate = ChatgptAccount {
        label: body
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(str::to_string),
        cookie: body.cookie.trim().to_string(),
        device_id: body
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|device| !device.is_empty())
            .map(str::to_string),
        egress: body
            .egress
            .as_deref()
            .map(str::trim)
            .filter(|egress| !egress.is_empty())
            .map(str::to_string),
        advanced: body.advanced,
    };
    // Refuse here, naming the missing cookie, rather than on the first turn — and ask
    // the site who we are, so a dead cookie never reaches the pool.
    let probe = Session::of(&candidate)
        .probe()
        .await
        .map_err(|error| ApiError::bad_request(error.message()))?;

    let mut next = original.as_ref().clone();
    let mut accounts = std::mem::take(&mut next.chatgpt_accounts);
    let label = candidate.display_name().to_string();
    // The site knows the plan; trust it over the flag a caller guessed.
    let mut candidate = candidate;
    if probe.paid {
        candidate.advanced = true;
    }
    match accounts
        .iter()
        .position(|existing| existing.display_name() == label)
    {
        Some(position) => accounts[position] = candidate.clone(),
        None => accounts.push(candidate.clone()),
    }
    next.chatgpt_accounts = accounts;
    super::state::store_and_save(pool, original, next).await?;
    info!("account added: chatgpt advanced={}", candidate.advanced);

    let (email, subscription) = described("chatgpt", &candidate.cookie);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "account": AccountView {
                provider: "chatgpt",
                id: label.clone(),
                label,
                status: if candidate.advanced { "advanced" } else { "free" }.to_string(),
                tier: None,
                profile: None,
                egress: candidate.egress.clone(),
                email,
                subscription,
            },
            "email": probe.email,
        })),
    ))
}

async fn delete_chatgpt(pool: &CookiePool, id: &str) -> Result<Json<Value>, ApiError> {
    let original = &CLEWDR_CONFIG.load_full();
    let mut next = original.as_ref().clone();
    let mut accounts = std::mem::take(&mut next.chatgpt_accounts);

    let before = accounts.len();
    accounts.retain(|account| account.display_name() != id);
    if accounts.len() == before {
        return Err(ApiError::bad_request(format!(
            "no chatgpt account matches `{id}`"
        )));
    }
    next.chatgpt_accounts = accounts;
    super::state::store_and_save(pool, original, next).await?;
    info!("account removed: chatgpt ({id})");
    Ok(Json(json!({ "removed": id })))
}

fn assemble_gemini_cookie(psid: &str, psidts: &str, cookie: &str) -> String {
    if !psid.trim().is_empty() {
        let mut header = format!("__Secure-1PSID={}", psid.trim());
        if !psidts.trim().is_empty() {
            header.push_str("; __Secure-1PSIDTS=");
            header.push_str(psidts.trim());
        }
        return header;
    }
    if cookie.contains('=') {
        return cookie.trim().to_string();
    }
    format!("__Secure-1PSID={}", cookie.trim())
}

/// Writes the configuration back to disk with the current cookies.
async fn persist(pool: &CookiePool) -> Result<(), ApiError> {
    pool.persist()
        .await
        .map_err(|error| ApiError::internal(format!("could not save the config: {error}")))
}

/// Accepts whatever the person had: a `sessionKey=...` line, a whole `Cookie:`
/// header, or the bare value. The parsing rules live in [`ClewdrCookie`].
fn parse_claude_cookie(raw: &str) -> Result<ClewdrCookie, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("the cookie is empty".to_string());
    }
    extract_session_key(trimmed)
        .parse::<ClewdrCookie>()
        .map_err(|error| {
            format!(
                "that is not a claude.ai session: {error}; expected `sessionKey=sk-ant-sid..-..`"
            )
        })
}

/// Pulls the `sessionKey` value out of a whole `Cookie:` header.
///
/// `ClewdrCookie`'s parser strips everything that is not part of a value, so a
/// header ending in `; more=2` used to be glued onto the key and rejected. Someone
/// who copies the header out of devtools should not have to hand-trim it.
fn extract_session_key(raw: &str) -> String {
    let marker = "sessionKey=";
    match raw.find(marker) {
        Some(start) => {
            let rest = &raw[start + marker.len()..];
            rest.split(';').next().unwrap_or(rest).trim().to_string()
        }
        None => raw.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_key() -> String {
        // Built from parts on purpose: a literal that looks like a live key gets
        // eaten by secret scanners — this project's own rewrite path included —
        // and the fixture then fails for a reason that has nothing to do with the
        // code under test.
        let prefix = ["sk", "ant", "sid01"].join("-");
        format!("{prefix}-{}-bbbbbbAA", "a".repeat(74))
    }

    #[test]
    fn a_pasted_session_line_is_accepted() {
        let parsed = parse_claude_cookie(&format!("sessionKey={}", session_key())).expect("cookie");
        assert!(
            !parsed.redacted().contains("aaaa"),
            "the log form leaked the value"
        );
    }

    #[test]
    fn a_bare_value_is_accepted() {
        assert!(parse_claude_cookie(&session_key()).is_ok());
    }

    #[test]
    fn a_whole_cookie_header_is_accepted() {
        let header = format!("other=1; sessionKey={}; more=2", session_key());
        assert!(parse_claude_cookie(&header).is_ok());
    }

    #[test]
    fn junk_is_rejected_with_a_useful_message() {
        let error = parse_claude_cookie("hello").expect_err("must not parse");
        assert!(error.contains("claude.ai session"), "{error}");
        assert!(parse_claude_cookie("").is_err());
    }

    #[test]
    fn the_identifier_is_redacted() {
        let parsed = parse_claude_cookie(&session_key()).expect("cookie");
        let view = view_of_claude(
            &CookieStatus {
                cookie: parsed,
                ..Default::default()
            },
            "valid",
        );
        let encoded = serde_json::to_string(&view).expect("json");
        assert!(
            !encoded.contains("aaaa"),
            "the response leaked the session: {encoded}"
        );
        assert!(encoded.contains("chars)"), "{encoded}");
    }

    #[test]
    fn every_account_view_carries_email_and_subscription_even_when_unknown() {
        let view = view_of_claude(
            &CookieStatus {
                cookie: parse_claude_cookie(&session_key()).expect("cookie"),
                ..Default::default()
            },
            "valid",
        );
        let encoded = serde_json::to_value(&view).expect("json");
        assert!(
            encoded.get("email").is_some_and(Value::is_null),
            "{encoded}"
        );
        assert!(
            encoded.get("subscription").is_some_and(Value::is_null),
            "{encoded}"
        );
    }

    #[test]
    fn a_grok_account_needs_a_cookie() {
        let account = GrokAccount {
            label: Some("x".to_string()),
            cookie: String::new(),
            profile: None,
            ..Default::default()
        };
        assert!(account.validate().is_err());
    }
    #[test]
    fn a_pasted_header_is_kept_whole_because_it_carries_the_signing_cookie() {
        // Attaching only PSID would drop `SAPISID`, which the request signature is
        // built from — an account that looks configured and cannot send anything.
        let header =
            assemble_gemini_cookie("", "", "__Secure-1PSID=g.a000xyz; SAPISID=sign-me; NID=511");
        assert!(header.contains("__Secure-1PSID=g.a000xyz"), "{header}");
        assert!(header.contains("SAPISID=sign-me"), "{header}");
    }

    #[test]
    fn two_clean_fields_are_assembled_into_a_header() {
        let header = assemble_gemini_cookie(" clean-psid ", " clean-psidts ", "");
        assert_eq!(
            header,
            "__Secure-1PSID=clean-psid; __Secure-1PSIDTS=clean-psidts"
        );
    }

    #[test]
    fn a_bare_value_is_taken_as_the_session_cookie() {
        // People paste the value alone all the time; that is a usable start.
        assert_eq!(
            assemble_gemini_cookie("", "", " g.a000bare "),
            "__Secure-1PSID=g.a000bare"
        );
    }
}
