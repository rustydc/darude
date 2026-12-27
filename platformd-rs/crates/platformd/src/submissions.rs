// App packages submitted by grains (docs/grain-updates.md).
//
// A grain holding publish.v1 can put a package in front of an admin; this
// module decides what may be queued and remembers what was decided. No
// authority moves through it: publishing happens in an admin's session.
//
// Everything about a submission is chosen by the grain, so nothing in it is
// believed until checked: file names stay inside the submission's own
// directory, sizes and counts are bounded, and the manifest may only point
// at files that were sent.

use crate::releases;
use anyhow::{anyhow, bail, Context, Result};
use darude_broker::Db;
use rusqlite::{params, OptionalExtension};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use tokio::io::AsyncWriteExt;

const MANIFEST: &str = "darude.app.yaml";
const MAX_MANIFEST: u64 = 256 * 1024;
const MAX_FILES: usize = 16;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Undecided submissions (and uploads under way) one grain may have.
const MAX_OPEN: usize = 5;
/// Disk a submission must leave for everything else on the server.
const SPARE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_NOTE: usize = 2000;

pub struct Submission {
    pub id: String,
    pub instance_id: String,
    /// The app it updates; None = a new app.
    pub package_id: Option<String>,
    pub app_id: String,
    pub note: String,
    pub created_at: i64,
}

fn root(data_dir: &Path) -> PathBuf {
    data_dir.join("submissions")
}

pub fn dir(data_dir: &Path, id: &str) -> PathBuf {
    root(data_dir).join(id)
}

/// A path inside the app directory, or an error: relative, no `..`, no
/// hidden names.
fn checked(path: &str) -> Result<&Path> {
    let p = Path::new(path);
    let plain = |c: Component<'_>| match c {
        Component::Normal(n) => n.to_str().is_some_and(|n| !n.starts_with('.')),
        _ => false,
    };
    if path.is_empty() || path.len() > 200 || path.contains('\0') || !p.components().all(plain) {
        bail!("{path:?} is not a file inside the app directory");
    }
    Ok(p)
}

fn open_count(db: &Db, instance_id: &str) -> Result<usize> {
    db.with(|c| {
        c.query_row(
            "SELECT COUNT(*) FROM app_submissions
             WHERE instance_id = ?1 AND status IN ('pending', 'publishing')",
            params![instance_id],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n as usize)
        .map_err(Into::into)
    })
}

/// A submission still being uploaded. Its files go when it is dropped.
pub struct Draft {
    id: String,
    instance_id: String,
    note: String,
    as_new: bool,
    dir: PathBuf,
    files: HashMap<PathBuf, tokio::fs::File>,
    bytes: u64,
    queued: bool,
}

