// Per-grain log capture + the shell's log-tail endpoint.
//
// Sandstorm kept a `log` file inside each grain dir and surfaced it in
// the UI; same idea here. The supervisor already pipes every grain's
// stdout/stderr (tail_lines) — instead of dumping those lines into
// platformd's own output, they land in data/instances/<id>/log,
// timestamped and interleaved with supervisor lifecycle markers
// (`=== starting …`, `=== ready after …`, `=== exited …`, signals),
// which are what make a slow startup or a crash loop legible. The
// per-grain FILE is also the permission boundary: a grain owner reads
// their grain's log without ever touching the service log.
//
// Bounded, no DB: the file is capped; on overflow it rotates once
// (log → log.1) so the tail always survives and disk use per grain is
// ~2×LOG_CAP worst case. The shell tails it by polling
// GET /api/instances/:id/log?after=<offset> — fits the shell's
// existing poll architecture; a push channel (SSE) can replace the
// poll later without changing the capture side.

use axum::{extract::State, http::HeaderMap, http::StatusCode, response::Response};
use serde::Deserialize;
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::reqctx::{err, json, require_instance_manager};
use crate::state::AppState;

/// Rotate once past this size. Big enough for a chatty boot
/// (migrations, JVM stacks), small enough to read whole.
const LOG_CAP: u64 = 1024 * 1024;
/// With no offset, the endpoint returns at most this much tail.
const TAIL_DEFAULT: u64 = 64 * 1024;
/// Per-poll response ceiling; the client immediately re-polls with
/// the returned offset to drain the rest.
const CHUNK_MAX: u64 = 256 * 1024;

/// Append-only, rotating writer for one grain's log file. Lives in
/// InstanceState (Rc) on the supervisor's LocalSet; the stdout/stderr
/// tail tasks and the lifecycle marker sites all write through it.
pub struct GrainLog {
    path: PathBuf,
    inner: RefCell<Inner>,
    /// Poke the shell's live stream (events.rs) on every write so an
    /// open log panel updates without waiting for a poll. None in
    /// tests and headless configurations.
    notify: Option<(crate::events::EventBus, String)>,
}

struct Inner {
    file: Option<File>,
    size: u64,
}

impl GrainLog {
    /// Open (append) the grain's log under its instance dir. Never
    /// fails: a grain whose log can't be written still runs — writes
    /// degrade to a one-time tracing warning.
    pub fn open(instance_dir: &Path, notify: Option<(crate::events::EventBus, String)>) -> Self {
        let path = instance_dir.join("log");
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Self {
            path,
            inner: RefCell::new(Inner { file: None, size }),
            notify,
        }
    }

    /// One grain-authored line, tagged with its stream ("out"/"err").
    pub fn line(&self, tag: &str, text: &str) {
        self.write(&format!("{} [{tag}] {text}\n", timestamp()));
    }

    /// One supervisor lifecycle marker.
    pub fn marker(&self, text: &str) {
        self.write(&format!("{} === {text}\n", timestamp()));
    }

    fn write(&self, s: &str) {
        let mut inner = self.inner.borrow_mut();
        if inner.size + s.len() as u64 > LOG_CAP {
            // Rotate: keep exactly one previous generation.
            inner.file = None;
            let _ = std::fs::rename(&self.path, self.path.with_extension("1"));
            inner.size = 0;
        }
        if inner.file.is_none() {
            if let Some(dir) = self.path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            match OpenOptions::new().create(true).append(true).open(&self.path) {
                Ok(f) => inner.file = Some(f),
                Err(e) => {
                    tracing::warn!(path = %self.path.display(), "grain log open: {e}");
                    return;
                }
            }
        }
        if let Some(f) = inner.file.as_mut() {
            if f.write_all(s.as_bytes()).is_ok() {
                inner.size += s.len() as u64;
                drop(inner);
                if let Some((bus, id)) = &self.notify {
                    bus.send(crate::events::BusEvent::Log(id.clone()));
                }
            }
        }
    }
}

/// "MM-DD HH:MM:SS.mmm" UTC from the wall clock — no chrono dep.
/// Civil-date math per Howard Hinnant's days-from-epoch algorithm.
fn timestamp() -> String {
    let millis = crate::auth::wall_clock_millis().max(0) as u64;
    let (secs, ms) = (millis / 1000, millis % 1000);
    let days = (secs / 86_400) as i64;
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{month:02}-{day:02} {h:02}:{m:02}:{s:02}.{ms:03}")
}

#[derive(Deserialize)]
pub(crate) struct LogQuery {
    /// Byte offset from a previous poll's `next`; absent = start from
    /// the last TAIL_DEFAULT bytes.
    after: Option<u64>,
}

