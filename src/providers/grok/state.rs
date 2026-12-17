//! Per-account state: who serves a request, how many may run at once, when a
//! failing account comes back, and how a conversation is resumed.
//!
//! Every rule here comes from the project's anti-block list, and each one exists
//! because the cheap version of it is what gets an account banned:
//!
//! * **One in-flight request per account by default.** Two parallel prompts on
//!   one cookie is not something a browser tab does, and it is the first signal
//!   a fraud system looks at.
//! * **A minimum interval between requests, with jitter.** Fixed intervals
//!   produce a perfectly periodic request pattern, which is machine-shaped even
//!   when the interval is generous.
//! * **Backoff that escalates, then quarantine.** A 429 is a pause; repeated
//!   401/anti-bot answers on the same account are a state, and the account has to
//!   stop being chosen instead of being retried.
//! * **Sticky egress and sticky fingerprint.** The profile is chosen once and
//!   carried with the account, never re-randomised per request.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::providers::grok::{
    config::{DEFAULT_PROFILE, GrokAccount},
    error::GrokError,
};

/// Takes a lock, ignoring poisoning.
///
/// These mutexes guard counters whose worst-case inconsistency is one wasted
/// request, so a panic elsewhere must not turn the whole account pool into a
/// permanently unusable one.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How long an account is parked after the first failures, then doubling.
const BASE_COOLDOWN: Duration = Duration::from_secs(20);
/// Ceiling for escalating backoff.
const MAX_COOLDOWN: Duration = Duration::from_mins(15);
/// Consecutive failures that take an account out of rotation entirely.
const FAILURES_TO_QUARANTINE: u32 = 6;
/// How long a quota-exhausted account stays out of rotation.
///
/// The site's free quota does not come back in minutes: parking for the generic
/// cooldown sent every other request into an account that could only fail, which
/// reads as a flaky engine. Six hours is long enough to stop wasting turns and
/// short enough that a daily user sees the account return on its own.
pub(super) const QUOTA_PARK: Duration = Duration::from_hours(6);
/// Default spacing between requests on the same account.
pub const DEFAULT_MIN_INTERVAL: Duration = Duration::from_secs(3);

/// Why an account is not being chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// Free right now.
    Ready,
    /// Busy: the in-flight cap is reached.
    Busy,
    /// Cooling down after a failure, until the given instant.
    Cooling { until: Instant },
    /// Parked: needs a human (fresh cookie) before it may be used again.
    Quarantined { reason: String },
}

/// Runtime state of one account.
#[derive(Debug)]
pub struct AccountSlot {
    /// Static configuration of the account.
    pub account: GrokAccount,
    /// Fingerprint profile this account presents, pinned on first use.
    pub profile: String,
    /// The account's own id on the site, needed for the socket URL and cookie.
    pub user_id: Mutex<Option<String>>,
    inflight: AtomicUsize,
    /// Unix millis before which this account must not be used again.
    next_allowed_ms: AtomicU64,
    breaker: Mutex<Breaker>,
}

/// Failure bookkeeping for one account.
#[derive(Debug, Default)]
struct Breaker {
    consecutive: u32,
    cooldown: Duration,
    quarantined: Option<String>,
    until: Option<Instant>,
    successes: u64,
    last_error: Option<String>,
}

impl AccountSlot {
    /// Builds a slot, pinning the profile the account will keep.
    ///
    /// # Errors
    /// Returns the validation message when the account has no usable cookie.
    pub fn new(account: GrokAccount) -> Result<Self, String> {
        account.validate()?;
        let profile = account
            .pinned_profile()
            .unwrap_or(DEFAULT_PROFILE)
            .to_string();
        Ok(Self {
            account,
            profile,
            user_id: Mutex::new(None),
            inflight: AtomicUsize::new(0),
            next_allowed_ms: AtomicU64::new(0),
            breaker: Mutex::new(Breaker::default()),
        })
    }

