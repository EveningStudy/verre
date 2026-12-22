//! Which connected clients are on screen. Work that only serves someone looking at the app waits
//! for one, and push notifications skip a device that is already showing Verre.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::time::Instant;

use crate::Core;

/// A client that sent nothing for this long, three of its 25-second heartbeats, may have lost its
/// network without the connection noticing. It no longer counts as on screen.
const SILENT_AFTER: Duration = Duration::from_secs(75);

pub(crate) struct Presence {
    inner: Mutex<Inner>,
    used_at: Mutex<Instant>,
}

impl Default for Presence {
    fn default() -> Self {
        Self {
            inner: Mutex::default(),
            used_at: Mutex::new(Instant::now()),
        }
    }
}

#[derive(Default)]
struct Inner {
    next: u64,
    clients: HashMap<u64, Client>,
    returned_at: Option<Instant>,
}

struct Client {
    device: String,
    /// What the client last reported; `None` until it reports, as clients from before
    /// `app.presence` never do.
    visible: Option<bool>,
    heard_at: Instant,
    open: HashSet<String>,
}

impl Client {
    /// On screen as far as background work is concerned: a client that never reported counts.
    fn may_be_on_screen(&self, now: Instant) -> bool {
        self.visible != Some(false) && now - self.heard_at < SILENT_AFTER
    }

    /// Certainly on screen, so a push to its device would only repeat what it shows.
    fn on_screen(&self, now: Instant) -> bool {
        self.visible == Some(true) && now - self.heard_at < SILENT_AFTER
    }
}

pub(crate) struct PresenceGuard {
    core: Arc<Core>,
    id: u64,
}

impl Drop for PresenceGuard {
    fn drop(&mut self) {
        self.core
            .presence
            .inner
            .lock()
            .unwrap()
            .clients
            .remove(&self.id);
    }
}

impl PresenceGuard {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PresenceSnapshot {
    pub(crate) visible: bool,
    pub(crate) returned_at: Option<Instant>,
    pub(crate) has_open: bool,
}

impl Presence {
    /// Returns true when this makes the first client visible after none were.
    pub(crate) fn set(&self, id: u64, visible: bool) -> bool {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let before = inner.any_on_screen(now);
        let Some(client) = inner.clients.get_mut(&id) else {
            return false;
        };
        client.visible = Some(visible);
        client.heard_at = now;
        if visible {
            *self.used_at.lock().unwrap() = now;
        }
        let returned = visible && !before;
        if returned {
            inner.returned_at = Some(now);
        }
        returned
    }

    /// Records that a client sent something, so its connection still works. Returns true when
    /// that brings back a visible client after none was on screen.
    pub(crate) fn heard(&self, id: u64) -> bool {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let before = inner.any_on_screen(now);
        let Some(client) = inner.clients.get_mut(&id) else {
            return false;
        };
        client.heard_at = now;
        let returned = !before && client.may_be_on_screen(now);
        if returned {
            inner.returned_at = Some(now);
        }
        returned
    }

    /// Someone asked for something, unlike a heartbeat that only shows the connection works.
    pub(crate) fn used(&self) {
        *self.used_at.lock().unwrap() = Instant::now();
    }

    pub(crate) fn unused_for(&self) -> Duration {
        self.used_at.lock().unwrap().elapsed()
    }

    /// The threads a client follows, as its connection's subscriptions stand.
    pub(crate) fn set_open<'a>(&self, id: u64, threads: impl IntoIterator<Item = &'a String>) {
        if let Some(client) = self.inner.lock().unwrap().clients.get_mut(&id) {
            client.open = threads.into_iter().cloned().collect();
        }
    }

    pub(crate) fn any_visible(&self) -> bool {
        self.inner.lock().unwrap().any_on_screen(Instant::now())
    }

    /// Whether a client on screen has a thread of this agent open.
    #[cfg(test)]
    pub(crate) fn agent_open(&self, agent_id: &str) -> bool {
        let now = Instant::now();
        let prefix = format!("{agent_id}:");
        self.inner.lock().unwrap().clients.values().any(|client| {
            client.may_be_on_screen(now) && client.open.iter().any(|id| id.starts_with(&prefix))
        })
    }

    pub(crate) fn device_visible(&self, device: &str) -> bool {
        let now = Instant::now();
        self.inner
            .lock()
            .unwrap()
            .clients
            .values()
            .any(|client| client.device == device && client.on_screen(now))
    }

