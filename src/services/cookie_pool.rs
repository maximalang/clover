use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};

use chrono::Utc;
use colored::Colorize;
use serde::Serialize;
use tracing::{error, info, warn};

use crate::{
    config::{
        CLEWDR_CONFIG, ClewdrCookie, CookieSnapshot, CookieStatus, Reason, UsageBreakdown,
        UselessCookie, take_global_cookies,
    },
    error::ClewdrError,
    providers::shared::availability::MIN_ACCOUNT_INTERVAL,
};

const INTERVAL: u64 = 300;
const SESSION_WINDOW_SECS: i64 = 5 * 60 * 60; // 5h
const WEEKLY_WINDOW_SECS: i64 = 7 * 24 * 60 * 60; // 7d

/// How many prompt hashes keep a remembered cookie
const STICKY_CAPACITY: usize = 1000;
/// How long a remembered cookie survives without being asked for again
const STICKY_IDLE: Duration = Duration::from_hours(1);

/// Remembers which cookie served a given prompt hash, so repeated requests
/// with the same system prompt keep hitting the same upstream account.
///
/// Bounded by both idleness and capacity, because the keys are attacker-
/// influenced: a caller varying the prompt would otherwise grow this forever.
/// Purely an optimisation — a miss costs a different cookie, nothing more — so
/// eviction only has to be approximately least-recently-used, which a linear
/// scan over at most [`STICKY_CAPACITY`] entries gives cheaply enough for a
/// path that already runs under the pool's mutex.
#[derive(Debug)]
struct StickyCookies {
    entries: HashMap<u64, (CookieStatus, Instant)>,
}

impl StickyCookies {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// The cookie remembered for `hash`, renewing its idle deadline.
    fn get(&mut self, hash: u64) -> Option<CookieStatus> {
        let now = Instant::now();
        let (cookie, last_used) = self.entries.get_mut(&hash)?;
        if now.duration_since(*last_used) >= STICKY_IDLE {
            self.entries.remove(&hash);
            return None;
        }
        *last_used = now;
        Some(cookie.clone())
    }

    /// Remembers `cookie` for `hash`, evicting if that would exceed capacity.
    fn insert(&mut self, hash: u64, cookie: CookieStatus) {
        let now = Instant::now();
        if !self.entries.contains_key(&hash) && self.entries.len() >= STICKY_CAPACITY {
            self.entries
                .retain(|_, (_, last_used)| now.duration_since(*last_used) < STICKY_IDLE);
            if self.entries.len() >= STICKY_CAPACITY
                && let Some(&oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, last_used))| *last_used)
                    .map(|(hash, _)| hash)
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(hash, (cookie, now));
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct CookieStatusInfo {
    pub valid: Vec<CookieStatus>,
    pub exhausted: Vec<CookieStatus>,
    pub invalid: Vec<UselessCookie>,
}

/// The cookie pool's data, and the only owner of it.
///
/// Every method here is synchronous and runs under [`CookiePool`]'s mutex, so
/// operations are serialized the same way a single-threaded owner would
/// serialize them. Nothing in here may block or await.
#[derive(Debug)]
struct PoolState {
    valid: VecDeque<CookieStatus>,
    exhausted: HashSet<CookieStatus>,
    invalid: HashSet<UselessCookie>,
    sticky: StickyCookies,
    /// When each cookie was last dispatched, per account. Spacing is a property
    /// of the account, not of the request, so it is not sticky-keyed.
    last_used: HashMap<ClewdrCookie, Instant>,
    /// Gap enforced between two dispatches on the same account.
    min_interval: Duration,
    // Queue a save, not a possibly obsolete copy of the account list.
    owner: Weak<Mutex<PoolState>>,
}

impl PoolState {
    /// Builds the initial pool by taking ownership of the config's cookies
    fn from_config(owner: Weak<Mutex<Self>>) -> Self {
        let loaded = take_global_cookies();
        // A cookie with a reset time is still cooling down; the rest are usable.
        let (usable, cooling): (Vec<_>, Vec<_>) = loaded
            .cookies
            .into_iter()
            .partition(|c| c.reset_time.is_none());
        let valid = VecDeque::from(usable);
        let exhausted = cooling.into_iter().collect::<HashSet<_>>();
        let invalid = loaded.wasted;

        Self {
            valid,
            exhausted,
            invalid,
            sticky: StickyCookies::new(),
            last_used: HashMap::new(),
            min_interval: MIN_ACCOUNT_INTERVAL,
            owner,
        }
    }

