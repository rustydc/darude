// Moving a grain from one release of its app to another
// (docs/grain-updates.md), and back when that goes wrong.
//
//   hold the grain stopped → copy its data → [rehearse the new release on
//   a second copy] → switch → start → healthy? keep : put both back
//
// The old release and the old data always travel together: old code may
// not be able to read data the new code has migrated.
//
// Every attempt is journaled in instance_updates before it touches
// anything, so `recover_interrupted_updates` can finish or undo it if the
// platform dies part-way. On disk, next to the grain's `state`:
//   state.pre-update.tmp   a copy being made
//   state.pre-update       the data as it was before the last update
//   state.pre-rollback     what a rollback displaced

use super::*;
use crate::releases::{self, Release};
use std::path::Path;

const SNAPSHOT: &str = "state.pre-update";
const SNAPSHOT_TMP: &str = "state.pre-update.tmp";
const DISPLACED: &str = "state.pre-rollback";

/// Synthetic instance ids a rehearsal boots under.
const REHEARSAL_PREFIX: &str = "rehearsal-";

/// The least time a new release gets to come up. Generous because its first
/// boot may migrate data; a manifest's `ready_secs` can extend it.
const START_TIMEOUT: Duration = Duration::from_secs(190);

/// How long it must then stay up to count as healthy.
const SETTLE: Duration = Duration::from_secs(3);

/// How long the pre-update data is kept for a rollback.
const SNAPSHOT_KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Free space an update must leave behind.
const SPARE_BYTES: u64 = 256 * 1024 * 1024;

struct Attempt {
    id: String,
    instance_id: String,
    from: String,
    to: String,
    status: String,
    error: Option<String>,
    finished_at: Option<i64>,
}

impl Attempt {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            instance_id: r.get("instance_id")?,
            from: r.get("from_release")?,
            to: r.get("to_release")?,
            status: r.get("status")?,
            error: r.get("error")?,
            finished_at: r.get("finished_at")?,
        })
    }
}

fn last_attempt(db: &Db, instance_id: &str) -> Result<Option<Attempt>> {
    use rusqlite::OptionalExtension;
    db.with(|c| {
        c.query_row(
            "SELECT * FROM instance_updates WHERE instance_id = ?1
             ORDER BY started_at DESC, rowid DESC LIMIT 1",
            params![instance_id],
            Attempt::from_row,
        )
        .optional()
        .map_err(Into::into)
    })
}

/// Has this grain already tried and left this release? Then it takes a
/// person to try it again.
fn declined(db: &Db, instance_id: &str, release_id: &str) -> Result<bool> {
    db.with(|c| {
        c.query_row(
            "SELECT EXISTS (SELECT 1 FROM instance_updates
              WHERE instance_id = ?1 AND to_release = ?2
                AND status IN ('rejected', 'rolled_back', 'reverted'))",
            params![instance_id, release_id],
            |r| r.get(0),
        )
        .map_err(Into::into)
    })
}

/// Will this grain move to `to` without being asked? Its app updates
/// itself, the release needs no new access, and it has not failed here.
fn moves_by_itself(db: &Db, instance_id: &str, from: &Release, to: &Release) -> Result<bool> {
    Ok(releases::updates_itself(db, &to.package_id)?
        && releases::added_access(&from.manifest()?.grain, &to.manifest()?.grain).is_empty()
        && !declined(db, instance_id, &to.id)?)
}

fn sibling(state_path: &str, name: &str) -> Result<PathBuf> {
    let dir = Path::new(state_path).parent().ok_or_else(|| anyhow!("state dir has no parent"))?;
    Ok(dir.join(name))
}