    /// Label used in logs and errors.
    pub fn label(&self) -> &str {
        self.account.display_name()
    }

    pub(crate) fn identity(&self) -> String {
        crate::providers::shared::availability::key("grok", &self.account.cookie)
    }

    /// Current availability, without changing anything.
    pub fn availability(&self, max_inflight: usize) -> Availability {
        let breaker = lock(&self.breaker);
        if let Some(reason) = &breaker.quarantined {
            return Availability::Quarantined {
                reason: reason.clone(),
            };
        }
        if let Some(until) = breaker.until
            && Instant::now() < until
        {
            return Availability::Cooling { until };
        }
        drop(breaker);
        if self.inflight.load(Ordering::Acquire) >= max_inflight.max(1) {
            return Availability::Busy;
        }
        Availability::Ready
    }

    /// Whether the spacing between requests has elapsed.
    pub fn interval_elapsed(&self) -> bool {
        now_millis() >= self.next_allowed_ms.load(Ordering::Acquire)
    }

    /// How long until this account may be used again.
    ///
    /// Covers both gates: the spacing between requests and a breaker cooldown
    /// after a failure. Reporting only the spacing gate told callers "retry in
    /// 1s" for an account parked for fifteen minutes after a quota error, which
    /// is worse than saying nothing.
    pub fn ready_in(&self) -> Option<Duration> {
        let mut wait: Option<Duration> = None;
        {
            let breaker = lock(&self.breaker);
            if let Some(until) = breaker.until {
                let remaining = until.saturating_duration_since(Instant::now());
                if !remaining.is_zero() {
                    wait = Some(remaining);
                }
            }
        }
        if !self.interval_elapsed() {
            let now = now_millis();
            let target = self.next_allowed_ms.load(Ordering::Acquire);
            let spacing = Duration::from_millis(target.saturating_sub(now));
            wait = Some(wait.map_or(spacing, |current| current.max(spacing)));
        }
        wait
    }