    /// The pool's cookies in the shape the config file expects
    fn snapshot(&self) -> CookieSnapshot {
        CookieSnapshot {
            cookies: self
                .valid
                .iter()
                .chain(self.exhausted.iter())
                .cloned()
                .collect(),
            wasted: self.invalid.clone(),
        }
    }

    /// Persists the pool alongside the current settings, in the background.
    ///
    /// Spawned rather than awaited because callers hold the pool lock, which
    /// must not be held across file I/O.
    fn save(&self) {
        let Some(state) = self.owner.upgrade() else {
            return;
        };
        if cfg!(test) || CLEWDR_CONFIG.load().no_fs {
            return;
        }
        let pool = CookiePool { state };
        tokio::spawn(async move {
            if let Err(e) = pool.persist().await {
                error!("Failed to save config: {}", e);
            }
        });
    }

    /// Logs the current state of cookie collections
    fn log(&self) {
        info!(
            "Valid: {}, Exhausted: {}, Invalid: {}",
            self.valid.len().to_string().green(),
            self.exhausted.len().to_string().yellow(),
            self.invalid.len().to_string().red(),
        );
    }

    /// Checks and resets cookies that have passed their reset time
    fn reset(&mut self) {
        let mut reset_cookies = Vec::new();
        self.exhausted.retain(|cookie| {
            let reset_cookie = cookie.clone().reset();
            if reset_cookie.reset_time.is_none() {
                reset_cookies.push(reset_cookie);
                false
            } else {
                true
            }
        });
        if reset_cookies.is_empty() {
            return;
        }
        // 将重置的 cookies 放回 valid，并进行增量 upsert
        for c in reset_cookies {
            self.valid.push_back(c);
        }
        self.save();
        self.log();
    }

    /// Reset in-memory usage buckets when local reset boundaries have elapsed.
    /// This avoids stale counters when cooldown windows expire between requests.
    fn refresh_usage_windows(&mut self) -> bool {
        fn reset_if_due(
            has_reset: Option<bool>,
            resets_at: &mut Option<i64>,
            usage: &mut UsageBreakdown,
            window_secs: i64,
            now: i64,
        ) -> bool {
            if has_reset == Some(true) && resets_at.is_some_and(|ts| now >= ts) {
                *usage = UsageBreakdown::default();
                *resets_at = Some(now + window_secs);
                return true;
            }
            false
        }

        let now = Utc::now().timestamp();
        let mut changed = false;

        let apply_resets = |cookie: &mut CookieStatus| {
            let mut cookie_changed = reset_if_due(
                cookie.session_has_reset,
                &mut cookie.session_resets_at,
                &mut cookie.session_usage,
                SESSION_WINDOW_SECS,
                now,
            );
            cookie_changed |= reset_if_due(
                cookie.weekly_has_reset,
                &mut cookie.weekly_resets_at,
                &mut cookie.weekly_usage,
                WEEKLY_WINDOW_SECS,
                now,
            );
            cookie_changed |= reset_if_due(
                cookie.weekly_sonnet_has_reset,
                &mut cookie.weekly_sonnet_resets_at,
                &mut cookie.weekly_sonnet_usage,
                WEEKLY_WINDOW_SECS,
                now,
            );
            cookie_changed
        };

        for cookie in &mut self.valid {
            changed |= apply_resets(cookie);
        }

        if !self.exhausted.is_empty() {
            let mut new_exhausted = HashSet::with_capacity(self.exhausted.len());
            for mut cookie in self.exhausted.drain() {
                changed |= apply_resets(&mut cookie);
                new_exhausted.insert(cookie);
            }
            self.exhausted = new_exhausted;
        }

        changed
    }

