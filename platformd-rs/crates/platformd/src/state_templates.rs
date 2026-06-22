// Grain state templates (docs/grain-templates.md): skip a package's
// expensive first-boot init (initdb, migration chains, doc/repo creation) by
// running it ONCE at PACKAGE-BUILD time, sealing the resulting state dir, and
// cloning that template into new instances.
//
// Capture point — package build, via the CLI:
//   - `platformd build-state-template <app-dir>` builds the sealed template
//     and exports it into the package (apps/<x>/<template>/). fetch.sh runs
//     it right after packing the image, so the template ships with the
//     package — content-addressed by construction (same bits, same digest).
//   - The RUNTIME never builds a template. A grain whose manifest declares
//     `template: <dir>` is cloned from that shipped directory at instance
//     creation (install.rs); presence of the directory is the only signal,
//     and a missing/empty one fails the launch loudly (the package wasn't
//     built). There is no lazy runtime build and no cold-boot fallback.
//
// The build itself (`build_for_grain` -> `run_build`) is an ordinary boot,
// denied its instance inputs: a synthetic (never persisted) instance row
// spawned through the normal supervisor path with every `requires` cap
// withheld (no grant rows exist for the synthetic id) and egress forced off,
// run to the normal readiness signal, stopped through the SIGTERM hibernation
// path, and sealed only after a clean stop. Grains are owner-agnostic
// platform-wide, so there is no identity to withhold. DARUDE_TEMPLATE_BUILD=1
// is set (advisory: a script MAY branch on it; never required).
//
// Clone primitive — reflink-or-copy, no filesystem requirement: FICLONE
// per file where the fs supports it (btrfs/XFS/ZFS: O(metadata)), byte
// copy everywhere else (ext4). The savings target is compute, not
// bytes, so the ext4 fallback still wins by seconds. Clones are plain
// self-contained directories: nothing references the template after
// creation, so template GC is trivial.

