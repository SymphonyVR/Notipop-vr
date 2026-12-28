use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{AppConfig, PrivacyMode};
use crate::notification::{
    AppIcon, EnqueueOutcome, FilterDecision, IconCache, Notification, NotificationFilter,
    NotificationId, NotificationQueue, PermissionState, QueueEvent, QueueStats,
};
use crate::platform::{BackendStatus, ListenerCommand, PlatformEvent};
use crate::scheduler::{DashboardMode, FadeAction, ReactiveScheduler};
use crate::ui::{
    DASHBOARD_HEIGHT, DASHBOARD_WIDTH, DashboardRenderer, DashboardState, DashboardTab,
    EmbeddedNotificationRenderer, PersistenceStatus, RenderFrameStats,
};
use crate::updater::{
    UpdateEvent, UpdateStatus, spawn_download_and_install, spawn_update_check,
};
use crate::vr::{DashboardEvent, VrPresenter, VrRuntimeStatus};

/// Cap continuous slider-drag `IVROverlay::SetOverlayRaw` uploads at ~30 Hz so drags stay
/// responsive without over-driving SteamVR's compositor IPC. Discrete actions (tab switch,
/// click, `PointerUp`, Apply/Save/Revert) flush immediately.
const MIN_DASHBOARD_RAW_SUBMIT_INTERVAL: Duration = Duration::from_millis(33);

/// End-to-end event-driven VR notification controller parameterized statically over `P: VrPresenter`.
pub struct NotificationApp<P: VrPresenter> {
    config: AppConfig,
    saved_config: AppConfig,
    config_path: PathBuf,
    filter: NotificationFilter,
    queue: NotificationQueue,
    icons: IconCache,
    cached_icon_apps: Arc<Mutex<HashSet<String>>>,
    renderer: EmbeddedNotificationRenderer,
    presenter: P,
    scheduler: ReactiveScheduler,
    listener_cmd_tx: Option<mpsc::Sender<ListenerCommand>>,
    event_tx: Option<mpsc::SyncSender<PlatformEvent>>,
    current_exe: Option<PathBuf>,
    current_version: String,
    just_applied_version: Option<String>,
    pending_release: Option<github_auto_updater::ReleaseInfo>,
    pending_staged_update: Option<github_auto_updater::PendingUpdate>,
    pending_install_after_exit: Option<github_auto_updater::PendingUpdate>,
    dashboard_state: DashboardState,
    /// Lazily allocated ONLY while the SteamVR Dashboard tab is focused (0 B when inactive).
    dashboard_renderer: Option<DashboardRenderer>,
    dashboard_events: Vec<DashboardEvent>,
    last_dashboard_submit: Option<Instant>,
    dashboard_submit_pending: bool,
    /// Lazily cached preview notification & badge icon (reserved key, dropped on tab exit).
    preview_cache: Option<(Notification, AppIcon)>,
    /// Temporary scheduler driving the Animation tab's full In -> Hold -> Out preview.
    preview_anim: Option<(ReactiveScheduler, Instant)>,
    preview_card_visible: bool,
    preview_renderer_dirty: bool,
    /// `true` when the next `present_active` call comes from queue promotion/replacement
    /// (uses `queued_transition`, default `Fade`, instead of re-bouncing).
    next_show_from_queue: bool,
    overlay_dirty: bool,
    overlay_visible: bool,
    exit_requested: bool,
    reconnect_count: u64,
}

impl<P: VrPresenter> NotificationApp<P> {
    pub fn new(config: AppConfig, mut presenter: P, now: Instant) -> Self {
        let mut config = config.validated();
        if presenter.prefers_premultiplied_overlay_alpha() {
            config.overlay.premultiplied_alpha = true;
        }
        let filter = NotificationFilter::new(config.filter.clone(), &config.behavior);
        let queue = NotificationQueue::new(&config.behavior);
        let icons = IconCache::new(config.behavior.max_cached_icons);
        let mut scheduler = ReactiveScheduler::new(&config.overlay, &config.behavior, now);

        // Connect first so `EmbeddedNotificationRenderer` allocates ONCE at the HMD-matched
        // resolution when SteamVR is already running (avoiding a wasted startup buffer).
        let connected = presenter.try_connect(&config.overlay).unwrap_or(false);
        if connected {
            if let Err(err) =
                presenter.ensure_autostart_registered(config.behavior.autostart_with_steamvr)
            {
                eprintln!("warning: SteamVR autostart registration failed: {err}");
            }
            if let Some(actual) = presenter.is_autostart_enabled() {
                config.behavior.autostart_with_steamvr = actual;
            }
        }
        scheduler.record_health_check(now, connected);

        let renderer = if connected
            && config.overlay.auto_match_hmd_ppd
            && let Some((w, h)) = presenter.recommended_overlay_resolution(&config.overlay)
        {
            EmbeddedNotificationRenderer::new_for_hmd(w, h, &config.overlay)
        } else {
            EmbeddedNotificationRenderer::new(&config.overlay)
        };

        let saved_config = config.clone();
        let dashboard_state = DashboardState::new(&config);

        Self {
            config,
            saved_config,
            config_path: PathBuf::from("notipop-vr.ron"),
            filter,
            queue,
            icons,
            cached_icon_apps: Arc::new(Mutex::new(HashSet::new())),
            renderer,
            presenter,
            scheduler,
            listener_cmd_tx: None,
            event_tx: None,
            current_exe: None,
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            just_applied_version: None,
            pending_release: None,
            pending_staged_update: None,
            pending_install_after_exit: None,
            dashboard_state,
            dashboard_renderer: None,
            dashboard_events: Vec::with_capacity(64),
            last_dashboard_submit: None,
            dashboard_submit_pending: false,
            preview_cache: None,
            preview_anim: None,
            preview_card_visible: false,
            preview_renderer_dirty: false,
            next_show_from_queue: false,
            overlay_dirty: false,
            overlay_visible: false,
            exit_requested: false,
            reconnect_count: 0,
        }
    }

    /// Set the exact RON file path used when the user explicitly clicks **Save** in SteamVR.
    pub fn set_config_path(&mut self, path: PathBuf) {
        self.config_path = path;
    }

    /// Attach the live OS listener control channel and initial backend availability status so
    /// Dashboard Settings stays in sync with runtime switches and automatic fallbacks.
    pub fn set_listener_control(
        &mut self,
        cmd_tx: mpsc::Sender<ListenerCommand>,
        initial_status: BackendStatus,
    ) {
        self.listener_cmd_tx = Some(cmd_tx);
        let _ = self.dashboard_state.set_backend_status(initial_status);
    }