    /// Refreshes elapsed usage windows, persisting only if something moved
    fn refresh_usage_windows_and_save(&mut self) {
        if self.refresh_usage_windows() {
            self.save();
        }
    }

    fn active(&self, cookie: &CookieStatus) -> bool {
        !self.invalid.iter().any(|entry| entry == cookie)
            && cookie
                .reset_time
                .is_none_or(|t| t <= Utc::now().timestamp())
    }

    fn spacing(&self, cookie: &CookieStatus) -> Duration {
        self.last_used
            .get(&cookie.cookie)
            .map_or(Duration::ZERO, |last| {
                self.min_interval.saturating_sub(last.elapsed())
            })
    }

    fn eligible(&self, cookie: &CookieStatus) -> bool {
        self.active(cookie) && self.spacing(cookie).is_zero()
    }

    fn dispatch(&mut self, hash: Option<u64>) -> Result<CookieStatus, ClewdrError> {
        self.reset();
        let preferred = hash.and_then(|h| self.sticky.get(h));
        let index = preferred
            .and_then(|saved| {
                self.valid
                    .iter()
                    .position(|c| *c == saved && self.eligible(c))
            })
            .or_else(|| self.valid.iter().position(|c| self.eligible(c)));
        let Some(cookie) = index.and_then(|i| self.valid.remove(i)) else {
            let now = Utc::now().timestamp();
            let soon = self
                .valid
                .iter()
                .filter_map(|c| self.last_used.get(&c.cookie))
                .map(|last| {
                    let left = self.min_interval.saturating_sub(last.elapsed());
                    now + i64::try_from(left.as_millis().div_ceil(1000))
                        .unwrap_or(2)
                        .max(1)
                })
                .chain(self.exhausted.iter().filter_map(|c| c.reset_time))
                .min();
            return Err(soon.map_or(ClewdrError::NoCookieAvailable, |until| {
                ClewdrError::InvalidCookie {
                    reason: Reason::TooManyRequest(until),
                }
            }));
        };
        self.last_used.insert(cookie.cookie.clone(), Instant::now());
        self.valid.push_back(cookie.clone());
        if let Some(h) = hash {
            self.sticky.insert(h, cookie.clone());
        }
        Ok(cookie)
    }

    /// Collects a returned cookie and processes it based on the return reason
    fn collect(&mut self, mut cookie: CookieStatus, reason: Option<Reason>) {
        let Some(reason) = reason else {
            if let Some(existing) = self.valid.iter_mut().find(|c| **c == cookie) {
                *existing = cookie;
                self.save();
            }
            return;
        };
        // A late failure cannot resurrect an account removed during a turn.
        if !self.valid.contains(&cookie) && !self.exhausted.contains(&cookie) {
            return;
        }
        match reason {
            Reason::NormalPro => {
                return;
            }
            // Both carry a reset timestamp, so the cookie is only parked.
            Reason::TooManyRequest(at) | Reason::Restricted(at) => {
                let now = Utc::now().timestamp();
                // A reset that is not in the future is not a cooldown, it is a
                // stale or skewed timestamp. Honouring it would put the cookie
                // straight back into rotation, which is the replay the limit
                // exists to prevent.
                let cooldown = if at > now { at } else { now + 60 };
                self.valid.retain(|c| *c != cookie);
                let previous = self
                    .exhausted
                    .take(&cookie)
                    .and_then(|c| c.reset_time)
                    .unwrap_or_default();
                cookie.reset_time = Some(cooldown.max(previous));
                cookie.reset_window_usage();
                self.last_used.remove(&cookie.cookie);
                self.exhausted.insert(cookie);
            }
            // Everything else retires the cookie for good.
            _ => {
                self.valid.retain(|c| *c != cookie);
                self.exhausted.remove(&cookie);
                let mut removed = cookie.clone();
                removed.reset_window_usage();
                if self
                    .invalid
                    .insert(UselessCookie::new(removed.cookie.clone(), reason))
                {
                    self.last_used.remove(&cookie.cookie);
                }
            }
        }
        self.save();
        self.log();
    }