/// The update picture for one grain, for its owner. None if it has no
/// release on record.
pub fn describe(
    db: &Db,
    broker: &Broker,
    instance_id: &str,
    state_path: &str,
) -> Result<Option<serde_json::Value>> {
    let Some(running) = releases::for_instance(db, instance_id)? else { return Ok(None) };
    let brief = |r: &Release| {
        serde_json::json!({
            "releaseId": r.id, "version": r.version, "digest": r.digest, "publishedAt": r.created_at,
        })
    };
    let last = last_attempt(db, instance_id)?;
    let mut available = serde_json::Value::Null;
    if let Some(cur) = releases::current(db, &running.package_id)?.filter(|c| c.id != running.id) {
        available = brief(&cur);
        available["addedAccess"] = serde_json::json!(releases::added_access(
            &running.manifest()?.grain,
            &cur.manifest()?.grain
        ));
        available["automatic"] =
            serde_json::json!(moves_by_itself(db, instance_id, &running, &cur)?);
        available["losesHostKernel"] = serde_json::json!(
            broker.privileged_tier_for_digest(Some(&running.digest))?.is_some()
                && broker.privileged_tier_for_digest(Some(&cur.digest))?.is_none()
        );
        available["lastError"] = serde_json::json!(last
            .as_ref()
            .filter(|a| a.to == cur.id)
            .and_then(|a| a.error.as_ref()));
    }
    let undo = last
        .filter(|a| a.status == "ok" && a.to == running.id)
        .filter(|_| sibling(state_path, SNAPSHOT).is_ok_and(|p| p.is_dir()));
    let rollback = match undo {
        Some(a) => releases::by_id(db, &a.from)?
            .map(|r| serde_json::json!({ "version": r.version, "updatedAt": a.finished_at })),
        None => None,
    };
    Ok(Some(serde_json::json!({
        "current": brief(&running), "available": available, "rollback": rollback,
    })))
}

/// Is there an update only the owner can start? (The badge on a grain.)
pub fn needs_owner(db: &Db, instance_id: &str) -> Result<bool> {
    let Some(running) = releases::for_instance(db, instance_id)? else { return Ok(false) };
    match releases::current(db, &running.package_id)? {
        Some(cur) if cur.id != running.id => Ok(!moves_by_itself(db, instance_id, &running, &cur)?),
        _ => Ok(false),
    }
}

impl Supervisor {
    /// Start a stopped grain, first taking a waiting automatic update. If
    /// that update fails the grain still starts, on the release it had.
    pub async fn start_current(self: &Rc<Self>, row: AppInstanceRow) -> Result<()> {
        // A restart asks for the start while the old process is still on
        // its way out; its data is not still until it has gone.
        loop {
            self.wait_until_released(&row.id).await;
            let Some(s) = self.state.borrow().get(&row.id).cloned() else { break };
            let changed = s.status_change.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let status = *s.status.borrow();
            match status {
                InstanceStatus::Ready | InstanceStatus::Starting => return Ok(()),
                InstanceStatus::Stopped => break,
                InstanceStatus::Stopping => changed.await,
            }
        }
        let target = self.automatic_update(&row).unwrap_or_else(|e| {
            tracing::warn!(instance = %row.name, "check for update: {e:#}");
            None
        });
        if let Some(target) = target {
            match self.run_update(&row.id, &target, false).await {
                Ok(()) => return Ok(()),
                Err(e) => tracing::warn!(instance = %row.name, version = %target.version,
                    "automatic update failed; staying on the old release: {e:#}"),
            }
        }
        // Re-read: the update attempt may have moved the row and back.
        let row = self
            .row_by_id(&row.id)
            .await
            .ok_or_else(|| anyhow!("instance {} no longer exists", row.id))?;
        self.start_instance(row).await
    }

    fn automatic_update(&self, row: &AppInstanceRow) -> Result<Option<Release>> {
        let Some(running) = self.release_of(row)? else { return Ok(None) };
        if let Err(e) = releases::sync(&self.db, &self.broker, &row.package_id) {
            tracing::warn!(instance = %row.name, "look for a new release: {e:#}");
        }
        let Some(cur) = releases::current(&self.db, &row.package_id)? else { return Ok(None) };
        if cur.id == running.id
            || cur.image_digest.is_none()
            || !moves_by_itself(&self.db, &row.id, &running, &cur)?
        {
            return Ok(None);
        }
        Ok(Some(cur))
    }

