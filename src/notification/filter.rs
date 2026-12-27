use std::time::{Duration, Instant};

use crate::config::{BehaviorConfig, FilterConfig, FilterMode, PrivacyMode};
use crate::notification::{Notification, sanitize_and_truncate_utf8, sanitize_single_line};

/// Operating-system notification permission status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PermissionState {
    #[default]
    Unknown,
    Allowed,
    Denied,
    Unsupported,
}

/// Reason a notification was suppressed before entering the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    PermissionRevoked,
    DoNotDisturb,
    Paused,
    BlockedApp,
    NotAllowlisted,
    EmptyContent,
    Duplicate,
    BurstLimited,
}

/// Outcome of passing a notification through [`NotificationFilter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterDecision {
    Accept(Notification),
    Drop(DropReason),
}

/// Evaluates DND, temporary pause, app allowlist/blocklist, sanitization, and privacy masking.
#[derive(Debug, Clone)]
pub struct NotificationFilter {
    filter_cfg: FilterConfig,
    do_not_disturb: bool,
    privacy_mode: PrivacyMode,
    max_title_bytes: usize,
    max_body_bytes: usize,
    paused_until: Option<Instant>,
    permission: PermissionState,
}

impl NotificationFilter {
    pub fn new(filter_cfg: FilterConfig, behavior: &BehaviorConfig) -> Self {
        Self {
            filter_cfg,
            do_not_disturb: behavior.do_not_disturb,
            privacy_mode: behavior.privacy_mode,
            max_title_bytes: behavior.max_title_bytes,
            max_body_bytes: behavior.max_body_bytes,
            paused_until: None,
            permission: PermissionState::Allowed,
        }
    }

    pub fn set_do_not_disturb(&mut self, enabled: bool) {
        self.do_not_disturb = enabled;
    }

    pub fn is_do_not_disturb(&self) -> bool {
        self.do_not_disturb
    }

    pub fn set_privacy_mode(&mut self, mode: PrivacyMode) {
        self.privacy_mode = mode;
    }

    pub fn privacy_mode(&self) -> PrivacyMode {
        self.privacy_mode
    }

    pub fn set_permission(&mut self, state: PermissionState) {
        self.permission = state;
    }

    pub fn permission(&self) -> PermissionState {
        self.permission
    }

    /// Temporarily pause incoming notifications for `duration` starting at `now`.
    pub fn pause_for(&mut self, now: Instant, duration: Duration) {
        self.paused_until = Some(now + duration);
    }

    pub fn resume(&mut self) {
        self.paused_until = None;
    }

    pub fn is_paused(&self, now: Instant) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    pub fn pause_deadline(&self, now: Instant) -> Option<Instant> {
        self.paused_until.filter(|&until| now < until)
    }

    pub fn update_config(&mut self, filter_cfg: FilterConfig, behavior: &BehaviorConfig) {
        self.filter_cfg = filter_cfg;
        self.do_not_disturb = behavior.do_not_disturb;
        self.privacy_mode = behavior.privacy_mode;
        self.max_title_bytes = behavior.max_title_bytes;
        self.max_body_bytes = behavior.max_body_bytes;
    }

    /// Evaluate and sanitize a raw incoming notification.
    pub fn evaluate(&mut self, mut notification: Notification, now: Instant) -> FilterDecision {
        if self.permission == PermissionState::Denied
            || self.permission == PermissionState::Unsupported
        {
            return FilterDecision::Drop(DropReason::PermissionRevoked);
        }

        if self.do_not_disturb {
            return FilterDecision::Drop(DropReason::DoNotDisturb);
        }

        if let Some(until) = self.paused_until {
            if now < until {
                return FilterDecision::Drop(DropReason::Paused);
            }
            self.paused_until = None;
        }

        notification.app_id = sanitize_single_line(&notification.app_id, 256);
        notification.app_name = sanitize_single_line(&notification.app_name, 128);
        if notification.app_name.is_empty() {
            notification.app_name = if notification.app_id.is_empty() {
                "Notification".to_owned()
            } else {
                notification.app_id.clone()
            };
        }

        if self.matches_list(&self.filter_cfg.blocklist, &notification, true) {
            return FilterDecision::Drop(DropReason::BlockedApp);
        }

        if self.filter_cfg.mode == FilterMode::Allowlist
            && !self.matches_list(&self.filter_cfg.allowlist, &notification, false)
        {
            return FilterDecision::Drop(DropReason::NotAllowlisted);
        }

        notification.title = sanitize_single_line(&notification.title, self.max_title_bytes);
        notification.body = sanitize_and_truncate_utf8(&notification.body, self.max_body_bytes);

        if notification.title.is_empty() && notification.body.is_empty() {
            return FilterDecision::Drop(DropReason::EmptyContent);
        }

        match self.privacy_mode {
            PrivacyMode::Off => {}
            PrivacyMode::HideBody => {
                if !notification.body.is_empty() {
                    notification.body = "Notification content hidden".to_owned();
                }
            }
            PrivacyMode::HideTitleAndBody => {
                notification.title = "New notification".to_owned();
                notification.body.clear();
            }
        }

        FilterDecision::Accept(notification)
    }