    /// Accepts a new cookie into the valid collection
    fn accept(&mut self, cookie: CookieStatus) {
        if self.valid.contains(&cookie)
            || self.exhausted.contains(&cookie)
            || self.invalid.iter().any(|c| *c == cookie)
        {
            warn!("Cookie already exists");
            return;
        }
        // A cookie that arrives still cooling (restored config, imported
        // account) must not be handed out before its deadline; it joins the
        // cooling set, not the ready one.
        if let Some(reset) = cookie.reset_time
            && reset > Utc::now().timestamp()
        {
            self.exhausted.insert(cookie);
        } else {
            self.last_used.remove(&cookie.cookie);
            self.valid.push_back(cookie);
        }
        self.save();
        self.log();
    }

    /// Creates a report of all cookie statuses
    fn report(&self) -> CookieStatusInfo {
        CookieStatusInfo {
            valid: self.valid.iter().cloned().collect(),
            exhausted: self.exhausted.iter().cloned().collect(),
            invalid: self.invalid.iter().cloned().collect(),
        }
    }

    /// Deletes a cookie from all collections
    fn delete(&mut self, cookie: &CookieStatus) -> Result<(), ClewdrError> {
        let mut found = false;
        self.valid.retain(|c| {
            found |= c == cookie;
            c != cookie
        });
        let useless = UselessCookie::new(cookie.cookie.clone(), Reason::Null);
        found |= self.exhausted.remove(cookie) | self.invalid.remove(&useless);

        if found {
            self.last_used.remove(&cookie.cookie);
            self.save();
            self.log();
            Ok(())
        } else {
            Err(ClewdrError::UnexpectedNone {
                msg: "Delete operation did not find the cookie",
            })
        }
    }
}

/// Shared handle to the cookie pool.
///
/// Cheap to clone; every clone talks to the same [`PoolState`]. All critical
/// sections are short and synchronous, so callers never await on the pool.
#[derive(Clone, Debug)]
pub struct CookiePool {
    state: Arc<Mutex<PoolState>>,
}

impl CookiePool {
    /// Loads the pool from the configuration and starts its reset ticker
    #[must_use]
    pub fn start() -> Self {
        let pool = Self {
            state: Arc::new_cyclic(|owner| Mutex::new(PoolState::from_config(owner.clone()))),
        };
        {
            let state = pool.lock();
            state.log();
            state.save();
        }
        pool.spawn_reset_ticker();
        pool
    }

    // Shared by explicit Claude edits, the startup save and background
    // updates. Read both snapshots only after any settings edit publishes.
    pub(crate) async fn persist(&self) -> Result<(), ClewdrError> {
        let _guard = crate::config::SETTINGS_WRITE.lock().await;
        let config = CLEWDR_CONFIG.load_full();
        config.save(&self.snapshot()).await
    }

    /// Local pacing is not an upstream outage and must not hide a model.
    /// A genuine provider wait is checked separately by health and the catalog.
    pub(crate) fn active_keys(&self, endpoint: &str) -> Vec<String> {
        let mut state = self.lock();
        state.reset();
        state
            .valid
            .iter()
            .filter(|c| state.active(c))
            .map(|c| crate::providers::shared::availability::key(endpoint, &c.cookie))
            .collect()
    }

