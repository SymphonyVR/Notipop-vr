use std::time::{Duration, Instant};

use crate::config::{BehaviorConfig, OverlayConfig};

/// Opacity fade transition phase controlled exclusively via OpenVR `SetOverlayAlpha`
/// (never re-rendering or re-uploading textures).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FadePhase {
    Hidden,
    FadingIn { started_at: Instant, duration: Duration },
    Visible,
    FadingOut { started_at: Instant, duration: Duration },
}

/// Action requested by [`ReactiveScheduler::step_fade`] on wakeup.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FadeAction {
    None,
    SetAlpha(f32),
    HideComplete,
}

/// Adaptive polling cadence for the SteamVR Dashboard settings tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardMode {
    /// Dashboard is closed: zero extra wakeups beyond the normal 2 s runtime health check.
    #[default]
    Closed,
    /// Dashboard is open on another tab: check at 500 ms so clicking our tab feels prompt
    /// while keeping dashboard renderer RAM at 0 B.
    OpenInactive,
    /// Our settings tab is focused: drain pointer events at ~60 Hz (0 renders if pointer is idle).
    TabActive,
}

const FADE_STEP_INTERVAL: Duration = Duration::from_millis(16);
const DASHBOARD_INACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DASHBOARD_ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(16);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

/// Event-driven wakeup and fade scheduler.
///
/// Never runs a conventional game loop or busy wait. Computes the exact next
/// deadline for `mpsc::Receiver::recv_timeout` so idle CPU overhead approaches 0%.
#[derive(Debug)]
pub struct ReactiveScheduler {
    base_opacity: f32,
    fade_in: Duration,
    fade_out: Duration,
    health_check_interval: Duration,
    reconnect_backoff: Duration,
    phase: FadePhase,
    dashboard_mode: DashboardMode,
    last_alpha_sent: Option<f32>,
    next_health_check: Instant,
    next_fade_step: Option<Instant>,
    next_dashboard_poll: Option<Instant>,
}

impl ReactiveScheduler {
    pub fn new(overlay: &OverlayConfig, behavior: &BehaviorConfig, now: Instant) -> Self {
        let interval = Duration::from_millis(behavior.steamvr_health_check_ms);
        Self {
            base_opacity: overlay.opacity,
            fade_in: Duration::from_millis(u64::from(overlay.fade_in_ms)),
            fade_out: Duration::from_millis(u64::from(overlay.fade_out_ms)),
            health_check_interval: interval,
            reconnect_backoff: interval,
            phase: FadePhase::Hidden,
            dashboard_mode: DashboardMode::Closed,
            last_alpha_sent: None,
            next_health_check: now + interval,
            next_fade_step: None,
            next_dashboard_poll: None,
        }
    }

    pub fn set_dashboard_mode(&mut self, mode: DashboardMode, now: Instant) {
        self.dashboard_mode = mode;
        self.next_dashboard_poll = match mode {
            DashboardMode::Closed => None,
            DashboardMode::OpenInactive => Some(now + DASHBOARD_INACTIVE_POLL_INTERVAL),
            DashboardMode::TabActive => Some(now + DASHBOARD_ACTIVE_POLL_INTERVAL),
        };
    }

    pub fn dashboard_mode(&self) -> DashboardMode {
        self.dashboard_mode
    }

    pub fn dashboard_poll_due(&self, now: Instant) -> bool {
        self.next_dashboard_poll.is_some_and(|dl| now >= dl)
    }

    pub fn update_config(&mut self, overlay: &OverlayConfig, behavior: &BehaviorConfig) {
        self.base_opacity = overlay.opacity;
        self.fade_in = Duration::from_millis(u64::from(overlay.fade_in_ms));
        self.fade_out = Duration::from_millis(u64::from(overlay.fade_out_ms));
        self.health_check_interval = Duration::from_millis(behavior.steamvr_health_check_ms);
        self.reconnect_backoff = self.health_check_interval;
    }

    pub fn phase(&self) -> FadePhase {
        self.phase
    }

    /// Begin displaying a freshly rendered notification. Returns the initial alpha to set
    /// before calling `show()`.
    pub fn begin_show(&mut self, now: Instant) -> f32 {
        if self.fade_in.is_zero() {
            self.phase = FadePhase::Visible;
            self.next_fade_step = None;
            self.last_alpha_sent = Some(self.base_opacity);
            self.base_opacity
        } else {
            self.phase = FadePhase::FadingIn {
                started_at: now,
                duration: self.fade_in,
            };
            self.next_fade_step = Some(now + FADE_STEP_INTERVAL);
            self.last_alpha_sent = Some(0.0);
            0.0
        }
    }

