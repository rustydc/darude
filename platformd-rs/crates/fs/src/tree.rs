// tree — confined path resolution and whole-tree operations for a
// capability rooted at a directory (fs.v1 over a platform volume,
// docs/fs-caps.md). The confinement contract: a Directory cap on a
// subtree is a real boundary, so `resolve_beneath` refuses absolute
// paths, `..`, and — the attenuation escape hatch — symlinks that
// resolve outside the root.

use std::io;
use std::path::{Component, Path, PathBuf};

/// Resolve `rel` against `root`, confined: no absolute paths, no `..`,
/// and no symlink escape (RESOLVE_BENEATH semantics — the deepest
/// existing part of the target is canonicalized and must stay under
/// the canonical root, so a symlink pointing outside the tree fails
/// the call rather than being followed). Empty `rel` is the root
/// itself. The returned path is root-joined, not canonicalized — a
/// confined in-tree symlink still opens through its link.
pub fn resolve_beneath(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err("absolute paths are not allowed (paths are relative to this capability's root)"
            .into());
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(c) => clean.push(c),
            Component::ParentDir => return Err("'..' is not allowed".into()),
            _ => return Err("invalid path".into()),
        }
    }
    let joined = root.join(&clean);
    let canon_root = root
        .canonicalize()
        .map_err(|e| format!("capability root unavailable: {e}"))?;
    // Canonicalize the deepest existing ancestor of the target (the
    // target itself when it exists — which also resolves a final
    // symlink component) and require it under the canonical root.
    let mut probe = joined.clone();
    let resolved = loop {
        match probe.canonicalize() {
            Ok(c) => break c,
            Err(_) => match probe.parent() {
                Some(parent) if parent.starts_with(root) => probe = parent.to_path_buf(),
                _ => break canon_root.clone(),
            },
        }
    };
    if !resolved.starts_with(&canon_root) {
        return Err("path escapes this capability's root (symlink)".into());
    }
    Ok(joined)
}

/// One directory entry / stat result, sparse-aware: `size_bytes` is
/// the apparent size, `allocated_bytes` the real disk usage
/// (st_blocks × 512) — a preallocated torrent file stats at full size
/// while mostly holes, and callers should see the difference.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// "file", "dir", or "symlink" (never followed; the link itself).
    pub kind: &'static str,
    pub size_bytes: u64,
    pub allocated_bytes: u64,
    pub modified_ms: u64,
}

fn entry_from_meta(name: String, meta: &std::fs::Metadata) -> Entry {
    use std::os::unix::fs::MetadataExt;
    let kind = if meta.is_dir() {
        "dir"
    } else if meta.file_type().is_symlink() {
        "symlink"
    } else {
        "file"
    };
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Entry {
        name,
        kind,
        size_bytes: if meta.is_dir() { 0 } else { meta.len() },
        allocated_bytes: meta.blocks() * 512,
        modified_ms,
    }
}

/// Stat one path (the link itself for symlinks, like lstat).
pub fn stat_entry(path: &Path) -> io::Result<Entry> {
    let meta = std::fs::symlink_metadata(path)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(entry_from_meta(name, &meta))
}

