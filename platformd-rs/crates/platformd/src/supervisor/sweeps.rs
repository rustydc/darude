// Background sweeps: hibernation (idle grains get SIGTERM + a durable
// state flip) and the scheduled-trigger drain.

use super::*;

impl Supervisor {
    /// The fs.v1 volume-watch loop (docs/fs-caps.md): re-arm persisted
    /// watches, then poll the host-side registry and fire changed ones
    /// through the durable trigger path. Runs forever on the LocalSet.
    pub async fn volume_watch_sweep_loop(self: Rc<Self>, backstop: Duration) {
        crate::rpc::volume_watch::load_persisted(&self.volume_watch, &self.db);
        let starter = self.starter();
        crate::rpc::volume_watch::run_watch_loop(
            self.volume_watch.clone(),
            self.data_dir.clone(),
            self.db.clone(),
            self.broker.clone(),
            self.sessions.clone(),
            starter,
            backstop,
        )
        .await;
    }

    pub async fn hibernation_sweep_loop(self: Rc<Self>, check_interval: Duration) {
        loop {
            tokio::time::sleep(check_interval).await;
            self.hibernation_sweep_once(std::time::Instant::now()).await;
        }
    }

    /// One sweep iteration. Extracted so tests can drive it without
    /// running the timer loop. `pub` so out-of-crate integration tests
    /// (the durable-held-caps gVisor smoke) can force a hibernation.
    pub async fn hibernation_sweep_once(&self, now: std::time::Instant) {
        // Ride the same clock: drop idle user sessions (identity-only
        // views since the handshake split; platform channels exempt).
        // A grain that's actively working — in-flight calls, or any
        // activity inside the idle window — keeps its sessions: caps
        // vended INTO a session (e.g. a detached subagent's `done`
        // Trigger param) die with it, so we don't cut them out from
        // under a grain mid-task.
        let dropped =
            self.sessions.evict_idle_user_sessions_unless(Self::USER_SESSION_MAX_IDLE, |gid| {
                self.state.borrow().get(gid).is_some_and(|s| {
                    *s.active_calls.borrow() > 0
                        || now.duration_since(*s.last_seen_at.borrow())
                            < Self::USER_SESSION_MAX_IDLE
                })
            });
        if dropped > 0 {
            tracing::debug!(dropped, "session pool: evicted idle user sessions");
        }
        // Snapshot states up front to avoid holding the borrow
        // across the kill syscall (and to dodge mutation during
        // iteration).
        let snapshot: Vec<Rc<InstanceState>> = self.state.borrow().values().cloned().collect();
        // Transports carrying a live grain's egress. Traffic through a
        // transport rides its data socket, never a cross-grain call, so
        // its last_seen_at says nothing about use: an idle-looking
        // transport can be the only route out for a busy consumer. A
        // consumer's start wakes its transports; keeping them up while
        // any consumer runs makes that "consumer running ⇒ transport
        // running" hold for the consumer's whole life. Once every
        // consumer has hibernated, the transport idles out as usual.
        let transports_in_use: std::collections::HashSet<String> = snapshot
            .iter()
            .filter(|c| {
                matches!(*c.status.borrow(), InstanceStatus::Ready | InstanceStatus::Starting)
            })
            .flat_map(|c| self.broker.egress_transports_for(&c.row.id).unwrap_or_default())
            .collect();
        for s in snapshot {
            // Escalation path: Stopping + deadline expired + still
            // alive → SIGKILL. Done first so a wedged SIGTERM gets
            // force-cleared every tick.
            if matches!(*s.status.borrow(), InstanceStatus::Stopping) {
                // Copy out of the RefCells before doing anything
                // that might want to borrow_mut later in the block —
                // `if let` extends temporary lifetimes through the
                // braces, so inline `*s.foo.borrow()` would hold a
                // Ref open across the borrow_mut on line 587 and
                // panic.
                let deadline_opt = *s.kill_deadline.borrow();
                let pid_opt = *s.pid.borrow();
                if let (Some(deadline), Some(pid)) = (deadline_opt, pid_opt) {
                    if now >= deadline {
                        tracing::warn!(
                            pid,
                            instance = %s.manifest.id,
                            id = %&s.row.id[..8],
                            "hibernation: SIGKILL (SIGTERM ignored past grace)"
                        );
                        // SAFETY: kill(2) on a known pid is safe;
                        // failure (process already exited) is
                        // benign. Don't clear pid here — the reap
                        // task is authoritative for that.
                        unsafe {
                            libc::kill(pid as libc::pid_t, libc::SIGKILL);
                        }
                        // A force-killed grain's state is not cleanly
                        // shut down — state-template builds check this
                        // and refuse to seal.
                        s.sigkilled.set(true);
                        s.log.marker("SIGKILL (SIGTERM ignored past grace)");
                        // Bump the deadline so we don't spam SIGKILL
                        // every tick if the kernel takes a moment.
                        *s.kill_deadline.borrow_mut() = Some(now + Duration::from_secs(5));
                    }
                }
                continue;
            }

            // No policy → the platform default applies; only an
            // explicit `idle_secs: 0` keeps a grain resident forever.
            let idle_limit = self.hibernate_idle_secs(&s.grain);
            if idle_limit == 0 {
                continue;
            }
            if !matches!(*s.status.borrow(), InstanceStatus::Ready) {
                continue;
            }
            let idle = now.duration_since(*s.last_seen_at.borrow());
            if idle < Duration::from_secs(idle_limit) {
                continue;
            }
            // Active calls hold the instance: don't kill a provider
            // mid-stream. ensure_running's bump catches call entry;
            // the guard's Drop catches normal exit. This check
            // catches the long-in-flight middle.
            if *s.active_calls.borrow() > 0 {
                continue;
            }
            if s.grain.egress_provider && transports_in_use.contains(&s.row.id) {
                continue;
            }
            let Some(pid) = *s.pid.borrow() else {
                continue;
            };
            tracing::info!(
                instance = %s.manifest.id,
                id = %&s.row.id[..8],
                idle_secs = idle.as_secs(),
                "hibernation: SIGTERM"
            );
            // Mark Stopping + record the SIGKILL deadline before
            // signalling. The reap task moves Stopping → Stopped
            // when the child exits; the sweep loop above force-
            // kills if SIGTERM is still pending after HIBERNATE_GRACE.
            *s.status.borrow_mut() = InstanceStatus::Stopping;
            *s.kill_deadline.borrow_mut() = Some(now + HIBERNATE_GRACE);
            s.status_change.notify_waiters();
            sigterm_grain(&s, pid).await;
        }
    }

