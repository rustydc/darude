// Grain backup/restore + package download (the shell's "download a
// grain" / "restore into a grain" endpoints).
//
// Sandstorm precedent: `backupGrain` zipped a grain's live data dir,
// freezing its cgroup for the duration so the bytes were consistent,
// and `restoreGrain` unpacked into a NEW grain. Darude already has
// first-class hibernation with wake-on-call, so we get a stronger
// guarantee more simply: QUIESCE the grain (graceful SIGTERM stop
// plus a supervisor maintenance hold that parks any wake until
// release — see Supervisor::begin_maintenance), pack the cold state
// dir, then release the hold. A grain that was running comes straight
// back; requests that raced the backup resume after the hold clears.
// Restore reuses the same quiesce to swap the state dir under an
// EXISTING grain in place — unlike Sandstorm, no new grain identity,
// so every capability, share, and audit row keeps pointing at the
// restored grain.
//
// Backup format: a gzipped tar with two members at the root —
//   darude-backup.json   format marker + app/grain identity (the
//                        restore endpoint refuses a backup whose app
//                        or grain template doesn't match the target)
//   state/               the grain's private state dir, verbatim
//
// Package download is the trivial cousin: tar the (immutable) app dir
// so the archive round-trips through POST /api/apps/upload. Admin-only,
// like install/upload.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::reqctx::{err, json, require_instance_manager, session_user};
use crate::state::{AppState, SupervisorCmd};
use crate::supervisor::QuiesceInfo;

/// The `kind` marker inside darude-backup.json. A restore refuses
/// anything else — feeding a random tarball (or an app package) into
/// a grain's state dir should fail loudly, not boot garbage.
const BACKUP_KIND: &str = "darude-grain-backup";
const BACKUP_FORMAT: u32 = 1;

#[derive(Deserialize)]
struct BackupMeta {
    kind: String,
    #[allow(dead_code)]
    format: Option<u32>,
    app: Option<String>,
    grain: Option<String>,
}

/// The identity columns backup/restore need from app_instances.
struct InstanceInfo {
    name: String,
    state_path: PathBuf,
    package_id: String,
}

fn instance_info(state: &AppState, instance_id: &str) -> Option<InstanceInfo> {
    state.db.with(|c| {
        c.query_row(
            "SELECT name, state_path, package_id FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![instance_id],
            |r| {
                Ok(InstanceInfo {
                    name: r.get(0)?,
                    state_path: PathBuf::from(r.get::<_, String>(1)?),
                    package_id: r.get(2)?,
                })
            },
        )
        .ok()
    })
}

/// The app dir holding exactly the version a grain runs. A workspace app's
/// directory moves on with each build, so check it still holds that release
/// rather than hand back a different version's code.
fn app_dir_for_instance(
    state: &AppState,
    instance_id: &str,
    package_id: &str,
) -> Result<PathBuf, String> {
    let release = crate::releases::for_instance(&state.db, instance_id).ok().flatten();
    let dir = match &release {
        Some(r) => r.app_dir.clone(),
        None => {
            crate::install::app_dir_for_package(&state.db, package_id).map_err(|e| e.to_string())?
        }
    };
    if !dir.is_dir() {
        return Err("package directory is gone".into());
    }
    if let Some(r) = release {
        if !crate::releases::read_candidate(&dir).is_ok_and(|c| c.digest == r.digest) {
            return Err("the version this grain runs is no longer on disk".into());
        }
    }
    Ok(dir)
}

/// Quiesce a grain through the supervisor (stop + maintenance hold).
/// Err is a ready-to-return Response.
async fn quiesce(state: &AppState, instance_id: &str) -> Result<QuiesceInfo, Response> {
    let Some(tx) = state.supervisor_tx.as_ref() else {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, "supervisor not running"));
    };
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(SupervisorCmd::QuiesceInstance {
            instance_id: instance_id.to_string(),
            respond: resp_tx,
        })
        .is_err()
    {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, "supervisor channel closed"));
    }
    match resp_rx.await {
        Ok(Ok(info)) => Ok(info),
        Ok(Err(msg)) => Err(err(StatusCode::CONFLICT, msg)),
        Err(_) => Err(err(StatusCode::INTERNAL_SERVER_ERROR, "supervisor dropped")),
    }
}

