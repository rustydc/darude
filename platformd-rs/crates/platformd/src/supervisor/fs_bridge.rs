// In-process host-side FUSE bridge for grain-served fs.v1 mounts
// (docs/fs-caps.md). The FUSE spikes settled the architecture: run the
// FUSE client HOST-SIDE (here, in platformd, which is privileged) and
// expose the mountpoint to the consumer via a gofer bind mount, so a
// gVisor consumer gets ordinary file semantics (mmap included) without
// the in-sandbox FUSE gaps.
//
// Threading — the crux. capnp-rpc is single-threaded + !Send and lives
// on platformd's LocalSet; fuser calls Filesystem methods synchronously
// on its OWN worker thread. So each FUSE op is shipped over a channel to
// a LocalSet task that owns the fs.v1 client, and the FUSE callback
// blocks on a sync reply. The client is typically a wake-on-call
// caretaker, so each op transparently wakes a hibernated provider.
//
// Addressing: FUSE is inode-based, fs.v1 is path-based — an inode<->path
// table, minted on lookup/readdir, root inode 1 = the fs.v1 root "".
//
// Read: lookup/getattr/readdir/read → stat/list/readFile.
// Write: FUSE's byte-oriented model over fs.v1's whole-file primitives
// — create/open mints a per-handle buffer, writes coalesce into it, and
// release flushes it as one writeFile; mkdir/unlink/rmdir/rename map
// straight through. rename also re-prefixes the inode↔path table (the
// kernel keeps addressing a moved entry by its old, inode-preserved ino).
// The mount's rw/ro mode follows the grant's `write` right.
//
// Teardown invariant: shut a mount down only AFTER the consumer sandbox
// (the FUSE client) is gone — the reap task, which fires on child exit.
// Then the fuser worker is idle in the kernel device read, so unmount +
// thread-join completes promptly and can't deadlock on an in-flight op
// waiting for this same LocalSet.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::mpsc::Sender as SyncSender;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};
use darude_wire::fs_v1_capnp::fs_v1;
use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow,
};
use tokio::sync::mpsc::UnboundedSender;

const TTL: Duration = Duration::from_secs(1);

struct AttrData {
    size: u64,
    is_dir: bool,
    mtime_ms: u64,
}
struct EntryData {
    name: String,
    is_dir: bool,
}

enum Cmd {
    Stat { path: String, reply: SyncSender<Result<AttrData, i32>> },
    List { path: String, reply: SyncSender<Result<Vec<EntryData>, i32>> },
    Read { path: String, offset: u64, size: u32, reply: SyncSender<Result<Vec<u8>, i32>> },
    // --- write plane (docs/fs-caps.md): mapped onto fs.v1's whole-file
    // primitives. FUSE's partial write(offset, data) is coalesced in a
    // per-handle buffer and flushed as one writeFile on release (below).
    WriteFile { path: String, data: Vec<u8>, reply: SyncSender<Result<(), i32>> },
    Mkdir { path: String, reply: SyncSender<Result<(), i32>> },
    Remove { path: String, recursive: bool, reply: SyncSender<Result<(), i32>> },
    Rename { from: String, to: String, reply: SyncSender<Result<(), i32>> },
}

/// Splice `data` into `buf` at `offset`, zero-extending if the write
/// starts past the current end (a sparse write). The pure core of the
/// bridge's write buffering — fs.v1 has no partial-write primitive, so
/// FUSE writes accumulate here and flush as one whole-file writeFile.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_at(buf: &mut Vec<u8>, offset: usize, data: &[u8]) {
    let end = offset + data.len();
    if buf.len() < end {
        buf.resize(end, 0);
    }
    buf[offset..end].copy_from_slice(data);
}

