// fs.v1 provider face for remote-host — the "a grain whose stuff is
// files serves fs.v1 as a second face" case (docs/fs-caps.md). It
// projects the remote host's filesystem (over SSH/SFTP) as fs.v1, so a
// consumer grain can MOUNT it: the supervisor's host-side FUSE bridge
// drives this face and binds the mountpoint into the consumer's sandbox
// — sshfs, as a capability, with the credential staying grain-private
// and the grant severable/audited like any other.
//
// Rooted + attenuating: the cap's view is the remote login directory;
// openDir("sub") vends a child face rooted deeper, and every path is
// confined (no ".." escape) beneath the cap's root. Rights ride the
// grant: `read` gates the observe surface, `write` the mutations —
// matching a volume's rights vocabulary so a share reads the same.
//
// v1 scope: the mount-critical surface (list/stat/readFile/writeFile/
// mkdir/remove/rename/openDir) plus readLines. search/glob/hash/du/
// quota/copy/changesSince/watch are deferred (the bridge never calls
// them; an agent using the capnp face directly gets a clear error).

use std::sync::Arc;

use capnp::capability::Promise;
use capnp::Error;
use capnp_rpc::pry;
use darude_runtime::fs_v1;

use crate::ssh::{RemoteEntry, RemoteManager};

/// Whole-file read ceiling for readFile with no explicit limit — the
/// RPC frame bound the platform's fs.v1 also honors.
const MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024;

// The fs.v1 rights vocabulary is read/write (volumes' vocabulary). But
// remote-host is a workspace-family grain: its ONE grain-level rights
// list is observe/control (docs: rights are grain-level, not per-face).
// So a share of THIS grain's fs.v1 carries observe/control. Accept both
// vocabularies and map them onto the fs semantics — observe ⇒ look,
// control ⇒ mutate — so the face works however it was shared.
fn grants_read(rights: &[String]) -> bool {
    rights.iter().any(|r| r == "read" || r == "observe")
}
fn grants_write(rights: &[String]) -> bool {
    rights.iter().any(|r| r == "write" || r == "control")
}

pub struct SftpFsImpl {
    mgr: Arc<RemoteManager>,
    /// This cap's root, relative to the remote login dir ("" = the
    /// login dir itself). openDir deepens it; every op resolves beneath.
    root_rel: String,
    can_read: bool,
    can_write: bool,
}

impl SftpFsImpl {
    pub fn new(mgr: Arc<RemoteManager>, rights: &[String]) -> Self {
        SftpFsImpl {
            mgr,
            root_rel: String::new(),
            can_read: grants_read(rights),
            can_write: grants_write(rights),
        }
    }

    fn child(&self, root_rel: String) -> SftpFsImpl {
        SftpFsImpl {
            mgr: self.mgr.clone(),
            root_rel,
            can_read: self.can_read,
            can_write: self.can_write,
        }
    }

    fn require_read(&self) -> Result<(), Error> {
        if self.can_read {
            Ok(())
        } else {
            Err(Error::failed("fs.v1: this capability lacks `read`".into()))
        }
    }
    fn require_write(&self) -> Result<(), Error> {
        if self.can_write {
            Ok(())
        } else {
            Err(Error::failed("fs.v1: this capability lacks `write`".into()))
        }
    }

    /// Join a caller path onto this cap's root, rejecting any `..`
    /// segment so the view can't escape the rooted subtree (the SFTP
    /// analogue of resolve_beneath — attenuation = confinement).
    fn resolve(&self, rel: &str) -> Result<String, Error> {
        for seg in rel.split('/') {
            if seg == ".." {
                return Err(Error::failed(format!("fs.v1: path escapes the root: {rel}")));
            }
        }
        let rel = rel.trim_start_matches('/');
        Ok(match (self.root_rel.as_str(), rel) {
            (r, "") => r.to_string(),
            ("", p) => p.to_string(),
            (r, p) => format!("{r}/{p}"),
        })
    }
}