/// Release the maintenance hold taken by `quiesce`, waking the grain
/// again if it was running before. Must run on EVERY path after a
/// successful quiesce — an unreleased hold parks the grain forever.
fn resume(state: &AppState, instance_id: &str, restart: bool) {
    if let Some(tx) = state.supervisor_tx.as_ref() {
        let _ = tx
            .send(SupervisorCmd::ResumeInstance { instance_id: instance_id.to_string(), restart });
    }
}

/// Keep a filename to a safe charset (it lands in a Content-Disposition
/// header and on the user's disk).
fn sanitize_filename(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "grain".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Stream a finished archive to the client and reclaim its staging dir.
/// The dir is removed right after the file is opened — on unix the open
/// fd keeps the bytes readable, so nothing is left behind even if the
/// client disconnects mid-download.
async fn stream_archive(staging: &Path, archive: &Path, filename: &str) -> Response {
    let file = match tokio::fs::File::open(archive).await {
        Ok(f) => f,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(staging).await;
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("open archive: {e}"));
        }
    };
    let len = file.metadata().await.ok().map(|m| m.len());
    let _ = tokio::fs::remove_dir_all(staging).await;
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/gzip")
        .header("content-disposition", format!("attachment; filename=\"{filename}\""));
    if let Some(len) = len {
        builder = builder.header("content-length", len);
    }
    builder
        .body(Body::from_stream(tokio_util::io::ReaderStream::new(file)))
        .unwrap_or_else(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("response: {e}")))
}

/// Run tar, mapping any failure (spawn or nonzero exit) to Err(msg).
async fn run_tar(args: &[&std::ffi::OsStr]) -> Result<(), String> {
    match tokio::process::Command::new("tar").args(args).status().await {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("tar exited {s}")),
        Err(e) => Err(format!("spawn tar: {e}")),
    }
}

/// Pack an app dir into a `.app.tgz` — `.`-rooted so darude.app.yaml
/// lands at the tar root, the layout POST /api/apps/upload expects
/// back. Shared by the standalone package download and the grain
/// backup's bundled `package.app.tgz` member.
async fn pack_app_dir(app_dir: &Path, out: &Path) -> Result<(), String> {
    run_tar(&["-czf".as_ref(), out.as_os_str(), "-C".as_ref(), app_dir.as_os_str(), ".".as_ref()])
        .await
}

#[derive(Deserialize)]
pub struct BackupQuery {
    /// `?package=1` bundles the grain's app package into the archive
    /// as a `package.app.tgz` member — a self-contained export: upload
    /// the inner member through POST /api/apps/upload on another
    /// deployment, launch, then restore the grain state over it.
    package: Option<String>,
}

fn flag_set(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1") | Some("true"))
}

