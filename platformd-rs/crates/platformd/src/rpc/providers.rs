// ProvidersRegistry — the cross-session cap relay.
//
// When app B's session calls handshake({llm: <impl>}), we stash that
// client cap here keyed by (instance_id, "llm.chat.v1"). When app A's
// session later asks for the same interface, the BootstrapApi looks
// it up and vends a caretaker that forwards through to B's cap.
//
// capnp Client is !Send + !Clone, so we store the underlying
// ClientHook (which IS clonable via add_ref) and reconstruct typed
// Clients when handing out. Everything lives on a LocalSet, so plain
// Rc<RefCell<...>> works.

use capnp::private::capability::ClientHook;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Default)]
pub struct ProvidersRegistry {
    inner: Rc<RefCell<Inner>>,
    /// Notified on every register(); resolve() awaits on this when a
    /// requested cap isn't there yet. Caps from upstream providers
    /// race against their downstream consumers' handshakes during
    /// initial provisioning.
    notify: Rc<Notify>,
}

#[derive(Default)]
struct Inner {
    map: HashMap<Key, Box<dyn ClientHook>>,
}

type Key = (String, String); // (instance_id, interface)

impl ProvidersRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, instance_id: &str, interface: &str, hook: Box<dyn ClientHook>) {
        self.inner
            .borrow_mut()
            .map
            .insert((instance_id.into(), interface.into()), hook);
        self.notify.notify_waiters();
    }

    pub fn get(&self, instance_id: &str, interface: &str) -> Option<Box<dyn ClientHook>> {
        let g = self.inner.borrow();
        g.map
            .get(&(instance_id.into(), interface.into()))
            .map(|h| h.add_ref())
    }

    pub async fn resolve(
        &self,
        instance_id: &str,
        interface: &str,
        timeout: Duration,
    ) -> Option<Box<dyn ClientHook>> {
        if let Some(c) = self.get(instance_id, interface) {
            return Some(c);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let waited = self.notify.notified();
            tokio::pin!(waited);
            if let Some(c) = self.get(instance_id, interface) {
                return Some(c);
            }
            if tokio::time::timeout_at(deadline, &mut waited).await.is_err() {
                return None;
            }
        }
    }

    /// Drop everything that instance B handed us when B's session
    /// disconnects. Stashed caps that survived B's session are dead
    /// stubs; we'd rather miss than vend a dangling cap.
    pub fn unregister_instance(&self, instance_id: &str) {
        self.inner
            .borrow_mut()
            .map
            .retain(|(id, _), _| id != instance_id);
    }
}
