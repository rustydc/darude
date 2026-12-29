// Releases: the fixed versions an app has shipped, and which one each
// grain runs (docs/grain-updates.md).
//
// The split:
//   app      app_packages — a stable identity. Launch grants, shelves and
//            spawn scopes key on its id, so they survive an update.
//   release  app_releases — immutable: the manifest text plus the image's
//            OCI digest, named by a digest over both.
//   grain    app_instances.release_id — which release this grain runs.
//
// The image BYTES are not copied into a release. The rootfs cache
// (<data>/runsc/images/<digest>) is content-addressed and already keeps
// every image a grain has run, and a launch pins the release's digest, so
// a grain runs exactly its release or refuses to start.
//
// A package from the platform's own source tree ('workspace') is a mutable
// directory, so its releases are discovered: `sync` compares what is on
// disk with the current release. An uploaded package only gains a release
// when an admin publishes one to it.

use anyhow::{anyhow, bail, Context, Result};
use darude_broker::{Broker, Db};
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::manifest::{parse as parse_manifest, GrainConfig, Manifest, Requirement};

/// Shipped in the platform's source tree; its grains update themselves.
pub const ORIGIN_WORKSPACE: &str = "workspace";
/// Uploaded by an admin; its grains wait for their owner.
pub const ORIGIN_UPLOAD: &str = "upload";

#[derive(Debug, Clone)]
pub struct Release {
    pub id: String,
    pub package_id: String,
    pub digest: String,
    pub image_digest: Option<String>,
    pub manifest_yaml: String,
    pub version: String,
    pub app_dir: PathBuf,
    pub published_by: Option<String>,
    pub created_at: i64,
}

const COLS: &str = "r.id, r.package_id, r.digest, r.image_digest, r.manifest_yaml, r.version, \
                    r.app_dir, r.published_by, r.created_at";

impl Release {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            package_id: r.get(1)?,
            digest: r.get(2)?,
            image_digest: r.get(3)?,
            manifest_yaml: r.get(4)?,
            version: r.get(5)?,
            app_dir: PathBuf::from(r.get::<_, String>(6)?),
            published_by: r.get(7)?,
            created_at: r.get(8)?,
        })
    }

    pub fn manifest(&self) -> Result<Manifest> {
        parse_manifest(&self.manifest_yaml)
    }

    pub fn has_archive(&self, runtime: &crate::manifest::RuntimeSpec) -> bool {
        runtime.image_archive().is_some_and(|rel| self.app_dir.join(rel).exists())
    }

    /// The image ref to launch: always pinned to this release's digest, so
    /// staging verifies the bytes whatever the manifest's own ref says.
    pub fn pinned_image(&self, image: &str) -> Result<String> {
        let digest = self.image_digest.as_deref().ok_or_else(|| {
            anyhow!(
                "version {} was recorded before its image was built; update the grain",
                self.version
            )
        })?;
        let repo = image.split_once('@').map_or(image, |(repo, _)| repo);
        Ok(format!("{repo}@{digest}"))
    }
}

/// What an app dir currently holds: a release that may not be recorded yet.
pub struct Candidate {
    pub manifest: Manifest,
    pub manifest_yaml: String,
    pub image_digest: Option<String>,
    pub digest: String,
}

/// Read an app dir as a release candidate. A missing image archive is not
/// an error (a catalog app may not be built on this host yet); a present
/// but unreadable one, or one that contradicts the manifest's pin, is.
pub fn read_candidate(app_dir: &Path) -> Result<Candidate> {
    let path = app_dir.join("darude.app.yaml");
    let manifest_yaml =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let manifest = parse_manifest(&manifest_yaml)?;
    let runtime = &manifest.grain.runtime;
    let pin = runtime.image().split_once('@').map(|(_, d)| d.to_string());
    let on_disk = match runtime.image_archive().map(|rel| app_dir.join(rel)) {
        Some(archive) if archive.exists() => Some(
            image_archive_digest(&archive)
                .with_context(|| format!("read image archive {}", archive.display()))?,
        ),
        _ => None,
    };
    if let (Some(pin), Some(got)) = (&pin, &on_disk) {
        if pin != got {
            bail!("the manifest pins image {pin}, but its archive holds {got}");
        }
    }
    let image_digest = pin.or(on_disk);
    let digest = release_digest(&manifest_yaml, image_digest.as_deref());
    Ok(Candidate { manifest, manifest_yaml, image_digest, digest })
}