/// GET /api/instances/:id/backup — download the grain's packed state.
///
/// Owner-or-admin. Quiesces the grain (so the packed bytes are a clean
/// shutdown, not a mid-write snapshot), tars state/ + metadata into a
/// staging file, releases the hold (restarting the grain if it was
/// running), then streams the file. The grain is only held for the
/// pack itself, not for the client's download — and the optional
/// package member is packed BEFORE the quiesce (packages are
/// immutable), so including it doesn't lengthen the downtime.
pub async fn route_api_instance_backup(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<BackupQuery>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    let Some(info) = instance_info(&state, &instance_id) else {
        return err(StatusCode::NOT_FOUND, "no such instance");
    };
    // App/grain identity for the metadata member; best-effort (a grain
    // whose package vanished can still be backed up).
    let identity = crate::rpc::offer::read_manifest_for_instance(&state.db, &instance_id)
        .ok()
        .map(|m| (m.id, m.grain.id.clone()));

    let staging = state.data_dir.join("backups").join(uuid::Uuid::new_v4().to_string());
    if let Err(e) = tokio::fs::create_dir_all(&staging).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir staging: {e}"));
    }

    // Optional package member, packed before the grain is touched.
    // Requested-but-unpackable is an error, not a silent omission — a
    // "self-contained" backup missing its package would be a nasty
    // surprise at restore-into-a-fresh-deployment time.
    let include_package = flag_set(&query.package);
    if include_package {
        let app_dir = match app_dir_for_instance(&state, &instance_id, &info.package_id) {
            Ok(d) => d,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                return err(StatusCode::NOT_FOUND, format!("{e}; back up without ?package=1"));
            }
        };
        if let Err(e) = pack_app_dir(&app_dir, &staging.join("package.app.tgz")).await {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("pack package: {e}"));
        }
    }

    let quiesce_info = match quiesce(&state, &instance_id).await {
        Ok(q) => q,
        Err(resp) => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return resp;
        }
    };

    // Pack under the hold; ALWAYS resume afterwards.
    let packed =
        pack_grain(&instance_id, &info, identity, quiesce_info, &staging, include_package).await;
    resume(&state, &instance_id, quiesce_info.was_running);

    let archive = match packed {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&staging).await;
            return err(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
    };
    let filename = format!(
        "{}-{}.grain.tgz",
        sanitize_filename(&info.name),
        &instance_id[..8.min(instance_id.len())]
    );
    stream_archive(&staging, &archive, &filename).await
}

/// The pack itself: metadata json + `tar -czf` into the caller's
/// staging dir. Factored out so the caller can unconditionally
/// resume() around it.
async fn pack_grain(
    instance_id: &str,
    info: &InstanceInfo,
    identity: Option<(String, String)>,
    quiesce_info: QuiesceInfo,
    staging: &Path,
    include_package: bool,
) -> Result<PathBuf, String> {
    let state_dir = &info.state_path;
    // A grain that never wrote anything still has the dir from install;
    // recreate defensively so tar never fails on a missing member.
    tokio::fs::create_dir_all(state_dir).await.map_err(|e| format!("state dir: {e}"))?;
    let state_parent =
        state_dir.parent().ok_or_else(|| "state dir has no parent".to_string())?.to_path_buf();
    let state_member =
        state_dir.file_name().ok_or_else(|| "state dir has no name".to_string())?.to_os_string();

    let (app, grain) = identity.unzip();
    let meta = serde_json::json!({
        "kind": BACKUP_KIND,
        "format": BACKUP_FORMAT,
        "instance_id": instance_id,
        "name": info.name,
        "app": app,
        "grain": grain,
        "package_id": info.package_id,
        "package_included": include_package,
        "created_at": crate::auth::wall_clock_millis(),
        // false = the grain had to be SIGKILLed (or died dirty) on the
        // way down; the bytes are a crash-consistent snapshot rather
        // than a clean shutdown. Recorded, not fatal — same stance as
        // Sandstorm's freeze-and-zip.
        "clean_shutdown": quiesce_info.clean_exit,
    });
    if quiesce_info.clean_exit == Some(false) {
        tracing::warn!(%instance_id, "backup: grain did not stop cleanly; packing crash-consistent state");
    }
    let meta_path = staging.join("darude-backup.json");
    tokio::fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap_or_default())
        .await
        .map_err(|e| format!("write metadata: {e}"))?;

    let archive = staging.join("grain.tgz");
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "-czf".as_ref(),
        archive.as_os_str(),
        "-C".as_ref(),
        staging.as_os_str(),
        "darude-backup.json".as_ref(),
    ];
    if include_package {
        args.push("package.app.tgz".as_ref());
    }
    args.push("-C".as_ref());
    args.push(state_parent.as_os_str());
    args.push(state_member.as_os_str());
    run_tar(&args).await.map_err(|e| format!("pack: {e}"))?;
    Ok(archive)
}

