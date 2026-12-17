use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use crate::config::AppConfig;
use crate::notification::{
    EnqueueOutcome, FilterDecision, IconCache, NotificationFilter, NotificationId,
    NotificationQueue, PermissionState, QueueEvent, QueueStats,
};
use crate::platform::PlatformEvent;
use crate::scheduler::{FadeAction, ReactiveScheduler};
use crate::ui::{EmbeddedNotificationRenderer, RenderFrameStats};
use crate::vr::{VrPresenter, VrRuntimeStatus};

/// End-to-end event-driven VR notification controller parameterized statically over `P: VrPresenter`.
pub struct NotificationApp<P: VrPresenter> {
    config: AppConfig,
    filter: NotificationFilter,
    queue: NotificationQueue,
    icons: IconCache,
    cached_icon_apps: Arc<Mutex<HashSet<String>>>,
    renderer: EmbeddedNotificationRenderer,
    presenter: P,
    scheduler: ReactiveScheduler,
    overlay_dirty: bool,
    overlay_visible: bool,
    reconnect_count: u64,
}

impl<P: VrPresenter> NotificationApp<P> {
    pub fn new(config: AppConfig, mut presenter: P, now: Instant) -> Self {
        let config = config.validated();
        let filter = NotificationFilter::new(config.filter.clone(), &config.behavior);
        let queue = NotificationQueue::new(&config.behavior);
        let icons = IconCache::new(config.behavior.max_cached_icons);
        let mut scheduler = ReactiveScheduler::new(&config.overlay, &config.behavior, now);

        // Connect first so `EmbeddedNotificationRenderer` allocates ONCE at the HMD-matched
        // resolution when SteamVR is already running (avoiding a wasted startup buffer).
        let connected = presenter.try_connect(&config.overlay).unwrap_or(false);
        scheduler.record_health_check(now, connected);

        let renderer = if connected
            && config.overlay.auto_match_hmd_ppd
            && let Some((w, h)) = presenter.recommended_overlay_resolution(&config.overlay)
        {
            EmbeddedNotificationRenderer::new_for_hmd(w, h, &config.overlay)
        } else {
            EmbeddedNotificationRenderer::new(&config.overlay)
        };

        Self {
            config,
            filter,
            queue,
            icons,
            cached_icon_apps: Arc::new(Mutex::new(HashSet::new())),
            renderer,
            presenter,
            scheduler,
            overlay_dirty: false,
            overlay_visible: false,
            reconnect_count: 0,
        }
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
        match self.queue.advance(now) {
            QueueEvent::Unchanged => {}
            QueueEvent::Activated(_) | QueueEvent::Replaced(_) => {
                self.overlay_dirty = true;
            }
            QueueEvent::Dismissed => {
                self.overlay_dirty = false;
                self.hide_overlay();
            }
        }

        match event {
            PlatformEvent::NotificationArrived {
                notification,
                icon_bytes,
            } => {
                // Filter and sanitize BEFORE decoding untrusted icon bytes so blocked/DND/paused
                // notifications cannot waste CPU or evict cached icons of allowed apps.
                match self.filter.evaluate(notification, now) {
                    FilterDecision::Drop(_) => {}
                    FilterDecision::Accept(clean) => {
                        if let Some(bytes) = icon_bytes
                            && let Some((_, evicted)) =
                                self.icons.insert_encoded(&clean.app_id, &bytes)
                        {
                            if let Ok(mut guard) = self.cached_icon_apps.lock() {
                                if let Some(ref evicted_app) = evicted {
                                    guard.remove(evicted_app);
                                }
                                guard.insert(clean.app_id.clone());
                            }
                            if let Some(evicted_app) = evicted {
                                self.renderer.evict_icon(&evicted_app);
                            }
                        }
                        match self.queue.enqueue(clean, now) {
                            EnqueueOutcome::Activated(_) | EnqueueOutcome::UpdatedActive(_) => {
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
            PlatformEvent::ShutdownRequested => return true,
        }
        false
    }

    /// Advance due timers, opacity fades, expiration, and bounded VR runtime health checks.
    /// Performs zero renders and zero texture uploads when idle or while a card is static.
    pub fn tick(&mut self, now: Instant, now_system: SystemTime) {
        // 1. Bounded SteamVR runtime health / reconnect check.
        if self.scheduler.health_check_due(now) {
            self.check_vr_health(now, now_system);
        }

        // 2. Advance opacity fade (alpha-only, never re-renders pixels).
        let expires_at = self.queue.next_deadline();
        match self.scheduler.step_fade(now, expires_at) {
            FadeAction::None => {}
            FadeAction::SetAlpha(alpha) => {
                if self.presenter.is_connected() && self.presenter.set_alpha(alpha).is_err() {
                    self.handle_presenter_disconnect(now);
                }
            }
            FadeAction::HideComplete => {
                self.hide_overlay();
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
        let deadline = self.scheduler.next_deadline(self.queue.next_deadline());
        deadline.saturating_duration_since(now)
    }

    /// Run the reactive event loop until `stop` becomes `true` or the event channel closes.
    pub fn run_event_loop(
        &mut self,
        event_rx: &mpsc::Receiver<PlatformEvent>,
        stop: &Arc<AtomicBool>,
    ) {
        while !stop.load(Ordering::Acquire) {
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
        self.overlay_dirty = false;
        self.overlay_visible = false;
        self.scheduler.force_hidden();
        self.presenter.shutdown();
    }

    fn apply_queue_event_deferred(&mut self, ev: QueueEvent) {
        match ev {
            QueueEvent::Unchanged => {}
            QueueEvent::Activated(_) | QueueEvent::Replaced(_) => {
                self.overlay_dirty = true;
            }
            QueueEvent::Dismissed => {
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

        let notif = &active.notification;
        let icon = self.icons.get(&notif.app_id);
        let (w, h) = self.renderer.dimensions();
        let rgba = self
            .renderer
            .render_notification(notif, icon.as_deref(), now_system);

        if self.presenter.submit_rgba8(w, h, rgba).is_err() {
            self.handle_presenter_disconnect(now);
            self.overlay_dirty = true;
            return;
        }

        let initial_alpha = self.scheduler.begin_show(now);
        if self.presenter.set_alpha(initial_alpha).is_err() || self.presenter.show().is_err() {
            self.handle_presenter_disconnect(now);
            self.overlay_dirty = true;
            return;
        }
        self.overlay_visible = true;
        self.overlay_dirty = false;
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

    fn handle_presenter_disconnect(&mut self, now: Instant) {
        self.presenter.shutdown();
        self.overlay_visible = false;
        self.scheduler.force_hidden();
        self.scheduler.record_health_check(now, false);
        if self.queue.active().is_some() {
            self.overlay_dirty = true;
        }
    }
}
