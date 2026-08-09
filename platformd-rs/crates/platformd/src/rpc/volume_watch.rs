// Durable fs.v1 watch on platform volumes — the push half of the
// reactive story (docs/fs-caps.md; changesSince is the pull half).
//
// This is the concrete instance of the pattern the FUSE work surfaced:
// a torrent grain writes to a volume through the bind-mount plane
// (never touching the capnp face), so only DISK observation host-side
// can see it. The platform owns data/volumes/, so it watches there and
// wakes interested consumers through the durable-trigger membrane — one
// host-side watcher instead of an (impossible) in-sandbox inotify per
// consumer.
//
// Mechanism: a poll loop on the platform LocalSet computes a cheap
// change-signature (darude_fs::tree::change_signature) per registered
// subtree; on a change it fires that watch's saved Trigger by token via
// triggers::deliver, which restore-wakes a hibernated consumer. Poll,
// not inotify, keeps it dependency-free and correct for bind-mount
// writes; inotify is a drop-in latency upgrade behind the same
// registry. Detection (poll_once) is pure + sync so it unit-tests
// without the broker/fire stack.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use darude_broker::{Broker, Db};
use darude_fs::tree;
use darude_runtime::introspect::Value;

use super::lazy_provider::InstanceStarter;
use super::session_pool::SessionPool;

struct WatchState {
    root: PathBuf,
    last_sig: (u64, u64, u64),
}

/// In-memory registry of live volume watches, keyed by sturdy-ref token.
/// Detection only — the DB rows (survival across restart) and the fire
/// (waking consumers) live in the callers, so this stays a pure,
/// testable core.
#[derive(Default)]
pub struct VolumeWatchRegistry {
    watches: RefCell<HashMap<String, WatchState>>,
}

impl VolumeWatchRegistry {
    pub fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    /// Start (or refresh) a watch on `root`, seeded with its current
    /// signature so the first fire is on the next *change*, not on
    /// registration.
    pub fn register(&self, token: String, root: PathBuf) {
        let sig = tree::change_signature(&root).unwrap_or((0, 0, 0));
        self.watches.borrow_mut().insert(token, WatchState { root, last_sig: sig });
    }

    pub fn deregister(&self, token: &str) {
        self.watches.borrow_mut().remove(token);
    }

    pub fn len(&self) -> usize {
        self.watches.borrow().len()
    }

    /// Tokens whose subtree signature changed since the last poll,
    /// updating the stored signatures. Pure + sync: the fire is the
    /// caller's job.
    pub fn poll_once(&self) -> Vec<String> {
        let mut changed = Vec::new();
        let mut w = self.watches.borrow_mut();
        for (token, st) in w.iter_mut() {
            let Ok(sig) = tree::change_signature(&st.root) else { continue };
            if sig != st.last_sig {
                st.last_sig = sig;
                changed.push(token.clone());
            }
        }
        changed
    }
}

/// Re-arm persisted watches at platform startup (survival across a
/// platform restart). Reads the volume_watches rows and registers each;
/// the sturdy_refs they fire through persist in the broker DB, so
/// firing by token via `deliver` needs no live handle.
pub fn load_persisted(reg: &VolumeWatchRegistry, db: &Db) {
    let rows: Vec<(String, String)> = db
        .with(|c| -> anyhow::Result<Vec<(String, String)>> {
            let mut stmt = c.prepare("SELECT token, root_path FROM volume_watches")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|r| r.ok())
                .collect();
            Ok(rows)
        })
        .unwrap_or_default();
    for (token, root) in rows {
        reg.register(token, PathBuf::from(root));
    }
}

/// The platform-side poll loop: every `interval`, fire the watches whose
/// subtree changed. Firing goes by token through the durable trigger
/// path (`triggers::deliver` → `restore_for_fire`), which wakes a
/// hibernated consumer; a dead token (consumer gone / severed) just
/// returns false and is harmless. Spawned once on the platform LocalSet.
pub async fn run_poll_loop(
    reg: Rc<VolumeWatchRegistry>,
    db: Db,
    broker: Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
    interval: Duration,
) {
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let changed = reg.poll_once();
        if changed.is_empty() {
            continue;
        }
        let now = crate::auth::wall_clock_millis();
        for token in changed {
            // Edge-triggered: the payload just says "something changed";
            // the consumer drains specifics via changesSince(nextCursor).
            let payloads = [Value::Struct(vec![
                ("kind".to_string(), Value::Text("fs.changed".to_string())),
                ("nextCursor".to_string(), Value::Int(now)),
            ])];
            match super::triggers::deliver(
                &token,
                &payloads,
                &db,
                &broker,
                sessions.clone(),
                starter.clone(),
            )
            .await
            {
                Ok(false) => {
                    // Dead subscription (consumer gone / token severed):
                    // drop the registration + its row so we stop probing.
                    reg.deregister(&token);
                    let t = token.clone();
                    let _ = db.with(|c| -> anyhow::Result<()> {
                        c.execute("DELETE FROM volume_watches WHERE token = ?1", rusqlite::params![t])?;
                        Ok(())
                    });
                }
                Ok(true) => {}
                Err(e) => tracing::warn!(token = %&token[..token.len().min(8)], "volume watch fire: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn tmp(tag: &str) -> Tmp {
        let d = std::env::temp_dir().join(format!("vol-watch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    #[test]
    fn detects_changes_per_subtree() {
        let t = tmp("detect");
        let root = &t.0;
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        let reg = VolumeWatchRegistry::new();
        reg.register("tok-a".into(), root.join("a"));
        reg.register("tok-b".into(), root.join("b"));
        assert_eq!(reg.len(), 2);

        // Nothing changed yet.
        assert!(reg.poll_once().is_empty());

        // A write under a/ fires only tok-a.
        std::fs::write(root.join("a/movie.mkv"), b"x").unwrap();
        assert_eq!(reg.poll_once(), vec!["tok-a".to_string()]);
        // Idempotent: no repeat fire without a new change.
        assert!(reg.poll_once().is_empty());

        // A delete under b/ (removing a pre-existing file) also fires it.
        std::fs::write(root.join("b/tmp"), b"y").unwrap();
        let _ = reg.poll_once(); // absorb the create
        std::fs::remove_file(root.join("b/tmp")).unwrap();
        assert_eq!(reg.poll_once(), vec!["tok-b".to_string()]);

        // Deregister stops detection.
        reg.deregister("tok-a");
        std::fs::write(root.join("a/another.mkv"), b"z").unwrap();
        assert!(reg.poll_once().is_empty());
    }
}