/// POST /api/instances/:id/restore — replace the grain's state dir
/// with an uploaded backup archive (the body is the raw .tgz, same
/// no-multipart streaming convention as /api/apps/upload).
///
/// Owner-or-admin. The upload is streamed to disk and extracted+
/// validated BEFORE the grain is touched — a corrupt or mismatched
/// archive never interrupts the running grain. Then: quiesce, swap
/// the state dir (the previous state survives one restore as
/// state.pre-restore, a manual undo handle), release, and restart if
/// it was running.
pub async fn route_api_instance_restore(
    State(state): State<AppState>,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    let Some(info) = instance_info(&state, &instance_id) else {
        return err(StatusCode::NOT_FOUND, "no such instance");
    };
    let state_dir = info.state_path.clone();
    let Some(instance_dir) = state_dir.parent().map(Path::to_path_buf) else {
        return err(StatusCode::INTERNAL_SERVER_ERROR, "state dir has no parent");
    };
    let target_identity =
        crate::rpc::offer::read_manifest_for_instance(&state.db, &instance_id).ok().map(|m| {
            let gid = m.grain.id.clone();
            (m, gid)
        });

    // 1. Stream the upload to a temp tar (same pattern as app upload).
    let scratch_id = uuid::Uuid::new_v4().to_string();
    let uploads = state.data_dir.join("uploads");
    if let Err(e) = tokio::fs::create_dir_all(&uploads).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir uploads: {e}"));
    }
    let tar_path = uploads.join(format!("restore-{scratch_id}.tar"));
    {
        let mut file = match tokio::fs::File::create(&tar_path).await {
            Ok(f) => f,
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, format!("create temp: {e}")),
        };
        let mut stream = req.into_body().into_data_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => {
                    if let Err(e) = file.write_all(&b).await {
                        let _ = tokio::fs::remove_file(&tar_path).await;
                        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}"));
                    }
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tar_path).await;
                    return err(StatusCode::BAD_REQUEST, format!("read body: {e}"));
                }
            }
        }
        if let Err(e) = file.flush().await {
            let _ = tokio::fs::remove_file(&tar_path).await;
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("flush: {e}"));
        }
    }

    // 2. Extract into a scratch dir NEXT TO the state dir (same
    // filesystem, so the swap below is two renames). tar auto-detects
    // gzip; --no-same-owner for the same reason as app upload.
    let extract_dir = instance_dir.join(format!("restore-tmp-{scratch_id}"));
    let cleanup_scratch = |tar_path: PathBuf, extract_dir: PathBuf| async move {
        let _ = tokio::fs::remove_file(&tar_path).await;
        let _ = tokio::fs::remove_dir_all(&extract_dir).await;
    };
    if let Err(e) = tokio::fs::create_dir_all(&extract_dir).await {
        let _ = tokio::fs::remove_file(&tar_path).await;
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir extract: {e}"));
    }
    if let Err(e) = run_tar(&[
        "--no-same-owner".as_ref(),
        "-xf".as_ref(),
        tar_path.as_os_str(),
        "-C".as_ref(),
        extract_dir.as_os_str(),
    ])
    .await
    {
        cleanup_scratch(tar_path, extract_dir).await;
        return err(
            StatusCode::BAD_REQUEST,
            format!("extract failed (upload a .grain.tgz backup): {e}"),
        );
    }

    // 3. Validate before touching the grain.
    let meta_bytes = match tokio::fs::read(extract_dir.join("darude-backup.json")).await {
        Ok(b) => b,
        Err(_) => {
            cleanup_scratch(tar_path, extract_dir).await;
            return err(
                StatusCode::BAD_REQUEST,
                "not a darude grain backup (missing darude-backup.json)",
            );
        }
    };
    let meta: BackupMeta = match serde_json::from_slice(&meta_bytes) {
        Ok(m) => m,
        Err(e) => {
            cleanup_scratch(tar_path, extract_dir).await;
            return err(StatusCode::BAD_REQUEST, format!("bad darude-backup.json: {e}"));
        }
    };
    if meta.kind != BACKUP_KIND {
        cleanup_scratch(tar_path, extract_dir).await;
        return err(StatusCode::BAD_REQUEST, "not a darude grain backup");
    }
    let new_state = extract_dir.join("state");
    if !new_state.is_dir() {
        cleanup_scratch(tar_path, extract_dir).await;
        return err(StatusCode::BAD_REQUEST, "backup has no state/ directory");
    }
    // Same app + same grain template, or the restored bytes are for a
    // different program entirely. (Sandstorm matched on appId the same
    // way when restoring into a fresh grain.)
    if let (Some((manifest, target_grain)), Some(app)) = (&target_identity, &meta.app) {
        if app != &manifest.id {
            cleanup_scratch(tar_path, extract_dir).await;
            return err(
                StatusCode::BAD_REQUEST,
                format!("backup is of app `{app}`, but this grain runs `{}`", manifest.id),
            );
        }
        if let Some(g) = &meta.grain {
            if g != target_grain {
                cleanup_scratch(tar_path, extract_dir).await;
                return err(
                    StatusCode::BAD_REQUEST,
                    format!("backup is of grain template `{g}`, but this instance runs `{target_grain}`"),
                );
            }
        }
    }

    // 4. Quiesce, swap, release.
    let quiesce_info = match quiesce(&state, &instance_id).await {
        Ok(q) => q,
        Err(resp) => {
            cleanup_scratch(tar_path, extract_dir).await;
            return resp;
        }
    };
    let swap = swap_state_dir(&state_dir, &new_state, &instance_dir).await;
    resume(&state, &instance_id, quiesce_info.was_running);
    cleanup_scratch(tar_path, extract_dir).await;
    match swap {
        Ok(()) => json(
            StatusCode::OK,
            serde_json::json!({
                "ok": true,
                "id": instance_id,
                "restarted": quiesce_info.was_running,
            }),
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("restore swap: {e}")),
    }
}