    pub fn saved_config(&self) -> &AppConfig {
        &self.saved_config
    }

    pub fn dashboard_renderer_allocated(&self) -> bool {
        self.dashboard_renderer.is_some()
    }

    pub fn dashboard_status(&self) -> PersistenceStatus {
        self.dashboard_state.status(&self.config, &self.saved_config)
    }

    pub fn dashboard_state(&self) -> &DashboardState {
        &self.dashboard_state
    }

    pub fn exit_requested(&self) -> bool {
        self.exit_requested
    }

    /// Attach background updater context (`event_tx`, running executable path, and optional
    /// `--update-just-applied` version guard against restart loops).
    pub fn set_updater_context(
        &mut self,
        event_tx: mpsc::SyncSender<PlatformEvent>,
        current_exe: PathBuf,
        current_version: String,
        just_applied_version: Option<String>,
    ) {
        self.event_tx = Some(event_tx);
        self.current_exe = Some(current_exe);
        self.current_version = current_version;
        self.just_applied_version = just_applied_version;
    }

    /// Kick off the startup GitHub Releases check when `updates.enabled` is true.
    pub fn trigger_startup_update_check(&mut self) {
        if !self.config.updates.enabled {
            let _ = self.dashboard_state.set_update_status(UpdateStatus::Disabled);
            return;
        }
        let (Some(tx), Some(exe)) = (self.event_tx.clone(), self.current_exe.clone()) else {
            return;
        };
        let timing = self.config.updates.install_timing;
        let _ = spawn_update_check(tx, self.current_version.clone(), exe, timing, true, false);
    }

    /// Take a verified update scheduled to install immediately after clean shutdown.
    pub fn take_pending_install(&mut self) -> Option<github_auto_updater::PendingUpdate> {
        self.pending_install_after_exit.take()
    }