    /// When a client last came on screen while none was.
    #[cfg(test)]
    pub(crate) fn returned_at(&self) -> Option<Instant> {
        self.inner.lock().unwrap().returned_at
    }

    /// Reads visibility, the latest return timestamp and whether `agent_id` has an open thread
    /// under a single lock and clock reading.
    pub(crate) fn snapshot(&self, agent_id: &str) -> PresenceSnapshot {
        let now = Instant::now();
        let prefix = format!("{agent_id}:");
        let inner = self.inner.lock().unwrap();
        let visible = inner.any_on_screen(now);
        let has_open = inner.clients.values().any(|client| {
            client.may_be_on_screen(now) && client.open.iter().any(|id| id.starts_with(&prefix))
        });
        PresenceSnapshot {
            visible,
            returned_at: inner.returned_at,
            has_open,
        }
    }
}

impl Inner {
    fn any_on_screen(&self, now: Instant) -> bool {
        self.clients
            .values()
            .any(|client| client.may_be_on_screen(now))
    }
}

impl Core {
    pub(crate) fn presence_join(self: &Arc<Self>, device: &str) -> PresenceGuard {
        let now = Instant::now();
        let mut inner = self.presence.inner.lock().unwrap();
        let returned = !inner.any_on_screen(now);
        inner.next += 1;
        let id = inner.next;
        inner.clients.insert(
            id,
            Client {
                device: device.to_owned(),
                visible: None,
                heard_at: now,
                open: HashSet::new(),
            },
        );
        if returned {
            inner.returned_at = Some(now);
        }
        drop(inner);
        if returned {
            self.history_requested.notify_waiters();
        }
        PresenceGuard {
            core: self.clone(),
            id,
        }
    }

    pub(crate) fn set_presence(&self, id: u64, visible: bool) {
        if self.presence.set(id, visible) {
            self.history_requested.notify_waiters();
        }
    }

    pub(crate) fn heard_from(&self, id: u64) {
        if self.presence.heard(id) {
            self.history_requested.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(presence: &Presence, id: u64, device: &str) {
        presence.inner.lock().unwrap().clients.insert(
            id,
            Client {
                device: device.into(),
                visible: None,
                heard_at: Instant::now(),
                open: HashSet::new(),
            },
        );
    }

    #[test]
    fn tracks_visibility_per_client_and_device() {
        let presence = Presence::default();
        join(&presence, 1, "local");
        join(&presence, 2, "phone");
        assert!(presence.any_visible(), "clients that never report count");
        assert!(
            !presence.device_visible("phone"),
            "but never hold back a push"
        );
        presence.set(1, false);
        assert!(!presence.set(2, false));
        assert!(!presence.any_visible());
        assert!(presence.returned_at().is_none());
        assert!(presence.set(2, true));
        assert!(presence.any_visible());
        assert!(presence.device_visible("phone"));
        assert!(!presence.device_visible("local"));
        let returned = presence.returned_at();
        assert!(returned.is_some());
        assert!(
            !presence.set(1, true),
            "another visible client is no return"
        );
        assert_eq!(presence.returned_at(), returned);
        assert!(!presence.set(2, false));
        assert!(!presence.set(1, false));
        assert!(!presence.any_visible());
        assert!(!presence.set(9, true), "unknown clients are ignored");
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_client_stops_counting_until_it_is_heard_again() {
        let presence = Presence::default();
        join(&presence, 1, "phone");
        presence.set(1, true);
        presence.set_open(1, &["kiro:a".to_owned()]);
        assert!(presence.agent_open("kiro"));
        assert!(!presence.agent_open("codex"));
        tokio::time::advance(SILENT_AFTER).await;
        assert!(!presence.any_visible());
        assert!(
            !presence.device_visible("phone"),
            "its pushes are sent again"
        );
        assert!(!presence.agent_open("kiro"));
        assert!(presence.heard(1), "hearing from it again is a return");
        assert!(presence.device_visible("phone"));
        presence.set_open(1, &[]);
        assert!(!presence.agent_open("kiro"));
    }

    #[test]
    fn a_hidden_client_keeps_open_threads_from_counting() {
        let presence = Presence::default();
        join(&presence, 1, "local");
        join(&presence, 2, "phone");
        presence.set(1, false);
        presence.set(2, true);
        presence.set_open(1, &["kiro:a".to_owned()]);
        assert!(presence.any_visible());
        assert!(!presence.agent_open("kiro"));
        let snap = presence.snapshot("kiro");
        assert!(snap.visible);
        assert!(!snap.has_open);
    }
}