/// Replace `state_dir` with `new_state` in two renames, keeping the
/// displaced dir as `state.pre-restore` (one-slot undo handle; the
/// next restore replaces it). Rolls the old dir back if the second
/// rename fails, so the grain is never left with no state dir at all.
async fn swap_state_dir(
    state_dir: &Path,
    new_state: &Path,
    instance_dir: &Path,
) -> Result<(), String> {
    let pre = instance_dir.join("state.pre-restore");
    let _ = tokio::fs::remove_dir_all(&pre).await;
    let had_old = state_dir.exists();
    if had_old {
        tokio::fs::rename(state_dir, &pre)
            .await
            .map_err(|e| format!("set aside old state: {e}"))?;
    }
    if let Err(e) = tokio::fs::rename(new_state, state_dir).await {
        if had_old {
            let _ = tokio::fs::rename(&pre, state_dir).await;
        }
        return Err(format!("move restored state in: {e}"));
    }
    Ok(())
}

/// GET /api/instances/:id/package — download the app package a grain
/// runs, as its own .app.tgz alongside the grain's state backup.
///
/// Owner-or-admin on the INSTANCE (the same gate as backup/restore):
/// the authority to export the code flows from managing a grain that
/// runs it, so a non-admin owner doesn't need the admin-only catalog
/// download below. No quiesce — packages are immutable.
pub async fn route_api_instance_package(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    let Some(info) = instance_info(&state, &instance_id) else {
        return err(StatusCode::NOT_FOUND, "no such instance");
    };
    let app_dir = match app_dir_for_instance(&state, &instance_id, &info.package_id) {
        Ok(d) => d,
        Err(e) => return err(StatusCode::NOT_FOUND, e),
    };
    let app_id =
        crate::rpc::offer::read_manifest_for_instance(&state.db, &instance_id).ok().map(|m| m.id);

    let staging = state.data_dir.join("backups").join(uuid::Uuid::new_v4().to_string());
    if let Err(e) = tokio::fs::create_dir_all(&staging).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir staging: {e}"));
    }
    let archive = staging.join("package.tgz");
    if let Err(e) = pack_app_dir(&app_dir, &archive).await {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("pack package: {e}"));
    }
    let filename = format!(
        "{}-{}.app.tgz",
        sanitize_filename(app_id.as_deref().unwrap_or("package")),
        &info.package_id[..8.min(info.package_id.len())]
    );
    stream_archive(&staging, &archive, &filename).await
}

