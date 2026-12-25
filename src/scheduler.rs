use std::time::{Duration, Instant};

use crate::config::{BehaviorConfig, OverlayConfig, TransitionStyle};

/// Opacity fade and optional spring pop-in/pop-out transition phase controlled exclusively
/// via OpenVR `SetOverlayAlpha` and `SetOverlayWidthInMeters` (never re-rendering or
/// re-uploading textures).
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
    /// Update overlay opacity and (when active transition style is `Pop`) width multiplier.
    Update { alpha: f32, scale: Option<f32> },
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

/// Starting width multiplier for trailer-matched pop-in (`0.50 -> ~1.05 overshoot -> 1.00`).
pub const POP_IN_START_SCALE: f32 = 0.50;
/// Ending width multiplier for trailer-matched pop-out (`1.00 -> ~1.01 -> 0.72`).
pub const POP_OUT_END_SCALE: f32 = 0.72;
/// Standard `easeOutBack` overshoot constant (~1.70158 -> peaks at ~1.050x with start=0.50).
const BACK_OUT_OVERSHOOT: f32 = 1.701_58;
/// Gentle `easeInBack` anticipation constant (~1.0 -> tiny ~1.01x lift before tucking to 0.72x).
const BACK_IN_ANTICIPATION: f32 = 1.0;

const FADE_STEP_INTERVAL: Duration = Duration::from_millis(16);
const DASHBOARD_INACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DASHBOARD_ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(16);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

#[inline]
fn pop_in_scale(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0) - 1.0;
    let c3 = BACK_OUT_OVERSHOOT + 1.0;
    let eased = 1.0 + c3 * u * u * u + BACK_OUT_OVERSHOOT * u * u;
    POP_IN_START_SCALE + (1.0 - POP_IN_START_SCALE) * eased
}

#[inline]
fn pop_out_scale(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let c3 = BACK_IN_ANTICIPATION + 1.0;
    let eased = c3 * t * t * t - BACK_IN_ANTICIPATION * t * t;
    1.0 + (POP_OUT_END_SCALE - 1.0) * eased
}

/// Event-driven wakeup and fade/pop scheduler.
///
/// Never runs a conventional game loop or busy wait. Computes the exact next
/// deadline for `mpsc::Receiver::recv_timeout` so idle CPU overhead approaches 0%.
#[derive(Debug)]
pub struct ReactiveScheduler {
    base_opacity: f32,
    entry_animation: TransitionStyle,
    exit_animation: TransitionStyle,
    queued_transition: TransitionStyle,
    active_entry_style: TransitionStyle,
    fade_in: Duration,
    fade_out: Duration,
    health_check_interval: Duration,
    reconnect_backoff: Duration,
    phase: FadePhase,
    dashboard_mode: DashboardMode,
    last_alpha_sent: Option<f32>,
    last_scale_sent: Option<f32>,
    next_health_check: Instant,
    next_fade_step: Option<Instant>,
    next_dashboard_poll: Option<Instant>,
}