    /// Immediately transition to hidden (e.g. external removal, disconnect, or revocation).
    pub fn force_hidden(&mut self) {
        self.phase = FadePhase::Hidden;
        self.next_fade_step = None;
        self.last_alpha_sent = None;
    }

    /// Begin fading out if configured, otherwise report immediate hide.
    pub fn begin_hide(&mut self, now: Instant) -> FadeAction {
        if self.phase == FadePhase::Hidden {
            return FadeAction::None;
        }
        if self.fade_out.is_zero() {
            self.force_hidden();
            return FadeAction::HideComplete;
        }
        if !matches!(self.phase, FadePhase::FadingOut { .. }) {
            self.phase = FadePhase::FadingOut {
                started_at: now,
                duration: self.fade_out,
            };
            self.next_fade_step = Some(now + FADE_STEP_INTERVAL);
        }
        FadeAction::None
    }

    /// Advance active fade-in or fade-out animation using only alpha updates.
    /// Does nothing when `Hidden` or `Visible` (zero idle/static work).
    pub fn step_fade(&mut self, now: Instant, active_expires_at: Option<Instant>) -> FadeAction {
        // Trigger fade-out slightly before `active_expires_at` when visible and fade_out > 0.
        if self.phase == FadePhase::Visible
            && !self.fade_out.is_zero()
            && let Some(expires_at) = active_expires_at
        {
            let fade_start = expires_at.checked_sub(self.fade_out).unwrap_or(now);
            if now >= fade_start {
                self.phase = FadePhase::FadingOut {
                    started_at: fade_start,
                    duration: self.fade_out,
                };
            }
        }

        match self.phase {
            FadePhase::Hidden | FadePhase::Visible => {
                self.next_fade_step = None;
                FadeAction::None
            }
            FadePhase::FadingIn {
                started_at,
                duration,
            } => {
                let elapsed = now.saturating_duration_since(started_at);
                let t = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
                // Smoothstep ease-out for comfortable VR entry.
                let eased = t * t * (3.0 - 2.0 * t);
                let alpha = self.base_opacity * eased;
                if t >= 1.0 {
                    self.phase = FadePhase::Visible;
                    self.next_fade_step = None;
                } else {
                    self.next_fade_step = Some(now + FADE_STEP_INTERVAL);
                }
                self.emit_alpha_if_changed(alpha)
            }
            FadePhase::FadingOut {
                started_at,
                duration,
            } => {
                let elapsed = now.saturating_duration_since(started_at);
                let t = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
                if t >= 1.0 {
                    self.force_hidden();
                    return FadeAction::HideComplete;
                }
                let eased = 1.0 - (t * t * (3.0 - 2.0 * t));
                let alpha = self.base_opacity * eased;
                self.next_fade_step = Some(now + FADE_STEP_INTERVAL);
                self.emit_alpha_if_changed(alpha)
            }
        }
    }

    pub fn health_check_due(&self, now: Instant) -> bool {
        now >= self.next_health_check
    }

    pub fn record_health_check(&mut self, now: Instant, connected: bool) {
        if connected {
            self.reconnect_backoff = self.health_check_interval;
            self.next_health_check = now + self.health_check_interval;
        } else {
            let wait = self.reconnect_backoff.min(MAX_RECONNECT_BACKOFF);
            self.next_health_check = now + wait;
            self.reconnect_backoff = (wait.saturating_mul(2)).min(MAX_RECONNECT_BACKOFF);
        }
    }

    /// Compute the exact next wakeup deadline for blocking waits (`recv_timeout`).
    pub fn next_deadline(&self, active_expires_at: Option<Instant>) -> Instant {
        let mut earliest = self.next_health_check;

        if let Some(fade_step) = self.next_fade_step {
            earliest = earliest.min(fade_step);
        }

        if let Some(dash_poll) = self.next_dashboard_poll {
            earliest = earliest.min(dash_poll);
        }

        if let Some(expires_at) = active_expires_at {
            earliest = earliest.min(expires_at);
            if self.phase == FadePhase::Visible
                && !self.fade_out.is_zero()
                && let Some(fade_start) = expires_at.checked_sub(self.fade_out)
            {
                earliest = earliest.min(fade_start);
            }
        }

        earliest
    }