    /// The pool is only ever poisoned by a panic in one of the short,
    /// side-effect-free critical sections above, so the state stays usable.
    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Periodically expires usage windows and un-parks cooled-down cookies.
    /// The ticker holds only a [`Weak`] reference, so it stops on its own once
    /// the last pool handle is dropped.
    fn spawn_reset_ticker(&self) {
        let weak: Weak<Mutex<PoolState>> = Arc::downgrade(&self.state);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(INTERVAL));
            loop {
                interval.tick().await;
                let Some(state) = weak.upgrade() else {
                    break;
                };
                {
                    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.refresh_usage_windows_and_save();
                    state.reset();
                }
            }
        });
    }

    /// Takes a cookie out of the rotation, preferring the one previously
    /// dispatched for `cache_hash` so identical system prompts stay sticky.
    ///
    /// # Errors
    /// [`ClewdrError::NoCookieAvailable`] if the valid pool is empty.
    pub fn request(&self, cache_hash: Option<u64>) -> Result<CookieStatus, ClewdrError> {
        // Claude Code and Web share the same upstream wait, including token counts.
        if let Some(wait) = crate::providers::shared::availability::wait_for("claude") {
            let deadline = Utc::now()
                .timestamp()
                .saturating_add(i64::try_from(wait.as_secs()).unwrap_or(i64::MAX));
            return Err(ClewdrError::InvalidCookie {
                reason: Reason::TooManyRequest(deadline),
            });
        }
        self.lock().dispatch(cache_hash)
    }

    /// Wait once, only for local pacing and never under the pool lock. Re-run
    /// admission after waking, so a newer refusal or concurrent turn wins.
    pub(crate) async fn request_paced(
        &self,
        hash: Option<u64>,
    ) -> Result<CookieStatus, ClewdrError> {
        let error = match self.request(hash) {
            Ok(cookie) => return Ok(cookie),
            Err(error) => error,
        };
        if crate::providers::shared::availability::wait_for("claude").is_some() {
            return Err(error);
        }
        let spacing = {
            let state = self.lock();
            state
                .valid
                .iter()
                .filter(|c| state.active(c))
                .map(|c| state.spacing(c))
                .min()
        };
        if let Some(wait) = spacing {
            tokio::time::sleep(wait).await;
            return self.request(hash);
        }
        Err(error)
    }

    /// Merge a completed turn into current counters instead of writing back a stale snapshot.
    pub(crate) fn record_usage(
        &self,
        cookie: &CookieStatus,
        input: u64,
        output: u64,
        family: crate::config::ModelFamily,
    ) {
        let mut state = self.lock();
        if let Some(current) = state.valid.iter_mut().find(|c| *c == cookie) {
            current.add_and_bucket_usage(input, output, family);
            state.save();
        }
    }

    /// Returns a cookie to the pool. `reason` retires or parks it; `None` just
    /// writes back the cookie's updated usage counters.
    pub fn return_cookie(&self, cookie: CookieStatus, reason: Option<Reason>) {
        self.lock().collect(cookie, reason);
    }

    /// Adds a new cookie. Duplicates are ignored with a warning.
    pub fn submit(&self, cookie: CookieStatus) {
        self.lock().accept(cookie);
    }

    /// The pool's cookies in the shape the config file expects, for callers
    /// that need to persist the config without owning the cookies themselves.
    #[must_use]
    pub fn snapshot(&self) -> CookieSnapshot {
        self.lock().snapshot()
    }

    /// Snapshot of every cookie the pool knows about
    #[must_use]
    pub fn status(&self) -> CookieStatusInfo {
        let mut state = self.lock();
        state.refresh_usage_windows_and_save();
        state.report()
    }

    /// Removes a cookie from every collection.
    ///
    /// # Errors
    /// [`ClewdrError::UnexpectedNone`] if the pool has never seen the cookie.
    pub fn delete(&self, cookie: &CookieStatus) -> Result<(), ClewdrError> {
        self.lock().delete(cookie)
    }
}

#[cfg(test)]
mod sticky_tests {
    use super::*;

    /// A distinct, well-formed cookie per `tag`.
    fn cookie(tag: char) -> CookieStatus {
        let raw = format!(
            "sk-ant-sid01-{}-{}AA",
            str::repeat(&tag.to_string(), 86),
            "b".repeat(6)
        );
        CookieStatus::new(&raw, None).expect("valid test cookie")
    }

    fn single_account() -> CookiePool {
        CookiePool {
            state: Arc::new(Mutex::new(PoolState {
                valid: VecDeque::from([cookie('a')]),
                exhausted: HashSet::new(),
                invalid: HashSet::new(),
                sticky: StickyCookies::new(),
                last_used: HashMap::new(),
                min_interval: Duration::from_millis(100),
                owner: Weak::new(),
            })),
        }
    }

    #[tokio::test]
    async fn claude_save_waits_for_an_in_flight_route_change() {
        let pool = single_account();
        let guard = crate::config::SETTINGS_WRITE.lock().await;
        let mut save = std::pin::pin!(pool.persist());
        assert!(futures::poll!(&mut save).is_pending());
        // Drop the future while blocked: do not touch global data or disk.
        drop(guard);
    }