    /// Claims one in-flight slot and schedules the next allowed start.
    fn take(&self, min_interval: Duration, max: usize) -> bool {
        let Ok(_) = self
            .inflight
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then(|| n + 1)
            })
        else {
            return false;
        };
        if min_interval.is_zero() {
            // No spacing configured: no gate to schedule, so a caller is never
            // told to wait for a delay that does not exist.
            self.next_allowed_ms.store(0, Ordering::Release);
            return true;
        }
        // Jitter keeps requests from landing on a perfectly periodic schedule.
        let jitter = now_millis() % 1000;
        let interval = u64::try_from(min_interval.as_millis()).unwrap_or(u64::MAX) + jitter;
        self.next_allowed_ms
            .store(now_millis().saturating_add(interval), Ordering::Release);
        true
    }

    /// The slot's breaker as it should be stored.
    fn stored_breaker(&self) -> StoredBreaker {
        let breaker = lock(&self.breaker);
        let now = now_ms();
        StoredBreaker {
            quarantined: breaker.quarantined.clone(),
            until_ms: breaker.until.map_or(0, |until| {
                let remaining = until.saturating_duration_since(Instant::now());
                now.saturating_add(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX))
            }),
            cooldown_ms: u64::try_from(breaker.cooldown.as_millis()).unwrap_or(0),
            consecutive: breaker.consecutive,
            last_error: breaker.last_error.clone(),
        }
    }

    /// Adopts stored state, if the deadline has not already passed.
    ///
    /// A cooldown that expired while the process was down is *not* restored:
    /// parking an account for a wait that already happened would take a healthy
    /// account out of rotation for no reason.
    fn restore_breaker(&self, stored: StoredBreaker) {
        let mut breaker = lock(&self.breaker);
        breaker.consecutive = stored.consecutive;
        breaker.cooldown = Duration::from_millis(stored.cooldown_ms);
        breaker.last_error = stored.last_error;
        if let Some(reason) = stored.quarantined {
            breaker.quarantined = Some(reason);
            breaker.until = None;
            return;
        }
        let remaining = stored.until_ms.saturating_sub(now_ms());
        if remaining > 0 {
            breaker.until = Instant::now().checked_add(Duration::from_millis(remaining));
            if breaker.until.is_none() {
                breaker.quarantined = Some("invalid retry deadline".into());
            }
        }
    }

    /// Releases one in-flight slot.
    fn release(&self) {
        self.inflight.fetch_sub(1, Ordering::AcqRel);
    }

    /// Records a success: the breaker resets.
    pub fn report_success(&self) {
        let mut breaker = lock(&self.breaker);
        breaker.successes += 1;
        // A success started before a parallel 429 cannot cancel that deadline.
        if breaker.until.is_some_and(|u| u > Instant::now()) || breaker.quarantined.is_some() {
            return;
        }
        breaker.consecutive = 0;
        breaker.cooldown = Duration::ZERO;
        breaker.until = None;
        breaker.last_error = None;
    }

    /// Records a failure and decides what the account is allowed to do next.
    ///
    /// The taxonomy matters more than the count: an auth rejection and an
    /// anti-bot answer park the account immediately (retrying cannot help and
    /// makes it worse), a rate limit pauses it for the requested time, and
    /// anything else escalates the cooldown.
    pub fn report_failure(&self, error: &GrokError, retry_after: Option<Duration>) {
        let mut breaker = lock(&self.breaker);
        breaker.last_error = Some(error.message());
        match error {
            GrokError::Auth { .. } | GrokError::AntiBot => {
                breaker.quarantined = Some(error.message());
                breaker.until = None;
                return;
            }
            GrokError::Quota { .. } => {
                // Out of quota is a state for the rest of the day, not a hiccup.
                let wait = retry_after.unwrap_or(QUOTA_PARK);
                breaker.until = Instant::now()
                    .checked_add(wait)
                    .map(|t| breaker.until.map_or(t, |u| u.max(t)));
                if breaker.until.is_none() {
                    breaker.quarantined = Some("invalid retry deadline".into());
                }
                breaker.cooldown = wait;
                return;
            }
            GrokError::RateLimit { .. } => {
                let wait = retry_after.unwrap_or_else(|| {
                    if breaker.cooldown.is_zero() {
                        BASE_COOLDOWN
                    } else {
                        breaker.cooldown.saturating_mul(2)
                    }
                });
                let wait = retry_after
                    .unwrap_or_else(|| wait.min(MAX_COOLDOWN))
                    .max(Duration::from_secs(1));
                breaker.cooldown = wait;
                breaker.until = Instant::now()
                    .checked_add(wait)
                    .map(|t| breaker.until.map_or(t, |u| u.max(t)));
                if breaker.until.is_none() {
                    breaker.quarantined = Some("invalid retry deadline".into());
                }
                return;
            }
            _ => {}
        }
        breaker.consecutive += 1;
        if breaker.consecutive >= FAILURES_TO_QUARANTINE {
            breaker.quarantined = Some(format!(
                "{} consecutive failures, last: {}",
                breaker.consecutive,
                error.message()
            ));
            return;
        }
        breaker.cooldown = if breaker.cooldown.is_zero() {
            BASE_COOLDOWN
        } else {
            (breaker.cooldown.saturating_mul(2)).min(MAX_COOLDOWN)
        };
        let deadline = Instant::now() + breaker.cooldown;
        breaker.until = Some(breaker.until.map_or(deadline, |u| u.max(deadline)));
    }

    /// Lifts a manual quarantine, e.g. after importing a fresh cookie.
    pub fn clear_quarantine(&self) {
        let mut breaker = lock(&self.breaker);
        breaker.quarantined = None;
        breaker.until = None;
        breaker.cooldown = Duration::ZERO;
        breaker.consecutive = 0;
    }

    /// Remembers the account's site id, resolved once.
    pub fn set_user_id(&self, id: impl Into<String>) {
        *lock(&self.user_id) = Some(id.into());
    }

    /// The site id, if it has been resolved.
    pub fn user_id(&self) -> Option<String> {
        lock(&self.user_id).clone()
    }
}