    fn sync_renderer_to_hmd(&mut self) {
        if !self.config.overlay.auto_match_hmd_ppd {
            return;
        }
        if let Some((w, h)) = self
            .presenter
            .recommended_overlay_resolution(&self.config.overlay)
        {
            self.renderer.resize_for_hmd(w, h, &self.config.overlay);
        }
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn filter_mut(&mut self) -> &mut NotificationFilter {
        &mut self.filter
    }

    pub fn queue_stats(&self) -> QueueStats {
        self.queue.stats()
    }

    pub fn render_stats(&self) -> RenderFrameStats {
        self.renderer.stats()
    }

    pub fn presenter(&self) -> &P {
        &self.presenter
    }

    pub fn presenter_mut(&mut self) -> &mut P {
        &mut self.presenter
    }

    pub fn renderer(&self) -> &EmbeddedNotificationRenderer {
        &self.renderer
    }

    pub fn reconnect_count(&self) -> u64 {
        self.reconnect_count
    }

    pub fn active_notification_id(&self) -> Option<NotificationId> {
        self.queue.active().map(|a| a.notification.id)
    }

    /// Shared set of sanitized `app_id`s currently resident in `IconCache`, passed to platform
    /// listeners so they skip redundant logo reads only when an icon is actually cached.
    pub fn cached_icon_apps_handle(&self) -> Arc<Mutex<HashSet<String>>> {
        Arc::clone(&self.cached_icon_apps)
    }

    /// Process one incoming platform event immediately.
    pub fn handle_platform_event(
        &mut self,
        event: PlatformEvent,
        now: Instant,
        now_system: SystemTime,
    ) {
        let _ = self.ingest_platform_event(event, now);
        self.flush_overlay_if_dirty(now, now_system);
    }

    /// Ingest a platform event into filter/queue/icon state without immediately uploading
    /// pixels, allowing `run_event_loop` to coalesce bursts before a single render/upload.
    /// Returns `true` if immediate shutdown was requested.
    fn ingest_platform_event(&mut self, event: PlatformEvent, now: Instant) -> bool {
        if matches!(event, PlatformEvent::ShutdownRequested) {
            return true;
        }
        // Expire/promote any elapsed active notification first so strict FIFO ordering holds.
        let ev = self.queue.advance(now);
        self.apply_queue_event_deferred(ev);

        match event {
            PlatformEvent::NotificationArrived { notification, icon } => {
                // Filter and sanitize BEFORE decoding untrusted icon bytes so blocked/DND/paused
                // notifications cannot waste CPU or evict cached icons of allowed apps.
                match self.filter.evaluate(notification, now) {
                    FilterDecision::Drop(_) => {}
                    FilterDecision::Accept(mut clean) => {
                        if let Some(img) = icon {
                            // Suppress sender/custom avatars under `HideTitleAndBody` and suppress
                            // `hero`/`inline` body images under `HideBody`.
                            let privacy = self.filter.privacy_mode();
                            let suppress_custom = img.custom_key.is_some()
                                && (privacy == PrivacyMode::HideTitleAndBody
                                    || (privacy == PrivacyMode::HideBody && img.is_body_image));
                            if !suppress_custom {
                                let is_app_logo = img.custom_key.is_none();
                                let key_ref = img
                                    .custom_key
                                    .as_deref()
                                    .unwrap_or(&clean.app_id);

                                // Skip redundant image decoding when this content key is already cached
                                // (zero String alloc and zero discarded Arc clone on cache hit).
                                let decoded_ok = if self.icons.peek(key_ref).is_some() {
                                    true
                                } else {
                                    let inserted = if let Some((rw, rh)) = img.raw_bgra_dimensions {
                                        AppIcon::from_bgra8_owned(rw, rh, img.bytes, 0)
                                            .map(|ic| self.icons.insert_icon(key_ref, ic))
                                    } else {
                                        self.icons.insert_encoded_with_options(
                                            key_ref,
                                            &img.bytes,
                                            img.circle_crop,
                                        )
                                    };
                                    if let Some((_, evicted)) = inserted {
                                        if let Ok(mut guard) = self.cached_icon_apps.lock() {
                                            if let Some(ref evicted_key) = evicted {
                                                guard.remove(evicted_key);
                                            }
                                            if is_app_logo {
                                                guard.insert(clean.app_id.clone());
                                            }
                                        }
                                        if let Some(evicted_key) = evicted {
                                            self.renderer.evict_icon(&evicted_key);
                                        }
                                        true
                                    } else {
                                        false
                                    }
                                };

                                if decoded_ok
                                    && !is_app_logo
                                    && let Some(key) = img.custom_key
                                {
                                    clean.icon_key = Some(key);
                                }
                            }
                        }
                        match self.queue.enqueue(clean, now) {
                            EnqueueOutcome::Activated(_) => {
                                self.next_show_from_queue = false;
                                self.overlay_dirty = true;
                            }
                            EnqueueOutcome::UpdatedActive(_) => {
                                self.next_show_from_queue = true;
                                self.overlay_dirty = true;
                            }
                            EnqueueOutcome::Queued(_) | EnqueueOutcome::Dropped(_) => {}
                        }
                    }
                }
            }
            PlatformEvent::NotificationRemoved(id) => {
                let ev = self.queue.remove_by_id(id, now);
                self.apply_queue_event_deferred(ev);
            }
            PlatformEvent::ReconciledLiveIds(live_ids) => {
                let ev = self.queue.reconcile_live_ids(&live_ids, now);
                self.apply_queue_event_deferred(ev);
            }
            PlatformEvent::PermissionChanged(state) => {
                self.filter.set_permission(state);
                if matches!(state, PermissionState::Denied | PermissionState::Unsupported) {
                    let ev = self.queue.clear_all();
                    self.apply_queue_event_deferred(ev);
                }
            }
            PlatformEvent::BackendStatusChanged(status) => {
                if self.dashboard_state.set_backend_status(status)
                    && self.dashboard_state.active
                    && self.dashboard_state.tab == DashboardTab::Appearance
                {
                    self.dashboard_submit_pending = true;
                }
            }
            PlatformEvent::Update(ev) => {
                self.handle_update_event(ev, now);
            }
            PlatformEvent::ShutdownRequested => return true,
        }
        false
    }

    /// Advance due timers, opacity fades, expiration, and bounded VR runtime health checks.
    /// Performs zero renders and zero texture uploads when idle or while a card is static.
    pub fn tick(&mut self, now: Instant, now_system: SystemTime) {
        // 1. Bounded SteamVR runtime health / reconnect check.
        // If a presenter silently dropped while the dashboard tab was open, tear down
        // dashboard state once without double-advancing reconnect backoff.
        let mut health_due = self.scheduler.health_check_due(now);
        if !self.presenter.is_connected() && self.dashboard_state.active {
            self.handle_presenter_disconnect(now);
            health_due = false;
        } else if health_due {
            self.check_vr_health(now, now_system);
        }

        // 1b. Adaptive SteamVR Dashboard settings tab lifecycle (0 B RAM when inactive).
        let swap_due = self.presenter.is_connected()
            && self.dashboard_state.active
            && self
                .presenter
                .dashboard_swap_due_at()
                .is_some_and(|at| now >= at);
        if self.presenter.is_connected()
            && (health_due
                || self.scheduler.dashboard_poll_due(now)
                || self.dashboard_submit_due(now)
                || swap_due)
        {
            self.sync_dashboard(now, now_system);
            if self.exit_requested {
                return;
            }
        }

        // 2. Advance opacity fade & pop-in/out scale (compositor floats only, never re-renders pixels).
        if self.queue.active().is_some() {
            if self.preview_anim.is_some() {
                self.stop_animation_preview(false);
            }
            let expires_at = self.queue.next_deadline();
            match self.scheduler.step_fade(now, expires_at) {
                FadeAction::None => {}
                FadeAction::Update { alpha, scale } => {
                    if self.presenter.is_connected() {
                        let alpha_ok = self.presenter.set_alpha(alpha).is_ok();
                        let scale_ok = if alpha_ok {
                            match scale {
                                Some(s) => self.presenter.set_width_scale(s).is_ok(),
                                None => true,
                            }
                        } else {
                            false
                        };
                        if !alpha_ok || !scale_ok {
                            self.handle_presenter_disconnect(now);
                        }
                    }
                }
                FadeAction::HideComplete => {
                    self.hide_overlay();
                }
            }
        } else if let Some((mut anim, expires_at)) = self.preview_anim.take() {
            match anim.step_fade(now, Some(expires_at)) {
                FadeAction::None => {
                    self.preview_anim = Some((anim, expires_at));
                }
                FadeAction::Update { alpha, scale } => {
                    if self.presenter.is_connected() {
                        let alpha_ok = self.presenter.set_alpha(alpha).is_ok();
                        let scale_ok = if alpha_ok {
                            match scale {
                                Some(s) => self.presenter.set_width_scale(s).is_ok(),
                                None => true,
                            }
                        } else {
                            false
                        };
                        if !alpha_ok || !scale_ok {
                            self.dashboard_state.set_animation_preview_playing(false);
                            self.handle_presenter_disconnect(now);
                            return;
                        }
                    }
                    self.preview_anim = Some((anim, expires_at));
                }
                FadeAction::HideComplete => {
                    self.dashboard_state.set_animation_preview_playing(false);
                    if self.presenter.is_connected() {
                        let scale_ok = self.presenter.set_width_scale(1.0).is_ok();
                        let vis_ok = if !scale_ok {
                            false
                        } else if self.dashboard_state.active && self.dashboard_state.preview_enabled {
                            let ok = self
                                .presenter
                                .set_alpha(self.dashboard_state.staged.overlay.opacity)
                                .is_ok()
                                && self.presenter.show().is_ok();
                            if ok {
                                self.preview_card_visible = true;
                                self.overlay_visible = true;
                            }
                            ok
                        } else {
                            let ok = self.presenter.hide().is_ok();
                            if ok {
                                self.preview_card_visible = false;
                                self.overlay_visible = false;
                            }
                            ok
                        };
                        if !vis_ok {
                            self.handle_presenter_disconnect(now);
                            return;
                        }
                    }
                    if self.dashboard_state.active {
                        self.render_and_submit_dashboard(now);
                    }
                }
            }
        }

        // 3. Advance notification expiration & pending promotion.
        let ev = self.queue.advance(now);
        self.apply_queue_event_deferred(ev);

        // 4. Flush at most one render/upload if the active notification changed or SteamVR reconnected.
        self.flush_overlay_if_dirty(now, now_system);
    }

    /// Exact timeout to pass into `mpsc::Receiver::recv_timeout`.
    pub fn next_wait_duration(&self, now: Instant) -> Duration {
        let mut deadline = self.scheduler.next_deadline(self.queue.next_deadline());
        if let Some((ref anim, expires_at)) = self.preview_anim {
            let anim_dl = anim.next_deadline(Some(expires_at));
            if anim_dl < deadline {
                deadline = anim_dl;
            }
        }
        if self.presenter.is_connected() && self.dashboard_state.active {
            if self.dashboard_submit_pending
                && let Some(last) = self.last_dashboard_submit
            {
                let flush_at = last + MIN_DASHBOARD_RAW_SUBMIT_INTERVAL;
                if flush_at < deadline {
                    deadline = flush_at;
                }
            }
            if let Some(swap_due_at) = self.presenter.dashboard_swap_due_at()
                && swap_due_at < deadline
            {
                deadline = swap_due_at;
            }
        }
        deadline.saturating_duration_since(now)
    }

    fn dashboard_submit_due(&self, now: Instant) -> bool {
        self.presenter.is_connected()
            && self.dashboard_state.active
            && self.dashboard_submit_pending
            && self
                .last_dashboard_submit
                .is_none_or(|last| now.duration_since(last) >= MIN_DASHBOARD_RAW_SUBMIT_INTERVAL)
    }

    /// Run the reactive event loop until `stop` becomes `true` or the event channel closes.
    pub fn run_event_loop(
        &mut self,
        event_rx: &mpsc::Receiver<PlatformEvent>,
        stop: &Arc<AtomicBool>,
    ) {
        while !stop.load(Ordering::Acquire) && !self.exit_requested {
            let now = Instant::now();
            let wait = self.next_wait_duration(now);
            match event_rx.recv_timeout(wait) {
                Ok(event) => {
                    let t = Instant::now();
                    if self.ingest_platform_event(event, t) {
                        break;
                    }
                    // Drain any immediately queued burst events before rendering/uploading once.
                    let mut quit = false;
                    while let Ok(more) = event_rx.try_recv() {
                        if self.ingest_platform_event(more, Instant::now()) {
                            quit = true;
                            break;
                        }
                    }
                    if quit {
                        break;
                    }
                    self.tick(Instant::now(), SystemTime::now());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.tick(Instant::now(), SystemTime::now());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.shutdown();
    }

    pub fn shutdown(&mut self) {
        self.dashboard_renderer = None;
        self.last_dashboard_submit = None;
        self.dashboard_submit_pending = false;
        self.preview_cache = None;
        self.preview_anim = None;
        self.renderer.evict_icon("nexavr.notifications.preview");
        self.dashboard_state.set_animation_preview_playing(false);
        self.dashboard_state.on_leave_tab();
        self.preview_card_visible = false;
        self.preview_renderer_dirty = false;
        self.next_show_from_queue = false;
        self.overlay_dirty = false;
        self.overlay_visible = false;
        self.scheduler.force_hidden();
        self.scheduler
            .set_dashboard_mode(DashboardMode::Closed, Instant::now());
        self.presenter.clear_dashboard_texture();
        self.presenter.shutdown();
    }

    fn apply_queue_event_deferred(&mut self, ev: QueueEvent) {
        match ev {
            QueueEvent::Unchanged => {}
            QueueEvent::Activated(_) | QueueEvent::Replaced(_) => {
                self.next_show_from_queue = true;
                self.overlay_dirty = true;
            }
            QueueEvent::Dismissed => {
                self.next_show_from_queue = false;
                self.overlay_dirty = false;
                self.hide_overlay();
            }
        }
    }

    fn flush_overlay_if_dirty(&mut self, now: Instant, now_system: SystemTime) {
        if self.overlay_dirty && self.presenter.is_connected() && self.queue.active().is_some() {
            self.present_active(now, now_system);
        }
    }

    fn hide_overlay(&mut self) {
        self.scheduler.force_hidden();
        if self.overlay_visible && self.presenter.is_connected() {
            let _ = self.presenter.hide();
            let _ = self.presenter.set_width_scale(1.0);
        }
        self.overlay_visible = false;
    }

    fn present_active(&mut self, now: Instant, now_system: SystemTime) {
        let Some(active) = self.queue.active() else {
            return;
        };

        if !self.presenter.is_connected() {
            // Defer rendering & upload until SteamVR reconnects (zero wasted work offline).
            self.overlay_dirty = true;
            return;
        }

        // Restore active overlay geometry/renderer before presenting a real notification so
        // unapplied `staged` preview tweaks can never leak into real notifications.
        if self.preview_card_visible || self.preview_renderer_dirty {
            let _ = self.presenter.configure_overlay(&self.config.overlay);
            if self.preview_renderer_dirty {
                reconfigure_renderer_for_overlay(
                    &mut self.renderer,
                    &self.presenter,
                    &self.config.overlay,
                );
                self.preview_renderer_dirty = false;
            }
        }

        let notif = &active.notification;
        let icon = notif
            .icon_key
            .as_deref()
            .and_then(|key| self.icons.get(key))
            .or_else(|| self.icons.get(&notif.app_id));
        let (w, h) = self.renderer.dimensions();
        let rgba = self
            .renderer
            .render_notification(notif, icon.as_deref(), now_system);

        if self.presenter.submit_rgba8(w, h, rgba).is_err() {
            self.handle_presenter_disconnect(now);
            self.overlay_dirty = true;
            return;
        }

        if self.preview_anim.is_some() {
            self.stop_animation_preview(false);
        }
        self.preview_card_visible = false;
        let from_queue = std::mem::replace(&mut self.next_show_from_queue, false);
        let (initial_alpha, initial_scale) = self.scheduler.begin_show(now, from_queue);
        let scale_ok = match initial_scale {
            Some(s) => self.presenter.set_width_scale(s).is_ok(),
            None => self.presenter.set_width_scale(1.0).is_ok(),
        };
        if !scale_ok || self.presenter.set_alpha(initial_alpha).is_err() || self.presenter.show().is_err() {
            self.handle_presenter_disconnect(now);
            self.overlay_dirty = true;
            return;
        }
        self.overlay_visible = true;
        self.overlay_dirty = false;
    }

    fn sync_dashboard(&mut self, now: Instant, now_system: SystemTime) {
        if self.presenter.take_close_requested() {
            self.exit_requested = true;
            return;
        }
        let dash_visible = self.presenter.is_dashboard_visible();
        let tab_active = dash_visible && self.presenter.is_dashboard_tab_active();

        if tab_active {
            if !self.dashboard_state.active {
                self.enter_dashboard_mode(now, now_system);
            } else {
                self.drain_and_apply_dashboard_events(now, now_system);
            }
            if self.presenter.take_close_requested() {
                self.exit_requested = true;
                return;
            }
            if self.dashboard_state.active {
                self.scheduler.set_dashboard_mode(DashboardMode::TabActive, now);
            }
        } else {
            if self.dashboard_state.active {
                self.leave_dashboard_mode(now, now_system);
                if self.presenter.take_close_requested() {
                    self.exit_requested = true;
                    return;
                }
            }
            let next_mode = if dash_visible {
                DashboardMode::OpenInactive
            } else {
                DashboardMode::Closed
            };
            self.scheduler.set_dashboard_mode(next_mode, now);
        }
    }

    fn enter_dashboard_mode(&mut self, now: Instant, now_system: SystemTime) {
        // Discard any stale events queued while inactive (e.g. a leftover Hidden/click).
        self.presenter
            .poll_dashboard_events(&mut self.dashboard_events);
        self.dashboard_events.clear();
        if self.presenter.take_close_requested() {
            self.exit_requested = true;
            return;
        }

        self.dashboard_state.on_enter_tab();
        // Sync displayed autostart state from SteamVR if the user has no unapplied autostart edit.
        // Only sync `saved_config` when there is no unsaved applied autostart diff so `AppliedNotSaved`
        // status is never silently masked.
        if self.dashboard_state.staged.behavior.autostart_with_steamvr
            == self.config.behavior.autostart_with_steamvr
            && let Some(actual) = self.presenter.is_autostart_enabled()
        {
            if self.saved_config.behavior.autostart_with_steamvr
                == self.config.behavior.autostart_with_steamvr
            {
                self.saved_config.behavior.autostart_with_steamvr = actual;
            }
            self.config.behavior.autostart_with_steamvr = actual;
            self.dashboard_state.staged.behavior.autostart_with_steamvr = actual;
        }
        self.dashboard_renderer = Some(DashboardRenderer::new_with_alpha(
            self.presenter.dashboard_uses_premultiplied_alpha(),
        ));
        let _ = self.presenter.set_visible_in_dashboard(true);

        // Only apply staged preview transform/renderer when no real notification is active
        // so unapplied edits never hijack or disrupt an active real notification fade/render.
        if self.queue.active().is_none() {
            let _ = self
                .presenter
                .configure_overlay(&self.dashboard_state.staged.overlay);
            if self.dashboard_state.preview_enabled {
                reconfigure_renderer_for_overlay(
                    &mut self.renderer,
                    &self.presenter,
                    &self.dashboard_state.staged.overlay,
                );
                self.preview_renderer_dirty = true;
                self.show_preview_card(now, now_system);
            }
        }
        self.render_and_submit_dashboard(now);
    }

    fn leave_dashboard_mode(&mut self, _now: Instant, _now_system: SystemTime) {
        // Explicit Apply/Save design: ZERO disk writes when closing/switching away!
        // Drain pending events BEFORE `clear_dashboard_texture()` so any queued
        // `VREvent_OverlayClosed` on `front_handle` is observed instead of discarded.
        self.presenter
            .poll_dashboard_events(&mut self.dashboard_events);
        self.dashboard_events.clear();
        self.presenter.clear_dashboard_texture();

        self.dashboard_state.on_leave_tab();
        self.dashboard_renderer = None;
        self.last_dashboard_submit = None;
        self.dashboard_submit_pending = false;
        self.preview_cache = None;
        self.preview_anim = None;
        self.dashboard_state.set_animation_preview_playing(false);
        self.renderer.evict_icon("nexavr.notifications.preview");
        let _ = self.presenter.set_visible_in_dashboard(false);

        // Revert live overlay transform & renderer ONCE back to `active` so unapplied `staged`
        // tweaks never leak into real in-game notifications.
        let _ = self.presenter.configure_overlay(&self.config.overlay);
        if self.preview_renderer_dirty {
            reconfigure_renderer_for_overlay(
                &mut self.renderer,
                &self.presenter,
                &self.config.overlay,
            );
            self.preview_renderer_dirty = false;
            if self.queue.active().is_some() {
                self.overlay_dirty = true;
            }
        }
        if self.preview_card_visible && self.queue.active().is_none() {
            self.preview_card_visible = false;
            self.hide_overlay();
        }
    }

    fn drain_and_apply_dashboard_events(&mut self, now: Instant, now_system: SystemTime) {
        self.presenter
            .poll_dashboard_events(&mut self.dashboard_events);
        let repaint_needed = self.presenter.take_dashboard_repaint_needed();
        if self.dashboard_events.is_empty() {
            if repaint_needed {
                self.resubmit_cached_dashboard_frame(now);
            } else if self.dashboard_submit_due(now) {
                self.render_and_submit_dashboard(now);
            }
            return;
        }

        let mut preview_xform_changed = false;
        let mut preview_visual_changed = false;
        let mut preview_toggled = false;
        let mut animation_preview_toggled = false;
        let mut update_check_requested = false;
        let mut update_install_requested = false;
        let mut hmd_resize_pending = false;
        let mut should_render_dashboard = false;
        let mut hidden_seen = false;
        let count = self.dashboard_events.len();

        // Execute state-committing actions (Revert / Apply / Save) in exact arrival order
        // so batches like `[Save, Revert]` or `[Apply, Slider]` never reorder user intent.
        for idx in 0..count {
            let ev = self.dashboard_events[idx];
            if matches!(ev, DashboardEvent::Hidden) {
                hidden_seen = true;
                break;
            }
            let act = self.dashboard_state.handle_event(ev);
            preview_xform_changed |= act.preview_xform_changed;
            preview_visual_changed |= act.preview_visual_changed;
            preview_toggled |= act.preview_toggled;
            animation_preview_toggled |= act.animation_preview_toggled;
            update_check_requested |= act.update_check_requested;
            update_install_requested |= act.update_install_requested;
            hmd_resize_pending |= act.hmd_resize_pending;
            should_render_dashboard |= act.should_render_dashboard;

            if act.revert_requested {
                self.dashboard_state.staged = self.saved_config.clone();
                preview_xform_changed = true;
                preview_visual_changed = true;
                hmd_resize_pending = self.dashboard_state.staged.overlay.auto_match_hmd_ppd;
                should_render_dashboard = true;
            }
            if act.apply_requested || act.save_requested {
                let autostart_ok = self.apply_staged_config(now);
                if act.save_requested {
                    match self.config.save(&self.config_path) {
                        Ok(()) => {
                            self.saved_config = self.config.clone();
                            self.dashboard_state.last_save_error = !autostart_ok;
                        }
                        Err(err) => {
                            eprintln!(
                                "warning: failed to save config to {}: {err}",
                                self.config_path.display()
                            );
                            self.dashboard_state.last_save_error = true;
                        }
                    }
                } else if !autostart_ok {
                    self.dashboard_state.last_save_error = true;
                }
                should_render_dashboard = true;
            }
        }
        self.dashboard_events.clear();

        // Execute any committed Apply/Save/Revert actions before handling Hidden in the same batch.
        if hidden_seen {
            self.leave_dashboard_mode(now, now_system);
            self.scheduler
                .set_dashboard_mode(DashboardMode::OpenInactive, now);
            return;
        }

        if repaint_needed && !should_render_dashboard && !self.dashboard_submit_pending {
            self.resubmit_cached_dashboard_frame(now);
        }

        let real_active = self.queue.active().is_some();
        let mut preview_drawn = false;
        if preview_toggled {
            if self.dashboard_state.preview_enabled {
                if !real_active {
                    let _ = self
                        .presenter
                        .configure_overlay(&self.dashboard_state.staged.overlay);
                    reconfigure_renderer_for_overlay(
                        &mut self.renderer,
                        &self.presenter,
                        &self.dashboard_state.staged.overlay,
                    );
                    self.preview_renderer_dirty = true;
                    self.show_preview_card(now, now_system);
                    preview_drawn = true;
                }
            } else if !real_active {
                if self.preview_anim.is_some() {
                    self.stop_animation_preview(false);
                    should_render_dashboard = true;
                } else if self.preview_card_visible {
                    self.preview_card_visible = false;
                    self.hide_overlay();
                }
            }
        }

        if !real_active && self.dashboard_state.preview_enabled {
            if preview_xform_changed && !preview_drawn {
                let _ = self
                    .presenter
                    .configure_overlay(&self.dashboard_state.staged.overlay);
            }
            if (preview_visual_changed || hmd_resize_pending) && !preview_drawn {
                let prev_dims = self.renderer.dimensions();
                reconfigure_renderer_for_overlay(
                    &mut self.renderer,
                    &self.presenter,
                    &self.dashboard_state.staged.overlay,
                );
                let dims_changed = self.renderer.dimensions() != prev_dims;
                if preview_visual_changed || dims_changed {
                    self.preview_renderer_dirty = true;
                    self.show_preview_card(now, now_system);
                }
            }
        }

        if animation_preview_toggled && !real_active {
            if self.preview_anim.is_some() {
                self.stop_animation_preview(self.dashboard_state.preview_enabled);
            } else {
                self.start_animation_preview(now, now_system);
            }
            should_render_dashboard = true;
        }

        if update_check_requested {
            if let (Some(tx), Some(exe)) = (self.event_tx.clone(), self.current_exe.clone()) {
                let _ = spawn_update_check(
                    tx,
                    self.current_version.clone(),
                    exe,
                    self.config.updates.install_timing,
                    false,
                    false,
                );
            }
            should_render_dashboard = true;
        }
        if update_install_requested {
            // Prefer `pending_release` if it is strictly newer than any stale staged update.
            let use_release = match (&self.pending_release, &self.pending_staged_update) {
                (Some(rel), Some(staged)) => github_auto_updater::Version::parse(&staged.version)
                    .is_none_or(|sv| rel.version > sv),
                (Some(_), None) => true,
                _ => false,
            };
            if use_release
                && let (Some(release), Some(tx), Some(exe)) = (
                    self.pending_release.clone(),
                    self.event_tx.clone(),
                    self.current_exe.clone(),
                )
            {
                let _ = spawn_download_and_install(tx, self.current_version.clone(), exe, release);
            } else if let Some(pending) = self.pending_staged_update.clone() {
                let version = pending.version.clone();
                let _ = self
                    .dashboard_state
                    .set_update_status(UpdateStatus::Installing { version });
                self.pending_install_after_exit = Some(pending);
                self.exit_requested = true;
            }
            should_render_dashboard = true;
        }

        if should_render_dashboard || self.dashboard_submit_pending {
            let is_dragging = self.dashboard_state.dragging().is_some();
            let throttled = !repaint_needed
                && is_dragging
                && self.last_dashboard_submit.is_some_and(|last| {
                    now.duration_since(last) < MIN_DASHBOARD_RAW_SUBMIT_INTERVAL
                });
            if throttled {
                self.dashboard_submit_pending = true;
            } else {
                let submitted = self.render_and_submit_dashboard(now);
                if repaint_needed && !submitted {
                    self.resubmit_cached_dashboard_frame(now);
                }
            }
        }
    }

    fn apply_staged_config(&mut self, _now: Instant) -> bool {
        let prev_autostart = self.config.behavior.autostart_with_steamvr;
        let prev_backend = self.config.behavior.listener_backend;
        let prev_privacy = self.config.behavior.privacy_mode;
        let prev_dnd = self.config.behavior.do_not_disturb;
        let prev_filter = self.config.filter.clone();
        self.config = self.dashboard_state.staged.clone().validated();
        let mut autostart_ok = true;
        if self.config.behavior.autostart_with_steamvr != prev_autostart
            && let Err(err) = self
                .presenter
                .set_autostart_enabled(self.config.behavior.autostart_with_steamvr)
        {
            eprintln!("warning: failed to update SteamVR autostart: {err}");
            if self.presenter.is_connected() {
                self.config.behavior.autostart_with_steamvr = prev_autostart;
                autostart_ok = false;
            }
        }
        self.dashboard_state.staged = self.config.clone();
        if self.config.behavior.listener_backend != prev_backend
            && let Some(ref tx) = self.listener_cmd_tx
        {
            let _ = tx.send(ListenerCommand::SetBackendMode(
                self.config.behavior.listener_backend,
            ));
        }
        self.filter
            .update_config(self.config.filter.clone(), &self.config.behavior);
        // Scrub live/queued notifications immediately when privacy, DND, or filters tighten.
        if (self.config.behavior.do_not_disturb && !prev_dnd)
            || self.config.behavior.privacy_mode != prev_privacy
            || self.config.filter != prev_filter
        {
            let ev = self.queue.clear_all();
            self.apply_queue_event_deferred(ev);
        }
        self.queue.update_config(&self.config.behavior);
        self.scheduler
            .update_config(&self.config.overlay, &self.config.behavior);
        if !self.dashboard_state.update_status.is_busy() {
            let next_status = if !self.config.updates.enabled {
                Some(UpdateStatus::Disabled)
            } else if matches!(self.dashboard_state.update_status, UpdateStatus::Disabled) {
                Some(UpdateStatus::Idle)
            } else {
                None
            };
            if let Some(st) = next_status {
                let _ = self.dashboard_state.set_update_status(st);
            }
        }
        reconfigure_renderer_for_overlay(
            &mut self.renderer,
            &self.presenter,
            &self.config.overlay,
        );
        self.preview_renderer_dirty = false;
        let _ = self.presenter.configure_overlay(&self.config.overlay);
        if self.queue.active().is_some() {
            self.overlay_dirty = true;
        }
        autostart_ok
    }

    fn resubmit_cached_dashboard_frame(&mut self, now: Instant) {
        let Some(ref dash) = self.dashboard_renderer else {
            return;
        };
        let Some(rgba) = dash.cached_rgba() else {
            self.dashboard_submit_pending = true;
            return;
        };
        if self
            .presenter
            .submit_dashboard_rgba8(DASHBOARD_WIDTH, DASHBOARD_HEIGHT, rgba)
            .is_err()
        {
            self.handle_presenter_disconnect(now);
            return;
        }
        self.last_dashboard_submit = Some(now);
        self.dashboard_submit_pending = false;
    }

    fn render_and_submit_dashboard(&mut self, now: Instant) -> bool {
        self.dashboard_submit_pending = false;
        let Some(ref mut dash) = self.dashboard_renderer else {
            return false;
        };
        let _ = self.dashboard_state.take_needs_render();
        let staged_ov = &self.dashboard_state.staged.overlay;
        let target_res = if staged_ov.auto_match_hmd_ppd {
            self.presenter
                .recommended_overlay_resolution(staged_ov)
                .unwrap_or((staged_ov.width_px, staged_ov.height_px))
        } else {
            (staged_ov.width_px, staged_ov.height_px)
        };
        let Some(rgba) = dash.render_if_dirty(
            &self.dashboard_state,
            &self.config,
            &self.saved_config,
            target_res,
        ) else {
            return false;
        };
        if self
            .presenter
            .submit_dashboard_rgba8(DASHBOARD_WIDTH, DASHBOARD_HEIGHT, rgba)
            .is_err()
        {
            self.handle_presenter_disconnect(now);
            return false;
        }
        self.last_dashboard_submit = Some(now);
        true
    }

    fn render_and_submit_preview_card(&mut self, now: Instant, now_system: SystemTime) -> bool {
        let (preview, icon) = self.preview_cache.get_or_insert_with(|| {
            (
                Notification {
                    id: NotificationId(0),
                    app_id: "nexavr.notifications.preview".into(),
                    app_name: "Preview".into(),
                    title: "Preview Card".into(),
                    body: "Drag sliders to place this card in your POV.".into(),
                    created_at: now_system,
                    icon_key: None,
                },
                build_preview_badge_icon(),
            )
        });
        let (w, h) = self.renderer.dimensions();
        let rgba = self
            .renderer
            .render_notification(preview, Some(icon), now_system);
        if self.presenter.submit_rgba8(w, h, rgba).is_err() {
            self.handle_presenter_disconnect(now);
            return false;
        }
        true
    }

    fn show_preview_card(&mut self, now: Instant, now_system: SystemTime) {
        if !self.render_and_submit_preview_card(now, now_system) {
            return;
        }
        if self
            .presenter
            .set_alpha(self.dashboard_state.staged.overlay.opacity)
            .is_err()
            || self.presenter.show().is_err()
        {
            self.handle_presenter_disconnect(now);
            return;
        }
        self.preview_card_visible = true;
        self.overlay_visible = true;
    }

    fn check_vr_health(&mut self, now: Instant, now_system: SystemTime) {
        if self.presenter.is_connected() {
            match self.presenter.poll_runtime_events() {
                VrRuntimeStatus::Connected => {
                    self.scheduler.record_health_check(now, true);
                }
                VrRuntimeStatus::Disconnected | VrRuntimeStatus::QuitRequested => {
                    self.handle_presenter_disconnect(now);
                }
            }
        } else {
            match self.presenter.try_connect(&self.config.overlay) {
                Ok(true) => {
                    self.reconnect_count += 1;
                    if let Err(err) = self
                        .presenter
                        .ensure_autostart_registered(self.config.behavior.autostart_with_steamvr)
                    {
                        eprintln!("warning: SteamVR autostart registration failed: {err}");
                    }
                    if self.dashboard_state.staged.behavior.autostart_with_steamvr
                        == self.config.behavior.autostart_with_steamvr
                        && let Some(actual) = self.presenter.is_autostart_enabled()
                    {
                        if self.saved_config.behavior.autostart_with_steamvr
                            == self.config.behavior.autostart_with_steamvr
                        {
                            self.saved_config.behavior.autostart_with_steamvr = actual;
                        }
                        self.config.behavior.autostart_with_steamvr = actual;
                        self.dashboard_state.staged.behavior.autostart_with_steamvr = actual;
                    }
                    self.scheduler.record_health_check(now, true);
                    self.sync_renderer_to_hmd();
                    if self.queue.active().is_some() {
                        self.present_active(now, now_system);
                    }
                }
                Ok(false) | Err(_) => {
                    self.scheduler.record_health_check(now, false);
                }
            }
        }
    }

    fn start_animation_preview(&mut self, now: Instant, now_system: SystemTime) {
        let staged = self.dashboard_state.staged.clone().validated();
        if self.presenter.configure_overlay(&staged.overlay).is_err() {
            self.handle_presenter_disconnect(now);
            return;
        }
        reconfigure_renderer_for_overlay(&mut self.renderer, &self.presenter, &staged.overlay);
        self.preview_renderer_dirty = true;
        if !self.render_and_submit_preview_card(now, now_system) {
            return;
        }

        let mut anim = ReactiveScheduler::new(&staged.overlay, &staged.behavior, now);
        let (alpha, scale) = anim.begin_show(now, false);
        if self.presenter.set_width_scale(scale.unwrap_or(1.0)).is_err()
            || self.presenter.set_alpha(alpha).is_err()
            || self.presenter.show().is_err()
        {
            self.handle_presenter_disconnect(now);
            return;
        }
        self.preview_card_visible = true;
        self.overlay_visible = true;
        let expires_at = now + Duration::from_millis(staged.behavior.display_duration_ms);
        self.preview_anim = Some((anim, expires_at));
        self.dashboard_state.set_animation_preview_playing(true);
    }

    fn stop_animation_preview(&mut self, restore_static_preview: bool) {
        self.preview_anim = None;
        self.dashboard_state.set_animation_preview_playing(false);
        if self.dashboard_state.active && self.dashboard_state.tab == DashboardTab::Animation {
            self.dashboard_submit_pending = true;
        }
        if self.presenter.is_connected() {
            let _ = self.presenter.set_width_scale(1.0);
            if restore_static_preview && self.dashboard_state.active {
                let _ = self
                    .presenter
                    .set_alpha(self.dashboard_state.staged.overlay.opacity);
                let _ = self.presenter.show();
                self.preview_card_visible = true;
                self.overlay_visible = true;
            } else if self.queue.active().is_none() && self.preview_card_visible {
                let _ = self.presenter.hide();
                self.preview_card_visible = false;
                self.overlay_visible = false;
            }
        }
    }

    fn handle_update_event(&mut self, ev: UpdateEvent, now: Instant) {
        let dirty = match ev {
            UpdateEvent::Checking => self.dashboard_state.set_update_status(UpdateStatus::Checking),
            UpdateEvent::UpToDate { latest } => {
                self.pending_release = None;
                self.pending_staged_update = None;
                self.dashboard_state
                    .set_update_status(UpdateStatus::UpToDate { latest })
            }
            UpdateEvent::Available { release } => {
                let version = release.version.to_string();
                if self
                    .pending_staged_update
                    .as_ref()
                    .and_then(|p| github_auto_updater::Version::parse(&p.version))
                    .is_some_and(|sv| release.version > sv)
                {
                    self.pending_staged_update = None;
                }
                self.pending_release = Some(*release);
                self.dashboard_state
                    .set_update_status(UpdateStatus::Available { version })
            }
            UpdateEvent::DownloadProgress { version, percent } => self
                .dashboard_state
                .set_update_status(UpdateStatus::Downloading { version, percent }),
            UpdateEvent::Staged {
                pending,
                auto_install_now,
            } => {
                let version = pending.version.clone();
                self.pending_release = None;
                let skip_loop = self.just_applied_version.as_deref() == Some(version.as_str());
                if skip_loop {
                    // Do not trust CLI flag to erase `pending.state`; simply block re-install this run.
                    self.pending_staged_update = None;
                    self.dashboard_state.set_update_status(UpdateStatus::Error {
                        message: format!("Version mismatch after updating to v{version}"),
                    })
                } else if auto_install_now {
                    // Exit cleanly immediately; `main.rs` shows the 2.5s topmost popup and
                    // applies the verified update in-place via NTFS rename.
                    self.pending_install_after_exit = Some(pending);
                    self.exit_requested = true;
                    self.dashboard_state
                        .set_update_status(UpdateStatus::Installing { version })
                } else {
                    self.pending_staged_update = Some(pending);
                    let notice = Notification {
                        id: NotificationId(u64::MAX - 1),
                        app_id: "nexavr.notipop.updater".into(),
                        app_name: "Notipop-VR".into(),
                        title: format!("Update v{version} Ready"),
                        body: "Verified update will install automatically on next startup.".into(),
                        created_at: SystemTime::now(),
                        icon_key: None,
                    };
                    if let EnqueueOutcome::Activated(_) | EnqueueOutcome::UpdatedActive(_) =
                        self.queue.enqueue(notice, now)
                    {
                        self.next_show_from_queue = false;
                        self.overlay_dirty = true;
                    }
                    self.dashboard_state
                        .set_update_status(UpdateStatus::ReadyNextStartup { version })
                }
            }
            UpdateEvent::Error { message } => {
                eprintln!("warning: auto-update check failed: {message}");
                self.dashboard_state
                    .set_update_status(UpdateStatus::Error { message })
            }
        };
        if dirty && self.dashboard_state.active && self.dashboard_state.tab == DashboardTab::Updates {
            self.dashboard_submit_pending = true;
        }
    }

    fn handle_presenter_disconnect(&mut self, now: Instant) {
        self.dashboard_renderer = None;
        self.last_dashboard_submit = None;
        self.dashboard_submit_pending = false;
        self.preview_cache = None;
        self.preview_anim = None;
        self.dashboard_state.set_animation_preview_playing(false);
        self.renderer.evict_icon("nexavr.notifications.preview");
        self.dashboard_state.on_leave_tab();
        self.preview_card_visible = false;
        if self.preview_renderer_dirty {
            self.renderer.reconfigure(&self.config.overlay);
            self.preview_renderer_dirty = false;
        }
        self.scheduler.set_dashboard_mode(DashboardMode::Closed, now);
        self.presenter.shutdown();
        self.overlay_visible = false;
        self.scheduler.force_hidden();
        self.scheduler.record_health_check(now, false);
        if self.queue.active().is_some() {
            self.overlay_dirty = true;
        }
    }
}

/// Free function avoids borrowing `&mut self` around `self.renderer` / `self.presenter`.
fn reconfigure_renderer_for_overlay<P: VrPresenter>(
    renderer: &mut EmbeddedNotificationRenderer,
    presenter: &P,
    overlay_cfg: &crate::config::OverlayConfig,
) {
    renderer.reconfigure(overlay_cfg);
    if overlay_cfg.auto_match_hmd_ppd
        && let Some((w, h)) = presenter.recommended_overlay_resolution(overlay_cfg)
    {
        renderer.resize_for_hmd(w, h, overlay_cfg);
    }
}

/// Synthesize a lightweight 128x128 preview badge once per dashboard session (`revision = 1`).
pub fn build_preview_badge_icon() -> AppIcon {
    const SIZE: u32 = 128;
    let center = (SIZE as f32) * 0.5 - 0.5;
    let radius = (SIZE as f32) * 0.46;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dist = (x as f32 - center).hypot(y as f32 - center);
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                let off = ((y * SIZE + x) * 4) as usize;
                let a = (cov * 255.0 + 0.5) as u8;
                let in_glyph = (36..92).contains(&x) && (44..76).contains(&y);
                let in_tail = (44..60).contains(&x) && (76..88).contains(&y);
                if in_glyph || in_tail {
                    rgba[off..off + 4].copy_from_slice(&[248, 250, 252, a]);
                } else {
                    rgba[off..off + 4].copy_from_slice(&[88, 101, 242, a]);
                }
            }
        }
    }
    AppIcon::from_rgba8(SIZE, SIZE, &rgba, u64::MAX).expect("valid preview icon")
}
