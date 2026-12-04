//! Which connected clients are on screen. Work that only serves someone looking at the app waits
//! for one, and push notifications skip a device that is already showing Verre.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::time::Instant;

use crate::Core;

#[derive(Default)]
pub(crate) struct Presence {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    clients: HashMap<u64, (String, bool)>,
    returned_at: Option<Instant>,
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

impl Presence {
    /// Returns true when this makes the first client visible after none were.
    pub(crate) fn set(&self, id: u64, visible: bool) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let before = inner.clients.values().any(|(_, visible)| *visible);
        let Some(entry) = inner.clients.get_mut(&id) else {
            return false;
        };
        entry.1 = visible;
        let returned = visible && !before;
        if returned {
            inner.returned_at = Some(Instant::now());
        }
        returned
    }

    pub(crate) fn any_visible(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .clients
            .values()
            .any(|(_, visible)| *visible)
    }

    pub(crate) fn device_visible(&self, device: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .clients
            .values()
            .any(|(key, visible)| *visible && key == device)
    }

    /// When a client last came on screen while none was.
    pub(crate) fn returned_at(&self) -> Option<Instant> {
        self.inner.lock().unwrap().returned_at
    }
}

impl Core {
    pub(crate) fn presence_join(self: &Arc<Self>, device: &str) -> PresenceGuard {
        let mut inner = self.presence.inner.lock().unwrap();
        inner.next += 1;
        let id = inner.next;
        inner.clients.insert(id, (device.to_owned(), false));
        drop(inner);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_visibility_per_client_and_device() {
        let presence = Presence::default();
        {
            let mut inner = presence.inner.lock().unwrap();
            inner.clients.insert(1, ("local".into(), false));
            inner.clients.insert(2, ("phone".into(), false));
        }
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
}
