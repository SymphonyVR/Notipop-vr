use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::config::BehaviorConfig;
use crate::notification::{DropReason, Notification, NotificationId};

/// Currently displayed notification with its exact scheduling timestamps.
#[derive(Debug, Clone)]
pub struct ActiveNotification {
    pub notification: Notification,
    pub shown_at: Instant,
    pub expires_at: Instant,
}

/// Queue event returned when state transitions occur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueEvent {
    Unchanged,
    Activated(NotificationId),
    Replaced(NotificationId),
    Dismissed,
}

/// Outcome of submitting an already-filtered notification to the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Activated(NotificationId),
    Queued(NotificationId),
    UpdatedActive(NotificationId),
    Dropped(DropReason),
}

/// Bounded operational counters (no notification content stored).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueStats {
    pub accepted: u64,
    pub dropped_duplicate: u64,
    pub dropped_burst: u64,
    pub dropped_overflow: u64,
    pub expired: u64,
    pub removed_externally: u64,
}

const MAX_DEDUP_ENTRIES: usize = 64;
const MAX_BURST_TRACKED_APPS: usize = 128;

/// Bounded notification queue with deduplication, per-app burst protection,
/// expiration scheduling, and OS-removal reconciliation.
pub struct NotificationQueue {
    display_duration: Duration,
    max_pending: usize,
    dedup_window: Duration,
    burst_window: Duration,
    burst_max_per_app: u32,
    active: Option<ActiveNotification>,
    pending: VecDeque<Notification>,
    recent_hashes: VecDeque<(u64, Instant)>,
    burst_windows: HashMap<String, VecDeque<Instant>>,
    stats: QueueStats,
}

impl NotificationQueue {
    pub fn new(behavior: &BehaviorConfig) -> Self {
        let max_pending = behavior.max_pending.max(1);
        Self {
            display_duration: Duration::from_millis(behavior.display_duration_ms),
            max_pending,
            dedup_window: Duration::from_millis(behavior.dedup_window_ms),
            burst_window: Duration::from_millis(behavior.burst_window_ms),
            burst_max_per_app: behavior.burst_max_per_app.max(1),
            active: None,
            pending: VecDeque::with_capacity(max_pending),
            recent_hashes: VecDeque::with_capacity(MAX_DEDUP_ENTRIES),
            burst_windows: HashMap::new(),
            stats: QueueStats::default(),
        }
    }

    pub fn update_config(&mut self, behavior: &BehaviorConfig) {
        self.display_duration = Duration::from_millis(behavior.display_duration_ms);
        self.max_pending = behavior.max_pending.max(1);
        self.dedup_window = Duration::from_millis(behavior.dedup_window_ms);
        self.burst_window = Duration::from_millis(behavior.burst_window_ms);
        self.burst_max_per_app = behavior.burst_max_per_app.max(1);
        while self.pending.len() > self.max_pending {
            self.pending.pop_front();
            self.stats.dropped_overflow += 1;
        }
    }