impl ReactiveScheduler {
    pub fn new(overlay: &OverlayConfig, behavior: &BehaviorConfig, now: Instant) -> Self {
        let interval = Duration::from_millis(behavior.steamvr_health_check_ms);
        Self {
            base_opacity: overlay.opacity,
            entry_animation: overlay.entry_animation,
            exit_animation: overlay.exit_animation,
            queued_transition: overlay.queued_transition,
            active_entry_style: overlay.entry_animation,
            fade_in: Duration::from_millis(u64::from(overlay.fade_in_ms)),
            fade_out: Duration::from_millis(u64::from(overlay.fade_out_ms)),
            health_check_interval: interval,
            reconnect_backoff: interval,
            phase: FadePhase::Hidden,
            dashboard_mode: DashboardMode::Closed,
            last_alpha_sent: None,
            last_scale_sent: None,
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
        self.entry_animation = overlay.entry_animation;
        self.exit_animation = overlay.exit_animation;
        self.queued_transition = overlay.queued_transition;
        if self.entry_animation == TransitionStyle::Fade
            && self.exit_animation == TransitionStyle::Fade
            && self.queued_transition == TransitionStyle::Fade
        {
            self.active_entry_style = TransitionStyle::Fade;
            self.last_scale_sent = None;
        }
        self.fade_in = Duration::from_millis(u64::from(overlay.fade_in_ms));
        self.fade_out = Duration::from_millis(u64::from(overlay.fade_out_ms));
        self.health_check_interval = Duration::from_millis(behavior.steamvr_health_check_ms);
        self.reconnect_backoff = self.health_check_interval;
    }

    pub fn phase(&self) -> FadePhase {
        self.phase
    }

    /// Begin displaying a freshly rendered notification. Returns `(initial_alpha, initial_scale)`
    /// to apply before calling `show()` so the first visible frame never flashes at full size.
    ///
    /// Pass `from_queue = true` when promoting a queued/replaced notification so it uses
    /// `queued_transition` (default `Fade`) instead of re-bouncing.
    pub fn begin_show(&mut self, now: Instant, from_queue: bool) -> (f32, Option<f32>) {
        let style = if from_queue {
            self.queued_transition
        } else {
            self.entry_animation
        };
        self.active_entry_style = style;
        let use_pop = style == TransitionStyle::Pop;
        if self.fade_in.is_zero() {
            self.phase = FadePhase::Visible;
            self.next_fade_step = None;
            self.last_alpha_sent = Some(self.base_opacity);
            let scale = use_pop.then_some(1.0);
            self.last_scale_sent = scale;
            (self.base_opacity, scale)
        } else {
            self.phase = FadePhase::FadingIn {
                started_at: now,
                duration: self.fade_in,
            };
            self.next_fade_step = Some(now + FADE_STEP_INTERVAL);
            self.last_alpha_sent = Some(0.0);
            let scale = use_pop.then_some(POP_IN_START_SCALE);
            self.last_scale_sent = scale;
            (0.0, scale)
        }
    }

    /// Immediately transition to hidden (e.g. external removal, disconnect, or revocation).
    pub fn force_hidden(&mut self) {
        self.phase = FadePhase::Hidden;
        self.next_fade_step = None;
        self.last_alpha_sent = None;
        self.last_scale_sent = None;
    }

    /// Begin fading/popping out if configured, otherwise report immediate hide.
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

    /// Advance active fade/pop-in or fade/pop-out animation using only compositor alpha & width.
    /// Does nothing when `Hidden` or `Visible` (zero idle/static work).
    pub fn step_fade(&mut self, now: Instant, active_expires_at: Option<Instant>) -> FadeAction {
        // Trigger fade/pop-out slightly before `active_expires_at` when visible and fade_out > 0.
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
                let use_pop = self.active_entry_style == TransitionStyle::Pop;
                let elapsed = now.saturating_duration_since(started_at);
                let t = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
                // Smoothstep alpha fade paired with optional `easeOutBack` scale pop.
                let eased_alpha = t * t * (3.0 - 2.0 * t);
                let alpha = self.base_opacity * eased_alpha;
                let scale = use_pop.then(|| pop_in_scale(t));
                if t >= 1.0 {
                    self.phase = FadePhase::Visible;
                    self.next_fade_step = None;
                    let settled_scale = use_pop.then_some(1.0);
                    let needs_emit = self.last_alpha_sent != Some(self.base_opacity)
                        || (use_pop && self.last_scale_sent != Some(1.0));
                    self.last_alpha_sent = Some(self.base_opacity);
                    self.last_scale_sent = settled_scale;
                    if needs_emit {
                        return FadeAction::Update {
                            alpha: self.base_opacity,
                            scale: settled_scale,
                        };
                    }
                    return FadeAction::None;
                }
                self.next_fade_step = Some(now + FADE_STEP_INTERVAL);
                self.emit_frame_if_changed(alpha, scale)
            }
            FadePhase::FadingOut {
                started_at,
                duration,
            } => {
                let use_pop = self.exit_animation == TransitionStyle::Pop;
                let elapsed = now.saturating_duration_since(started_at);
                let t = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
                if t >= 1.0 {
                    self.force_hidden();
                    return FadeAction::HideComplete;
                }
                let eased_alpha = 1.0 - (t * t * (3.0 - 2.0 * t));
                let alpha = self.base_opacity * eased_alpha;
                let scale = use_pop.then(|| pop_out_scale(t));
                self.next_fade_step = Some(now + FADE_STEP_INTERVAL);
                self.emit_frame_if_changed(alpha, scale)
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

    fn emit_frame_if_changed(&mut self, alpha: f32, scale: Option<f32>) -> FadeAction {
        let alpha_same = self
            .last_alpha_sent
            .is_some_and(|prev| (prev - alpha).abs() < 0.002);
        let scale_same = match (self.last_scale_sent, scale) {
            (Some(prev), Some(next)) => (prev - next).abs() < 0.002,
            (None, None) => true,
            _ => false,
        };
        if alpha_same && scale_same {
            return FadeAction::None;
        }
        self.last_alpha_sent = Some(alpha);
        self.last_scale_sent = scale;
        FadeAction::Update { alpha, scale }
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
            entry_animation: TransitionStyle::Fade,
            exit_animation: TransitionStyle::Pop,
            ..Default::default()
        };
        let beh = BehaviorConfig::default();
        let mut sched = ReactiveScheduler::new(&ov, &beh, now);

        let (alpha, scale) = sched.begin_show(now, false);
        assert!((alpha - ov.opacity).abs() < 1e-6);
        assert_eq!(scale, None);
        assert_eq!(sched.phase(), FadePhase::Visible);

        let expires = now + Duration::from_secs(5);
        // Next wakeup must be the health check (2s), NOT 16ms!
        let dl = sched.next_deadline(Some(expires));
        assert_eq!(dl, now + Duration::from_millis(beh.steamvr_health_check_ms));
        assert_eq!(
            sched.step_fade(now + Duration::from_secs(1), Some(expires)),
            FadeAction::None
        );
    }

    #[test]
    fn default_fade_in_and_pop_out_and_queued_fade_work() {
        let now = Instant::now();
        let ov = OverlayConfig {
            fade_in_ms: 100,
            fade_out_ms: 100,
            ..Default::default()
        };
        assert_eq!(ov.entry_animation, TransitionStyle::Fade);
        assert_eq!(ov.exit_animation, TransitionStyle::Pop);
        assert_eq!(ov.queued_transition, TransitionStyle::Fade);
        let beh = BehaviorConfig::default();
        let mut sched = ReactiveScheduler::new(&ov, &beh, now);

        // Fresh default entry is Fade (no scale change).
        assert_eq!(sched.begin_show(now, false), (0.0, None));
        let mid = sched.step_fade(now + Duration::from_millis(50), None);
        assert!(matches!(mid, FadeAction::Update { scale: None, .. }));
        let _ = sched.step_fade(now + Duration::from_millis(120), None);
        assert_eq!(sched.phase(), FadePhase::Visible);

        // Default exit is Pop (shrinks cleanly toward POP_OUT_END_SCALE).
        let expires = now + Duration::from_millis(500);
        let fade_late = sched.step_fade(now + Duration::from_millis(485), Some(expires));
        assert!(
            matches!(fade_late, FadeAction::Update { alpha, scale: Some(s) } if alpha < ov.opacity && (POP_OUT_END_SCALE..0.90).contains(&s)),
            "expected pop-out shrink toward {POP_OUT_END_SCALE}, got {fade_late:?}"
        );
        assert_eq!(sched.step_fade(expires, Some(expires)), FadeAction::HideComplete);
    }

    #[test]
    fn pop_in_overshoot_and_queued_fade_override_individually() {
        let now = Instant::now();
        let ov = OverlayConfig {
            fade_in_ms: 100,
            fade_out_ms: 100,
            entry_animation: TransitionStyle::Pop,
            exit_animation: TransitionStyle::Fade,
            queued_transition: TransitionStyle::Fade,
            ..Default::default()
        };
        let beh = BehaviorConfig::default();
        let mut sched = ReactiveScheduler::new(&ov, &beh, now);

        assert_eq!(sched.begin_show(now, false), (0.0, Some(POP_IN_START_SCALE)));
        let peak = sched.step_fade(now + Duration::from_millis(58), None);
        assert!(
            matches!(peak, FadeAction::Update { alpha, scale: Some(s) } if alpha > 0.1 && alpha < ov.opacity && s > 1.04 && s < 1.06),
            "expected ~1.05x pop-in overshoot, got {peak:?}"
        );
        let end = sched.step_fade(now + Duration::from_millis(120), None);
        assert!(
            matches!(end, FadeAction::Update { alpha, scale: Some(s) } if (alpha - ov.opacity).abs() < 0.001 && (s - 1.0).abs() < 0.001),
            "expected exact settled 1.0x state, got {end:?}"
        );

        // Exit is Fade (scale: None).
        let expires = now + Duration::from_millis(500);
        let exit_mid = sched.step_fade(now + Duration::from_millis(450), Some(expires));
        assert!(matches!(exit_mid, FadeAction::Update { scale: None, .. }));
        assert_eq!(sched.step_fade(expires, Some(expires)), FadeAction::HideComplete);

        // Queued promotion uses queued_transition (Fade), NOT Pop.
        assert_eq!(sched.begin_show(expires, true), (0.0, None));
        let q_mid = sched.step_fade(expires + Duration::from_millis(50), None);
        assert!(matches!(q_mid, FadeAction::Update { scale: None, .. }));
    }

    #[test]
    fn pop_curves_hit_exact_endpoints_and_trailer_overshoot() {
        assert!((pop_in_scale(0.0) - POP_IN_START_SCALE).abs() < 1e-5);
        assert!((pop_in_scale(1.0) - 1.0).abs() < 1e-5);
        let peak = (0..=100)
            .map(|i| pop_in_scale(i as f32 / 100.0))
            .fold(0.0_f32, f32::max);
        assert!((1.045..=1.055).contains(&peak), "unexpected peak {peak}");

        assert!((pop_out_scale(0.0) - 1.0).abs() < 1e-5);
        assert!((pop_out_scale(1.0) - POP_OUT_END_SCALE).abs() < 1e-5);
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