use anyhow::{anyhow, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use crate::supervisor::{AppInstanceRow, InstanceStatus, Supervisor};

/// How long the build may take to reach readiness. Matches the
/// supervisor's extended template-build readiness deadline (180s —
/// build-mode entrypoints may defer their readiness socket until
/// provisioning completes) plus margin — if the readiness probe gave
/// up, we will too.
const BUILD_READY_TIMEOUT: Duration = Duration::from_secs(190);

/// How long a SIGTERM'd build grain gets to exit cleanly. The
/// hibernation sweep escalates to SIGKILL after its own grace; a build
/// that needed the escalation is NOT sealable (unclean datastore), so
/// this just bounds our wait before declaring failure.
const BUILD_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// `sha256:abc...` → `sha256-abc...` (a clean directory name).
fn digest_dirname(digest: &str) -> String {
    digest.replace([':', '/'], "-")
}

/// The sealed template dir for (digest, grain): data/templates/<digest>/<grain>.
fn template_dir(data_dir: &Path, digest: &str, grain_id: &str) -> PathBuf {
    data_dir.join("templates").join(digest_dirname(digest)).join(grain_id)
}

/// Recursively clone `src` into `dst` (which must not exist or be empty).
/// Regular files are cloned via FICLONE where the filesystem supports it
/// and byte-copied otherwise; directories are recreated; symlinks are
/// recreated as symlinks. Permissions are preserved by fs::copy on the
/// copy path and by the clone sharing the inode's data (mode is set
/// explicitly after FICLONE).
pub fn clone_dir(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src).with_context(|| format!("read_dir {}", src.display()))? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_dir() {
            clone_dir(&from, &to)?;
        } else if ft.is_symlink() {
            let target = fs::read_link(&from)?;
            std::os::unix::fs::symlink(&target, &to)
                .with_context(|| format!("symlink {}", to.display()))?;
        } else if !ft.is_file() {
            // Sockets, FIFOs, devices: runtime artifacts a grain left in
            // its state dir (e.g. grist's tool socket survives the build's
            // SIGTERM stop and gets sealed). They can't be byte-copied —
            // File::open on a socket is ENXIO — and a fresh boot recreates
            // them anyway, so skip rather than fail the whole clone.
            tracing::debug!(path = %from.display(), "clone: skipping special file");
        } else {
            clone_file(&from, &to)
                .with_context(|| format!("clone {} -> {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

/// FICLONE (reflink) one file, falling back to a byte copy on any
/// failure — EOPNOTSUPP/EXDEV (fs without reflink), EINVAL, anything.
/// Identical observable result either way.
fn clone_file(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;
    let src_f = fs::File::open(src)?;
    let dst_f = fs::File::create(dst)?;
    // SAFETY: FICLONE on two owned, open fds; the kernel validates both.
    let rc = unsafe { libc::ioctl(dst_f.as_raw_fd(), libc::FICLONE, src_f.as_raw_fd()) };
    if rc == 0 {
        let mode = src_f.metadata()?.permissions().mode();
        dst_f.set_permissions(fs::Permissions::from_mode(mode))?;
        return Ok(());
    }
    drop(dst_f);
    fs::copy(src, dst)?; // preserves permissions
    Ok(())
}

/// Build the sealed state template for one grain at PACKAGE-BUILD time and
/// return the sealed dir. Invoked only by the `platformd build-state-template`
/// CLI (fetch.sh), never by any launch path: boots the grain once with its caps
/// withheld + egress off, runs its first-boot init to readiness, SIGTERM-stops
/// it cleanly, and seals the resulting state dir. The CLI then exports the
/// sealed dir into the package (apps/<x>/<template>/), which ships with the
/// package and is reflink-cloned into every instance at create time.
pub async fn build_for_grain(
    sup: &Rc<Supervisor>,
    package_id: &str,
    grain_id: &str,
) -> Result<PathBuf> {
    let digest = sup
        .broker()
        .content_digest_for_package(package_id)?
        .ok_or_else(|| anyhow!("package {package_id} has no content digest"))?;
    run_build(sup, package_id, &digest, grain_id).await
}

/// The build itself: boot a synthetic instance to readiness, stop it
/// cleanly, move its state dir into the templates tree. Returns the
/// sealed template dir.
async fn run_build(
    sup: &Rc<Supervisor>,
    package_id: &str,
    digest: &str,
    grain_id: &str,
) -> Result<PathBuf> {
    let build_id = format!("tmplbuild-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    let inst_dir = sup.data_dir().join("instances").join(&build_id);
    let state_dir = inst_dir.join("state");
    fs::create_dir_all(&state_dir)?;
    fs::create_dir_all(inst_dir.join("run"))?;

    // Synthetic, never-persisted row: the supervisor works off the row +
    // its in-memory map, so DB status UPDATEs no-op harmlessly, start_all
    // never sees it, and no grant rows exist for the id (requires are
    // withheld by construction). route_host: None — no public host.
    let row = AppInstanceRow {
        id: build_id.clone(),
        package_id: package_id.to_string(),
        name: format!("state-template build ({grain_id})"),
        state_path: state_dir.to_string_lossy().into_owned(),
        route_path: format!("/app/{build_id}/"),
        status: "installed".into(),
        created_at: crate::auth::wall_clock_millis(),
        route_host: None,
        grain_id: grain_id.to_string(),
    };

    sup.register_template_build(&build_id);
    let result = drive_build(sup, row).await;
    sup.unregister_template_build(&build_id);

    match result {
        Ok(()) => {
            let dest = template_dir(&sup.data_dir(), digest, grain_id);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let _ = fs::remove_dir_all(&dest);
            fs::rename(&state_dir, &dest)
                .with_context(|| format!("seal: move state into {}", dest.display()))?;
            let _ = fs::remove_dir_all(&inst_dir);
            Ok(dest)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&inst_dir);
            Err(e)
        }
    }
}

/// The provisioning-complete marker a build-mode grain touches under its state
/// dir once first-boot init is done (migrations, doc/repo creation). Decouples
/// the seal from http.sock readiness: a grain that serves via the ingress
/// `port` has its http.sock bound by the platform IMMEDIATELY (before any
/// post-bind provisioning), so http.sock-readiness would seal too early. The
/// grain itself signals "done" instead. Removed before the seal so it never
/// ships inside the template.
const PROVISIONED_MARKER: &str = ".darude-provisioned";

/// Boot → provisioned-marker → SIGTERM → cleanly stopped, against the synthetic
/// row. The grain runs with DARUDE_TEMPLATE_BUILD=1; its build-mode start.sh
/// touches $DARUDE_STATE_DIR/.darude-provisioned when its first-boot init is
/// complete, then keeps serving until the SIGTERM flushes its datastores.
async fn drive_build(sup: &Rc<Supervisor>, row: AppInstanceRow) -> Result<()> {
    let id = row.id.clone();
    let marker = PathBuf::from(&row.state_path).join(PROVISIONED_MARKER);
    sup.start_instance(row).await.context("start build grain")?;

    // Wait for the grain to signal provisioning complete (or die / time out).
    let deadline = tokio::time::Instant::now() + BUILD_READY_TIMEOUT;
    let provisioned = loop {
        if marker.exists() {
            break true;
        }
        // await_status doubles as a 250ms poll AND a liveness check: if the
        // grain exits before signalling, it transitions to Stopped and we fail
        // fast; otherwise the 250ms timeout is just the poll interval.
        if sup
            .await_status(&id, Duration::from_millis(250), |s| {
                matches!(s, InstanceStatus::Stopped)
            })
            .await
        {
            break false; // grain exited before signalling provisioning
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
    };
    if !provisioned {
        sup.stop_instance(&id);
        let _ = sup
            .await_status(&id, BUILD_STOP_TIMEOUT, |s| matches!(s, InstanceStatus::Stopped))
            .await;
        sup.discard_instance_state(&id);
        return Err(anyhow!(
            "build grain never signalled provisioning complete (no {PROVISIONED_MARKER} \
             under its state dir within {BUILD_READY_TIMEOUT:?})"
        ));
    }

    // Stop through the hibernation path (SIGTERM to the grain
    // entrypoint; the sweep escalates a wedged grain to SIGKILL after
    // its grace, which fails the build — never seal an unclean stop).
    sup.stop_instance(&id);
    let stopped = sup
        .await_status(&id, BUILD_STOP_TIMEOUT, |s| matches!(s, InstanceStatus::Stopped))
        .await;
    let killed = sup.was_sigkilled(&id);
    let clean_exit = sup.last_exit_success(&id);
    // Don't ship the build-only marker inside the sealed template.
    let _ = std::fs::remove_file(&marker);
    sup.discard_instance_state(&id);
    if !stopped {
        return Err(anyhow!("build grain did not stop within {BUILD_STOP_TIMEOUT:?}"));
    }
    if killed {
        return Err(anyhow!("build grain ignored SIGTERM (SIGKILL escalation) — state not sealable"));
    }
    // Exit 0 means the entrypoint saw the SIGTERM and shut its
    // datastores down (the `template: true` assertion); death by
    // signal means the state on disk is whatever was mid-write.
    if clean_exit != Some(true) {
        return Err(anyhow!(
            "build grain did not exit cleanly on SIGTERM (exit success: {clean_exit:?}) — state not sealable"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn clone_dir_copies_nested_tree_with_modes_and_symlinks() {
        let tmp = std::env::temp_dir().join(format!("darude-tplclone-{}", uuid::Uuid::new_v4()));
        let src = tmp.join("src");
        let dst = tmp.join("clone");

        fs::create_dir_all(src.join("pgdata/base")).unwrap();
        fs::write(src.join("pgdata/PG_VERSION"), "16\n").unwrap();
        fs::write(src.join("pgdata/base/1"), b"\x00\x01data").unwrap();
        fs::write(src.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("pgdata/PG_VERSION", src.join("ver")).unwrap();

        clone_dir(&src, &dst).unwrap();

        assert_eq!(fs::read_to_string(dst.join("pgdata/PG_VERSION")).unwrap(), "16\n");
        assert_eq!(fs::read(dst.join("pgdata/base/1")).unwrap(), b"\x00\x01data");
        // Exec bit survives both the FICLONE and the copy path.
        let mode = fs::metadata(dst.join("run.sh")).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "exec bits preserved (mode {mode:o})");
        // Symlinks are recreated as symlinks, not followed.
        let link = dst.join("ver");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("pgdata/PG_VERSION"));
        // And the clone is independent: mutating it leaves the source alone.
        fs::write(dst.join("pgdata/PG_VERSION"), "17\n").unwrap();
        assert_eq!(fs::read_to_string(src.join("pgdata/PG_VERSION")).unwrap(), "16\n");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clone_dir_skips_stale_unix_sockets() {
        let tmp = std::env::temp_dir().join(format!("darude-tplsock-{}", uuid::Uuid::new_v4()));
        let src = tmp.join("src");
        let dst = tmp.join("clone");

        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("landing.db"), b"data").unwrap();
        // A grain's runtime socket sealed into the template (the grist
        // tool socket case) must not fail the clone of new instances.
        let _listener = std::os::unix::net::UnixListener::bind(src.join("tool.sock")).unwrap();

        clone_dir(&src, &dst).unwrap();

        assert_eq!(fs::read(dst.join("landing.db")).unwrap(), b"data");
        assert!(!dst.join("tool.sock").exists(), "socket is skipped, not cloned");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn digest_dirname_is_path_safe() {
        assert_eq!(digest_dirname("sha256:ab/cd"), "sha256-ab-cd");
    }
}