    pub fn active(&self) -> Option<&ActiveNotification> {
        self.active.as_ref()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn stats(&self) -> QueueStats {
        self.stats
    }

    /// Exact instant when the currently active notification expires (or `None` when idle).
    pub fn next_deadline(&self) -> Option<Instant> {
        self.active.as_ref().map(|a| a.expires_at)
    }

    /// Submit a filtered notification at `now`.
    pub fn enqueue(&mut self, notification: Notification, now: Instant) -> EnqueueOutcome {
        // Expire any elapsed active notification while preserving strict FIFO order for
        // pending notifications so new arrivals never jump ahead of waiting items.
        if self.active.as_ref().is_some_and(|a| now >= a.expires_at) {
            self.active = None;
            self.stats.expired += 1;
            if let Some(next) = self.pending.pop_front() {
                self.active = Some(ActiveNotification {
                    notification: next,
                    shown_at: now,
                    expires_at: now + self.display_duration,
                });
            }
        }

        // Update in place if an active notification with the exact same OS ID arrives with new text.
        if let Some(active) = &self.active
            && active.notification.id == notification.id
        {
            if active.notification.title == notification.title
                && active.notification.body == notification.body
                && active.notification.icon_key == notification.icon_key
            {
                self.stats.dropped_duplicate += 1;
                return EnqueueOutcome::Dropped(DropReason::Duplicate);
            }
            let id = notification.id;
            if !self.check_and_record_burst(&notification.app_id, now) {
                self.stats.dropped_burst += 1;
                return EnqueueOutcome::Dropped(DropReason::BurstLimited);
            }
            if let Some(active) = &mut self.active {
                active.notification = notification;
                active.shown_at = now;
                active.expires_at = now + self.display_duration;
            }
            self.stats.accepted += 1;
            return EnqueueOutcome::UpdatedActive(id);
        }

        // Replace queued entry with the same OS ID if it updated before display.
        if let Some(existing) = self.pending.iter_mut().find(|n| n.id == notification.id) {
            if existing.title == notification.title
                && existing.body == notification.body
                && existing.icon_key == notification.icon_key
            {
                self.stats.dropped_duplicate += 1;
                return EnqueueOutcome::Dropped(DropReason::Duplicate);
            }
            *existing = notification;
            self.stats.accepted += 1;
            return EnqueueOutcome::Queued(existing.id);
        }

        // Deduplicate by content hash within `dedup_window`.
        let hash = content_hash(&notification);
        self.prune_dedup(now);
        if !self.dedup_window.is_zero() && self.recent_hashes.iter().any(|&(h, _)| h == hash) {
            self.stats.dropped_duplicate += 1;
            return EnqueueOutcome::Dropped(DropReason::Duplicate);
        }

        // Per-application burst protection (sliding window).
        if !self.check_and_record_burst(&notification.app_id, now) {
            self.stats.dropped_burst += 1;
            return EnqueueOutcome::Dropped(DropReason::BurstLimited);
        }

        // Record dedup fingerprint (bounded ring).
        if self.recent_hashes.len() >= MAX_DEDUP_ENTRIES {
            self.recent_hashes.pop_front();
        }
        self.recent_hashes.push_back((hash, now));
        self.stats.accepted += 1;

        let id = notification.id;
        if self.active.is_none() {
            self.active = Some(ActiveNotification {
                notification,
                shown_at: now,
                expires_at: now + self.display_duration,
            });
            return EnqueueOutcome::Activated(id);
        }

        if self.pending.len() >= self.max_pending {
            self.pending.pop_front();
            self.stats.dropped_overflow += 1;
        }
        self.pending.push_back(notification);
        EnqueueOutcome::Queued(id)
    }

    /// Advance expiration timers and promote the next queued notification if due.
    pub fn advance(&mut self, now: Instant) -> QueueEvent {
        let expired = self.active.as_ref().is_some_and(|a| now >= a.expires_at);
        if !expired {
            if self.active.is_none()
                && let Some(next) = self.pending.pop_front()
            {
                let id = next.id;
                self.active = Some(ActiveNotification {
                    notification: next,
                    shown_at: now,
                    expires_at: now + self.display_duration,
                });
                return QueueEvent::Activated(id);
            }
            return QueueEvent::Unchanged;
        }

        self.active = None;
        self.stats.expired += 1;
        if let Some(next) = self.pending.pop_front() {
            let id = next.id;
            self.active = Some(ActiveNotification {
                notification: next,
                shown_at: now,
                expires_at: now + self.display_duration,
            });
            QueueEvent::Replaced(id)
        } else {
            QueueEvent::Dismissed
        }
    }

    /// Handle OS-level notification removal (e.g. user dismissed it on the desktop).
    pub fn remove_by_id(&mut self, id: NotificationId, now: Instant) -> QueueEvent {
        if let Some(pos) = self.pending.iter().position(|n| n.id == id) {
            self.pending.remove(pos);
            self.stats.removed_externally += 1;
            return QueueEvent::Unchanged;
        }
        if self.active.as_ref().is_some_and(|a| a.notification.id == id) {
            self.active = None;
            self.stats.removed_externally += 1;
            if let Some(next) = self.pending.pop_front() {
                let next_id = next.id;
                self.active = Some(ActiveNotification {
                    notification: next,
                    shown_at: now,
                    expires_at: now + self.display_duration,
                });
                return QueueEvent::Replaced(next_id);
            }
            return QueueEvent::Dismissed;
        }
        QueueEvent::Unchanged
    }

    /// Reconcile queued/active notifications against the current set of live OS notification IDs
    /// after startup, reconnect, or exceptional conditions.
    pub fn reconcile_live_ids(
        &mut self,
        live_ids: &HashSet<NotificationId>,
        now: Instant,
    ) -> QueueEvent {
        let before_pending = self.pending.len();
        self.pending.retain(|n| live_ids.contains(&n.id));
        self.stats.removed_externally += (before_pending - self.pending.len()) as u64;

        if self
            .active
            .as_ref()
            .is_some_and(|a| !live_ids.contains(&a.notification.id))
        {
            self.active = None;
            self.stats.removed_externally += 1;
            if let Some(next) = self.pending.pop_front() {
                let id = next.id;
                self.active = Some(ActiveNotification {
                    notification: next,
                    shown_at: now,
                    expires_at: now + self.display_duration,
                });
                return QueueEvent::Replaced(id);
            }
            return QueueEvent::Dismissed;
        }
        QueueEvent::Unchanged
    }

    /// Clear all visible and pending notifications (e.g. when permission is revoked).
    pub fn clear_all(&mut self) -> QueueEvent {
        let had_active = self.active.take().is_some();
        self.pending.clear();
        if had_active {
            QueueEvent::Dismissed
        } else {
            QueueEvent::Unchanged
        }
    }

    fn prune_dedup(&mut self, now: Instant) {
        while let Some(&(_, ts)) = self.recent_hashes.front() {
            if now.saturating_duration_since(ts) > self.dedup_window {
                self.recent_hashes.pop_front();
            } else {
                break;
            }
        }
    }

    fn check_and_record_burst(&mut self, app_id: &str, now: Instant) -> bool {
        let key_lower = app_id.to_ascii_lowercase();
        if let Some(entry) = self.burst_windows.get_mut(&key_lower) {
            while let Some(&front) = entry.front() {
                if now.saturating_duration_since(front) > self.burst_window {
                    entry.pop_front();
                } else {
                    break;
                }
            }
            if entry.len() >= self.burst_max_per_app as usize {
                return false;
            }
            entry.push_back(now);
            return true;
        }

        // Bound the number of tracked app keys by pruning stale entries first,
        // then evicting the stalest bucket instead of an arbitrary HashMap slot.
        if self.burst_windows.len() >= MAX_BURST_TRACKED_APPS {
            let window = self.burst_window;
            self.burst_windows.retain(|_, times| {
                while let Some(&front) = times.front() {
                    if now.saturating_duration_since(front) > window {
                        times.pop_front();
                    } else {
                        break;
                    }
                }
                !times.is_empty()
            });
            if self.burst_windows.len() >= MAX_BURST_TRACKED_APPS
                && let Some(evict_key) = self
                    .burst_windows
                    .iter()
                    .min_by_key(|(_, times)| times.back().copied())
                    .map(|(k, _)| k.clone())
            {
                self.burst_windows.remove(&evict_key);
            }
        }

        let mut entry = VecDeque::with_capacity(self.burst_max_per_app as usize + 1);
        entry.push_back(now);
        self.burst_windows.insert(key_lower, entry);
        true
    }
}

/// Deterministic 64-bit FNV-1a content fingerprint (zero heap retention).
fn content_hash(n: &Notification) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut h = OFFSET;
    for slice in [n.app_id.as_bytes(), b"\x1f", n.title.as_bytes(), b"\x1f", n.body.as_bytes()] {
        for &b in slice {
            h ^= u64::from(b);
            h = h.wrapping_mul(PRIME);
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    fn notif(id: u64, app: &str, title: &str, body: &str) -> Notification {
        Notification {
            id: NotificationId(id),
            app_id: app.into(),
            app_name: app.into(),
            title: title.into(),
            body: body.into(),
            created_at: SystemTime::UNIX_EPOCH,
            icon_key: None,
        }
    }

    #[test]
    fn deduplicates_identical_content_within_window() {
        let now = Instant::now();
        let mut q = NotificationQueue::new(&BehaviorConfig::default());
        assert_eq!(
            q.enqueue(notif(1, "discord", "Alex", "VR?"), now),
            EnqueueOutcome::Activated(NotificationId(1))
        );
        assert_eq!(
            q.enqueue(notif(2, "discord", "Alex", "VR?"), now + Duration::from_secs(1)),
            EnqueueOutcome::Dropped(DropReason::Duplicate)
        );
        // After dedup window (3s), identical content is allowed again.
        assert_eq!(
            q.enqueue(notif(3, "discord", "Alex", "VR?"), now + Duration::from_secs(4)),
            EnqueueOutcome::Queued(NotificationId(3))
        );
    }

    #[test]
    fn enforces_burst_limit_and_bounded_queue_overflow() {
        let now = Instant::now();
        let cfg = BehaviorConfig {
            max_pending: 3,
            burst_max_per_app: 10,
            ..Default::default()
        };
        let mut q = NotificationQueue::new(&cfg);

        // 1 active + 6 pending from different ids -> queue stays capped at 3.
        for i in 1..=7 {
            q.enqueue(notif(i, "chat", &format!("Msg {i}"), "Body"), now);
        }
        assert_eq!(q.pending_len(), 3);
        assert_eq!(q.stats().dropped_overflow, 3);

        // Burst limit hit after 10 within 10s.
        for i in 8..=12 {
            let outcome = q.enqueue(notif(i, "chat", &format!("Msg {i}"), "Body"), now);
            if i > 10 {
                assert_eq!(outcome, EnqueueOutcome::Dropped(DropReason::BurstLimited));
            }
        }
        assert_eq!(q.stats().dropped_burst, 2);
    }

    #[test]
    fn expiration_promotes_pending_then_dismisses() {
        let now = Instant::now();
        let mut q = NotificationQueue::new(&BehaviorConfig::default());
        q.enqueue(notif(1, "app", "First", "A"), now);
        q.enqueue(notif(2, "app", "Second", "B"), now);

        let t1 = q.next_deadline().unwrap();
        assert_eq!(q.advance(t1), QueueEvent::Replaced(NotificationId(2)));
        assert_eq!(q.active().unwrap().notification.id, NotificationId(2));

        let t2 = q.next_deadline().unwrap();
        assert_eq!(q.advance(t2), QueueEvent::Dismissed);
        assert!(q.active().is_none());
        assert!(q.next_deadline().is_none());
    }
}
