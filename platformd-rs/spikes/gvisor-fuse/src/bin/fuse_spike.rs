// gVisor FUSE consumer spike (docs/fs-caps.md v2).
//
// Runs entirely inside a runsc sandbox. One process plays BOTH ends of
// the v2 mount plane, because the point is the boundary in the middle —
// the kernel's FUSE path under gVisor's sentry — not the RPC transport:
//
//   * FUSE SERVER (background thread): a tiny read-only fs — a directory
//     with a small file and a 4 MiB deterministic file — mounted via the
//     mount(2) syscall (fuser, libfuse off). In the real design this is
//     the in-sandbox `fs-bridge` translating to fs.v1; here it just
//     answers from memory.
//   * CONSUMER (main thread): does the three operations a mounted grain
//     filesystem must support, each a distinct gVisor FUSE code path:
//       1. readdir  — FUSE_READDIR
//       2. read     — FUSE_READ, sequential, spanning many pages
//       3. mmap     — page faults serviced by FUSE_READ through the
//                     sentry's memory manager (the historically shaky
//                     path, and the one Jellyfin-class consumers need).
//
// Prints PASS/FAIL markers the harness greps, plus the UTS nodename so a
// human can see it truly ran under gVisor (runsc sets it to "runsc").

use std::ffi::OsStr;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEntry, Request,
};

const TTL: Duration = Duration::from_secs(1);

/// Server-side callback tracing (FUSE_TRACE=1). The load-bearing
/// diagnostic: under a runtime that forwards FUSE ops these fire for
/// every consumer syscall; under gVisor only init + the mount-time root
/// getattr fire, because the sentry answers the rest itself (ENOSYS).
fn trace(s: &str) {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| std::env::var("FUSE_TRACE").is_ok()) {
        eprintln!("SRV: {s}");
    }
}

const SMALL_INO: u64 = 2;
const BIG_INO: u64 = 3;
const SMALL_NAME: &str = "hello.txt";
const BIG_NAME: &str = "big.bin";
const SMALL_BODY: &[u8] = b"hello, fuse\n";
const BIG_LEN: usize = 4 * 1024 * 1024; // 4 MiB: many pages, many FUSE_READs.

/// Deterministic content so both ends agree without shipping the bytes:
/// byte i = (i * 131 + 7) mod 251. Non-trivial, non-repeating over a page.
fn big_byte(i: usize) -> u8 {
    ((i.wrapping_mul(131).wrapping_add(7)) % 251) as u8
}

