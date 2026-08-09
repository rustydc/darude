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
// Read-only v1 (lookup/getattr/readdir/read → stat/list/readFile).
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
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry,
    Request,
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
        blocks: (a.size + 511) / 512,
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
}

impl BridgeFs {
    fn new(tx: UnboundedSender<Cmd>) -> Self {
        let mut ino_to_path = HashMap::new();
        let mut path_to_ino = HashMap::new();
        ino_to_path.insert(1, String::new());
        path_to_ino.insert(String::new(), 1);
        BridgeFs { ino_to_path, path_to_ino, next_ino: 2, tx }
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
}

impl Filesystem for BridgeFs {
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(parent_path) = self.path_of(parent) else { return reply.error(libc::ENOENT) };
        let Some(name) = name.to_str() else { return reply.error(libc::ENOENT) };
        let child = join(&parent_path, name);
        match self.stat_call(child.clone()) {
            Ok(a) => {
                let ino = self.ino_for(&child);
                reply.entry(&TTL, &mkattr(ino, &a), 0);
            }
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&mut self, _req: &Request, ino: u64, reply: ReplyAttr) {
        let Some(path) = self.path_of(ino) else { return reply.error(libc::ENOENT) };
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

    fn readdir(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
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

/// Mount a provider's `fs.v1` at `mountpoint` (created if absent),
/// read-only. Must be called from within platformd's LocalSet (it
/// spawn_local's the servicing task). The fuser session runs on its own
/// worker thread and bridges here via a channel.
pub fn mount(client: fs_v1::Client, mountpoint: PathBuf) -> Result<FsBridgeHandle> {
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
                        Ok(r) => match r.get().and_then(|r| r.get_blob()).and_then(|b| b.get_data()) {
                            Ok(data) => Ok(data.to_vec()),
                            Err(_) => Err(libc::EIO),
                        },
                        Err(_) => Err(libc::EIO),
                    };
                    let _ = reply.send(out);
                }
            }
        }
    });

    let session = fuser::spawn_mount2(BridgeFs::new(tx), &mountpoint, &[MountOption::RO])
        .with_context(|| format!("fs-bridge: mount {}", mountpoint.display()))?;
    tracing::info!(mnt = %mountpoint.display(), "fs-bridge: mounted");

    Ok(FsBridgeHandle { session: Some(session), task, mountpoint })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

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

            let handle = mount(client, mnt.clone()).unwrap();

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
}