    /// Update a grain because its owner asked: rehearsed first, and left
    /// running (or not) as it was found if the update doesn't take.
    pub async fn update_instance(self: &Rc<Self>, id: &str, release_id: &str) -> Result<()> {
        let target = releases::by_id(&self.db, release_id)?
            .ok_or_else(|| anyhow!("no such release {release_id}"))?;
        let was_running =
            matches!(self.status(id), Some(InstanceStatus::Ready | InstanceStatus::Starting));
        let result = self.run_update(id, &target, true).await;
        if result.is_err() && was_running {
            if let Some(row) = self.row_by_id(id).await {
                if let Err(e) = self.start_instance(row).await {
                    tracing::warn!(instance = %id, "restart after a failed update: {e:#}");
                }
            }
        }
        result
    }

    /// Undo the last update: the previous release, with the data from just
    /// before it. The data being replaced is kept as state.pre-rollback.
    pub async fn rollback_instance(self: &Rc<Self>, id: &str) -> Result<()> {
        let row = self.row_by_id(id).await.ok_or_else(|| anyhow!("no such grain"))?;
        let undoable = |a: &Attempt| a.status == "ok" && row.release_id.as_ref() == Some(&a.to);
        let attempt = last_attempt(&self.db, id)?
            .filter(undoable)
            .filter(|_| sibling(&row.state_path, SNAPSHOT).is_ok_and(|p| p.is_dir()))
            .ok_or_else(|| anyhow!("there is no update to undo"))?;
        self.begin_maintenance(id).await?;
        let put_back = self.put_back(&attempt, "reverted", None).await;
        self.end_maintenance(id);
        put_back?;
        let row = self.row_by_id(id).await.ok_or_else(|| anyhow!("no such grain"))?;
        self.start_instance(row).await
    }

    /// One update, start to finish. Ok: the grain is up on `target`. Err: it
    /// is stopped, on the release and data it had, and may be started.
    async fn run_update(self: &Rc<Self>, id: &str, target: &Release, asked: bool) -> Result<()> {
        if asked {
            // Unpacking an image can take minutes: do it while the grain
            // is still up. (An automatic update finds it already stopped.)
            self.stage_release(target).await?;
        }
        self.begin_maintenance(id).await?;
        let switched = self.switch_release(id, target, asked).await;
        self.end_maintenance(id);
        let attempt = switched?;

        // No await between the release above and start_instance recording
        // the boot, so a parked wake finds it Starting, not startable.
        let failure = match self.start_and_watch(id).await {
            Ok(()) => {
                self.finish(&attempt.id, "ok", None)?;
                tracing::info!(instance = %id, version = %target.version, "updated");
                self.push_snapshot(id);
                return Ok(());
            }
            Err(e) => e,
        };
        tracing::warn!(instance = %id, version = %target.version, "update rolled back: {failure:#}");
        // A backup may have slipped in while the new release was starting.
        while self.maintenance_held(id) {
            self.wait_until_released(id).await;
        }
        self.begin_maintenance(id).await?;
        let message = format!("{failure:#}");
        let put_back = self.put_back(&attempt, "rolled_back", Some(&message)).await;
        self.end_maintenance(id);
        put_back.context("put the old release back")?;
        self.push_snapshot(id);
        Err(failure)
    }

    async fn start_and_watch(self: &Rc<Self>, id: &str) -> Result<()> {
        let row = self.db.with(|c| {
            c.query_row(
                "SELECT * FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
                params![id],
                AppInstanceRow::from_row,
            )
        })?;
        self.boot_and_watch(row).await
    }