/// A claimed account. Releasing happens on drop, so a failure path that forgets
/// to report cannot also leak the in-flight slot.
#[derive(Debug)]
pub struct Lease {
    slot: Arc<AccountSlot>,
}

impl Lease {
    /// The claimed slot.
    #[must_use]
    pub fn slot(&self) -> &AccountSlot {
        &self.slot
    }

    /// Shared handle to the slot, for storing resolved ids while holding it.
    #[must_use]
    pub fn handle(&self) -> Arc<AccountSlot> {
        Arc::clone(&self.slot)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.slot.release();
    }
}

/// What an account is not allowed to do, in a form that survives a restart.
///
/// `Instant` cannot be written to disk — it is meaningless in another process, let
/// alone after a reboot — so the deadline is stored as an absolute unix time and
/// re-based against the clock when it is read back.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredBreaker {
    /// Reason the account is parked, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quarantined: Option<String>,
    /// Unix millis the cooldown ends; `0` when there is none.
    #[serde(default)]
    until_ms: u64,
    /// Length of the last cooldown, so an escalating backoff keeps escalating.
    #[serde(default)]
    cooldown_ms: u64,
    /// How many failures in a row, so a restart does not restart the count.
    #[serde(default)]
    consecutive: u32,
    /// Last error text, for the human reading `/api/accounts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
}

/// Unix millis now, saturating at the epoch.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Where breaker state lives: beside the config file, so a checkout that is
/// copied wholesale keeps its account health with it.
#[must_use]
pub fn default_state_path() -> PathBuf {
    crate::config::CONFIG_PATH.parent().map_or_else(
        || PathBuf::from("grok-breakers.json"),
        |parent| parent.join("grok-breakers.json"),
    )
}

/// All accounts known to this process.
#[derive(Debug)]
pub struct Registry {
    slots: Vec<Arc<AccountSlot>>,
    cursor: AtomicUsize,
    max_inflight: usize,
    min_interval: Duration,
}

impl Registry {
    /// Builds a registry from configuration, rejecting empty cookies up front.
    ///
    /// # Errors
    /// Returns the validation message of the first account that cannot be used.
    pub fn new(
        accounts: Vec<GrokAccount>,
        max_inflight: usize,
        min_interval: Duration,
    ) -> Result<Self, String> {
        let mut slots = Vec::with_capacity(accounts.len());
        for account in accounts {
            slots.push(Arc::new(AccountSlot::new(account)?));
        }
        Ok(Self {
            slots,
            cursor: AtomicUsize::new(0),
            max_inflight: max_inflight.max(1),
            min_interval,
        })
    }

    /// Reads breaker state from `path` into the slots.
    ///
    /// Called on every registry build, which is what makes a config edit — adding
    /// an account, pinning a profile — stop resetting the health of the accounts
    /// that were already there. A missing or unreadable file is not an error: the
    /// engine starts with healthy accounts and learns otherwise from the sites.
    pub fn restore_breakers(&self, path: &Path) {
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Ok(stored) = serde_json::from_slice::<HashMap<String, StoredBreaker>>(&bytes) else {
            tracing::warn!(path = %path.display(), "ignoring unreadable grok breaker state");
            return;
        };
        for slot in &self.slots {
            if let Some(state) = stored
                .get(&slot.identity())
                .or_else(|| stored.get(slot.label()))
            {
                slot.restore_breaker(state.clone());
            }
        }
    }