/// GET /api/instances/:id/log — poll-tail the grain's log.
///
/// Owner-or-admin (same gate as backup/restore). Returns
/// `{ data, next, size, reset }`: the client re-polls with
/// `?after=<next>`; `reset: true` means the offset didn't resolve
/// (rotation/truncation) and `data` restarts from the current tail.
pub(crate) async fn route_api_instance_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(instance_id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<LogQuery>,
) -> Response {
    if let Err(resp) = require_instance_manager(&state, &headers, &instance_id) {
        return resp;
    }
    // Existence check does double duty: 404 for bogus ids, and — since
    // the id is joined into a filesystem path below — only ids the
    // control plane minted ever reach the read.
    let exists = state.db.with(|c| {
        c.query_row(
            "SELECT 1 FROM app_instances WHERE id = ?1 AND deleted_at IS NULL",
            rusqlite::params![instance_id],
            |_| Ok(()),
        )
        .is_ok()
    });
    if !exists {
        return err(StatusCode::NOT_FOUND, "no such instance");
    }
    let chunk = read_log_chunk(&state, &instance_id, query.after).await;
    json(
        StatusCode::OK,
        serde_json::json!({
            "data": chunk.data,
            "next": chunk.next,
            "size": chunk.size,
            "reset": chunk.reset,
        }),
    )
}

pub(crate) struct LogChunk {
    pub data: String,
    pub next: u64,
    pub size: u64,
    pub reset: bool,
}

/// One offset-resumed read of a grain's log — the unit both transports
/// speak: the polled REST endpoint above and the SSE stream
/// (events.rs) emit exactly this shape. Callers authorize + validate
/// the instance id BEFORE this touches the filesystem.
pub(crate) async fn read_log_chunk(
    state: &AppState,
    instance_id: &str,
    after: Option<u64>,
) -> LogChunk {
    let path = state.data_dir.join("instances").join(instance_id).join("log");
    let size = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
    let (start, reset) = resolve_offset(after, size);
    let mut data = Vec::new();
    if size > start {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        // A read that races rotation (or fails outright) reports empty;
        // the next round resolves against the new file via `reset`.
        if let Ok(mut f) = tokio::fs::File::open(&path).await {
            if f.seek(std::io::SeekFrom::Start(start)).await.is_ok() {
                let want = (size - start).min(CHUNK_MAX);
                let mut limited = f.take(want);
                let _ = limited.read_to_end(&mut data).await;
            }
        }
    }
    let next = start + data.len() as u64;
    LogChunk {
        data: String::from_utf8_lossy(&data).into_owned(),
        next,
        size,
        reset,
    }
}

/// Where to start reading given the client's offset and the current
/// file size. An offset past the end means the file rotated (or was
/// truncated) since the last poll — restart from the tail and say so.
fn resolve_offset(after: Option<u64>, size: u64) -> (u64, bool) {
    match after {
        Some(a) if a <= size => (a, false),
        Some(_) => (size.saturating_sub(TAIL_DEFAULT), true),
        None => (size.saturating_sub(TAIL_DEFAULT), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_offset_tail_resume_and_reset() {
        // First poll: tail only.
        assert_eq!(resolve_offset(None, 200_000), (200_000 - TAIL_DEFAULT, false));
        assert_eq!(resolve_offset(None, 10), (0, false));
        // Resume from a live offset.
        assert_eq!(resolve_offset(Some(150), 200), (150, false));
        assert_eq!(resolve_offset(Some(200), 200), (200, false));
        // Offset past EOF = rotation: restart from tail, flag it.
        assert_eq!(resolve_offset(Some(500), 200), (0, true));
    }

    #[test]
    fn grain_log_writes_and_rotates() {
        let dir = std::env::temp_dir().join(format!("darude-glog-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = GrainLog::open(&dir, None);
        log.marker("starting (pid 42)");
        log.line("out", "hello");
        log.line("err", "uh oh");
        let text = std::fs::read_to_string(dir.join("log")).unwrap();
        assert!(text.contains("=== starting (pid 42)"), "{text}");
        assert!(text.contains("[out] hello"));
        assert!(text.contains("[err] uh oh"));
        // Every line is timestamped MM-DD HH:MM:SS.mmm.
        for l in text.lines() {
            assert!(
                l.len() > 19 && l.as_bytes()[2] == b'-' && l.as_bytes()[5] == b' ',
                "untimestamped line: {l}"
            );
        }

        // Blow past the cap: the file rotates once and keeps writing.
        let big = "x".repeat(64 * 1024);
        for _ in 0..20 {
            log.line("out", &big);
        }
        assert!(dir.join("log.1").exists(), "rotated generation kept");
        let cur = std::fs::metadata(dir.join("log")).unwrap().len();
        assert!(cur <= LOG_CAP, "current log stays under cap ({cur})");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timestamps_are_calendar_correct() {
        // wall_clock_millis is "now"; just sanity-check the shape and
        // that the algorithm produces a valid month/day.
        let ts = timestamp();
        let month: u32 = ts[0..2].parse().unwrap();
        let day: u32 = ts[3..5].parse().unwrap();
        assert!((1..=12).contains(&month), "{ts}");
        assert!((1..=31).contains(&day), "{ts}");
    }
}