    /// Background sweep: fire scheduled triggers as they come due. The
    /// clock twin of `hibernation_sweep_loop`. It sleeps until the next
    /// `fire_at`, then fires due rows. `wake` is poked by a broker
    /// listener whenever a row is inserted (on another thread, via the
    /// HTTP handler or the grain-facing Schedule cap), so a
    /// just-scheduled trigger fires on time instead of waiting out a
    /// sleep computed before it existed. `BACKSTOP` bounds the sleep so
    /// the loop re-reads the table periodically even if a wake is ever
    /// missed (belt-and-braces against wall-clock adjustments).
    ///
    /// Designed to be spawned once from main on the LocalSet.
    pub async fn schedule_sweep_loop(self: Rc<Self>, wake: Arc<tokio::sync::Notify>) {
        const FLOOR: Duration = Duration::from_millis(250);
        const BACKSTOP: Duration = Duration::from_secs(60);
        loop {
            let now = now_millis();
            let sleep = match self.broker.next_scheduled_trigger_at() {
                Ok(Some(next)) => {
                    let delta = (next - now).max(0) as u64;
                    Duration::from_millis(delta).clamp(FLOOR, BACKSTOP)
                }
                Ok(None) => BACKSTOP,
                Err(e) => {
                    tracing::warn!("schedule sweep: next_scheduled_trigger_at: {e}");
                    BACKSTOP
                }
            };
            // Wake on the sooner of: the computed sleep elapsing, or a
            // new row being inserted. A wake just re-reads the table on
            // the next loop iteration (recomputing the sleep), so an
            // insert of an imminent trigger fires it right away.
            tokio::select! {
                _ = tokio::time::sleep(sleep) => {}
                _ = wake.notified() => {}
            }
            self.schedule_sweep_once().await;
        }
    }