    /// Writes breaker state to `path`, atomically.
    ///
    /// Written through a temporary file and renamed, because the file is rewritten
    /// on every failure and a crash mid-write must not leave a pool that believes
    /// every account is healthy.
    pub fn persist_breakers(&self, path: &Path) {
        static WRITE: Mutex<()> = Mutex::new(());
        let _writer = lock(&WRITE);
        let mut map = HashMap::with_capacity(self.slots.len());
        for slot in &self.slots {
            let stored = slot.stored_breaker();
            let quiet = stored.quarantined.is_none()
                && stored.until_ms == 0
                && stored.consecutive == 0
                && stored.cooldown_ms == 0;
            if !quiet {
                map.insert(slot.identity(), stored);
            }
        }
        let Ok(json) = serde_json::to_vec_pretty(&map) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            tracing::warn!(%error, "could not create the breaker state directory");
            return;
        }
        if let Err(error) = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, path)) {
            tracing::warn!(%error, path = %path.display(), "could not persist grok breaker state");
        }
    }

    /// Number of configured accounts.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether no account is configured at all.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Every slot, for diagnostics.
    pub fn slots(&self) -> &[Arc<AccountSlot>] {
        &self.slots
    }

    /// Claims an account, skipping busy, cooling and quarantined ones.
    ///
    /// Round-robin from a cursor rather than "first available": a fixed order
    /// hammers the first account until it fails, which is exactly the pattern
    /// that gets one account banned while the rest sit idle.
    ///
    /// # Errors
    /// [`GrokError::NoAccount`] when none can serve and the reason is permanent,
    /// [`GrokError::RateLimit`] with the shortest wait when they are all busy.
    pub fn acquire(&self) -> Result<Lease, GrokError> {
        self.acquire_for(super::models::GrokTier::Basic, None)
    }

    pub(crate) fn ready_plan(&self) -> Option<super::models::GrokTier> {
        self.slots
            .iter()
            .filter(|s| {
                matches!(
                    s.availability(self.max_inflight),
                    Availability::Ready | Availability::Busy
                )
            })
            .map(|s| s.account.tier)
            .max()
    }

    pub(crate) fn acquire_for(
        &self,
        minimum: super::models::GrokTier,
        pinned: Option<&str>,
    ) -> Result<Lease, GrokError> {
        if self.slots.is_empty() {
            return Err(GrokError::NoAccount {
                detail: "no grok account is configured; add [[grok_accounts]] to clover.toml"
                    .to_string(),
            });
        }
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % self.slots.len();
        let mut seen_busy = false;
        let mut earliest: Option<Duration> = None;
        let mut reasons: Vec<String> = Vec::new();
        for offset in 0..self.slots.len() {
            let slot = &self.slots[(start + offset) % self.slots.len()];
            if slot.account.tier < minimum || pinned.is_some_and(|id| id != slot.identity()) {
                continue;
            }
            match slot.availability(self.max_inflight) {
                Availability::Ready => {
                    if !slot.interval_elapsed() {
                        // Spacing gate: note how long, keep looking, so a single
                        // account does not block the pool.
                        if let Some(wait) = slot.ready_in() {
                            earliest = Some(earliest.map_or(wait, |best| best.min(wait)));
                        }
                        continue;
                    }
                    if slot.take(self.min_interval, self.max_inflight) {
                        return Ok(Lease {
                            slot: Arc::clone(slot),
                        });
                    }
                    seen_busy = true;
                }
                Availability::Busy => seen_busy = true,
                Availability::Cooling { .. } => {
                    if let Some(wait) = slot.ready_in() {
                        earliest = Some(earliest.map_or(wait, |best| best.min(wait)));
                    } else {
                        // Cooling with no interval left still has to report the
                        // cooldown, so the caller waits the right amount.
                        earliest =
                            Some(earliest.map_or(BASE_COOLDOWN, |best| best.min(BASE_COOLDOWN)));
                    }
                }
                Availability::Quarantined { reason } => {
                    reasons.push(format!("{}: {reason}", slot.label()));
                }
            }
        }
        if seen_busy || earliest.is_some() {
            return Err(GrokError::RateLimit {
                retry_after: earliest,
            });
        }
        if !reasons.is_empty() {
            return Err(GrokError::NoAccount {
                detail: reasons.join("; "),
            });
        }
        Err(GrokError::NoAccount {
            detail: "no eligible account for this plan or conversation".into(),
        })
    }

    /// Snapshot for logs and the config page.
    pub fn snapshot(&self) -> Vec<AccountSnapshot> {
        self.slots
            .iter()
            .map(|slot| AccountSnapshot {
                label: slot.label().to_string(),
                profile: slot.profile.clone(),
                availability: slot.availability(self.max_inflight),
                user_id_known: slot.user_id().is_some(),
            })
            .collect()
    }
}