/// Check that an uploaded package's image, if it brings one, is what its
/// digest says. Reads the whole image, so call it off the async threads.
pub fn verify_upload(app_dir: &Path) -> Result<()> {
    let candidate = read_candidate(app_dir)?;
    let archive = candidate.manifest.grain.runtime.image_archive().map(|rel| app_dir.join(rel));
    match (archive.filter(|a| a.exists()), &candidate.image_digest) {
        (Some(archive), Some(digest)) => crate::oci_archive::verify(&archive, digest),
        _ => Ok(()),
    }
}

/// A release's identity: the manifest bytes and the image's OCI manifest
/// digest, which itself covers the image config and every layer. This is
/// what a host-kernel approval keys on. A `template:` directory is not
/// covered: it only seeds the data of NEW grains.
pub fn release_digest(manifest_yaml: &str, image_digest: Option<&str>) -> String {
    let mut h = Sha256::new();
    h.update(b"darude-release-v1\n");
    h.update(format!("manifest sha256:{:x}\n", Sha256::digest(manifest_yaml.as_bytes())));
    h.update(format!("image {}\n", image_digest.unwrap_or("none")));
    format!("sha256:{:x}", h.finalize())
}

/// The image manifest digest an OCI archive (.tar) or layout directory
/// names in its index.json, without unpacking the image.
pub fn image_archive_digest(archive: &Path) -> Result<String> {
    let index = if archive.is_dir() {
        std::fs::read(archive.join("index.json"))?
    } else {
        read_tar_member(&mut std::fs::File::open(archive)?, "index.json")?
    };
    digest_from_index(&index)
}

/// The first image manifest digest in an OCI `index.json`.
pub fn digest_from_index(index: &[u8]) -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(index).context("parse index.json")?;
    v.pointer("/manifests/0/digest")
        .and_then(|d| d.as_str())
        .filter(|d| d.starts_with("sha256:"))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no image manifest digest in index.json"))
}

/// Pull one small top-level file out of an uncompressed tar by walking its
/// headers. Archives run to gigabytes and this happens on every start, so
/// it seeks past the layers instead of reading them.
fn read_tar_member<R: Read + Seek>(tar: &mut R, name: &str) -> Result<Vec<u8>> {
    const MAX: u64 = 4 * 1024 * 1024;
    let mut h = [0u8; 512];
    loop {
        tar.read_exact(&mut h).with_context(|| format!("no {name} in the archive"))?;
        if h.iter().all(|b| *b == 0) {
            bail!("no {name} in the archive");
        }
        let size = tar_size(&h[124..136])?;
        let raw = &h[..100];
        let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
        let member = std::str::from_utf8(&raw[..end]).unwrap_or("");
        if member.strip_prefix("./").unwrap_or(member) == name {
            if size > MAX {
                bail!("{name} is implausibly large ({size} bytes)");
            }
            let mut out = vec![0; size as usize];
            tar.read_exact(&mut out)?;
            return Ok(out);
        }
        let skip = i64::try_from(size.div_ceil(512) * 512)?;
        tar.seek(SeekFrom::Current(skip))?;
    }
}