/// An open writable file: its path and the coalescing buffer. `loaded`
/// tracks whether `buf` yet reflects the file's current bytes (a
/// modify-in-place open loads lazily on the first write; a create/trunc
/// starts empty-and-loaded). `dirty` gates the flush.
struct WriteHandle {
    path: String,
    buf: Vec<u8>,
    loaded: bool,
    dirty: bool,
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn mkattr(ino: u64, a: &AttrData) -> FileAttr {
    let kind = if a.is_dir { FileType::Directory } else { FileType::RegularFile };
    let mtime = UNIX_EPOCH + Duration::from_millis(a.mtime_ms);
    FileAttr {
        ino,
        size: a.size,
        blocks: a.size.div_ceil(512),
        atime: mtime,
        mtime,
        ctime: mtime,
        crtime: mtime,
        kind,
        perm: if a.is_dir { 0o555 } else { 0o444 },
        nlink: if a.is_dir { 2 } else { 1 },
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

struct BridgeFs {
    ino_to_path: HashMap<u64, String>,
    path_to_ino: HashMap<String, u64>,
    next_ino: u64,
    tx: UnboundedSender<Cmd>,
    /// Open writable file handles, keyed by the fh we hand back from
    /// open/create. fh 0 is reserved for read-only opens (no buffer).
    handles: HashMap<u64, WriteHandle>,
    next_fh: u64,
}

impl BridgeFs {
    fn new(tx: UnboundedSender<Cmd>) -> Self {
        let mut ino_to_path = HashMap::new();
        let mut path_to_ino = HashMap::new();
        ino_to_path.insert(1, String::new());
        path_to_ino.insert(String::new(), 1);
        BridgeFs { ino_to_path, path_to_ino, next_ino: 2, tx, handles: HashMap::new(), next_fh: 1 }
    }
    fn ino_for(&mut self, path: &str) -> u64 {
        if let Some(&i) = self.path_to_ino.get(path) {
            return i;
        }
        let i = self.next_ino;
        self.next_ino += 1;
        self.ino_to_path.insert(i, path.to_string());
        self.path_to_ino.insert(path.to_string(), i);
        i
    }
    fn path_of(&self, ino: u64) -> Option<String> {
        self.ino_to_path.get(&ino).cloned()
    }
    /// Rewrite the inode↔path table after a rename. rename(2) preserves
    /// the inode, so the kernel keeps addressing the moved entry by its
    /// old ino — the table must follow the path or every later op on that
    /// ino targets the vanished source (a truncate/write would hit ENOENT
    /// on the provider). Re-prefixes the moved path AND, for a directory
    /// move, every descendant path already minted under it. Also drops any
    /// stale mapping sitting on the destination (an overwritten target).
    fn remap_path(&mut self, from: &str, to: &str) {
        let from_slash = format!("{from}/");
        let moves: Vec<(u64, String)> = self
            .ino_to_path
            .iter()
            .filter_map(|(&ino, p)| {
                if p == from {
                    Some((ino, to.to_string()))
                } else {
                    p.strip_prefix(&from_slash).map(|rest| (ino, format!("{to}/{rest}")))
                }
            })
            .collect();
        for (ino, new_path) in moves {
            if let Some(old) = self.ino_to_path.insert(ino, new_path.clone()) {
                self.path_to_ino.remove(&old);
            }
            // A pre-existing ino for the destination path is now shadowed;
            // let this ino own it (the kernel will forget the old one).
            self.path_to_ino.insert(new_path, ino);
        }
    }
    fn stat_call(&self, path: String) -> Result<AttrData, i32> {
        let (r, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::Stat { path, reply: r }).is_err() {
            return Err(libc::EIO);
        }
        rx.recv().unwrap_or(Err(libc::EIO))
    }
    fn list_call(&self, path: String) -> Result<Vec<EntryData>, i32> {
        let (r, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::List { path, reply: r }).is_err() {
            return Err(libc::EIO);
        }
        rx.recv().unwrap_or(Err(libc::EIO))
    }
    fn read_call(&self, path: String, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let (r, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::Read { path, offset, size, reply: r }).is_err() {
            return Err(libc::EIO);
        }
        rx.recv().unwrap_or(Err(libc::EIO))
    }
    fn write_file_call(&self, path: String, data: Vec<u8>) -> Result<(), i32> {
        let (r, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::WriteFile { path, data, reply: r }).is_err() {
            return Err(libc::EIO);
        }
        rx.recv().unwrap_or(Err(libc::EIO))
    }
    fn mkdir_call(&self, path: String) -> Result<(), i32> {
        let (r, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::Mkdir { path, reply: r }).is_err() {
            return Err(libc::EIO);
        }
        rx.recv().unwrap_or(Err(libc::EIO))
    }
    fn remove_call(&self, path: String, recursive: bool) -> Result<(), i32> {
        let (r, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::Remove { path, recursive, reply: r }).is_err() {
            return Err(libc::EIO);
        }
        rx.recv().unwrap_or(Err(libc::EIO))
    }
    fn rename_call(&self, from: String, to: String) -> Result<(), i32> {
        let (r, rx) = std::sync::mpsc::channel();
        if self.tx.send(Cmd::Rename { from, to, reply: r }).is_err() {
            return Err(libc::EIO);
        }
        rx.recv().unwrap_or(Err(libc::EIO))
    }

    /// Flush an open handle's buffer to the provider as one whole-file
    /// writeFile, if it's dirty. Clears the dirty flag on success. The
    /// single fs.v1 mutation a burst of FUSE writes collapses into.
    fn flush_handle(&mut self, fh: u64) -> Result<(), i32> {
        let Some(h) = self.handles.get(&fh) else { return Ok(()) };
        if !h.dirty {
            return Ok(());
        }
        let (path, data) = (h.path.clone(), h.buf.clone());
        self.write_file_call(path, data)?;
        if let Some(h) = self.handles.get_mut(&fh) {
            h.dirty = false;
        }
        Ok(())
    }

    /// Ensure a write handle's buffer holds the file's current bytes
    /// before a partial (offset > 0 / modify-in-place) write. A
    /// create/trunc handle is already `loaded` empty; this lazy-loads an
    /// opened-for-modify file with one readFile (bounded by the RPC
    /// 16 MiB frame, the same ceiling writeFile has).
    fn ensure_loaded(&mut self, fh: u64) -> Result<(), i32> {
        let Some(h) = self.handles.get(&fh) else { return Err(libc::EBADF) };
        if h.loaded {
            return Ok(());
        }
        let path = h.path.clone();
        let cur = self.read_call(path, 0, u32::MAX)?;
        if let Some(h) = self.handles.get_mut(&fh) {
            h.buf = cur;
            h.loaded = true;
        }
        Ok(())
    }
}

impl Filesystem for BridgeFs {
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(parent_path) = self.path_of(parent) else { return reply.error(libc::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(libc::ENOENT) };
        let child = join(&parent_path, name);
        // A just-created, not-yet-flushed child resolves from its open
        // buffer (it isn't on the provider until release flushes it).
        let buffered_len =
            self.handles.values().find(|h| h.path == child && h.loaded).map(|h| h.buf.len() as u64);
        if let Some(size) = buffered_len {
            let ino = self.ino_for(&child);
            let a = AttrData { size, is_dir: false, mtime_ms: now_ms() };
            return reply.entry(&TTL, &mkattr(ino, &a), 0);
        }
        match self.stat_call(child.clone()) {
            Ok(a) => {
                let ino = self.ino_for(&child);
                reply.entry(&TTL, &mkattr(ino, &a), 0);
            }
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&mut self, _req: &Request, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let Some(path) = self.path_of(ino) else { return reply.error(libc::ENOENT) };
        // A file open for write that hasn't flushed yet won't stat on
        // the provider (a fresh create) or would stat stale (a modify);
        // prefer the live buffer size while we hold a loaded handle for
        // this path, so create→write→stat sees the bytes just written.
        if let Some(h) = self.handles.values().find(|h| h.path == path && h.loaded) {
            let a = AttrData { size: h.buf.len() as u64, is_dir: false, mtime_ms: now_ms() };
            return reply.attr(&TTL, &mkattr(ino, &a));
        }
        match self.stat_call(path) {
            Ok(a) => reply.attr(&TTL, &mkattr(ino, &a)),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyData,
    ) {
        let Some(path) = self.path_of(ino) else { return reply.error(libc::ENOENT) };
        match self.read_call(path, offset.max(0) as u64, size) {
            Ok(bytes) => reply.data(&bytes),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let Some(path) = self.path_of(ino) else { return reply.error(libc::ENOENT) };
        let entries = match self.list_call(path.clone()) {
            Ok(e) => e,
            Err(e) => return reply.error(e),
        };
        let mut rows: Vec<(u64, FileType, String)> =
            vec![(ino, FileType::Directory, ".".into()), (ino, FileType::Directory, "..".into())];
        for e in &entries {
            let child = join(&path, &e.name);
            let cino = self.ino_for(&child);
            let kind = if e.is_dir { FileType::Directory } else { FileType::RegularFile };
            rows.push((cino, kind, e.name.clone()));
        }
        for (i, (cino, kind, name)) in rows.into_iter().enumerate().skip(offset as usize) {
            if reply.add(cino, (i + 1) as i64, kind, &name) {
                break;
            }
        }
        reply.ok();
    }

    // === write plane ===================================================
    // FUSE's byte-oriented write model over fs.v1's whole-file
    // primitives: a create/open mints a WriteHandle, writes coalesce
    // into its buffer, and release flushes it as one writeFile. Only
    // reached on a read-write mount (a read-only mount is rejected by
    // the kernel before the op arrives), so these need no rights check
    // of their own — the mount option IS the enforcement.

    fn open(&mut self, _req: &Request, ino: u64, flags: i32, reply: ReplyOpen) {
        let write = flags & (libc::O_WRONLY | libc::O_RDWR) != 0;
        if !write {
            // Read-only open: fh 0, no buffer (read() goes to the provider).
            return reply.opened(0, 0);
        }
        let Some(path) = self.path_of(ino) else { return reply.error(libc::ENOENT) };
        // O_TRUNC starts empty-and-loaded (and dirty, so a truncate that
        // writes nothing still lands an empty file); otherwise load lazily
        // on the first write to preserve the existing bytes.
        let trunc = flags & libc::O_TRUNC != 0;
        let fh = self.next_fh;
        self.next_fh += 1;
        self.handles.insert(fh, WriteHandle { path, buf: Vec::new(), loaded: trunc, dirty: trunc });
        reply.opened(fh, 0);
    }

    fn create(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let Some(parent_path) = self.path_of(parent) else { return reply.error(libc::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(libc::EINVAL) };
        let path = join(&parent_path, name);
        let ino = self.ino_for(&path);
        let fh = self.next_fh;
        self.next_fh += 1;
        // A fresh file: empty, loaded, dirty (so close writes it even if
        // nothing was written — `touch` semantics).
        self.handles.insert(fh, WriteHandle { path, buf: Vec::new(), loaded: true, dirty: true });
        let a = AttrData { size: 0, is_dir: false, mtime_ms: now_ms() };
        reply.created(&TTL, &mkattr(ino, &a), 0, fh, 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &mut self,
        _req: &Request,
        _ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock: Option<u64>,
        reply: ReplyWrite,
    ) {
        if !self.handles.contains_key(&fh) {
            return reply.error(libc::EBADF);
        }
        if let Err(e) = self.ensure_loaded(fh) {
            return reply.error(e);
        }
        let n = data.len();
        if let Some(h) = self.handles.get_mut(&fh) {
            write_at(&mut h.buf, offset.max(0) as usize, data);
            h.dirty = true;
        }
        reply.written(n as u32);
    }

    fn flush(&mut self, _req: &Request, _ino: u64, fh: u64, _lock_owner: u64, reply: ReplyEmpty) {
        match self.flush_handle(fh) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn fsync(&mut self, _req: &Request, _ino: u64, fh: u64, _datasync: bool, reply: ReplyEmpty) {
        match self.flush_handle(fh) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn release(
        &mut self,
        _req: &Request,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let r = self.flush_handle(fh);
        self.handles.remove(&fh);
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &mut self,
        _req: &Request,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<std::time::SystemTime>,
        fh: Option<u64>,
        _crtime: Option<std::time::SystemTime>,
        _chgtime: Option<std::time::SystemTime>,
        _bkuptime: Option<std::time::SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let Some(path) = self.path_of(ino) else { return reply.error(libc::ENOENT) };
        // The only attribute fs.v1 can honor is size (truncate). mode /
        // times have no fs.v1 primitive, so we accept-and-ignore them
        // (returning the current attrs) rather than fail a chmod/utimens
        // that follows a write — the file's bytes are the contract.
        if let Some(new_size) = size {
            if let Some(fh) = fh.filter(|fh| self.handles.contains_key(fh)) {
                // ftruncate on an open handle: resize its buffer.
                if let Err(e) = self.ensure_loaded(fh) {
                    return reply.error(e);
                }
                if let Some(h) = self.handles.get_mut(&fh) {
                    h.buf.resize(new_size as usize, 0);
                    h.dirty = true;
                    let a =
                        AttrData { size: h.buf.len() as u64, is_dir: false, mtime_ms: now_ms() };
                    return reply.attr(&TTL, &mkattr(ino, &a));
                }
            }
            // truncate(path, size) with no open handle: read-resize-write
            // in one shot.
            let mut buf = match self.read_call(path.clone(), 0, u32::MAX) {
                Ok(b) => b,
                Err(e) => return reply.error(e),
            };
            buf.resize(new_size as usize, 0);
            if let Err(e) = self.write_file_call(path, buf) {
                return reply.error(e);
            }
            let a = AttrData { size: new_size, is_dir: false, mtime_ms: now_ms() };
            return reply.attr(&TTL, &mkattr(ino, &a));
        }
        // No size change: reflect current provider state (best-effort),
        // or a live buffer if one is open.
        if let Some(h) = self.handles.values().find(|h| h.path == path && h.loaded) {
            let a = AttrData { size: h.buf.len() as u64, is_dir: false, mtime_ms: now_ms() };
            return reply.attr(&TTL, &mkattr(ino, &a));
        }
        match self.stat_call(path) {
            Ok(a) => reply.attr(&TTL, &mkattr(ino, &a)),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let Some(parent_path) = self.path_of(parent) else { return reply.error(libc::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(libc::EINVAL) };
        let path = join(&parent_path, name);
        if let Err(e) = self.mkdir_call(path.clone()) {
            return reply.error(e);
        }
        let ino = self.ino_for(&path);
        let a = AttrData { size: 0, is_dir: true, mtime_ms: now_ms() };
        reply.entry(&TTL, &mkattr(ino, &a), 0);
    }

    fn unlink(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(parent_path) = self.path_of(parent) else { return reply.error(libc::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(libc::EINVAL) };
        match self.remove_call(join(&parent_path, name), false) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(parent_path) = self.path_of(parent) else { return reply.error(libc::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(libc::EINVAL) };
        // Non-recursive: rmdir(2) requires an empty dir, and fs.v1's
        // remove without `recursive` errors on a non-empty one — same
        // contract.
        match self.remove_call(join(&parent_path, name), false) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &mut self,
        _req: &Request,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let (Some(pp), Some(np)) = (self.path_of(parent), self.path_of(newparent)) else {
            return reply.error(libc::ENOENT);
        };
        let (Some(name), Some(newname)) = (name.to_str(), newname.to_str()) else {
            return reply.error(libc::EINVAL);
        };
        let (from, to) = (join(&pp, name), join(&np, newname));
        match self.rename_call(from.clone(), to.clone()) {
            Ok(()) => {
                self.remap_path(&from, &to);
                reply.ok();
            }
            Err(e) => reply.error(e),
        }
    }
}

/// A live host-side FUSE mount serving a provider's fs.v1. Holding it
/// keeps the mount up; dropping it unmounts (and ends the servicing
/// task). Store one per grain-served `mount:` slot on the consumer's
/// InstanceState; drop them in the reap task after the sandbox exits.
pub struct FsBridgeHandle {
    /// None after shutdown. Dropping it unmounts + joins the fuser
    /// worker thread.
    session: Option<fuser::BackgroundSession>,
    task: tokio::task::JoinHandle<()>,
    pub mountpoint: PathBuf,
}

impl FsBridgeHandle {
    /// The mountpoint's parent must be created by the caller (under the
    /// consumer's run dir).
    pub fn mountpoint(&self) -> &std::path::Path {
        &self.mountpoint
    }
}

impl Drop for FsBridgeHandle {
    fn drop(&mut self) {
        // Unmount (drops the session → fuser umount + worker join) then
        // end the servicing task; its channel closes anyway once BridgeFs
        // drops. Safe here because teardown happens after the sandbox is
        // gone (reap task), so no FUSE op is in flight to deadlock on.
        self.session.take();
        self.task.abort();
    }
}

/// Mount a provider's `fs.v1` at `mountpoint` (created if absent).
/// `writable` picks the mount's rw/ro mode (from the grant's `write`
/// right; docs/fs-caps.md). Must be called from within platformd's
/// LocalSet (it spawn_local's the servicing task). The fuser session
/// runs on its own worker thread and bridges here via a channel.
pub fn mount(client: fs_v1::Client, mountpoint: PathBuf, writable: bool) -> Result<FsBridgeHandle> {
    std::fs::create_dir_all(&mountpoint)
        .with_context(|| format!("fs-bridge: mkdir {}", mountpoint.display()))?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();

    // The servicing task owns the fs.v1 client and translates each FUSE
    // op into a capnp call. Spawned before the mount so it's ready when
    // the first op (the mount-time root getattr) arrives.
    let task = tokio::task::spawn_local(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                Cmd::Stat { path, reply } => {
                    let mut req = client.stat_request();
                    req.get().set_path(&path);
                    let out = match req.send().promise.await {
                        Ok(r) => match r.get().and_then(|r| r.get_entry()) {
                            Ok(e) => {
                                let is_dir =
                                    e.get_kind().ok().and_then(|k| k.to_str().ok()) == Some("dir");
                                Ok(AttrData {
                                    size: e.get_size_bytes(),
                                    is_dir,
                                    mtime_ms: e.get_modified_ms(),
                                })
                            }
                            Err(_) => Err(libc::EIO),
                        },
                        Err(_) => Err(libc::ENOENT),
                    };
                    let _ = reply.send(out);
                }
                Cmd::List { path, reply } => {
                    let mut req = client.list_request();
                    {
                        let mut p = req.get();
                        p.set_path(&path);
                        p.set_page_size(0);
                        p.set_page_token("");
                    }
                    let out = match req.send().promise.await {
                        Ok(r) => match r.get().and_then(|r| r.get_entries()) {
                            Ok(entries) => {
                                let mut out = Vec::new();
                                for e in entries.iter() {
                                    let name = e
                                        .get_name()
                                        .ok()
                                        .and_then(|n| n.to_str().ok())
                                        .unwrap_or("")
                                        .to_string();
                                    let is_dir = e.get_kind().ok().and_then(|k| k.to_str().ok())
                                        == Some("dir");
                                    if !name.is_empty() {
                                        out.push(EntryData { name, is_dir });
                                    }
                                }
                                Ok(out)
                            }
                            Err(_) => Err(libc::EIO),
                        },
                        Err(_) => Err(libc::EIO),
                    };
                    let _ = reply.send(out);
                }
                Cmd::Read { path, offset, size, reply } => {
                    let mut req = client.read_file_request();
                    {
                        let mut p = req.get();
                        p.set_path(&path);
                        p.set_offset(offset);
                        p.set_limit(size);
                    }
                    let out = match req.send().promise.await {
                        Ok(r) => {
                            match r.get().and_then(|r| r.get_blob()).and_then(|b| b.get_data()) {
                                Ok(data) => Ok(data.to_vec()),
                                Err(_) => Err(libc::EIO),
                            }
                        }
                        Err(_) => Err(libc::EIO),
                    };
                    let _ = reply.send(out);
                }
                Cmd::WriteFile { path, data, reply } => {
                    let mut req = client.write_file_request();
                    {
                        let mut p = req.get();
                        p.set_path(&path);
                        p.init_blob().set_data(&data);
                    }
                    let out = match req.send().promise.await {
                        Ok(_) => Ok(()),
                        // A provider write failure is most often a rights
                        // block (ro grant) — EACCES is the honest errno.
                        Err(_) => Err(libc::EACCES),
                    };
                    let _ = reply.send(out);
                }
                Cmd::Mkdir { path, reply } => {
                    let mut req = client.mkdir_request();
                    req.get().set_path(&path);
                    let out = match req.send().promise.await {
                        Ok(_) => Ok(()),
                        Err(_) => Err(libc::EACCES),
                    };
                    let _ = reply.send(out);
                }
                Cmd::Remove { path, recursive, reply } => {
                    let mut req = client.remove_request();
                    {
                        let mut p = req.get();
                        p.set_path(&path);
                        p.set_recursive(recursive);
                    }
                    let out = match req.send().promise.await {
                        Ok(_) => Ok(()),
                        Err(_) => Err(libc::EACCES),
                    };
                    let _ = reply.send(out);
                }
                Cmd::Rename { from, to, reply } => {
                    let mut req = client.rename_request();
                    {
                        let mut p = req.get();
                        p.set_from(&from);
                        p.set_to(&to);
                    }
                    let out = match req.send().promise.await {
                        Ok(_) => Ok(()),
                        Err(_) => Err(libc::EACCES),
                    };
                    let _ = reply.send(out);
                }
            }
        }
    });

    // A writable mount omits MountOption::RO so the kernel lets write
    // ops through to us; a read-only one keeps RO, and the kernel
    // rejects writes before they ever reach the bridge (belt to the
    // grant's braces — the bind is also ro).
    let opts = if writable { vec![] } else { vec![MountOption::RO] };
    let session = fuser::spawn_mount2(BridgeFs::new(tx), &mountpoint, &opts)
        .with_context(|| format!("fs-bridge: mount {}", mountpoint.display()))?;
    tracing::info!(mnt = %mountpoint.display(), writable, "fs-bridge: mounted");

    Ok(FsBridgeHandle { session: Some(session), task, mountpoint })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    // The write-buffer splice — the pure core of the write plane, so it
    // unit-tests without /dev/fuse. Covers the shapes a FUSE write burst
    // produces before it flushes as one whole-file writeFile.
    #[test]
    fn write_at_covers_append_overwrite_and_sparse() {
        // Sequential append from empty (the editor "write whole file" path).
        let mut b = Vec::new();
        write_at(&mut b, 0, b"hello ");
        write_at(&mut b, 6, b"world");
        assert_eq!(b, b"hello world");

        // Overwrite in the middle, no growth.
        write_at(&mut b, 6, b"WORLD");
        assert_eq!(b, b"hello WORLD");

        // Overwrite past the end grows the buffer.
        write_at(&mut b, 9, b"LD!!");
        assert_eq!(b, b"hello WORLD!!");

        // A sparse write (offset beyond the current end) zero-fills the gap.
        let mut s = b"ab".to_vec();
        write_at(&mut s, 5, b"cd");
        assert_eq!(s, vec![b'a', b'b', 0, 0, 0, b'c', b'd']);

        // Truncate is just a resize (what setattr(size) does to the buffer).
        let mut t = b"abcdef".to_vec();
        t.resize(3, 0);
        assert_eq!(t, b"abc");
        t.resize(5, 0);
        assert_eq!(t, vec![b'a', b'b', b'c', 0, 0]);
    }

    // The rename inode-table remap — the fix for "rename preserves the
    // inode, so the kernel keeps addressing the moved entry by its old
    // ino." Without it a truncate/write after a rename targets the
    // vanished source path (found live via the write-plane e2e). Pure:
    // no FUSE, so CI runs it.
    #[test]
    fn remap_path_follows_a_rename_including_descendants() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
        let mut fs = BridgeFs::new(tx);
        // Mint inos the way lookup/create would.
        let f = fs.ino_for("note.txt");
        let d = fs.ino_for("d");
        let child = fs.ino_for("dir/child.txt");
        let dir = fs.ino_for("dir");

        // Move a file: its ino now resolves to the new path, the old path
        // is gone from the forward map.
        fs.remap_path("note.txt", "d/note.txt");
        assert_eq!(fs.path_of(f).as_deref(), Some("d/note.txt"));
        assert_eq!(fs.ino_for("d/note.txt"), f, "new path resolves to the same ino");
        assert!(!fs.path_to_ino.contains_key("note.txt"), "old path purged");
        assert_eq!(fs.path_of(d).as_deref(), Some("d"), "unrelated ino untouched");

        // Move a directory: the dir AND every descendant re-prefix.
        fs.remap_path("dir", "moved");
        assert_eq!(fs.path_of(dir).as_deref(), Some("moved"));
        assert_eq!(fs.path_of(child).as_deref(), Some("moved/child.txt"));
        assert!(!fs.path_to_ino.contains_key("dir/child.txt"));
    }

    // Mount the REAL production bridge over a real in-process fs.v1
    // server (VolumeFsImpl over a temp dir) and read/list through the
    // FUSE mountpoint. Proves the bridge translation + threading end to
    // end without a grain, a sidecar, or gVisor. #[ignore]d because it
    // needs root + /dev/fuse (CI lacks them); run manually:
    //   cargo test -p darude-platformd fs_bridge_mounts_real_fs_v1 -- --ignored --nocapture
    #[test]
    #[ignore]
    fn fs_bridge_mounts_real_fs_v1() {
        use darude_broker::{Broker, Db, GrantParams};

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            // A VolumeFsImpl over a temp volume dir with content.
            let base = std::env::temp_dir().join(format!("fsb-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let data_dir = base.join("data");
            let mnt = base.join("mnt");
            let db = Db::memory().unwrap();
            let broker = Arc::new(Broker::new(db.clone()).unwrap());
            db.with(|c| {
                c.execute("INSERT INTO objects (id,type,name,created_at) VALUES ('alice','user','alice',0)", []).unwrap();
                c.execute("INSERT INTO users (id,handle,display_name,is_admin,created_at) VALUES ('alice','alice','A',0,0)", []).unwrap();
            });
            let alice = crate::users::get_user_by_id(&db, "alice").unwrap().unwrap();
            let vol = crate::volumes::create_volume(&broker, &db, &alice, "media", &data_dir).unwrap();
            let root = crate::volumes::volume_dir(&data_dir, &vol.id);
            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::write(root.join("hello.txt"), b"hello via fuse\n").unwrap();
            std::fs::write(root.join("sub/nested.txt"), b"nested").unwrap();
            let cap = broker.grant_capability(&GrantParams {
                subject_id: "alice".into(), object_id: vol.id.clone(),
                rights: vec!["read".into()], parent_id: Some(vol.owner_cap.clone()),
                logical: None, display_tag: None, offerer_username: None,
                offer_label: None, offer_interface: Some("fs.v1".into()),
            }).unwrap();
            let client: fs_v1::Client = capnp_rpc::new_client(crate::rpc::volume::VolumeFsImpl {
                db: db.clone(), broker: broker.clone(), root,
                volume_id: vol.id.clone(), authority_cap_id: cap, watch_reg: None,
            });

            let handle = mount(client, mnt.clone(), false).unwrap();

            // Read + list through the mount on a blocking thread (the
            // LocalSet must stay free to service the FUSE ops).
            let mnt2 = mnt.clone();
            let (body, names) = tokio::task::spawn_blocking(move || {
                let body = std::fs::read(mnt2.join("hello.txt")).unwrap();
                let mut names: Vec<String> = std::fs::read_dir(&mnt2).unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
                names.sort();
                let nested = std::fs::read(mnt2.join("sub/nested.txt")).unwrap();
                assert_eq!(nested, b"nested");
                (body, names)
            }).await.unwrap();

            assert_eq!(body, b"hello via fuse\n");
            assert_eq!(names, vec!["hello.txt".to_string(), "sub".to_string()]);

            drop(handle);
            let _ = std::fs::remove_dir_all(&base);
        });
    }

    // The WRITE plane end to end: mount a rw bridge over a real
    // VolumeFsImpl and drive create/write/close, mkdir, rename, and
    // unlink through the FUSE mountpoint — each landing as the matching
    // fs.v1 mutation on the backing volume dir. Same root+/dev/fuse
    // requirement, so #[ignore]d; run:
    //   cargo test -p darude-platformd fs_bridge_write_plane -- --ignored --nocapture
    #[test]
    #[ignore]
    fn fs_bridge_write_plane() {
        use darude_broker::{Broker, Db, GrantParams};

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let base = std::env::temp_dir().join(format!("fsbw-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let data_dir = base.join("data");
            let mnt = base.join("mnt");
            let db = Db::memory().unwrap();
            let broker = Arc::new(Broker::new(db.clone()).unwrap());
            db.with(|c| {
                c.execute("INSERT INTO objects (id,type,name,created_at) VALUES ('alice','user','alice',0)", []).unwrap();
                c.execute("INSERT INTO users (id,handle,display_name,is_admin,created_at) VALUES ('alice','alice','A',0,0)", []).unwrap();
            });
            let alice = crate::users::get_user_by_id(&db, "alice").unwrap().unwrap();
            let vol = crate::volumes::create_volume(&broker, &db, &alice, "media", &data_dir).unwrap();
            let root = crate::volumes::volume_dir(&data_dir, &vol.id);
            let cap = broker.grant_capability(&GrantParams {
                subject_id: "alice".into(), object_id: vol.id.clone(),
                rights: vec!["read".into(), "write".into()], parent_id: Some(vol.owner_cap.clone()),
                logical: None, display_tag: None, offerer_username: None,
                offer_label: None, offer_interface: Some("fs.v1".into()),
            }).unwrap();
            let client: fs_v1::Client = capnp_rpc::new_client(crate::rpc::volume::VolumeFsImpl {
                db: db.clone(), broker: broker.clone(), root: root.clone(),
                volume_id: vol.id.clone(), authority_cap_id: cap, watch_reg: None,
            });

            let handle = mount(client, mnt.clone(), true).unwrap();

            let mnt2 = mnt.clone();
            tokio::task::spawn_blocking(move || {
                // create + write + close -> writeFile on the backing dir.
                std::fs::write(mnt2.join("note.txt"), b"first body").unwrap();
                // mkdir -> mkdir.
                std::fs::create_dir(mnt2.join("d")).unwrap();
                // rename -> rename (the publish primitive).
                std::fs::rename(mnt2.join("note.txt"), mnt2.join("d/note.txt")).unwrap();
                // overwrite through the mount.
                std::fs::write(mnt2.join("d/note.txt"), b"second body!!").unwrap();
                // unlink -> remove.
                std::fs::write(mnt2.join("trash"), b"x").unwrap();
                std::fs::remove_file(mnt2.join("trash")).unwrap();
            }).await.unwrap();

            // Every mutation landed on the backing volume directory.
            assert!(!root.join("note.txt").exists(), "renamed away");
            assert!(root.join("d").is_dir(), "mkdir landed");
            assert_eq!(std::fs::read(root.join("d/note.txt")).unwrap(), b"second body!!");
            assert!(!root.join("trash").exists(), "unlink landed");

            drop(handle);
            let _ = std::fs::remove_dir_all(&base);
        });
    }
}
