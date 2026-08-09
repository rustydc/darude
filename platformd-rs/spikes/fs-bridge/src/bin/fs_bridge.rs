// The host-side fs-bridge: mount a FUSE filesystem and translate its
// kernel ops into `fs.v1` capnp calls to a provider over a UDS. This is
// the real component the FUSE spikes validated the placement of — run it
// host-side (supervisor), expose the mount to a consumer via the gofer.
//
// Two hard bits:
//  * THREADING. capnp-rpc is single-threaded + !Send; fuser calls
//    Filesystem methods synchronously on its own worker thread. So each
//    FUSE op is shipped over a channel to a tokio LocalSet task that
//    owns the fs.v1 client, and the FUSE callback blocks on a reply.
//  * ADDRESSING. FUSE is inode-based; fs.v1 is path-based. The bridge
//    keeps an inode<->path table, minted on lookup/readdir.
//
// Read-only v1 (lookup/getattr/readdir/open/read) — covers the
// media-server / notebook-read consumers; write is a follow-up.

use anyhow::{anyhow, Context, Result};
use fs_bridge_spike::fs_v1_capnp::fs_v1;
use fuser::{FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, Request};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::mpsc::Sender as SyncSender;
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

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

// FUSE op -> capnp task. Each carries a sync reply channel the callback
// blocks on. Errno on the error side so the callback can reply cleanly.
enum Cmd {
    Stat { path: String, reply: SyncSender<Result<AttrData, i32>> },
    List { path: String, reply: SyncSender<Result<Vec<EntryData>, i32>> },
    Read { path: String, offset: u64, size: u32, reply: SyncSender<Result<Vec<u8>, i32>> },
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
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
        ino_to_path.insert(1, String::new()); // root inode = fs.v1 root path ""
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
    // Ship a command to the capnp task and block on the reply.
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
        // "." and ".." first, then the fs.v1 listing.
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

async fn run(sock: String, mnt: String) -> Result<()> {
    // Dial the provider's fs.v1 over the UDS.
    let stream = tokio::net::UnixStream::connect(&sock).await.with_context(|| format!("connect {sock}"))?;
    let (rd, wr) = stream.into_split();
    let network = capnp_rpc::twoparty::VatNetwork::new(
        futures::io::BufReader::new(rd.compat()),
        futures::io::BufWriter::new(wr.compat_write()),
        capnp_rpc::rpc_twoparty_capnp::Side::Client,
        Default::default(),
    );
    let mut rpc = capnp_rpc::RpcSystem::new(Box::new(network), None);
    let client: fs_v1::Client = rpc.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
    tokio::task::spawn_local(async move {
        if let Err(e) = rpc.await {
            eprintln!("BRIDGE: rpc ended: {e}");
        }
    });

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();

    // Mount host-side. fuser spawns its own worker thread; BridgeFs (with
    // the command sender) is owned there. Held so it isn't dropped early;
    // an external umount ends the session, drops BridgeFs, closes the
    // channel, and the loop below exits.
    let _session = fuser::spawn_mount2(BridgeFs::new(tx), &mnt, &[MountOption::RO])
        .with_context(|| format!("mount {mnt}"))?;
    eprintln!("BRIDGE: mounted {mnt} -> fs.v1 @ {sock}");

    // Service FUSE ops as fs.v1 calls until the mount goes away.
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Stat { path, reply } => {
                let mut req = client.stat_request();
                req.get().set_path(&path);
                let out = match req.send().promise.await {
                    Ok(r) => match r.get().and_then(|r| r.get_entry()) {
                        Ok(e) => {
                            let is_dir = e.get_kind().ok().and_then(|k| k.to_str().ok()) == Some("dir");
                            Ok(AttrData { size: e.get_size_bytes(), is_dir, mtime_ms: e.get_modified_ms() })
                        }
                        Err(_) => Err(libc::EIO),
                    },
                    // A failed stat is "not found" to the kernel.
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
                                let name = e.get_name().ok().and_then(|n| n.to_str().ok()).unwrap_or("").to_string();
                                let is_dir = e.get_kind().ok().and_then(|k| k.to_str().ok()) == Some("dir");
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
    eprintln!("BRIDGE: unmounted, exiting");
    Ok(())
}

fn main() -> Result<()> {
    let sock = std::env::args().nth(1).ok_or_else(|| anyhow!("usage: fs-bridge <fs.v1-sock> <mountpoint>"))?;
    let mnt = std::env::args().nth(2).ok_or_else(|| anyhow!("mountpoint required"))?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, run(sock, mnt))
}