fn fill_entry(mut b: fs_v1::entry::Builder, e: &RemoteEntry) {
    b.set_name(e.name.as_str());
    b.set_kind(e.kind);
    b.set_size_bytes(e.size);
    // No cheap allocated-size over SFTP; report the apparent size.
    b.set_allocated_bytes(e.size);
    b.set_modified_ms(e.mtime_ms);
}

fn guess_mime(name: &str) -> &'static str {
    match name.rsplit('.').next().map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("txt" | "md" | "log" | "conf" | "cfg" | "ini") => "text/plain",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

impl fs_v1::Server for SftpFsImpl {
    fn list(
        &mut self,
        params: fs_v1::ListParams,
        mut results: fs_v1::ListResults,
    ) -> Promise<(), Error> {
        pry!(self.require_read());
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            let mut entries =
                mgr.list_dir(&path).await.map_err(|e| Error::failed(format!("list {rel}: {e}")))?;
            // Name-sorted, matching the platform fs.v1 (stable paging even
            // though v1 returns a single page — no next_page_token).
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            let mut r = results.get();
            r.set_next_page_token("");
            let mut list = r.init_entries(entries.len() as u32);
            for (i, e) in entries.iter().enumerate() {
                fill_entry(list.reborrow().get(i as u32), e);
            }
            Ok(())
        })
    }

    fn stat(
        &mut self,
        params: fs_v1::StatParams,
        mut results: fs_v1::StatResults,
    ) -> Promise<(), Error> {
        pry!(self.require_read());
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            let e = mgr.stat(&path).await.map_err(|e| Error::failed(format!("stat {rel}: {e}")))?;
            fill_entry(results.get().init_entry(), &e);
            Ok(())
        })
    }

    fn read_file(
        &mut self,
        params: fs_v1::ReadFileParams,
        mut results: fs_v1::ReadFileResults,
    ) -> Promise<(), Error> {
        pry!(self.require_read());
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let offset = p.get_offset();
        let limit = p.get_limit();
        let path = pry!(self.resolve(&rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            let want = if limit == 0 { 0 } else { (limit as u64).min(MAX_BLOB_BYTES) as usize };
            let (data, total) = mgr
                .read_file(&path, offset, want)
                .await
                .map_err(|e| Error::failed(format!("readFile {rel}: {e}")))?;
            // Guard the whole-file (limit=0) case against the RPC ceiling.
            if limit == 0 && total > MAX_BLOB_BYTES {
                return Err(Error::failed(format!(
                    "readFile {rel}: {total} bytes exceeds the {MAX_BLOB_BYTES}-byte ceiling — \
                     pass offset/limit to read a range"
                )));
            }
            let name = rel.rsplit('/').find(|s| !s.is_empty()).unwrap_or("").to_string();
            let mut r = results.get();
            r.set_total_bytes(total);
            r.set_truncated((data.len() as u64) < total);
            let mut b = r.init_blob();
            b.set_mime_type(guess_mime(&name));
            b.set_file_name(name.as_str());
            b.set_data(&data);
            Ok(())
        })
    }

    fn read_lines(
        &mut self,
        params: fs_v1::ReadLinesParams,
        mut results: fs_v1::ReadLinesResults,
    ) -> Promise<(), Error> {
        pry!(self.require_read());
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let start_line = p.get_start_line();
        let max_lines = match p.get_max_lines() {
            0 => 500,
            m => (m as usize).min(5000),
        };
        let path = pry!(self.resolve(&rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            // Whole-file read (bounded), then slice lines — the remote has
            // no ranged line reader; the byte ceiling bounds the cost.
            let (data, _total) = mgr
                .read_file(&path, 0, MAX_BLOB_BYTES as usize)
                .await
                .map_err(|e| Error::failed(format!("readLines {rel}: {e}")))?;
            let text = String::from_utf8_lossy(&data);
            let lines: Vec<&str> = text.split_inclusive('\n').collect();
            let start = start_line.min(lines.len() as u64) as usize;
            let end = (start + max_lines).min(lines.len());
            let byte_offset: u64 = lines[..start].iter().map(|l| l.len() as u64).sum();
            let chunk: String = lines[start..end].concat();
            let mut r = results.get();
            r.set_text(chunk.as_str());
            r.set_byte_offset(byte_offset);
            r.set_line_count((end - start) as u32);
            r.set_more_lines(end < lines.len());
            Ok(())
        })
    }

    fn open_dir(
        &mut self,
        params: fs_v1::OpenDirParams,
        mut results: fs_v1::OpenDirResults,
    ) -> Promise<(), Error> {
        pry!(self.require_read());
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let deeper = pry!(self.resolve(&rel));
        // Subtree attenuation: the child cap is rooted deeper; rights
        // ride along. (Liveness/verification of the dir is lazy — the
        // first op on the child stats it.)
        let client: fs_v1::Client = capnp_rpc::new_client(self.child(deeper));
        results.get().set_dir(client);
        Promise::ok(())
    }

    fn write_file(
        &mut self,
        params: fs_v1::WriteFileParams,
        _results: fs_v1::WriteFileResults,
    ) -> Promise<(), Error> {
        pry!(self.require_write());
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let data = pry!(pry!(p.get_blob()).get_data()).to_vec();
        let path = pry!(self.resolve(&rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            mgr.write_file(&path, &data)
                .await
                .map_err(|e| Error::failed(format!("writeFile {rel}: {e}")))?;
            Ok(())
        })
    }

    fn mkdir(
        &mut self,
        params: fs_v1::MkdirParams,
        _results: fs_v1::MkdirResults,
    ) -> Promise<(), Error> {
        pry!(self.require_write());
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            mgr.mkdir(&path).await.map_err(|e| Error::failed(format!("mkdir {rel}: {e}")))?;
            Ok(())
        })
    }

    fn remove(
        &mut self,
        params: fs_v1::RemoveParams,
        _results: fs_v1::RemoveResults,
    ) -> Promise<(), Error> {
        pry!(self.require_write());
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let recursive = p.get_recursive();
        let path = pry!(self.resolve(&rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            mgr.remove(&path, recursive)
                .await
                .map_err(|e| Error::failed(format!("remove {rel}: {e}")))?;
            Ok(())
        })
    }

    fn rename(
        &mut self,
        params: fs_v1::RenameParams,
        _results: fs_v1::RenameResults,
    ) -> Promise<(), Error> {
        pry!(self.require_write());
        let p = pry!(params.get());
        if p.get_no_replace() {
            return Promise::err(Error::failed("exclusive rename unavailable over SFTP".into()));
        }
        let from_rel = pry!(pry!(p.get_from()).to_str()).to_string();
        let to_rel = pry!(pry!(p.get_to()).to_str()).to_string();
        let from = pry!(self.resolve(&from_rel));
        let to = pry!(self.resolve(&to_rel));
        let mgr = self.mgr.clone();
        Promise::from_future(async move {
            mgr.rename(&from, &to)
                .await
                .map_err(|e| Error::failed(format!("rename {from_rel}->{to_rel}: {e}")))?;
            Ok(())
        })
    }

    // --- deferred surface (docs/fs-caps.md): the bridge never calls
    // these; an agent using the capnp face directly gets a clear error
    // until the sshfs provider grows them. ---

    fn search(&mut self, _: fs_v1::SearchParams, _: fs_v1::SearchResults) -> Promise<(), Error> {
        Promise::err(Error::unimplemented(
            "fs.v1 search: not implemented on the sshfs provider".into(),
        ))
    }
    fn glob(&mut self, _: fs_v1::GlobParams, _: fs_v1::GlobResults) -> Promise<(), Error> {
        Promise::err(Error::unimplemented(
            "fs.v1 glob: not implemented on the sshfs provider".into(),
        ))
    }
    fn hash(&mut self, _: fs_v1::HashParams, _: fs_v1::HashResults) -> Promise<(), Error> {
        Promise::err(Error::unimplemented(
            "fs.v1 hash: not implemented on the sshfs provider".into(),
        ))
    }
    fn du(&mut self, _: fs_v1::DuParams, _: fs_v1::DuResults) -> Promise<(), Error> {
        Promise::err(Error::unimplemented("fs.v1 du: not implemented on the sshfs provider".into()))
    }
    fn quota(&mut self, _: fs_v1::QuotaParams, _: fs_v1::QuotaResults) -> Promise<(), Error> {
        Promise::err(Error::unimplemented(
            "fs.v1 quota: not implemented on the sshfs provider".into(),
        ))
    }
    fn copy(&mut self, _: fs_v1::CopyParams, _: fs_v1::CopyResults) -> Promise<(), Error> {
        Promise::err(Error::unimplemented(
            "fs.v1 copy: not implemented on the sshfs provider".into(),
        ))
    }
    fn changes_since(
        &mut self,
        _: fs_v1::ChangesSinceParams,
        _: fs_v1::ChangesSinceResults,
    ) -> Promise<(), Error> {
        Promise::err(Error::unimplemented(
            "fs.v1 changesSince: not implemented on the sshfs provider".into(),
        ))
    }
    fn watch(&mut self, _: fs_v1::WatchParams, _: fs_v1::WatchResults) -> Promise<(), Error> {
        Promise::err(Error::unimplemented(
            "fs.v1 watch: not implemented on the sshfs provider".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(rights: &[&str], root_rel: &str) -> SftpFsImpl {
        // A non-connecting RemoteManager: constructing it only makes local
        // dirs; resolve()/rights checks never touch the network.
        let dir = std::env::temp_dir().join(format!("rh-fs-test-{}", std::process::id()));
        let mgr = RemoteManager::new(dir, None);
        let mut fs =
            SftpFsImpl::new(mgr, &rights.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        fs.root_rel = root_rel.to_string();
        fs
    }

    // The attenuation boundary: paths join beneath the cap's root and a
    // `..` segment can never escape it — the security-critical logic that
    // makes openDir a real confinement, not a hint.
    #[test]
    fn resolve_confines_beneath_the_root() {
        let fs = mk(&["read"], "");
        assert_eq!(fs.resolve("").unwrap(), "");
        assert_eq!(fs.resolve("a/b.txt").unwrap(), "a/b.txt");
        assert_eq!(fs.resolve("/leading").unwrap(), "leading");

        let child = mk(&["read"], "sub/dir");
        assert_eq!(child.resolve("").unwrap(), "sub/dir");
        assert_eq!(child.resolve("f.txt").unwrap(), "sub/dir/f.txt");

        // Any `..` segment is refused — no escape from the rooted subtree.
        for esc in ["..", "../x", "a/../../etc/passwd", "sub/../.."] {
            assert!(child.resolve(esc).is_err(), "must reject escape: {esc}");
        }
        // A literal ".." inside a name is fine (only whole segments count).
        assert!(child.resolve("a..b").is_ok());
    }

    // Rights ride the grant: read gates the observe surface, write the
    // mutations — an fs.v1 read-only share can't mutate.
    #[test]
    fn rights_gate_read_and_write() {
        let ro = mk(&["read"], "");
        assert!(ro.require_read().is_ok());
        assert!(ro.require_write().is_err());

        let rw = mk(&["read", "write"], "");
        assert!(rw.require_read().is_ok() && rw.require_write().is_ok());

        // remote-host's grain-level vocabulary is observe/control; the
        // fs.v1 face maps observe⇒read, control⇒write so a share of THIS
        // grain works however it was granted.
        let observe = mk(&["observe"], "");
        assert!(observe.require_read().is_ok() && observe.require_write().is_err());
        let control = mk(&["observe", "control"], "");
        assert!(control.require_read().is_ok() && control.require_write().is_ok());

        // No relevant right at all — fail closed on both.
        let none = mk(&["launch"], "");
        assert!(none.require_read().is_err() && none.require_write().is_err());
    }

    #[test]
    fn mime_guess_covers_common_types() {
        assert_eq!(guess_mime("notes.md"), "text/plain");
        assert_eq!(guess_mime("a.JSON"), "application/json");
        assert_eq!(guess_mime("photo.jpeg"), "image/jpeg");
        assert_eq!(guess_mime("blob"), "application/octet-stream");
    }
}
