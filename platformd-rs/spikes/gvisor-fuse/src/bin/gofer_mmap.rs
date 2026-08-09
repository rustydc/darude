// Does gVisor mmap a gofer-backed host file? (docs/fs-caps.md)
//
// The question the FUSE spike does NOT answer: if the SUPERVISOR mounts
// something on the host and exposes it to the sandbox as an ordinary
// path (a plain bind mount — exactly what a platform VOLUME is), the
// sandbox sees gofer/directfs-backed host files, NOT an in-sandbox FUSE
// mount. That path has nothing to do with gVisor's unimplemented
// FUSE-mmap (#3234); it's the same machinery gVisor uses to mmap an
// executable. This checks it directly.
//
// Two modes:
//   gofer_mmap --write PATH   host-side: write a 4 MiB deterministic file
//   gofer_mmap PATH           in-sandbox: mmap it MAP_PRIVATE and
//                             MAP_SHARED (PROT_READ) and verify every byte

use std::os::unix::io::AsRawFd;

const LEN: usize = 4 * 1024 * 1024;

fn byte(i: usize) -> u8 {
    ((i.wrapping_mul(131).wrapping_add(7)) % 251) as u8
}

fn verify_mmap(path: &str, shared: bool) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
    let flags = if shared { libc::MAP_SHARED } else { libc::MAP_PRIVATE };
    let p = unsafe {
        libc::mmap(std::ptr::null_mut(), LEN, libc::PROT_READ, flags, file.as_raw_fd(), 0)
    };
    if p == libc::MAP_FAILED {
        return Err(format!("mmap: {}", std::io::Error::last_os_error()));
    }
    let map = unsafe { std::slice::from_raw_parts(p as *const u8, LEN) };
    // Sequential, then a back-to-front one-byte-per-page sweep so
    // readahead can't mask a broken fault path.
    let mut bad = None;
    for i in 0..LEN {
        if map[i] != byte(i) {
            bad = Some((i, map[i]));
            break;
        }
    }
    if bad.is_none() {
        let mut idx = LEN - 1;
        loop {
            if map[idx] != byte(idx) {
                bad = Some((idx, map[idx]));
                break;
            }
            if idx < 4096 {
                break;
            }
            idx -= 4096;
        }
    }
    unsafe { libc::munmap(p, LEN) };
    match bad {
        Some((i, got)) => Err(format!("byte {i} = {got} != {}", byte(i))),
        None => Ok(()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--write") {
        let path = &args[2];
        let data: Vec<u8> = (0..LEN).map(byte).collect();
        std::fs::write(path, &data).unwrap();
        println!("wrote {LEN} bytes to {path}");
        return;
    }
    let path = args.get(1).cloned().unwrap_or_else(|| "/data/big.bin".into());
    let uts = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    println!("GRAIN: uts={:?} path={path}", uts.trim());

    let mut ok = true;
    for (label, shared) in [("MAP_PRIVATE", false), ("MAP_SHARED", true)] {
        match verify_mmap(&path, shared) {
            Ok(()) => println!("{label} OK: {LEN} bytes via mapping"),
            Err(e) => {
                println!("{label} FAIL: {e}");
                ok = false;
            }
        }
    }
    println!("{}", if ok { "GOFER_MMAP_OK" } else { "GOFER_MMAP_FAIL" });
}