    fn two_accounts() -> CookiePool {
        let pool = single_account();
        pool.lock().valid.push_back(cookie('b'));
        pool
    }

    #[tokio::test]
    async fn local_account_cooldown_allows_a_different_independent_turn() {
        use crate::providers::shared::availability as av;
        let _isolation = av::CLAUDE_WAIT_TEST.lock().await;
        av::clear_site_for_test("claude");
        let pool = two_accounts();
        let first = pool.request_paced(None).await.unwrap();
        pool.return_cookie(
            first.clone(),
            Some(Reason::TooManyRequest(Utc::now().timestamp() + 900)),
        );
        assert_eq!(pool.request_paced(None).await.unwrap(), cookie('b'));
        assert_ne!(first, cookie('b'));
    }

    #[tokio::test]
    async fn reset_timestamp_does_not_identify_a_private_quota() {
        use crate::{error::CheckClaudeErr, providers::shared::availability as av};
        let _isolation = av::CLAUDE_WAIT_TEST.lock().await;
        av::clear_site_for_test("claude");
        let pool = two_accounts();
        let first = pool.request_paced(None).await.unwrap();
        let reset = Utc::now().timestamp() + 900;
        let raw = http::Response::builder()
            .status(429)
            .header("content-type", "application/json")
            .body(format!(
                r#"{{"error":{{"type":"rate_limit_error","message":"{{\"resetsAt\":{reset}}}"}}}}"#
            ))
            .unwrap();
        let error = wreq::Response::from(raw).check_claude().await.unwrap_err();
        av::observe_claude("claude", &first, "test-model", &Err(error), &pool);
        assert!(av::wait_for("claude").is_some_and(|s| s.as_secs() >= 899));
        assert!(pool.request(None).is_err());
        av::clear_site_for_test("claude");
    }

    #[tokio::test]
    async fn unattributed_429_still_pauses_the_leaf_and_does_not_switch() {
        use crate::{error::CheckClaudeErr, providers::shared::availability as av};
        let _isolation = av::CLAUDE_WAIT_TEST.lock().await;
        av::clear_site_for_test("claude");
        let pool = two_accounts();
        let first = pool.request_paced(None).await.unwrap();
        let raw = http::Response::builder()
            .status(429)
            .header("retry-after", "300")
            .body("{}")
            .unwrap();
        let error = wreq::Response::from(raw).check_claude().await.unwrap_err();
        av::observe_claude("claude", &first, "test-model", &Err(error), &pool);
        assert!(av::wait_for("claude").is_some());
        av::clear_site_for_test("claude");
    }

    #[tokio::test]
    async fn spacing_and_real_cooldowns_have_different_wait_policies() {
        let _isolation = crate::providers::shared::availability::CLAUDE_WAIT_TEST
            .lock()
            .await;
        let pool = single_account();
        let first = pool.lock().dispatch(None).unwrap();
        let initial = pool.lock().last_used[&first.cookie];
        let next = pool.request_paced(None).await.unwrap();
        assert_eq!(next, first);
        assert!(initial.elapsed() >= pool.lock().min_interval);
        pool.return_cookie(
            first,
            Some(Reason::TooManyRequest(Utc::now().timestamp() + 600)),
        );
        let result = tokio::time::timeout(Duration::from_secs(1), pool.request_paced(None))
            .await
            .unwrap();
        assert!(matches!(
            result,
            Err(ClewdrError::InvalidCookie {
                reason: Reason::TooManyRequest(_)
            })
        ));
    }

    #[test]
    fn local_spacing_keeps_the_catalog_stable_but_exhaustion_hides_it() {
        let pool = single_account();
        let active = pool.active_keys("claude");
        assert_eq!(active.len(), 1);
        let c = pool.lock().dispatch(None).unwrap();
        assert!(pool.lock().dispatch(None).is_err());
        assert_eq!(pool.active_keys("claude"), active);
        pool.return_cookie(
            c,
            Some(Reason::TooManyRequest(Utc::now().timestamp() + 500)),
        );
        assert!(pool.active_keys("claude").is_empty());
    }