/// List one directory, name-sorted (not recursive; unreadable entries
/// are skipped rather than failing the listing).
pub fn list_dir(path: &Path) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for ent in std::fs::read_dir(path)? {
        let Ok(ent) = ent else { continue };
        let Ok(meta) = ent.metadata().or_else(|_| std::fs::symlink_metadata(ent.path())) else {
            continue;
        };
        out.push(entry_from_meta(ent.file_name().to_string_lossy().into_owned(), &meta));
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// FICLONE (reflink) one file, falling back to a byte copy on any
/// failure — EOPNOTSUPP/EXDEV (fs without reflink), EINVAL, anything.
/// Identical observable result either way; O(metadata) where the
/// filesystem supports it, so duplicating a huge file never moves the
/// bytes (the state_templates clone ladder, per file).
pub fn copy_file_reflink(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::AsRawFd;
    let src_f = std::fs::File::open(src)?;
    let dst_f = std::fs::File::create(dst)?;
    // SAFETY: FICLONE on two owned, open fds; the kernel validates both.
    let rc = unsafe { libc::ioctl(dst_f.as_raw_fd(), libc::FICLONE, src_f.as_raw_fd()) };
    if rc == 0 {
        let mode = src_f.metadata()?.permissions().mode();
        dst_f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        return Ok(());
    }
    drop(dst_f);
    std::fs::copy(src, dst)?; // preserves permissions
    Ok(())
}

/// Streaming SHA-256 of one file: (lowercase hex, size in bytes).
pub fn hash_file(path: &Path) -> io::Result<(String, u64)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Recursive subtree accounting (symlinks counted as themselves, never
/// followed — a link cannot inflate a du with a tree outside the root).
#[derive(Debug, Default, Clone, Copy)]
pub struct DuSummary {
    pub apparent_bytes: u64,
    pub allocated_bytes: u64,
    pub file_count: u64,
    pub dir_count: u64,
}

pub fn du(path: &Path) -> io::Result<DuSummary> {
    use std::os::unix::fs::MetadataExt;
    let mut sum = DuSummary::default();
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        sum.apparent_bytes = meta.len();
        sum.allocated_bytes = meta.blocks() * 512;
        sum.file_count = 1;
        return Ok(sum);
    }
    sum.dir_count = 1;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for ent in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(ent.path()) else { continue };
            sum.allocated_bytes += meta.blocks() * 512;
            if meta.is_dir() {
                sum.dir_count += 1;
                stack.push(ent.path());
            } else {
                sum.apparent_bytes += meta.len();
                sum.file_count += 1;
            }
        }
    }
    Ok(sum)
}

/// A file created/modified since a cursor — the payload of fs.v1
/// changesSince. `rel_path` is relative to the scanned root.
#[derive(Debug, Clone)]
pub struct Change {
    pub rel_path: String,
    pub modified_ms: u64,
    pub size_bytes: u64,
}

/// Files under `root` whose mtime is strictly after `cursor_ms`,
/// oldest-first, capped at `max` (returns `truncated = true` when the
/// cap cut it). Symlinks are treated as files (never followed — no
/// loops, no escape). Deletes are not observable this way (an mtime
/// scan, like a poll); a `watch` fire signals that something changed
/// and the holder re-lists if it cares about removals.
pub fn changes_since(root: &Path, cursor_ms: u64, max: usize) -> io::Result<(Vec<Change>, bool)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let path = ent.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            if mtime > cursor_ms {
                let rel = path
                    .strip_prefix(root)
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                out.push(Change { rel_path: rel, modified_ms: mtime, size_bytes: meta.len() });
            }
        }
    }
    out.sort_by(|a, b| a.modified_ms.cmp(&b.modified_ms).then(a.rel_path.cmp(&b.rel_path)));
    let truncated = out.len() > max;
    out.truncate(max);
    Ok((out, truncated))
}

