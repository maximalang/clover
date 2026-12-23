use std::time::{Duration, Instant};

pub(super) const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Single-flight UI state. A click during the automatic startup check adopts
/// that result: never start a second request or discard the manual feedback.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum UpdateStatus {
    Idle,
    Checking,
    Available,
    Current,
    Installed,
    Failed,
    RateLimited,
    Unavailable,
}

impl UpdateStatus {
    pub(super) const fn has_new_version(self) -> bool {
        matches!(self, Self::Available | Self::Installed)
    }
}

pub(super) struct Control {
    status: UpdateStatus,
    manual: bool,
    cooldown: Option<(Instant, Duration)>,
}

impl Control {
    pub(super) const fn new() -> Self {
        Self {
            status: UpdateStatus::Idle,
            manual: false,
            cooldown: None,
        }
    }

    pub(super) fn status(&self) -> UpdateStatus {
        if self.status == UpdateStatus::RateLimited && self.remaining_wait().is_none() {
            UpdateStatus::Idle
        } else {
            self.status
        }
    }

    fn remaining_wait(&self) -> Option<Duration> {
        let (start, wait) = self.cooldown?;
        wait.checked_sub(start.elapsed()).filter(|d| !d.is_zero())
    }

    pub(super) fn rate_limited(&mut self, wait: Duration) {
        self.status = UpdateStatus::RateLimited;
        self.cooldown = Some((Instant::now(), wait));
        self.manual = false;
    }

    pub(super) fn next_check_in(&self) -> Duration {
        // Keeping an extraordinarily long wait bounded here is safe: both
        // automatic and manual entry still check the unshortened deadline.
        self.remaining_wait()
            .unwrap_or_default()
            .clamp(CHECK_INTERVAL, Duration::from_secs(86_400))
    }

    /// True only when the caller must enqueue a new run.
    pub(super) fn request(&mut self) -> bool {
        if self.remaining_wait().is_some() {
            return false;
        }
        match self.status {
            UpdateStatus::Unavailable | UpdateStatus::Installed => false,
            UpdateStatus::Checking | UpdateStatus::Available => {
                self.manual = true;
                false
            }
            _ => {
                self.status = UpdateStatus::Checking;
                self.manual = true;
                true
            }
        }
    }

    pub(super) fn begin_auto(&mut self) -> bool {
        if self.remaining_wait().is_some()
            || matches!(
                self.status,
                UpdateStatus::Checking
                    | UpdateStatus::Available
                    | UpdateStatus::Installed
                    | UpdateStatus::Unavailable
            )
        {
            return false;
        }
        self.manual = self.status == UpdateStatus::Current;
        self.status = UpdateStatus::Checking;
        true
    }

    /// Only a newer stable release with an accepted asset may signal availability.
    pub(super) fn available(&mut self) {
        if self.status == UpdateStatus::Checking {
            self.status = UpdateStatus::Available;
        }
    }

    pub(super) fn finish(&mut self, installed: bool) {
        self.status = if installed {
            UpdateStatus::Installed
        } else if self.manual {
            UpdateStatus::Current
        } else {
            UpdateStatus::Idle
        };
        self.manual = false;
    }

    pub(super) fn failed(&mut self) {
        self.status = UpdateStatus::Failed;
        self.manual = false;
    }

    pub(super) fn unavailable(&mut self) {
        self.status = UpdateStatus::Unavailable;
        self.manual = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hourly_timer_and_manual_clicks_both_respect_the_server_wait() {
        let mut c = Control::new();
        assert_eq!(c.next_check_in(), Duration::from_secs(3600));
        c.rate_limited(Duration::from_secs(7200));
        assert_eq!(c.status(), UpdateStatus::RateLimited);
        assert!(c.next_check_in() > Duration::from_secs(7100));
        assert!(!c.request());
        assert!(!c.begin_auto());
        c.rate_limited(Duration::ZERO);
        assert_eq!(c.status(), UpdateStatus::Idle);
        assert!(c.request());
        assert_eq!(c.next_check_in(), CHECK_INTERVAL);
    }

    #[test]
    fn only_a_new_release_is_green_and_download_clicks_are_single_flight() {
        let mut c = Control::new();
        assert!(!c.status().has_new_version());
        assert!(c.request());
        assert!(!c.status().has_new_version());
        c.finish(false);
        assert!(!c.status().has_new_version());
        assert!(c.begin_auto());
        c.available();
        assert_eq!(c.status(), UpdateStatus::Available);
        assert!(c.status().has_new_version());
        assert!(!c.request());
        assert!(!c.begin_auto());
        c.failed();
        assert!(!c.status().has_new_version());
        assert!(c.request());
        c.available();
        c.finish(true);
        assert_eq!(c.status(), UpdateStatus::Installed);
        assert!(c.status().has_new_version());
    }

    #[test]
    fn released_button_reports_current_and_can_check_again() {
        let mut c = Control::new();
        assert!(c.request());
        assert_eq!(c.status(), UpdateStatus::Checking);
        assert!(!c.request());
        c.finish(false);
        assert_eq!(c.status(), UpdateStatus::Current);
        assert!(c.request());
    }
    #[test]
    fn manual_click_during_auto_receives_visible_result_without_duplicate() {
        let mut c = Control::new();
        assert!(c.begin_auto());
        assert!(!c.request());
        assert!(!c.begin_auto());
        c.finish(false);
        assert_eq!(c.status(), UpdateStatus::Current);
    }
    #[test]
    fn queued_click_wins_over_auto_tick() {
        let mut c = Control::new();
        assert!(c.request());
        assert!(!c.begin_auto());
        c.finish(true);
        assert_eq!(c.status(), UpdateStatus::Installed);
        assert!(!c.request());
        assert!(!c.begin_auto());
    }
    #[test]
    fn failure_can_retry_but_disabled_is_explicit() {
        let mut c = Control::new();
        assert!(c.request());
        c.failed();
        assert_eq!(c.status(), UpdateStatus::Failed);
        assert!(c.request());
        c.unavailable();
        assert_eq!(c.status(), UpdateStatus::Unavailable);
        assert!(!c.request());
    }
    #[test]
    fn initial_quiet_check_stays_quiet_without_click() {
        let mut c = Control::new();
        assert!(c.begin_auto());
        c.finish(false);
        assert_eq!(c.status(), UpdateStatus::Idle);
    }
}