/// A tar size field: octal text, or big-endian binary with the top bit set
/// (GNU's encoding for members over 8 GiB).
fn tar_size(field: &[u8]) -> Result<u64> {
    if field[0] & 0x80 != 0 {
        let n = field[1..]
            .iter()
            .try_fold(0u64, |n, b| n.checked_mul(256).and_then(|n| n.checked_add(u64::from(*b))));
        return n.filter(|n| *n < 1 << 50).ok_or_else(|| anyhow!("bad tar member size"));
    }
    let text = std::str::from_utf8(field)?.trim_matches(|c: char| c == '\0' || c == ' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).context("bad tar member size")
}

/// Record a candidate as the package's current release. Returns the release
/// and whether it was new; bytes already published are not duplicated.
pub fn record(
    db: &Db,
    package_id: &str,
    app_dir: &Path,
    c: &Candidate,
    published_by: Option<&str>,
) -> Result<(Release, bool)> {
    let now = crate::auth::wall_clock_millis();
    db.with(|conn| -> Result<(Release, bool)> {
        let tx = conn.unchecked_transaction()?;
        let new = tx.execute(
            "INSERT INTO app_releases (id, package_id, digest, image_digest, manifest_yaml,
                                       version, app_dir, published_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (package_id, digest) DO NOTHING",
            params![
                uuid::Uuid::new_v4().to_string(),
                package_id,
                c.digest,
                c.image_digest,
                c.manifest_yaml,
                c.manifest.version,
                app_dir.to_string_lossy(),
                published_by,
                now,
            ],
        )? > 0;
        let release = tx.query_row(
            &format!("SELECT {COLS} FROM app_releases r WHERE package_id = ?1 AND digest = ?2"),
            params![package_id, c.digest],
            Release::from_row,
        )?;
        // The app row follows its current release: catalog metadata, the
        // digest admins approve, and where new launches find icon/template.
        tx.execute(
            "UPDATE app_packages SET current_release_id = ?2, content_digest = ?3,
                                     manifest_json = ?4, source_url = ?5
             WHERE id = ?1",
            params![
                package_id,
                release.id,
                release.digest,
                serde_json::json!({
                    "id": c.manifest.id, "name": c.manifest.name, "version": c.manifest.version,
                })
                .to_string(),
                format!("file://{}", release.app_dir.display()),
            ],
        )?;
        tx.commit()?;
        Ok((release, new))
    })
}

pub fn by_id(db: &Db, release_id: &str) -> Result<Option<Release>> {
    db.with(|c| {
        c.query_row(
            &format!("SELECT {COLS} FROM app_releases r WHERE r.id = ?1"),
            params![release_id],
            Release::from_row,
        )
        .optional()
        .map_err(Into::into)
    })
}

/// The package's current release: what new grains launch on, and what
/// existing ones are offered.
pub fn current(db: &Db, package_id: &str) -> Result<Option<Release>> {
    db.with(|c| {
        c.query_row(
            &format!(
                "SELECT {COLS} FROM app_releases r
                 JOIN app_packages p ON p.current_release_id = r.id WHERE p.id = ?1"
            ),
            params![package_id],
            Release::from_row,
        )
        .optional()
        .map_err(Into::into)
    })
}

/// The release a grain runs.
pub fn for_instance(db: &Db, instance_id: &str) -> Result<Option<Release>> {
    db.with(|c| {
        c.query_row(
            &format!(
                "SELECT {COLS} FROM app_releases r
                 JOIN app_instances i ON i.release_id = r.id WHERE i.id = ?1"
            ),
            params![instance_id],
            Release::from_row,
        )
        .optional()
        .map_err(Into::into)
    })
}

/// Whether an app's grains take new releases by themselves.
pub fn updates_itself(db: &Db, package_id: &str) -> Result<bool> {
    let origin: Option<String> = db.with(|c| {
        c.query_row("SELECT origin FROM app_packages WHERE id = ?1", params![package_id], |r| {
            r.get(0)
        })
        .optional()
    })?;
    Ok(origin.as_deref() == Some(ORIGIN_WORKSPACE))
}

/// Notice a new version of a workspace app on disk and make it the current
/// release. A no-op for uploads, whose directories never change.
pub fn sync(db: &Db, broker: &Broker, package_id: &str) -> Result<()> {
    if !updates_itself(db, package_id)? {
        return Ok(());
    }
    let app_dir = crate::install::app_dir_for_package(db, package_id)?;
    let candidate = read_candidate(&app_dir)?;
    let previous = current(db, package_id)?;
    if previous.as_ref().is_some_and(|r| r.digest == candidate.digest) {
        return Ok(());
    }
    // A rebuild in progress: keep the last complete release current.
    if candidate.image_digest.is_none()
        && previous.as_ref().is_some_and(|r| r.image_digest.is_some())
    {
        return Ok(());
    }
    let (release, _) = record(db, package_id, &app_dir, &candidate, None)?;
    tracing::info!(app = %candidate.manifest.id, version = %release.version,
        digest = %release.digest, "new release");
    if let Some(p) = previous {
        carry_host_kernel_grant(broker, &p.digest, &release.digest)?;
    }
    Ok(())
}

/// Host-kernel approval follows a workspace app from one release to the
/// next. Whoever can change that tree also supplies the platform itself, so
/// asking again on every deploy would guard nothing. An uploaded app gets
/// no such carry: its approval covers one exact release.
fn carry_host_kernel_grant(broker: &Broker, from: &str, to: &str) -> Result<()> {
    if broker.privileged_tier_for_digest(Some(to))?.is_some() {
        return Ok(());
    }
    if let Some(tier) = broker.privileged_tier_for_digest(Some(from))? {
        broker.grant_privileged_isolation(
            to,
            &tier,
            &format!("carried over from release {from}"),
            "platform",
        )?;
    }
    Ok(())
}

/// Boot-time catch-up: give every package a current release, sync the
/// workspace ones, and pin grains that predate releases to what they would
/// have run anyway. One package's failure never blocks the rest.
pub fn adopt_all(db: &Db, broker: &Broker, workspace_root: &Path, data_dir: &Path) -> Result<()> {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let (root, data_dir) = (real(workspace_root), real(data_dir));
    let rows: Vec<(String, Option<String>, Option<String>)> = db.with(|c| {
        c.prepare("SELECT id, content_digest, current_release_id FROM app_packages")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()
    })?;
    for (id, old_digest, release) in rows {
        // Uploads live in the data dir, which may itself be under the root.
        // Checked for every package, because that was once overlooked.
        let uploaded = crate::install::app_dir_for_package(db, &id)
            .is_ok_and(|dir| dir.starts_with(&data_dir));
        if uploaded {
            set_origin(db, &id, false)?;
        }
        let step = match release {
            Some(_) => sync(db, broker, &id),
            None => adopt_one(db, broker, &root, uploaded, &id, old_digest.as_deref()),
        };
        if let Err(e) = step {
            tracing::warn!(package = %id, "releases: {e:#}");
        }
    }
    db.with(|c| {
        c.execute(
            "UPDATE app_instances SET release_id =
               (SELECT current_release_id FROM app_packages p WHERE p.id = package_id)
             WHERE release_id IS NULL",
            [],
        )
    })?;
    Ok(())
}

fn adopt_one(
    db: &Db,
    broker: &Broker,
    root: &Path,
    uploaded: bool,
    package_id: &str,
    old_digest: Option<&str>,
) -> Result<()> {
    let app_dir = crate::install::app_dir_for_package(db, package_id)?;
    set_origin(db, package_id, !uploaded && app_dir.starts_with(root))?;
    let (release, _) = record(db, package_id, &app_dir, &read_candidate(&app_dir)?, None)?;
    // Approvals used to name the manifest alone. Re-key each onto the exact
    // release it has been covering, so nothing changes tier on upgrade.
    if let Some(old) = old_digest {
        carry_host_kernel_grant(broker, old, &release.digest)?;
    }
    Ok(())
}

pub fn set_origin(db: &Db, package_id: &str, in_workspace: bool) -> Result<()> {
    let origin = if in_workspace { ORIGIN_WORKSPACE } else { ORIGIN_UPLOAD };
    db.with(|c| {
        c.execute("UPDATE app_packages SET origin = ?2 WHERE id = ?1", params![package_id, origin])
    })?;
    Ok(())
}

/// What an update would let a grain do that it cannot do now, in words for
/// the person deciding. Only access the platform hands over by itself
/// counts. A new slot to connect another grain is not access: it stays
/// empty until the owner connects something.
pub fn added_access(old: &GrainConfig, new: &GrainConfig) -> Vec<String> {
    use crate::manifest::{grain_egress, grain_egress_allow};
    let mut out = Vec::new();
    for slot in crate::manifest::grain_udp(new) {
        if !crate::manifest::grain_udp(old).contains(slot) {
            out.push(format!("Public UDP listener ({slot}, requires operator approval)"));
        }
    }
    if grain_egress(new) {
        let (was, now) = (grain_egress_allow(old), grain_egress_allow(new));
        if !grain_egress(old) {
            out.push(if now.is_empty() {
                "Internet access to any site".into()
            } else {
                format!("Internet access to {}", now.join(", "))
            });
        } else if !was.is_empty() {
            let more: Vec<_> = now.iter().filter(|h| !was.contains(h)).cloned().collect();
            if now.is_empty() {
                out.push("Internet access to any site".into());
            } else if !more.is_empty() {
                out.push(format!("Internet access to {}", more.join(", ")));
            }
        }
    }
    if new.egress_provider && !old.egress_provider {
        out.push("Carry other grains’ internet traffic".into());
    }
    for (logical, req) in &new.requires {
        let Some((interface, rights)) = platform_cap(req) else { continue };
        let had = old.requires.get(logical).and_then(platform_cap).filter(|(i, _)| *i == interface);
        let more: Vec<&str> = effective_rights(interface, rights)
            .into_iter()
            .filter(|r| {
                !had.is_some_and(|(_, was)| {
                    let was = effective_rights(interface, was);
                    was.contains(r) || (was.contains(&"spawn:*") && r.starts_with("spawn:"))
                })
            })
            .collect();
        if !more.is_empty() {
            out.push(describe(interface, &more));
        }
    }
    let caps: Vec<_> = new.caps.iter().filter(|c| !old.caps.contains(c)).cloned().collect();
    if !caps.is_empty() {
        out.push(format!("Extra privileges inside its sandbox ({})", caps.join(", ")));
    }
    out
}

/// Everything a new app asks for: what it adds to a grain with no access.
pub fn all_access(grain: &GrainConfig) -> Vec<String> {
    let mut none = grain.clone();
    none.requires.clear();
    none.caps.clear();
    none.egress_provider = false;
    added_access(&none, grain)
}

/// The interfaces the platform grants from the manifest alone.
pub fn platform_cap(req: &Requirement) -> Option<(&str, &[String])> {
    match req {
        Requirement::Interface { interface, rights, .. }
            if matches!(
                interface.as_str(),
                "spawn.v1"
                    | "shelf.v1"
                    | "powerbox_request.v1"
                    | "publish.v1"
                    | "user-notify.v1"
                    | "delegate.v1"
                    | "self.v1"
            ) =>
        {
            Some((interface, rights))
        }
        _ => None,
    }
}

/// Declared rights with each interface's default filled in, as the grant_*
/// helpers in install.rs do. Reading its own wiring is every grain's due,
/// so a read-only Self is no rights at all here.
fn effective_rights<'a>(interface: &str, rights: &'a [String]) -> Vec<&'a str> {
    let declared: Vec<&str> = rights.iter().map(String::as_str).collect();
    match interface {
        "self.v1" => declared.into_iter().filter(|r| *r != "read").collect(),
        "spawn.v1" => {
            let scope: Vec<&str> =
                declared.into_iter().filter(|r| r.starts_with("spawn:")).collect();
            if scope.is_empty() {
                vec!["spawn:own"]
            } else {
                scope
            }
        }
        _ => vec!["all"],
    }
}

fn describe(interface: &str, rights: &[&str]) -> String {
    match interface {
        "spawn.v1" if rights.contains(&"spawn:*") => "Start any app you can launch".into(),
        "spawn.v1" if rights == ["spawn:own"] => "Start more copies of itself".into(),
        "spawn.v1" => {
            let apps: Vec<_> = rights.iter().map(|r| r.trim_start_matches("spawn:")).collect();
            format!("Start other apps ({})", apps.join(", "))
        }
        "shelf.v1" => "See and organize your shelf".into(),
        "powerbox_request.v1" => "Ask you for access to other grains".into(),
        "publish.v1" => "Submit apps and updates for an admin to publish".into(),
        "user-notify.v1" => "Send notifications to users who opt in".into(),
        "delegate.v1" => "Pass its access on to other grains".into(),
        _ => format!("Manage its own connections ({})", rights.join(", ")),
    }
}

#[cfg(test)]
#[path = "releases_tests.rs"]
mod tests;