/// GET /api/apps/:package_id/download — download an installed app
/// package as a .tgz of its app dir. Admin-only (matches install/
/// upload); the archive round-trips through POST /api/apps/upload.
pub async fn route_api_package_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(package_id): axum::extract::Path<String>,
) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let app_dir = match crate::install::app_dir_for_package(&state.db, &package_id) {
        Ok(d) => d,
        Err(_) => return err(StatusCode::NOT_FOUND, "no such package"),
    };
    if !app_dir.is_dir() {
        return err(StatusCode::NOT_FOUND, "package directory is gone");
    }
    // Manifest id for a friendly filename; fall back to the package id.
    let app_id: Option<String> = state.db.with(|c| {
        c.query_row(
            "SELECT manifest_json FROM app_packages WHERE id = ?1",
            rusqlite::params![package_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|mj| serde_json::from_str::<serde_json::Value>(&mj).ok())
        .and_then(|v| v.get("id").and_then(|s| s.as_str()).map(str::to_string))
    });

    let staging = state.data_dir.join("backups").join(uuid::Uuid::new_v4().to_string());
    if let Err(e) = tokio::fs::create_dir_all(&staging).await {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir staging: {e}"));
    }
    let archive = staging.join("package.tgz");
    if let Err(e) = pack_app_dir(&app_dir, &archive).await {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("pack package: {e}"));
    }
    let filename = format!(
        "{}-{}.app.tgz",
        sanitize_filename(app_id.as_deref().unwrap_or("package")),
        &package_id[..8.min(package_id.len())]
    );
    stream_archive(&staging, &archive, &filename).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_are_sanitized() {
        assert_eq!(sanitize_filename("My Notes (v2)!"), "My-Notes--v2");
        assert_eq!(sanitize_filename("../../etc"), "..-..-etc");
        assert_eq!(sanitize_filename(""), "grain");
        assert_eq!(sanitize_filename("---"), "grain");
        assert_eq!(sanitize_filename("ok_name-1.2"), "ok_name-1.2");
    }

    #[test]
    fn backup_meta_rejects_wrong_kind() {
        let m: BackupMeta = serde_json::from_str(r#"{"kind":"something-else"}"#).unwrap();
        assert_ne!(m.kind, BACKUP_KIND);
        let m: BackupMeta = serde_json::from_str(
            r#"{"kind":"darude-grain-backup","format":1,"app":"notes","grain":"main"}"#,
        )
        .unwrap();
        assert_eq!(m.kind, BACKUP_KIND);
        assert_eq!(m.app.as_deref(), Some("notes"));
        assert_eq!(m.grain.as_deref(), Some("main"));
    }

    #[tokio::test]
    async fn swap_state_dir_keeps_pre_restore_and_rolls_back() {
        let tmp = std::env::temp_dir().join(format!("darude-swaptest-{}", uuid::Uuid::new_v4()));
        let inst = tmp.join("inst");
        let state_dir = inst.join("state");
        let new_state = inst.join("restore-tmp/state");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("old.txt"), "old").unwrap();
        std::fs::create_dir_all(&new_state).unwrap();
        std::fs::write(new_state.join("new.txt"), "new").unwrap();

        swap_state_dir(&state_dir, &new_state, &inst).await.unwrap();
        assert!(state_dir.join("new.txt").exists());
        assert!(inst.join("state.pre-restore/old.txt").exists());
        assert!(!new_state.exists());

        // Failure of the second rename (source gone) rolls the old
        // state back into place.
        let missing = inst.join("nope/state");
        let r = swap_state_dir(&state_dir, &missing, &inst).await;
        assert!(r.is_err());
        assert!(state_dir.join("new.txt").exists(), "rolled back");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