    #[tokio::test]
    async fn terminal_event_accounts_usage_before_the_consumer_can_drop_it() {
        use futures::StreamExt;
        let pool = single_account();
        let mut state = crate::claude_web_state::ClaudeWebState::new(pool.clone());
        state.stream = true;
        state.cookie = Some(cookie('a'));
        state.usage.input_tokens = 13;
        let raw = concat!(
            "event: completion\ndata: {\"completion\":\"hello world\"}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let response = state
            .transform_response(wreq::Response::from(http::Response::new(raw)))
            .await
            .unwrap();
        let mut stream = response.into_body().into_data_stream();
        while let Some(chunk) = stream.next().await {
            if String::from_utf8_lossy(&chunk.unwrap()).contains("message_stop") {
                drop(stream);
                let usage = &pool.lock().valid[0].lifetime_usage;
                assert_eq!(usage.total_input_tokens, 13);
                assert!(usage.total_output_tokens > 0);
                return;
            }
        }
        panic!("missing terminal frame");
    }

    #[tokio::test]
    async fn refusal_without_json_cannot_keep_the_account_ready() {
        use crate::error::CheckClaudeErr;
        for status in [401, 403] {
            let pool = single_account();
            let raw = http::Response::builder()
                .status(status)
                .body("refused")
                .unwrap();
            let error = wreq::Response::from(raw).check_claude().await.unwrap_err();
            crate::providers::shared::availability::observe_claude(
                "claude",
                &cookie('a'),
                "test-model",
                &Err(error),
                &pool,
            );
            assert!(pool.active_keys("claude").is_empty(), "{status}");
        }
    }

    #[test]
    fn spacing_rotates_and_never_uses_an_exhausted_cookie() {
        let mut state = PoolState {
            valid: VecDeque::from([cookie('a'), cookie('b')]),
            exhausted: HashSet::from([CookieStatus {
                reset_time: Some(Utc::now().timestamp() + 3600),
                ..cookie('c')
            }]),
            invalid: HashSet::new(),
            sticky: StickyCookies::new(),
            last_used: HashMap::new(),
            min_interval: Duration::from_secs(2),
            owner: Weak::new(),
        };
        assert_eq!(state.dispatch(Some(1)).unwrap(), cookie('a'));
        assert_eq!(state.dispatch(Some(1)).unwrap(), cookie('b'));
        assert!(matches!(
            state.dispatch(None),
            Err(ClewdrError::InvalidCookie {
                reason: Reason::TooManyRequest(_)
            })
        ));
        state.last_used.clear();
        assert_eq!(state.dispatch(Some(1)).unwrap(), cookie('b'));
    }

    #[tokio::test]
    async fn quota_overrides_stickiness_and_honors_the_latest_deadline() {
        let mut state = PoolState {
            valid: VecDeque::from([cookie('a'), cookie('b')]),
            exhausted: HashSet::new(),
            invalid: HashSet::new(),
            sticky: StickyCookies::new(),
            last_used: HashMap::new(),
            min_interval: Duration::ZERO,
            owner: Weak::new(),
        };
        let first = state.dispatch(Some(7)).unwrap();
        let deadline = Utc::now().timestamp() + 7200;
        state.collect(first.clone(), Some(Reason::TooManyRequest(deadline)));
        state.collect(first.clone(), Some(Reason::TooManyRequest(deadline - 50)));
        assert_eq!(state.dispatch(Some(7)).unwrap(), cookie('b'));
        state.collect(cookie('b'), Some(Reason::TooManyRequest(deadline + 60)));
        assert!(
            matches!(state.dispatch(None),Err(ClewdrError::InvalidCookie{reason:Reason::TooManyRequest(until)}) if until==deadline)
        );
        let mut expired = state.exhausted.take(&first).unwrap();
        expired.reset_time = Some(Utc::now().timestamp());
        state.exhausted.insert(expired);
        assert_eq!(state.dispatch(None).unwrap(), first);
    }

    #[test]
    fn a_remembered_cookie_comes_back_for_the_same_hash() {
        let mut sticky = StickyCookies::new();
        sticky.insert(1, cookie('a'));

        assert_eq!(sticky.get(1), Some(cookie('a')));
    }

    #[test]
    fn an_unknown_hash_is_a_miss() {
        let mut sticky = StickyCookies::new();
        sticky.insert(1, cookie('a'));

        assert_eq!(sticky.get(2), None);
    }

    #[test]
    fn re_inserting_a_hash_replaces_the_cookie() {
        let mut sticky = StickyCookies::new();
        sticky.insert(1, cookie('a'));
        sticky.insert(1, cookie('b'));

        assert_eq!(sticky.get(1), Some(cookie('b')));
        assert_eq!(sticky.entries.len(), 1);
    }

    /// The keys are prompt hashes, so a caller varying its system prompt
    /// controls how many there are. Without a cap this would grow without
    /// bound for as long as the process runs.
    #[test]
    fn the_map_never_exceeds_its_capacity() {
        let mut sticky = StickyCookies::new();
        for hash in 0..(STICKY_CAPACITY as u64 * 3) {
            sticky.insert(hash, cookie('a'));
        }

        assert!(
            sticky.entries.len() <= STICKY_CAPACITY,
            "grew to {} entries",
            sticky.entries.len()
        );
    }

    /// Overflowing the cap must drop the entry that has gone longest without
    /// being asked for, not an arbitrary one, or a busy prompt would lose its
    /// cookie to a burst of one-off ones.
    #[test]
    fn eviction_takes_the_least_recently_used_entry() {
        let mut sticky = StickyCookies::new();
        for hash in 0..STICKY_CAPACITY as u64 {
            sticky.insert(hash, cookie('a'));
        }
        // Touch the oldest key so it is no longer the least recently used.
        assert!(sticky.get(0).is_some());

        // One more entry than fits, forcing exactly one eviction.
        sticky.insert(u64::MAX, cookie('b'));

        assert!(sticky.get(0).is_some(), "the touched entry must survive");
        assert_eq!(sticky.get(u64::MAX), Some(cookie('b')));
        assert!(sticky.get(1).is_none(), "the untouched oldest must be gone");
    }

    /// Re-inserting an existing key is not growth, so it must not evict.
    #[test]
    fn refreshing_a_full_map_evicts_nothing() {
        let mut sticky = StickyCookies::new();
        for hash in 0..STICKY_CAPACITY as u64 {
            sticky.insert(hash, cookie('a'));
        }

        sticky.insert(0, cookie('b'));

        assert_eq!(sticky.entries.len(), STICKY_CAPACITY);
        assert_eq!(sticky.get(0), Some(cookie('b')));
        assert!(sticky.get(1).is_some(), "no other entry should have gone");
    }

    #[test]
    fn an_idle_entry_is_not_returned() {
        let mut sticky = StickyCookies::new();
        sticky.insert(1, cookie('a'));
        // Backdate the entry past the idle deadline.
        sticky.entries.get_mut(&1).unwrap().1 = Instant::now()
            .checked_sub(STICKY_IDLE + Duration::from_secs(1))
            .expect("the test clock must reach back past the idle window");

        assert_eq!(sticky.get(1), None);
        assert!(
            sticky.entries.is_empty(),
            "the stale entry should be dropped"
        );
    }

    /// Reading an entry renews it, so a prompt that keeps being asked for
    /// keeps its cookie however long the process has been up.
    #[test]
    fn reading_an_entry_renews_its_deadline() {
        let mut sticky = StickyCookies::new();
        sticky.insert(1, cookie('a'));
        // Nearly stale, but not yet.
        sticky.entries.get_mut(&1).unwrap().1 = Instant::now()
            .checked_sub(
                STICKY_IDLE
                    .checked_sub(Duration::from_secs(30))
                    .expect("the idle window is longer than 30s"),
            )
            .expect("the test clock must reach back into the idle window");

        assert!(sticky.get(1).is_some());

        // The read should have reset the clock, leaving a full idle window.
        let age = sticky.entries[&1].1.elapsed();
        assert!(
            age < Duration::from_secs(1),
            "deadline was not renewed: {age:?}"
        );
    }
}