/// A cheap change-signature of a subtree, for a poller to detect "did
/// anything change since last check" without a full diff: (file count,
/// newest mtime in millis, total apparent bytes). Any create, delete,
/// truncate, or in-place write moves at least one component. Cheaper
/// than hashing every path; false "no change" is impossible for
/// size/count changes and near-impossible for content writes (mtime
/// moves). Symlinks counted as files, never followed.
pub fn change_signature(root: &Path) -> io::Result<(u64, u64, u64)> {
    let mut count: u64 = 0;
    let mut newest: u64 = 0;
    let mut bytes: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(ent.path()) else { continue };
            if meta.is_dir() {
                stack.push(ent.path());
                continue;
            }
            count += 1;
            bytes += meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            newest = newest.max(mtime);
        }
    }
    Ok((count, newest, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TmpDir(PathBuf);
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmp(tag: &str) -> TmpDir {
        let dir = std::env::temp_dir().join(format!("darude-fs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TmpDir(dir)
    }

    #[test]
    fn resolve_beneath_confines() {
        let t = tmp("beneath");
        let root = &t.0;
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.txt"), b"x").unwrap();

        // Plain relative paths resolve; empty is the root.
        assert_eq!(resolve_beneath(root, "sub/a.txt").unwrap(), root.join("sub/a.txt"));
        assert_eq!(resolve_beneath(root, "").unwrap(), root.clone());
        // Nonexistent targets resolve (writeFile creates them).
        assert_eq!(resolve_beneath(root, "new/deep/f.bin").unwrap(), root.join("new/deep/f.bin"));

        // Absolute and .. are refused outright.
        assert!(resolve_beneath(root, "/etc/passwd").is_err());
        assert!(resolve_beneath(root, "sub/../../etc").is_err());

        // A symlink pointing OUTSIDE the root is an escape — refused,
        // whether it's the final component or an ancestor.
        std::os::unix::fs::symlink("/etc", root.join("out")).unwrap();
        assert!(resolve_beneath(root, "out").is_err());
        assert!(resolve_beneath(root, "out/passwd").is_err());

        // A symlink pointing INSIDE the root is fine.
        std::os::unix::fs::symlink(root.join("sub"), root.join("alias")).unwrap();
        assert!(resolve_beneath(root, "alias/a.txt").is_ok());
    }

    #[test]
    fn stat_list_hash_du_and_copy() {
        let t = tmp("ops");
        let root = &t.0;
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("d/one.txt"), b"hello").unwrap();
        std::fs::write(root.join("two.bin"), vec![0u8; 4096]).unwrap();

        let ents = list_dir(root).unwrap();
        assert_eq!(
            ents.iter().map(|e| (e.name.as_str(), e.kind)).collect::<Vec<_>>(),
            vec![("d", "dir"), ("two.bin", "file")]
        );
        let st = stat_entry(&root.join("d/one.txt")).unwrap();
        assert_eq!((st.kind, st.size_bytes), ("file", 5));
        assert!(st.modified_ms > 0);

        let (h, n) = hash_file(&root.join("d/one.txt")).unwrap();
        assert_eq!(n, 5);
        // sha256("hello")
        assert_eq!(h, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");

        let sum = du(root).unwrap();
        assert_eq!((sum.file_count, sum.dir_count), (2, 2));
        assert_eq!(sum.apparent_bytes, 5 + 4096);

        copy_file_reflink(&root.join("d/one.txt"), &root.join("copy.txt")).unwrap();
        assert_eq!(std::fs::read(root.join("copy.txt")).unwrap(), b"hello");
    }

    #[test]
    fn changes_since_and_signature() {
        let t = tmp("changes");
        let root = &t.0;
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("sub/b.txt"), b"bb").unwrap();

        // cursor 0 → everything, oldest-first, relative paths.
        let (ch, trunc) = changes_since(root, 0, 100).unwrap();
        assert!(!trunc);
        let names: Vec<&str> = ch.iter().map(|c| c.rel_path.as_str()).collect();
        assert!(names.contains(&"a.txt") && names.contains(&"sub/b.txt"), "{names:?}");
        assert!(ch.iter().all(|c| c.modified_ms > 0));

        // A cursor at "now" → nothing (mtimes are <= now).
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let (ch2, _) = changes_since(root, now + 1000, 100).unwrap();
        assert!(ch2.is_empty());

        // maxResults truncates and keeps the oldest.
        let (ch3, trunc3) = changes_since(root, 0, 1).unwrap();
        assert_eq!((ch3.len(), trunc3), (1, true));

        // The signature moves when a file is added.
        let sig0 = change_signature(root).unwrap();
        std::fs::write(root.join("c.txt"), b"ccc").unwrap();
        let sig1 = change_signature(root).unwrap();
        assert_ne!(sig0, sig1);
        assert_eq!(sig1.0, sig0.0 + 1); // one more file
        assert_eq!(sig1.2, sig0.2 + 3); // three more bytes
    }
}