impl Drop for Draft {
    fn drop(&mut self) {
        if !self.queued {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

impl Draft {
    pub fn new(
        db: &Db,
        data_dir: &Path,
        instance_id: &str,
        note: &str,
        as_new: bool,
    ) -> Result<Self> {
        if open_count(db, instance_id)? >= MAX_OPEN {
            bail!("{MAX_OPEN} submissions are already waiting for an admin");
        }
        // One at a time per grain, so uploads that never finish can't pile
        // up either: the directory name is the claim.
        let id = uuid::Uuid::new_v4().to_string();
        let dir = root(data_dir).join(format!("draft-{instance_id}"));
        std::fs::create_dir_all(root(data_dir))?;
        std::fs::create_dir(&dir).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => anyhow!("another upload is still under way"),
            _ => anyhow!(e).context("make room for the upload"),
        })?;
        Ok(Self {
            id,
            instance_id: instance_id.into(),
            note: note.trim().chars().take(MAX_NOTE).collect(),
            as_new,
            dir,
            files: HashMap::new(),
            bytes: 0,
            queued: false,
        })
    }

    pub async fn write(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let rel = checked(path)?;
        self.bytes += data.len() as u64;
        if self.bytes > MAX_BYTES {
            bail!("the package is larger than {} GB", MAX_BYTES >> 30);
        }
        if crate::supervisor::update::free_bytes(&self.dir)? < SPARE_BYTES + data.len() as u64 {
            bail!("the server is short of disk space");
        }
        if !self.files.contains_key(rel) {
            if self.files.len() >= MAX_FILES {
                bail!("a package has at most {MAX_FILES} files; put the app's own in its image");
            }
            let full = self.dir.join(rel);
            std::fs::create_dir_all(full.parent().unwrap_or(&self.dir))?;
            let file = tokio::fs::File::create_new(&full)
                .await
                .with_context(|| format!("create {path}"))?;
            self.files.insert(rel.to_path_buf(), file);
        }
        let file = self.files.get_mut(rel).expect("just opened");
        file.write_all(data).await.with_context(|| format!("write {path}"))?;
        Ok(())
    }

    /// Check the package and queue it. Returns its id and what publishing it
    /// would do, in a line.
    pub async fn finish(mut self, db: &Db) -> Result<(String, String)> {
        for file in self.files.values_mut() {
            file.flush().await?;
        }
        self.files.clear();
        let dir = self.dir.clone();
        let candidate = tokio::task::spawn_blocking(move || check_package(&dir)).await??;
        let app = &candidate.manifest;
        let target = if self.as_new { None } else { target_for(db, &app.id)? };
        let summary = match &target {
            Some(package_id) => {
                let current = releases::current(db, package_id)?
                    .ok_or_else(|| anyhow!("that app has no version on record"))?;
                if current.digest == candidate.digest {
                    bail!("{} {} is already published, with the same image", app.name, app.version);
                }
                format!("{} {} → {}", app.name, current.version, app.version)
            }
            None => format!("{} {}, a new app", app.name, app.version),
        };

        // A newer submission of the same thing takes the older one's place.
        let kept = dir_of(&self.dir, &self.id);
        std::fs::rename(&self.dir, &kept)?;
        self.dir = kept;
        let replaced: Vec<String> = db.with(|c| -> Result<Vec<String>> {
            let tx = c.unchecked_transaction()?;
            let now = crate::auth::wall_clock_millis();
            let replaced = tx
                .prepare(
                    "UPDATE app_submissions SET status = 'replaced', resolved_at = ?4
                     WHERE status = 'pending' AND instance_id = ?1 AND app_id = ?2
                       AND package_id IS ?3
                     RETURNING id",
                )?
                .query_map(params![self.instance_id, app.id, target, now], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            tx.execute(
                "INSERT INTO app_submissions
                   (id, instance_id, package_id, app_id, note, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
                params![self.id, self.instance_id, target, app.id, self.note, now],
            )?;
            tx.commit()?;
            Ok(replaced)
        })?;
        self.queued = true;
        for old in replaced {
            let _ = std::fs::remove_dir_all(dir_of(&self.dir, &old));
        }
        tracing::info!(instance = %self.instance_id, id = %self.id, %summary, "package submitted");
        Ok((self.id.clone(), summary))
    }
}

/// The directory of submission `id`, given any other one's.
fn dir_of(sibling: &Path, id: &str) -> PathBuf {
    sibling.with_file_name(id)
}

/// Read a submitted package, refusing one that reaches outside itself.
fn check_package(dir: &Path) -> Result<releases::Candidate> {
    let size = std::fs::metadata(dir.join(MANIFEST))
        .map_err(|_| anyhow!("the package has no {MANIFEST}"))?
        .len();
    if size > MAX_MANIFEST {
        bail!("{MANIFEST} is implausibly large");
    }
    // Paths first: reading the candidate opens the archive they name.
    let manifest = crate::manifest::parse(&std::fs::read_to_string(dir.join(MANIFEST))?)?;
    let runtime = &manifest.grain.runtime;
    let archive =
        runtime.image_archive().ok_or_else(|| anyhow!("the manifest names no image `archive:`"))?;
    for (what, path) in [("archive", Some(archive)), ("icon", manifest.icon.as_deref())] {
        let Some(path) = path else { continue };
        if !dir.join(checked(path).with_context(|| format!("`{what}:`"))?).is_file() {
            bail!("the manifest's `{what}:` {path} was not sent");
        }
    }
    // It would seed new grains from whatever directory it named.
    if manifest.grain.template.is_some() {
        bail!("a submitted package can't bring a `template:`");
    }
    let candidate = releases::read_candidate(dir)?;
    let Some(digest) = &candidate.image_digest else {
        bail!("the package does not contain its app image");
    };
    crate::oci_archive::verify(&dir.join(archive), digest)?;
    Ok(candidate)
}

/// The uploaded app a package with this manifest id is meant to update. The
/// id is only the grain's word for it; the admin sees which app it names.
fn target_for(db: &Db, app_id: &str) -> Result<Option<String>> {
    let rows: Vec<(String, String)> = db.with(|c| {
        c.prepare("SELECT id, origin FROM app_packages ORDER BY created_at")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()
    })?;
    let mut uploaded = Vec::new();
    for (id, origin) in rows {
        if releases::current(db, &id)?.and_then(|r| r.manifest().ok()).map(|m| m.id).as_deref()
            != Some(app_id)
        {
            continue;
        }
        if origin == "workspace" {
            bail!("`{app_id}` ships with Darude, so it changes with Darude itself");
        }
        uploaded.push(id);
    }
    match uploaded.len() {
        0 | 1 => Ok(uploaded.pop()),
        n => bail!("{n} uploaded apps are called `{app_id}`; an admin has to upload this one"),
    }
}

/// What a grain may learn about its own submission.
pub fn status(db: &Db, instance_id: &str, id: &str) -> Result<String> {
    let status: Option<String> = db.with(|c| {
        c.query_row(
            "SELECT status FROM app_submissions WHERE id = ?1 AND instance_id = ?2",
            params![id, instance_id],
            |r| r.get(0),
        )
        .optional()
    })?;
    match status.as_deref() {
        None => bail!("no submission {id} from this grain"),
        Some("publishing") => Ok("pending".into()),
        Some(s) => Ok(s.into()),
    }
}

/// Everything waiting for an admin, oldest first.
pub fn pending(db: &Db) -> Result<Vec<Submission>> {
    db.with(|c| {
        c.prepare(
            "SELECT s.id, s.instance_id, s.package_id, s.app_id, s.note, s.created_at
             FROM app_submissions s JOIN app_instances i ON i.id = s.instance_id
             WHERE s.status = 'pending' AND i.deleted_at IS NULL ORDER BY s.created_at",
        )?
        .query_map([], |r| {
            Ok(Submission {
                id: r.get(0)?,
                instance_id: r.get(1)?,
                package_id: r.get(2)?,
                app_id: r.get(3)?,
                note: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()
        .map_err(Into::into)
    })
}

/// Take a pending submission to act on it, so two admins can't both.
/// `resolve` or `release` must follow.
pub fn claim(db: &Db, id: &str) -> Result<Submission> {
    let found = pending(db)?.into_iter().find(|s| s.id == id);
    let n = db.with(|c| {
        c.execute(
            "UPDATE app_submissions SET status = 'publishing' WHERE id = ?1 AND status = 'pending'",
            params![id],
        )
    })?;
    found.filter(|_| n == 1).ok_or_else(|| anyhow!("that submission is no longer waiting"))
}

/// Put a claimed submission back in the queue.
pub fn release(db: &Db, id: &str) -> Result<()> {
    db.with(|c| {
        c.execute(
            "UPDATE app_submissions SET status = 'pending' WHERE id = ?1 AND status = 'publishing'",
            params![id],
        )
    })?;
    Ok(())
}

pub fn resolve(db: &Db, id: &str, status: &str, by: &str) -> Result<()> {
    db.with(|c| {
        c.execute(
            "UPDATE app_submissions SET status = ?2, resolved_by = ?3, resolved_at = ?4
             WHERE id = ?1 AND status = 'publishing'",
            params![id, status, by, crate::auth::wall_clock_millis()],
        )
    })?;
    Ok(())
}

/// At boot: requeue decisions the platform died during, and drop files no
/// waiting submission owns.
pub fn recover(db: &Db, data_dir: &Path) -> Result<()> {
    db.with(|c| {
        c.execute("UPDATE app_submissions SET status = 'pending' WHERE status = 'publishing'", [])
    })?;
    let waiting: Vec<String> = pending(db)?.into_iter().map(|s| s.id).collect();
    let Ok(entries) = std::fs::read_dir(root(data_dir)) else { return Ok(()) };
    for e in entries.flatten() {
        if !e.file_name().to_str().is_some_and(|n| waiting.iter().any(|w| w == n)) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "submissions_tests.rs"]
mod tests;