    fn matches_list(
        &self,
        list: &[String],
        notification: &Notification,
        match_display_name: bool,
    ) -> bool {
        list.iter().any(|entry| {
            let entry = entry.trim();
            !entry.is_empty()
                && (entry.eq_ignore_ascii_case(&notification.app_id)
                    || (match_display_name && entry.eq_ignore_ascii_case(&notification.app_name)))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::notification::NotificationId;

    fn sample(app_id: &str, app_name: &str, title: &str, body: &str) -> Notification {
        Notification {
            id: NotificationId(1),
            app_id: app_id.into(),
            app_name: app_name.into(),
            title: title.into(),
            body: body.into(),
            created_at: SystemTime::UNIX_EPOCH,
            icon_key: None,
        }
    }

    #[test]
    fn blocklist_and_allowlist_match_case_insensitively() {
        let now = Instant::now();
        let behavior = BehaviorConfig::default();
        let mut filter = NotificationFilter::new(
            FilterConfig {
                mode: FilterMode::Blocklist,
                allowlist: vec![],
                blocklist: vec!["discord".into()],
            },
            &behavior,
        );
        assert_eq!(
            filter.evaluate(sample("com.squirrel.Discord", "Discord", "Alex", "Hi"), now),
            FilterDecision::Drop(DropReason::BlockedApp)
        );
        // Zero-width space spoofing in app_name must still match blocklist after sanitization.
        assert_eq!(
            filter.evaluate(
                sample("com.other.client", "Dis\u{200B}cord", "Alex", "Hi"),
                now
            ),
            FilterDecision::Drop(DropReason::BlockedApp)
        );
        // BiDi / invisible formatting controls in title must be stripped cleanly.
        assert_eq!(
            crate::notification::sanitize_single_line("A\u{200E}\u{200B}\u{FEFF}B\u{202E}C", 32),
            "ABC"
        );

        filter.update_config(
            FilterConfig {
                mode: FilterMode::Allowlist,
                allowlist: vec!["com.valve.steam".into()],
                blocklist: vec![],
            },
            &behavior,
        );
        // Spoofed display name `"Steam"` must NOT bypass allowlist matching against `app_id`.
        assert_eq!(
            filter.evaluate(sample("com.evil.phish", "Steam", "Alex", "Hi"), now),
            FilterDecision::Drop(DropReason::NotAllowlisted)
        );
        assert_eq!(
            filter.evaluate(sample("com.discord", "Discord", "Alex", "Hi"), now),
            FilterDecision::Drop(DropReason::NotAllowlisted)
        );
        assert!(matches!(
            filter.evaluate(sample("com.valve.steam", "Steam", "Friend", "Online"), now),
            FilterDecision::Accept(_)
        ));
    }

    #[test]
    fn privacy_mode_and_pause_behave_as_configured() {
        let now = Instant::now();
        let behavior = BehaviorConfig {
            privacy_mode: PrivacyMode::HideTitleAndBody,
            ..Default::default()
        };
        let mut filter = NotificationFilter::new(FilterConfig::default(), &behavior);

        filter.pause_for(now, Duration::from_secs(30));
        assert_eq!(
            filter.evaluate(sample("app", "Discord", "Alex", "Secret"), now + Duration::from_secs(10)),
            FilterDecision::Drop(DropReason::Paused)
        );

        let decision = filter.evaluate(
            sample("app", "Discord", "Alex", "Secret"),
            now + Duration::from_secs(31),
        );
        match decision {
            FilterDecision::Accept(n) => {
                assert_eq!(n.app_name, "Discord");
                assert_eq!(n.title, "New notification");
                assert!(n.body.is_empty());
            }
            other => panic!("expected accept after pause expired, got {other:?}"),
        }
    }
}
