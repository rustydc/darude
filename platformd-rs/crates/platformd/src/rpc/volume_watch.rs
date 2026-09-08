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
// Mechanism, a ladder: inotify (via the `notify` crate) is a
// low-latency POKE, and a periodic signature poll is the correctness
// BACKSTOP. On either wake, the loop computes a cheap change-signature
// (darude_fs::tree::change_signature) per registered subtree and fires
// the changed ones. Firing is always signature-verified, so a spurious
// inotify event fires nothing and a missed one (overflow, exhausted
// max_user_watches, an fs without inotify) is caught by the backstop —
// inotify only ever moves latency, never correctness. A per-watch fire
// cooldown coalesces a write burst so a hibernating consumer isn't
// hammered with wakeups. Detection (poll_once) is pure + sync so it
// unit-tests without the broker/fire stack.
//
// Default fire cooldown: a change fires at most once per this window
// per watched subtree (a continuous write coalesces to one wake per
// window; the consumer drains everything-so-far via changesSince).
pub const FIRE_COOLDOWN_MS: u64 = 5_000;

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
    /// Unix millis of the last fire (0 = never), for the cooldown.
    last_fired_ms: u64,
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
        self.watches
            .borrow_mut()
            .insert(token, WatchState { root, last_sig: sig, last_fired_ms: 0 });
    }

    pub fn deregister(&self, token: &str) {
        self.watches.borrow_mut().remove(token);
    }

    pub fn len(&self) -> usize {
        self.watches.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.watches.borrow().is_empty()
    }

    /// Tokens to FIRE now: subtrees whose signature changed AND whose
    /// last fire was more than `cooldown_ms` ago. A changed-but-cooling
    /// subtree keeps its old signature (stays "dirty") so it fires on
    /// the first poll after the cooldown — a write burst thus coalesces
    /// to one fire per window instead of one per detected change. Pure
    /// + sync: the fire itself is the caller's job.
    pub fn poll_once(&self, now_ms: u64, cooldown_ms: u64) -> Vec<String> {
        let mut fire = Vec::new();
        let mut w = self.watches.borrow_mut();
        for (token, st) in w.iter_mut() {
            let Ok(sig) = tree::change_signature(&st.root) else { continue };
            if sig != st.last_sig {
                // First fire (never fired) is immediate; after that, at
                // most once per cooldown window.
                let ready =
                    st.last_fired_ms == 0 || now_ms >= st.last_fired_ms.saturating_add(cooldown_ms);
                if ready {
                    st.last_sig = sig;
                    st.last_fired_ms = now_ms.max(1); // 1 = "has fired"
                    fire.push(token.clone());
                }
                // else: dirty but cooling down — leave last_sig frozen.
            }
        }
        fire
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

/// The platform-side watch loop: inotify (low-latency poke) over a
/// signature-poll (correctness backstop). On either wake it fires the
/// watches whose subtree changed, by token through the durable trigger
/// path (`triggers::deliver` → `restore_for_fire`, which wakes a
/// hibernated consumer); a dead token (consumer gone / severed) just
/// returns false and is pruned. `backstop` is the slow poll interval —
/// with inotify active it rarely fires; without it (unsupported fs /
/// exhausted watches) it is the only mechanism. Spawned once on the
/// platform LocalSet.
pub async fn run_watch_loop(
    reg: Rc<VolumeWatchRegistry>,
    data_dir: PathBuf,
    db: Db,
    broker: Arc<Broker>,
    sessions: Rc<SessionPool>,
    starter: Rc<dyn InstanceStarter>,
    backstop: Duration,
) {
    // Best-effort inotify over the whole volumes tree (recursive mode
    // picks up volumes + subtrees created later). Any event pokes the
    // loop, which then signature-verifies before firing. Failure to set
    // it up (fs without inotify, watch limit) degrades to poll-only.
    let poke = Arc::new(tokio::sync::Notify::new());
    let vol_dir = data_dir.join("volumes");
    let _ = std::fs::create_dir_all(&vol_dir);
    let _watcher = {
        use notify::Watcher;
        let poke = poke.clone();
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                poke.notify_one();
            }
        }) {
            Ok(mut w) => match w.watch(&vol_dir, notify::RecursiveMode::Recursive) {
                Ok(()) => {
                    tracing::info!(dir = %vol_dir.display(), "volume watch: inotify active");
                    Some(w)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "volume watch: inotify watch failed; poll-only");
                    None
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "volume watch: inotify unavailable; poll-only");
                None
            }
        }
    };

    let mut tick = tokio::time::interval(backstop);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = poke.notified() => {
                // Coalesce an event burst (a torrent writing many files)
                // into one detection pass; the fire cooldown then bounds
                // wakeups per subtree beyond that.
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        let now = crate::auth::wall_clock_millis().max(0) as u64;
        let changed = reg.poll_once(now, FIRE_COOLDOWN_MS);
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
                        c.execute(
                            "DELETE FROM volume_watches WHERE token = ?1",
                            rusqlite::params![t],
                        )?;
                        Ok(())
                    });
                }
                Ok(true) => {}
                Err(e) => {
                    tracing::warn!(token = %&token[..token.len().min(8)], "volume watch fire: {e}")
                }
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

        // Nothing changed yet (cooldown 0 = detection only here).
        assert!(reg.poll_once(1000, 0).is_empty());

        // A write under a/ fires only tok-a.
        std::fs::write(root.join("a/movie.mkv"), b"x").unwrap();
        assert_eq!(reg.poll_once(2000, 0), vec!["tok-a".to_string()]);
        // Idempotent: no repeat fire without a new change.
        assert!(reg.poll_once(3000, 0).is_empty());

        // A delete under b/ (removing a pre-existing file) also fires it.
        std::fs::write(root.join("b/tmp"), b"y").unwrap();
        let _ = reg.poll_once(4000, 0); // absorb the create
        std::fs::remove_file(root.join("b/tmp")).unwrap();
        assert_eq!(reg.poll_once(5000, 0), vec!["tok-b".to_string()]);

        // Deregister stops detection.
        reg.deregister("tok-a");
        std::fs::write(root.join("a/another.mkv"), b"z").unwrap();
        assert!(reg.poll_once(6000, 0).is_empty());
    }

    // The fire cooldown coalesces a burst: a changed subtree fires once,
    // stays quiet during the window despite further writes, then fires
    // again on the first poll after the window.
    #[test]
    fn fire_cooldown_coalesces_bursts() {
        let t = tmp("cooldown");
        let root = &t.0;
        std::fs::create_dir_all(root.join("c")).unwrap();
        let reg = VolumeWatchRegistry::new();
        reg.register("tok".into(), root.join("c"));
        let cd = 10_000;

        std::fs::write(root.join("c/1"), b"a").unwrap();
        assert_eq!(reg.poll_once(1000, cd), vec!["tok".to_string()]); // fires at t=1000

        // More writes inside the window: detected as dirty, but suppressed.
        std::fs::write(root.join("c/2"), b"b").unwrap();
        assert!(reg.poll_once(3000, cd).is_empty());
        std::fs::write(root.join("c/3"), b"c").unwrap();
        assert!(reg.poll_once(8000, cd).is_empty());

        // After the window, the still-dirty subtree fires once more.
        assert_eq!(reg.poll_once(12000, cd), vec!["tok".to_string()]);
        // ...and then quiesces until the next real change.
        assert!(reg.poll_once(30000, cd).is_empty());
    }
}