    async fn boot_and_watch(self: &Rc<Self>, row: AppInstanceRow) -> Result<()> {
        let id = row.id.clone();
        if let Err(e) = self.start_instance(row).await {
            self.fail_start(&id, &format!("{e:#}"));
            return Err(e.context("the new version could not be started"));
        }
        let boot = self.state.borrow().get(&id).cloned();
        let Some(boot) = boot else { bail!("instance {id} no longer exists") };
        let patience = Duration::from_secs(boot.grain.ready_secs.unwrap_or(0)).max(START_TIMEOUT);
        let deadline = tokio::time::Instant::now() + patience;
        self.await_status(&id, patience, |s| {
            matches!(s, InstanceStatus::Ready | InstanceStatus::Stopped)
        })
        .await;
        // Ready can mean no more than "the socket exists": for an app behind
        // the port bridge, the bridge makes it before the app is listening.
        // Hold out for an answer, and for the app to outlive giving it.
        let mut answered = boot.http_socket_path.is_none();
        while matches!(self.status(&id), Some(InstanceStatus::Ready)) {
            if answered {
                let stopped = |s| matches!(s, InstanceStatus::Stopped);
                if !self.await_status(&id, SETTLE, stopped).await {
                    break;
                }
            } else if tokio::time::Instant::now() >= deadline {
                break;
            } else {
                answered = match &boot.http_socket_path {
                    Some(sock) => answers_http(sock).await,
                    None => true,
                };
                if !answered {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
        match self.status(&id) {
            Some(InstanceStatus::Ready) if answered => Ok(()),
            Some(InstanceStatus::Stopped) | None => {
                Err(anyhow!("the new version stopped while starting{}", self.log_tail(&id)))
            }
            _ => Err(anyhow!(
                "the new version was not ready after {}s{}",
                patience.as_secs(),
                self.log_tail(&id)
            )),
        }
    }

    /// The end of a grain's log, to say why it didn't start.
    fn log_tail(&self, id: &str) -> String {
        let log = self.data_dir.join("instances").join(id).join("log");
        let text = std::fs::read(log).unwrap_or_default();
        let text = String::from_utf8_lossy(&text[text.len().saturating_sub(4096)..]).into_owned();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let tail = lines[lines.len().saturating_sub(6)..].join("\n");
        if tail.is_empty() {
            tail
        } else {
            format!(":\n{tail}")
        }
    }

    /// Everything up to and including the switch, with the grain held
    /// stopped. On Err nothing about the grain has changed.
    async fn switch_release(
        self: &Rc<Self>,
        id: &str,
        target: &Release,
        rehearse: bool,
    ) -> Result<Attempt> {
        let row = self.row_by_id(id).await.ok_or_else(|| anyhow!("no such grain"))?;
        let from = self
            .release_of(&row)?
            .ok_or_else(|| anyhow!("this grain has no release on record to go back to"))?;
        if target.package_id != row.package_id {
            bail!("that release belongs to a different app");
        }
        if target.id == from.id {
            bail!("this grain already runs that release");
        }
        let attempt = Attempt {
            id: uuid::Uuid::new_v4().to_string(),
            instance_id: id.to_string(),
            from: from.id.clone(),
            to: target.id.clone(),
            status: "preparing".into(),
            error: None,
            finished_at: None,
        };
        self.db.with(|c| {
            c.execute(
                "INSERT INTO instance_updates
                   (id, instance_id, from_release, to_release, status, started_at)
                 VALUES (?1, ?2, ?3, ?4, 'preparing', ?5)",
                params![attempt.id, id, from.id, target.id, crate::auth::wall_clock_millis()],
            )
        })?;
        let tmp = sibling(&row.state_path, SNAPSHOT_TMP)?;
        let mut on_failure = "failed";
        let prepared: Result<()> = async {
            self.stage_release(target).await?;
            let state = PathBuf::from(&row.state_path);
            check_space(&state, if rehearse { 2 } else { 1 }).await?;
            remove_tree(&tmp).await?;
            copy_tree(&state, &tmp).await.context("copy the grain's data")?;
            if rehearse {
                if let Err(e) = self.rehearse(&row, target, &tmp).await {
                    on_failure = "rejected";
                    return Err(e.context("tried on a copy of its data"));
                }
            }
            let snapshot = sibling(&row.state_path, SNAPSHOT)?;
            remove_tree(&snapshot).await?;
            tokio::fs::rename(&tmp, &snapshot).await?;
            Ok(())
        }
        .await;
        if let Err(e) = prepared {
            let _ = remove_tree(&tmp).await;
            self.finish(&attempt.id, on_failure, Some(&format!("{e:#}")))?;
            return Err(e);
        }
        let (old, new) = (from.manifest()?, target.manifest()?);
        // A release that gains a web UI needs a hostname to serve it on.
        let route_host = (row.route_host.is_none() && grain_has_http(&new.grain))
            .then(|| crate::install::new_route_host(&new.id));
        self.db.with(|c| -> Result<()> {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "UPDATE app_instances SET release_id = ?2, route_host = COALESCE(route_host, ?3)
                 WHERE id = ?1",
                params![id, target.id, route_host],
            )?;
            tx.execute(
                "UPDATE instance_updates SET status = 'starting' WHERE id = ?1",
                params![attempt.id],
            )?;
            tx.commit()?;
            Ok(())
        })?;
        // From here a failure must put the data back too.
        let ready = crate::install::apply_platform_caps(
            &self.db,
            &self.broker,
            id,
            &row.package_id,
            &old.grain,
            &new.grain,
        );
        if let Err(e) = ready {
            let message = format!("{e:#}");
            self.put_back(&attempt, "rolled_back", Some(&message)).await?;
            return Err(e);
        }
        // The new code gets a clean slate with the crash-loop breaker.
        if let Some(s) = self.state.borrow().get(id) {
            s.crash_strikes.set(0);
        }
        Ok(attempt)
    }

    /// Boot the new release on a throwaway copy of the grain's data, the way
    /// a state-template build boots: no internet, no connections to other
    /// grains, never visible in the shell. Ok once it reports ready.
    async fn rehearse(
        self: &Rc<Self>,
        row: &AppInstanceRow,
        target: &Release,
        data: &Path,
    ) -> Result<()> {
        let id = format!("{REHEARSAL_PREFIX}{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let dir = self.data_dir.join("instances").join(&id);
        std::fs::create_dir_all(dir.join("run"))?;
        let state = dir.join("state");
        if let Err(e) = copy_tree(data, &state).await {
            let _ = remove_tree(&dir).await;
            return Err(e);
        }
        self.register_template_build(&id);
        let result = self
            .boot_and_watch(AppInstanceRow {
                id: id.clone(),
                name: format!("{} (rehearsal)", row.name),
                state_path: state.to_string_lossy().into_owned(),
                route_path: format!("/app/{id}/"),
                route_host: None,
                release_id: Some(target.id.clone()),
                ..row.clone()
            })
            .await;
        // The verdict is in; don't hold the real grain up for the teardown.
        let sup = self.clone();
        tokio::task::spawn_local(async move {
            sup.stop_instance(&id).await;
            let stopped = |s| matches!(s, InstanceStatus::Stopped);
            sup.await_status(&id, QUIESCE_STOP_TIMEOUT, stopped).await;
            sup.discard_instance_state(&id);
            sup.unregister_template_build(&id);
            if let Err(e) = remove_tree(&dir).await {
                tracing::warn!("clean up rehearsal {}: {e:#}", dir.display());
            }
        });
        result
    }

    async fn stage_release(&self, release: &Release) -> Result<()> {
        let manifest = release.manifest()?;
        let runtime = &manifest.grain.runtime;
        let image = release.pinned_image(runtime.image())?;
        let archive = runtime.image_archive().map(|rel| release.app_dir.join(rel));
        let data_dir = self.data_dir.clone();
        tokio::task::spawn_blocking(move || {
            Self::stage_image_rootfs(&data_dir, &image, archive.as_deref())
        })
        .await?
        .map(|_| ())
        .context("unpack the new version")
    }

    /// Return a held grain to the release and data it had before `attempt`.
    /// Safe to repeat from any point it may have been interrupted at.
    async fn put_back(&self, attempt: &Attempt, status: &str, error: Option<&str>) -> Result<()> {
        let id = &attempt.instance_id;
        let row = self.row_by_id(id).await.ok_or_else(|| anyhow!("no such grain"))?;
        self.db.with(|c| {
            c.execute(
                "UPDATE instance_updates SET status = 'reverting' WHERE id = ?1",
                params![attempt.id],
            )
        })?;
        let state = PathBuf::from(&row.state_path);
        let snapshot = sibling(&row.state_path, SNAPSHOT)?;
        let displaced = sibling(&row.state_path, DISPLACED)?;
        // No snapshot means an earlier try already moved it into place.
        if snapshot.is_dir() {
            if state.is_dir() {
                remove_tree(&displaced).await?;
                tokio::fs::rename(&state, &displaced).await?;
            }
            tokio::fs::rename(&snapshot, &state).await?;
        } else if !state.is_dir() {
            bail!("neither the grain's data nor its copy is where it should be");
        }
        self.db.with(|c| -> Result<()> {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "UPDATE app_instances SET release_id = ?2 WHERE id = ?1",
                params![id, attempt.from],
            )?;
            tx.execute(
                "UPDATE instance_updates SET status = ?2, error = ?3, finished_at = ?4
                 WHERE id = ?1",
                params![attempt.id, status, error, crate::auth::wall_clock_millis()],
            )?;
            tx.commit()?;
            Ok(())
        })?;
        // Only a start that never came up: nobody's work is in there.
        if status == "rolled_back" {
            let _ = remove_tree(&displaced).await;
        }
        if let (Some(old), Some(new)) =
            (releases::by_id(&self.db, &attempt.from)?, releases::by_id(&self.db, &attempt.to)?)
        {
            crate::install::apply_platform_caps(
                &self.db,
                &self.broker,
                id,
                &row.package_id,
                &new.manifest()?.grain,
                &old.manifest()?.grain,
            )?;
        }
        Ok(())
    }

    fn finish(&self, attempt_id: &str, status: &str, error: Option<&str>) -> Result<()> {
        self.db.with(|c| {
            c.execute(
                "UPDATE instance_updates SET status = ?2, error = ?3, finished_at = ?4
                 WHERE id = ?1",
                params![attempt_id, status, error, crate::auth::wall_clock_millis()],
            )
        })?;
        Ok(())
    }

    /// Before anything starts: undo updates the platform died in the middle
    /// of. A release never seen healthy gets no benefit of the doubt; an
    /// automatic one is simply tried again.
    pub async fn recover_interrupted_updates(&self) -> Result<()> {
        let open: Vec<Attempt> = self.db.with(|c| {
            c.prepare(
                "SELECT u.* FROM instance_updates u JOIN app_instances i ON i.id = u.instance_id
                 WHERE i.deleted_at IS NULL
                   AND u.status IN ('preparing', 'starting', 'reverting')",
            )?
            .query_map([], Attempt::from_row)?
            .collect::<rusqlite::Result<_>>()
        })?;
        for a in open {
            tracing::warn!(instance = %a.instance_id, stage = %a.status,
                "undoing an update the platform stopped during");
            let undone = match a.status.as_str() {
                "preparing" => {
                    if let Some(row) = self.row_by_id(&a.instance_id).await {
                        let _ = remove_tree(&sibling(&row.state_path, SNAPSHOT_TMP)?).await;
                    }
                    self.finish(&a.id, "interrupted", None)
                }
                _ => self.put_back(&a, "interrupted", None).await,
            };
            if let Err(e) = undone {
                tracing::error!(instance = %a.instance_id, "undo an interrupted update: {e:#}");
            }
        }
        if let Ok(entries) = std::fs::read_dir(self.data_dir.join("instances")) {
            for e in entries.flatten() {
                if e.file_name().to_string_lossy().starts_with(REHEARSAL_PREFIX) {
                    let _ = remove_tree(&e.path()).await;
                }
            }
        }
        Ok(())
    }

    /// Drop pre-update data whose rollback window has passed.
    pub async fn prune_update_snapshots(&self) -> Result<()> {
        let before = crate::auth::wall_clock_millis() - SNAPSHOT_KEEP_MS;
        let old: Vec<String> = self.db.with(|c| {
            c.prepare(
                "SELECT i.state_path FROM app_instances i
                 WHERE i.deleted_at IS NULL AND (
                   SELECT u.status = 'ok' AND u.finished_at < ?1 FROM instance_updates u
                   WHERE u.instance_id = i.id ORDER BY u.started_at DESC, u.rowid DESC LIMIT 1)",
            )?
            .query_map(params![before], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()
        })?;
        for state in old {
            let snapshot = sibling(&state, SNAPSHOT)?;
            if snapshot.is_dir() {
                remove_tree(&snapshot).await?;
            }
        }
        Ok(())
    }
}

/// Does anything speak HTTP on the other end? Any status will do: a grain
/// may well refuse a request that carries no user.
async fn answers_http(sock: &Path) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let ask = async {
        let mut s = tokio::net::UnixStream::connect(sock).await?;
        s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
        let mut head = [0u8; 5];
        s.read_exact(&mut head).await?;
        Ok::<_, std::io::Error>(&head == b"HTTP/")
    };
    matches!(tokio::time::timeout(Duration::from_secs(10), ask).await, Ok(Ok(true)))
}

/// Copy a grain's data faithfully: ownership, modes, links, sparse files,
/// sharing blocks where the filesystem can.
async fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    tree_cmd("cp", &["-a".as_ref(), "--reflink=auto".as_ref(), "-T".as_ref()], &[from, to]).await
}

async fn remove_tree(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    tree_cmd("rm", &["-rf".as_ref(), "--".as_ref()], &[dir]).await
}

/// Run a file tool over a grain's data. A rootless platform may not be able
/// to read what a grain wrote as another uid of its own user namespace, so
/// on failure it tries again from inside such a namespace (the same trick,
/// and helper, as sealing a state template).
async fn tree_cmd(tool: &str, flags: &[&std::ffi::OsStr], paths: &[&Path]) -> Result<()> {
    let run = |mut c: tokio::process::Command| async move {
        let out = c.args(flags).args(paths).stdin(Stdio::null()).output().await?;
        if out.status.success() {
            return Ok(());
        }
        Err(anyhow!("{tool}: {}", String::from_utf8_lossy(&out.stderr).trim()))
    };
    let Err(direct) = run(tokio::process::Command::new(tool)).await else { return Ok(()) };
    // SAFETY: geteuid has no failure modes and touches no memory.
    if unsafe { libc::geteuid() } == 0 {
        return Err(direct);
    }
    let mut mapped = tokio::process::Command::new(crate::state_templates::unshare_binary());
    mapped.args(["--map-root-user", "--map-auto", tool]);
    run(mapped).await.map_err(|_| direct)
}

/// Refuse an update that could fill the disk every grain shares.
async fn check_space(state: &Path, copies: u64) -> Result<()> {
    let dir = state.to_path_buf();
    let (used, free) = tokio::task::spawn_blocking(move || -> Result<(u64, u64)> {
        Ok((tree_bytes(&dir), free_bytes(&dir)?))
    })
    .await??;
    let need = used * copies + SPARE_BYTES;
    if free < need {
        let mb = |b: u64| b.div_ceil(1024 * 1024);
        bail!(
            "not enough disk space to update safely: needs {} MB free, has {} MB",
            mb(need),
            mb(free)
        );
    }
    Ok(())
}

fn tree_bytes(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .filter_map(|e| Some((e.path(), e.metadata().ok()?)))
        .map(|(p, m)| m.blocks() * 512 + if m.is_dir() { tree_bytes(&p) } else { 0 })
        .sum()
}

pub(crate) fn free_bytes(dir: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and a struct the call fills in.
    if unsafe { libc::statvfs(path.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error()).context("check free disk space");
    }
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
}