    /// Fire every scheduled trigger due as of now. One-shots and dead
    /// rows are deleted; repeating rows re-arm. Extracted so tests can
    /// drive it without the timer loop.
    pub(crate) async fn schedule_sweep_once(self: &Rc<Self>) {
        let now = now_millis();
        let due = match self.broker.due_scheduled_triggers(now) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("schedule sweep: due query: {e}");
                return;
            }
        };
        if due.is_empty() {
            return;
        }
        let starter: Rc<dyn crate::rpc::lazy_provider::InstanceStarter> =
            Rc::new(SupervisorStarter { sup: self.clone() });
        for row in due {
            // A durable-cap drain (debounce/digest Defer) delivers the
            // COALESCED pending, not the row's stale payload — route it
            // through drain_durable. Everything else is an ordinary
            // scheduled call.
            let fired = if row.method.as_deref() == Some(crate::rpc::triggers::DURABLE_DRAIN_METHOD)
            {
                crate::rpc::triggers::drain_durable(
                    &row.owner_subject,
                    &row.token,
                    &self.db,
                    &self.broker,
                    self.sessions.clone(),
                    starter.clone(),
                )
                .await
            } else {
                let payload = decode_trigger_payload(row.payload.as_deref());
                crate::rpc::triggers::invoke_saved(
                    &row.token,
                    row.method.as_deref(),
                    &payload,
                    &self.db,
                    &self.broker,
                    self.sessions.clone(),
                    starter.clone(),
                )
                .await
            };
            let alive = matches!(fired, Ok(true));
            if !alive {
                // Dead token (unknown / severed / target gone) — drop
                // the row so we don't retry a doomed delivery forever.
                if let Err(e) = self.broker.delete_scheduled_trigger(&row.id, None) {
                    tracing::warn!(id = %row.id, "schedule sweep: prune dead row: {e}");
                }
                continue;
            }
            match row.repeat_ms {
                // Repeating: advance fire_at by one period from the
                // scheduled time (not `now`) so drift doesn't accumulate.
                Some(period) if period > 0 => {
                    let next = row.fire_at + period;
                    if let Err(e) = self.broker.rearm_scheduled_trigger(&row.id, next) {
                        tracing::warn!(id = %row.id, "schedule sweep: rearm: {e}");
                    }
                }
                // One-shot: done, remove it.
                _ => {
                    if let Err(e) = self.broker.delete_scheduled_trigger(&row.id, None) {
                        tracing::warn!(id = %row.id, "schedule sweep: delete one-shot: {e}");
                    }
                }
            }
        }
    }
}

/// Stage the readonly rootfs skeleton for a gVisor grain: an (almost) empty
/// directory carrying only the merged-usr symlinks (`lib`/`lib64`/`bin`/`sbin`
/// → `usr/…`) and the `/usr` mount point. The host `/usr` is bound over that
/// mount point read-only by the OCI config, so every shared library, dynamic
/// loader, and interpreter resolves through the symlinks — the same layout
/// bwrap gives a grain (`--ro-bind /usr /usr` + the four symlinks), so a
/// grain's `command` runs unmodified. runsc creates the remaining bind-mount
/// points (`/darude/*`, `/proc`, `/dev`) itself.
/// Decode a scheduled trigger's stored payload (a serialized
/// TriggerValue message) into the neutral `Value` the deliver path
/// builds from. A missing or unreadable payload fires as `Null` rather
/// than skipping the trigger — the schedule is the contract, the
/// payload is best-effort.
fn decode_trigger_payload(bytes: Option<&[u8]>) -> darude_runtime::introspect::Value {
    let Some(bytes) = bytes else {
        return darude_runtime::introspect::Value::Null;
    };
    let reader = match capnp::serialize::read_message(bytes, capnp::message::ReaderOptions::new()) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("schedule: payload decode (read_message): {e}");
            return darude_runtime::introspect::Value::Null;
        }
    };
    let root = match reader.get_root::<darude_wire::trigger_v1_capnp::trigger_value::Reader>() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("schedule: payload decode (get_root): {e}");
            return darude_runtime::introspect::Value::Null;
        }
    };
    darude_runtime::trigger::read_trigger_value(root)
        .unwrap_or(darude_runtime::introspect::Value::Null)
}