/// One row of [`Registry::snapshot`].
#[derive(Debug, Clone)]
pub struct AccountSnapshot {
    /// Account label.
    pub label: String,
    /// Pinned fingerprint profile.
    pub profile: String,
    /// Whether it can serve right now.
    pub availability: Availability,
    /// Whether the site id has been resolved.
    pub user_id_known: bool,
}

/// Milliseconds since the epoch, saturating rather than panicking.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(label: &str) -> GrokAccount {
        GrokAccount {
            label: Some(label.into()),
            cookie: format!("sso={label}"),
            ..Default::default()
        }
    }

    fn registry(count: usize) -> Registry {
        let accounts = (0..count).map(|i| account(&format!("acc{i}"))).collect();
        Registry::new(accounts, 1, Duration::ZERO).expect("registry")
    }

    #[test]
    fn explicit_limit_is_not_shortened_and_paid_selection_never_uses_basic() {
        use crate::providers::grok::models::GrokTier;
        let free = account("free");
        let mut premium = account("paid");
        premium.tier = GrokTier::Super;
        let registry = Registry::new(vec![free, premium], 1, Duration::ZERO).unwrap();
        let lease = registry.acquire_for(GrokTier::Super, None).unwrap();
        assert_eq!(lease.slot().label(), "paid");
        let wait = Duration::from_secs(21576);
        lease.slot().report_failure(
            &GrokError::RateLimit {
                retry_after: Some(wait),
            },
            Some(wait),
        );
        lease.slot().report_failure(
            &GrokError::RateLimit {
                retry_after: Some(Duration::from_secs(5)),
            },
            Some(Duration::from_secs(5)),
        );
        lease.slot().report_success();
        assert!(lease.slot().ready_in().unwrap().as_secs() >= 21574);
        let pinned = lease.slot().identity();
        assert!(
            registry
                .acquire_for(GrokTier::Basic, Some(&pinned))
                .is_err()
        );
        drop(lease);
        assert!(registry.acquire_for(GrokTier::Super, None).is_err());
        assert_eq!(registry.acquire().unwrap().slot().label(), "free");
    }

    #[test]
    fn empty_registry_reports_a_configuration_problem() {
        let registry = Registry::new(Vec::new(), 1, Duration::ZERO).expect("valid");
        assert!(registry.is_empty());
        match registry.acquire() {
            Err(GrokError::NoAccount { detail }) => assert!(detail.contains("grok_accounts")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn empty_cookie_is_rejected_at_construction() {
        let bad = GrokAccount {
            label: Some("x".into()),
            cookie: "  ".into(),
            profile: None,
            ..Default::default()
        };
        assert!(Registry::new(vec![bad], 1, Duration::ZERO).is_err());
    }

    #[test]
    fn in_flight_cap_is_enforced_per_account() {
        let registry = registry(1);
        let first = registry.acquire().expect("first lease");
        assert!(matches!(
            registry.acquire(),
            Err(GrokError::RateLimit { .. })
        ));
        drop(first);
        assert!(
            registry.acquire().is_ok(),
            "slot must be reusable after release"
        );
    }

    #[test]
    fn round_robin_spreads_requests_across_accounts() {
        let registry = registry(2);
        let first = registry.acquire().expect("first");
        let label1 = first.slot().label().to_string();
        let second = registry.acquire().expect("second");
        let label2 = second.slot().label().to_string();
        assert_ne!(
            label1, label2,
            "two accounts must not both hit the first slot"
        );
    }

    #[test]
    fn auth_failure_quarantines_the_account_immediately() {
        let registry = registry(1);
        let lease = registry.acquire().expect("lease");
        lease.slot().report_failure(
            &GrokError::Auth {
                account: "acc0".into(),
            },
            None,
        );
        let snapshot = registry.snapshot();
        assert!(matches!(
            snapshot[0].availability,
            Availability::Quarantined { .. }
        ));
        match registry.acquire() {
            Err(GrokError::NoAccount { detail }) => assert!(detail.contains("acc0")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn antibot_quarantines_and_a_success_does_not_lift_it() {
        let slot = AccountSlot::new(account("a")).expect("slot");
        slot.report_failure(&GrokError::AntiBot, None);
        slot.report_success();
        assert!(matches!(
            slot.availability(1),
            Availability::Quarantined { .. }
        ));
        slot.clear_quarantine();
        assert_eq!(slot.availability(1), Availability::Ready);
    }

    #[test]
    fn rate_limit_cools_down_with_the_requested_delay() {
        let slot = AccountSlot::new(account("a")).expect("slot");
        slot.report_failure(
            &GrokError::RateLimit {
                retry_after: Some(Duration::from_secs(30)),
            },
            Some(Duration::from_secs(30)),
        );
        match slot.availability(1) {
            Availability::Cooling { until } => {
                let wait = until.saturating_duration_since(Instant::now());
                assert!(
                    wait > Duration::from_secs(20),
                    "cooldown too short: {wait:?}"
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_cooling_account_reports_the_cooldown_not_the_spacing() {
        // Live bug: after a quota error the account was parked for fifteen
        // minutes, but the caller was told "retry in 1s" because only the spacing
        // gate was consulted.
        let slot = AccountSlot::new(account("a")).expect("slot");
        slot.report_failure(
            &GrokError::Quota {
                account: "a".into(),
            },
            None,
        );
        let wait = slot
            .ready_in()
            .expect("a parked account must report a wait");
        assert!(
            wait > Duration::from_secs(60),
            "cooldown reported as {wait:?}, which is the spacing gate"
        );
    }

    #[test]
    fn a_quota_exhausted_account_is_parked_for_hours_not_minutes() {
        let slot = AccountSlot::new(account("a")).expect("slot");
        slot.report_failure(
            &GrokError::Quota {
                account: "a".into(),
            },
            None,
        );
        let wait = slot.ready_in().expect("parked accounts report a wait");
        assert!(
            wait > Duration::from_hours(3),
            "quota park is only {wait:?}; the next turn would waste itself on it"
        );
    }

    #[test]
    fn a_ready_account_reports_no_wait() {
        let slot = AccountSlot::new(account("a")).expect("slot");
        assert_eq!(slot.ready_in(), None);
    }

    #[test]
    fn repeated_failures_escalate_then_quarantine() {
        let slot = AccountSlot::new(account("a")).expect("slot");
        let error = GrokError::Upstream {
            message: "boom".into(),
            code: Some(503),
        };
        let mut cooldowns = Vec::new();
        for _ in 0..(FAILURES_TO_QUARANTINE - 1) {
            slot.report_failure(&error, None);
            if let Availability::Cooling { until } = slot.availability(1) {
                cooldowns.push(until.saturating_duration_since(Instant::now()));
            }
        }
        assert!(cooldowns.len() >= 2);
        assert!(
            cooldowns.last() > cooldowns.first(),
            "cooldown must grow: {cooldowns:?}"
        );
        slot.report_failure(&error, None);
        assert!(matches!(
            slot.availability(1),
            Availability::Quarantined { .. }
        ));
    }

    #[test]
    fn minimum_interval_gates_the_same_account() {
        let accounts = vec![account("solo")];
        let registry = Registry::new(accounts, 1, Duration::from_secs(30)).expect("registry");
        let lease = registry.acquire().expect("first");
        drop(lease);
        match registry.acquire() {
            // With one account and a live spacing gate, the request has to wait
            // rather than be served immediately.
            Err(GrokError::RateLimit { retry_after }) => {
                assert!(retry_after.is_some(), "must report how long to wait");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn profile_is_pinned_from_configuration_or_defaulted() {
        let slot = AccountSlot::new(account("a")).expect("slot");
        assert_eq!(slot.profile, DEFAULT_PROFILE);
        let pinned = GrokAccount {
            label: Some("b".into()),
            cookie: "sso=b".into(),
            profile: Some("firefox139".into()),
            ..Default::default()
        };
        let slot = AccountSlot::new(pinned).expect("slot");
        assert_eq!(slot.profile, "firefox139");
    }

    #[test]
    fn snapshot_survives_an_unresolved_user_id() {
        let registry = registry(1);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert!(!snapshot[0].user_id_known);
        registry.slots()[0].set_user_id("u-1");
        assert!(registry.snapshot()[0].user_id_known);
    }
    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("clover-breakers-{}-{tag}.json", std::process::id()))
    }

    #[test]
    fn a_cooldown_survives_a_restart() {
        let path = temp_path("cooldown");
        let _ = std::fs::remove_file(&path);
        let before = registry(1);
        before.slots()[0].report_failure(
            &GrokError::RateLimit {
                retry_after: Some(Duration::from_secs(120)),
            },
            Some(Duration::from_secs(120)),
        );
        before.persist_breakers(&path);

        // A new process, same config: it must not treat the account as healthy.
        let after = registry(1);
        assert!(
            after.slots()[0].ready_in().is_none(),
            "fresh registry starts ready"
        );
        after.restore_breakers(&path);
        let wait = after.slots()[0].ready_in().expect("cooling after restore");
        assert!(
            wait > Duration::from_secs(60),
            "cooldown came back as {wait:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_quarantine_survives_a_restart() {
        let path = temp_path("quarantine");
        let _ = std::fs::remove_file(&path);
        let before = registry(1);
        before.slots()[0].report_failure(
            &GrokError::Auth {
                account: "acc0".into(),
            },
            None,
        );
        before.persist_breakers(&path);

        let after = registry(1);
        after.restore_breakers(&path);
        assert!(matches!(
            after.slots()[0].availability(1),
            Availability::Quarantined { .. }
        ));
        assert!(
            after.acquire().is_err(),
            "a parked account must not be leased"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_wait_that_elapsed_while_down_is_not_restored() {
        // Parking an account for a wait that already happened would take a healthy
        // account out of rotation for nothing.
        let path = temp_path("expired");
        let stale = format!(
            r#"{{"acc0":{{"until_ms":{},"cooldown_ms":900000}}}}"#,
            now_ms().saturating_sub(1_000)
        );
        std::fs::write(&path, stale).expect("write");
        let registry = registry(1);
        registry.restore_breakers(&path);
        assert!(registry.slots()[0].ready_in().is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_healthy_pool_writes_no_state_and_survives_garbage() {
        let path = temp_path("healthy");
        let _ = std::fs::remove_file(&path);
        let registry = registry(2);
        registry.persist_breakers(&path);
        let written = std::fs::read_to_string(&path).expect("state file");
        assert_eq!(written.trim(), "{}", "healthy accounts must not be parked");

        std::fs::write(&path, b"not json at all").expect("write");
        registry.restore_breakers(&path); // must not panic or park anything
        assert!(registry.slots()[0].ready_in().is_none());
        let _ = std::fs::remove_file(&path);
    }
}