fn attr(ino: u64, size: u64, kind: FileType, perm: u16) -> FileAttr {
    FileAttr {
        ino,
        size,
        blocks: (size + 511) / 512,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind,
        perm,
        nlink: if kind == FileType::Directory { 2 } else { 1 },
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

struct SpikeFs;

impl Filesystem for SpikeFs {
    fn init(
        &mut self,
        _req: &Request,
        _cfg: &mut fuser::KernelConfig,
    ) -> Result<(), libc::c_int> {
        trace("init called");
        Ok(())
    }

    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        trace(&format!("lookup parent={parent} name={name:?}"));
        if parent != 1 {
            return reply.error(libc::ENOENT);
        }
        match name.to_str() {
            Some(SMALL_NAME) => {
                reply.entry(&TTL, &attr(SMALL_INO, SMALL_BODY.len() as u64, FileType::RegularFile, 0o444), 0)
            }
            Some(BIG_NAME) => {
                reply.entry(&TTL, &attr(BIG_INO, BIG_LEN as u64, FileType::RegularFile, 0o444), 0)
            }
            _ => reply.error(libc::ENOENT),
        }
    }

    fn getattr(&mut self, _req: &Request, ino: u64, reply: ReplyAttr) {
        trace(&format!("getattr ino={ino}"));
        let a = match ino {
            1 => attr(1, 0, FileType::Directory, 0o555),
            SMALL_INO => attr(SMALL_INO, SMALL_BODY.len() as u64, FileType::RegularFile, 0o444),
            BIG_INO => attr(BIG_INO, BIG_LEN as u64, FileType::RegularFile, 0o444),
            _ => return reply.error(libc::ENOENT),
        };
        reply.attr(&TTL, &a);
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
        trace(&format!("read ino={ino} offset={offset} size={size}"));
        let off = offset.max(0) as usize;
        match ino {
            SMALL_INO => {
                let end = (off + size as usize).min(SMALL_BODY.len());
                reply.data(if off >= SMALL_BODY.len() { &[] } else { &SMALL_BODY[off..end] });
            }
            BIG_INO => {
                let end = (off + size as usize).min(BIG_LEN);
                let mut buf = Vec::with_capacity(end.saturating_sub(off));
                for i in off..end {
                    buf.push(big_byte(i));
                }
                reply.data(&buf);
            }
            _ => reply.error(libc::ENOENT),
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
        trace(&format!("readdir ino={ino} offset={offset}"));
        if ino != 1 {
            return reply.error(libc::ENOENT);
        }
        let entries = [
            (1, FileType::Directory, "."),
            (1, FileType::Directory, ".."),
            (SMALL_INO, FileType::RegularFile, SMALL_NAME),
            (BIG_INO, FileType::RegularFile, BIG_NAME),
        ];
        for (i, (e_ino, kind, name)) in entries.iter().enumerate().skip(offset as usize) {
            if reply.add(*e_ino, (i + 1) as i64, *kind, name) {
                break; // buffer full
            }
        }
        reply.ok();
    }
}

/// Try a matrix of raw mount(2) calls to learn what gVisor's sentry
/// accepts for a fuse mount. Diagnostic only (FUSE_MOUNT_MATRIX=1).
fn mount_matrix(mnt: &str) {
    use std::os::unix::io::AsRawFd;
    let c_mnt = std::ffi::CString::new(mnt).unwrap();
    let c_fuse = std::ffi::CString::new("fuse").unwrap();

    let variants: &[(&str, &str, u64)] = &[
        ("src=/dev/fuse rootmode=40000 flags=0", "/dev/fuse", 0),
        ("src=/dev/fuse rootmode=40000 flags=NODEV|NOSUID", "/dev/fuse", libc::MS_NODEV | libc::MS_NOSUID),
        ("src=fuse rootmode=40000 flags=0", "fuse", 0),
        ("src=none rootmode=40000 flags=0", "none", 0),
    ];
    for (label, source, flags) in variants {
        let dev = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/fuse") {
            Ok(f) => f,
            Err(e) => {
                println!("MATRIX [{label}]: open /dev/fuse: {e}");
                continue;
            }
        };
        // rootmode MUST carry S_IFDIR (0o40000) for a dir root; that's
        // the value the kernel fuse driver validates against the root
        // inode. Try the canonical form.
        let opts = format!("fd={},rootmode=40000,user_id=0,group_id=0", dev.as_raw_fd());
        let c_src = std::ffi::CString::new(*source).unwrap();
        let c_opts = std::ffi::CString::new(opts).unwrap();
        let rc = unsafe {
            libc::mount(
                c_src.as_ptr(),
                c_mnt.as_ptr(),
                c_fuse.as_ptr(),
                *flags,
                c_opts.as_ptr() as *const libc::c_void,
            )
        };
        if rc == 0 {
            println!("MATRIX [{label}]: MOUNT OK");
            unsafe { libc::umount(c_mnt.as_ptr()) };
        } else {
            let e = std::io::Error::last_os_error();
            println!("MATRIX [{label}]: mount errno={:?} {e}", e.raw_os_error());
        }
        drop(dev);
    }
}

fn fail(msg: &str) -> ! {
    println!("SPIKE FAIL: {msg}");
    std::process::exit(1);
}

fn main() {
    // Host-side serve mode: mount SpikeFs and block, serving until the
    // mountpoint is unmounted. Used by hostfuse-gofer-mmap.sh to stand
    // up a HOST FUSE mount that a gVisor sandbox then reads through the
    // gofer — the "mount the fs-bridge host-side" architecture.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--serve") {
        let mnt = args.get(2).cloned().unwrap_or_else(|| "/tmp/hostfuse".into());
        println!("SERVING {mnt}");
        // Blocks until unmounted (fusermount -u / umount).
        if let Err(e) = fuser::mount2(SpikeFs, &mnt, &[MountOption::RO]) {
            fail(&format!("serve mount failed: {e}"));
        }
        println!("SERVE DONE");
        return;
    }

    let mnt = std::env::args().nth(1).unwrap_or_else(|| "/mnt/fuse".into());
    let uts = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap_or_default()
        .trim()
        .to_string();
    println!("GRAIN: uts={uts:?} mnt={mnt}");

    // Diagnostic: what does the guest /dev look like, and can we open
    // /dev/fuse at all? (mount failures are almost always a missing or
    // unopenable device node.)
    match std::fs::read_dir("/dev") {
        Ok(rd) => {
            let mut devs: Vec<String> =
                rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            devs.sort();
            println!("DIAG: /dev = {devs:?}");
        }
        Err(e) => println!("DIAG: read_dir(/dev): {e}"),
    }
    if std::env::var("FUSE_MOUNT_MATRIX").is_ok() {
        mount_matrix(&mnt);
        return;
    }

    // Mount via the mount(2) syscall path (libfuse off) — the in-sandbox
    // route gVisor's sentry intercepts. Keep the session alive until the
    // tests finish, then drop it to unmount.
    // NB: no FSName option. fuser uses FSName as the mount(2) `source`
    // argument; a real kernel ignores source for fuse, but gVisor's
    // sentry resolves it as a path and ENOENTs on a bare label. Leaving
    // it unset keeps source = "/dev/fuse", which exists.
    let session = match fuser::spawn_mount2(SpikeFs, &mnt, &[MountOption::RO]) {
        Ok(s) => s,
        Err(e) => fail(&format!("mount failed: {e} (does gVisor expose /dev/fuse? is mount(2) served?)")),
    };
    println!("MOUNT OK");
    let big_path = Path::new(&mnt).join(BIG_NAME);

    // Probe each FUSE operation independently and record the outcome, so
    // one run maps exactly which opcodes gVisor's sentry implements
    // (ENOSYS = "gVisor doesn't serve this") rather than bailing on the
    // first gap.
    let mut results: Vec<(&str, Result<String, String>)> = Vec::new();
    let check = |name: &'static str, r: Result<String, String>, results: &mut Vec<_>| {
        match &r {
            Ok(s) => println!("{name} OK: {s}"),
            Err(e) => println!("{name} FAIL: {e}"),
        }
        results.push((name, r));
    };

    // getattr — stat the mount root and the big file (FUSE_GETATTR).
    let r = std::fs::metadata(&mnt)
        .and_then(|_| std::fs::metadata(&big_path))
        .map(|m| format!("big.bin size={}", m.len()))
        .map_err(|e| e.to_string());
    check("GETATTR", r, &mut results);

    // readdir — the listing a browser/agent walks (FUSE_OPENDIR + READDIR).
    let r = std::fs::read_dir(&mnt)
        .and_then(|rd| {
            let mut names: Vec<String> =
                rd.map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned())).collect::<Result<_, _>>()?;
            names.sort();
            Ok(names)
        })
        .map_err(|e| e.to_string())
        .and_then(|names| {
            if names == vec![BIG_NAME.to_string(), SMALL_NAME.to_string()] {
                Ok(format!("{names:?}"))
            } else {
                Err(format!("wrong names: {names:?}"))
            }
        });
    check("READDIR", r, &mut results);

    // sequential read — the stream/transcode path (FUSE_OPEN + many READs).
    let r = std::fs::read(&big_path).map_err(|e| e.to_string()).and_then(|got| {
        if got.len() != BIG_LEN {
            Err(format!("len {} != {BIG_LEN}", got.len()))
        } else if let Some(i) = (0..BIG_LEN).find(|&i| got[i] != big_byte(i)) {
            Err(format!("byte {i} = {} != {}", got[i], big_byte(i)))
        } else {
            Ok(format!("{BIG_LEN} bytes verified"))
        }
    });
    check("READ", r, &mut results);

    // mmap — page faults serviced by FUSE_READ through the sentry's memory
    // manager. The historically shaky gVisor path; the one media servers
    // and sqlite depend on.
    let r = (|| -> Result<String, String> {
        let file = std::fs::File::open(&big_path).map_err(|e| e.to_string())?;
        let map = unsafe { memmap2::Mmap::map(&file) }.map_err(|e| e.to_string())?;
        if map.len() != BIG_LEN {
            return Err(format!("len {} != {BIG_LEN}", map.len()));
        }
        if let Some(i) = (0..BIG_LEN).find(|&i| map[i] != big_byte(i)) {
            return Err(format!("seq byte {i} = {} != {}", map[i], big_byte(i)));
        }
        // Strided back-to-front sweep, one byte per page, so readahead of
        // the whole file can't mask a broken fault path.
        let page = 4096;
        let mut idx = BIG_LEN.saturating_sub(1);
        loop {
            if map[idx] != big_byte(idx) {
                return Err(format!("strided byte {idx} = {} != {}", map[idx], big_byte(idx)));
            }
            if idx < page {
                break;
            }
            idx -= page;
        }
        Ok(format!("{BIG_LEN} bytes via mapping (sequential + strided)"))
    })();
    check("MMAP", r, &mut results);

    drop(session); // unmount

    let failed: Vec<_> = results.iter().filter(|(_, r)| r.is_err()).map(|(n, _)| *n).collect();
    if failed.is_empty() {
        println!("SPIKE_OK");
    } else {
        println!("SPIKE_PARTIAL: failed {failed:?}");
    }
}