    fn emit_alpha_if_changed(&mut self, alpha: f32) -> FadeAction {
        if self
            .last_alpha_sent
            .is_some_and(|prev| (prev - alpha).abs() < 0.002)
        {
            return FadeAction::None;
        }
        self.last_alpha_sent = Some(alpha);
        FadeAction::SetAlpha(alpha)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_visible_phase_schedules_zero_intermediate_wakeups() {
        let now = Instant::now();
        let ov = OverlayConfig {
            fade_in_ms: 0,
            fade_out_ms: 200,
            ..Default::default()
        };
        let beh = BehaviorConfig::default();
        let mut sched = ReactiveScheduler::new(&ov, &beh, now);

        let alpha = sched.begin_show(now);
        assert!((alpha - ov.opacity).abs() < 1e-6);
        assert_eq!(sched.phase(), FadePhase::Visible);

        let expires = now + Duration::from_secs(5);
        // Next wakeup must be the health check (2s), NOT 16ms!
        let dl = sched.next_deadline(Some(expires));
        assert_eq!(dl, now + Duration::from_millis(beh.steamvr_health_check_ms));
        assert_eq!(sched.step_fade(now + Duration::from_secs(1), Some(expires)), FadeAction::None);
    }

    #[test]
    fn fade_in_and_fade_out_complete_cleanly() {
        let now = Instant::now();
        let ov = OverlayConfig {
            fade_in_ms: 100,
            fade_out_ms: 100,
            ..Default::default()
        };
        let beh = BehaviorConfig::default();
        let mut sched = ReactiveScheduler::new(&ov, &beh, now);

        assert_eq!(sched.begin_show(now), 0.0);
        let mid = sched.step_fade(now + Duration::from_millis(50), None);
        assert!(matches!(mid, FadeAction::SetAlpha(a) if a > 0.1 && a < ov.opacity));

        let end = sched.step_fade(now + Duration::from_millis(120), None);
        assert!(matches!(end, FadeAction::SetAlpha(a) if (a - ov.opacity).abs() < 0.01));
        assert_eq!(sched.phase(), FadePhase::Visible);

        let expires = now + Duration::from_millis(500);
        let fade_mid = sched.step_fade(now + Duration::from_millis(450), Some(expires));
        assert!(matches!(fade_mid, FadeAction::SetAlpha(a) if a < ov.opacity));

        let done = sched.step_fade(expires, Some(expires));
        assert_eq!(done, FadeAction::HideComplete);
        assert_eq!(sched.phase(), FadePhase::Hidden);
    }

    #[test]
    fn dashboard_modes_schedule_exact_adaptive_cadences() {
        let now = Instant::now();
        let ov = OverlayConfig::default();
        let beh = BehaviorConfig::default();
        let mut sched = ReactiveScheduler::new(&ov, &beh, now);

        // Closed: zero extra wakeups beyond 2 s health check.
        assert_eq!(sched.dashboard_mode(), DashboardMode::Closed);
        assert_eq!(
            sched.next_deadline(None),
            now + Duration::from_millis(beh.steamvr_health_check_ms)
        );
        assert!(!sched.dashboard_poll_due(now + Duration::from_secs(1)));

        // OpenInactive: 500 ms poll cadence.
        sched.set_dashboard_mode(DashboardMode::OpenInactive, now);
        assert_eq!(sched.next_deadline(None), now + Duration::from_millis(500));
        assert!(!sched.dashboard_poll_due(now + Duration::from_millis(499)));
        assert!(sched.dashboard_poll_due(now + Duration::from_millis(500)));

        // TabActive: 16 ms event drain cadence.
        sched.set_dashboard_mode(DashboardMode::TabActive, now);
        assert_eq!(sched.next_deadline(None), now + Duration::from_millis(16));
        assert!(sched.dashboard_poll_due(now + Duration::from_millis(16)));

        // Returning to Closed drops dashboard poll timer immediately.
        sched.set_dashboard_mode(DashboardMode::Closed, now);
        assert_eq!(
            sched.next_deadline(None),
            now + Duration::from_millis(beh.steamvr_health_check_ms)
        );
    }
}
