// fs.v1 over a platform VOLUME — the agent leg of docs/fs-caps.md.
//
// The holder is a grain (or, later, any client the platform dials this
// for): its `fs.v1` grant (subject = the grain, object = the volume)
// arrives via a share-with-grain and is vended through `Self.held()`,
// where it lowers into the agent's tool list under the volume's name —
// the NamedShelfImpl pattern exactly. No grain process serves this;
// the platform is the provider, over the plain directory at
// data/volumes/<id>.
//
// Authority is re-read per call (check + rights off the live grant
// row), so severing the share kills the surface on the next call and
// attenuating it narrows immediately. 'read' unlocks the observe
// surface, 'write' the mutating one.
//
// Path discipline: every caller path resolves through
// darude_fs::tree::resolve_beneath — no absolute paths, no `..`, no
// symlink escape — so a cap scoped to a subtree (openDir) is a real
// boundary. openDir vends a NEW VolumeFsImpl rooted deeper; rights
// still come from the same grant row, so attenuation and sever follow
// the subtree cap too.
//
// Heavy filesystem work (ranged reads, hashing, du, search, copy) runs
// on spawn_blocking — a 40 GB hash must not stall the platform's
// executor. This surface is RPC-sized by design; bulk data rides the
// mount plane (docs/fs-caps.md, "The mount"), not capnp.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use capnp::capability::Promise;
use capnp::Error;
use capnp_rpc::pry;
use darude_broker::{Broker, Db};
use darude_fs::{fileio, search, tree};
use darude_wire::fs_v1_capnp::fs_v1;

/// list() page size when the caller passes pageSize = 0, and the
/// per-call ceiling.
const LIST_DEFAULT_PAGE: usize = 500;
const LIST_MAX_PAGE: usize = 2000;

pub struct VolumeFsImpl {
    pub db: Db,
    pub broker: Arc<Broker>,
    /// The tree this cap sees: the volume dir, or a subtree of it for
    /// a cap vended by openDir().
    pub root: PathBuf,
    pub volume_id: String,
    /// The fs.v1 grant row — sever anchor + live rights source.
    pub authority_cap_id: String,
    /// The platform's host-side watch registry, for watch(). None on a
    /// context-less handle (tests) — watch() then reports unavailable.
    pub watch_reg: Option<Rc<super::volume_watch::VolumeWatchRegistry>>,
}

impl VolumeFsImpl {
    /// The grant's rights, read fresh per call (live attenuation), or
    /// an error if the grant is severed/revoked.
    fn live_rights(&self) -> Result<Vec<String>, Error> {
        if self.broker.is_severed(&self.authority_cap_id) {
            return Err(Error::failed(format!(
                "fs: capability {} has been revoked",
                self.authority_cap_id
            )));
        }
        let row = self
            .broker
            .get_capability(&self.authority_cap_id)
            .ok()
            .flatten()
            .ok_or_else(|| Error::failed("fs: capability row missing".into()))?;
        if row.revoked_at.is_some() {
            return Err(Error::failed("fs: capability has been revoked".into()));
        }
        Ok(serde_json::from_str(&row.rights_json).unwrap_or_default())
    }

    fn require(&self, right: &str) -> Result<(), Error> {
        let rights = self.live_rights()?;
        if !rights.iter().any(|r| r == right) {
            return Err(Error::failed(format!("fs: this share does not include '{right}'")));
        }
        Ok(())
    }

    fn resolve(&self, rel: &str) -> Result<PathBuf, Error> {
        tree::resolve_beneath(&self.root, rel).map_err(Error::failed)
    }

    fn child(&self, root: PathBuf) -> VolumeFsImpl {
        VolumeFsImpl {
            db: self.db.clone(),
            broker: self.broker.clone(),
            root,
            volume_id: self.volume_id.clone(),
            authority_cap_id: self.authority_cap_id.clone(),
            watch_reg: self.watch_reg.clone(),
        }
    }
}

fn fill_entry(mut b: fs_v1::entry::Builder, e: &tree::Entry) {
    b.set_name(e.name.as_str());
    b.set_kind(e.kind);
    b.set_size_bytes(e.size_bytes);
    b.set_allocated_bytes(e.allocated_bytes);
    b.set_modified_ms(e.modified_ms);
}

fn fill_text_list(mut b: capnp::text_list::Builder, items: &[String]) {
    for (i, s) in items.iter().enumerate() {
        b.set(i as u32, s.as_str());
    }
}

impl fs_v1::Server for VolumeFsImpl {
    fn list(
        &mut self,
        params: fs_v1::ListParams,
        mut results: fs_v1::ListResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let page_size = match p.get_page_size() {
            0 => LIST_DEFAULT_PAGE,
            n => (n as usize).min(LIST_MAX_PAGE),
        };
        let token = pry!(pry!(p.get_page_token()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        Promise::from_future(async move {
            let entries = tokio::task::spawn_blocking(move || tree::list_dir(&path))
                .await
                .map_err(|e| Error::failed(format!("list {rel}: {e}")))?
                .map_err(|e| Error::failed(format!("list {rel}: {e}")))?;
            // Entries are name-sorted; the page token is the last name
            // of the previous page (stable under concurrent writes: a
            // new earlier name is missed, never repeated).
            let start = if token.is_empty() {
                0
            } else {
                entries.partition_point(|e| e.name.as_str() <= token.as_str())
            };
            let page: Vec<_> =
                entries[start.min(entries.len())..].iter().take(page_size).cloned().collect();
            let next = if start + page.len() < entries.len() {
                page.last().map(|e| e.name.clone()).unwrap_or_default()
            } else {
                String::new()
            };
            let mut r = results.get();
            r.set_next_page_token(next.as_str());
            let mut list = r.init_entries(page.len() as u32);
            for (i, e) in page.iter().enumerate() {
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
        pry!(self.require(crate::volumes::RIGHT_READ));
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        match tree::stat_entry(&path) {
            Ok(e) => {
                fill_entry(results.get().init_entry(), &e);
                Promise::ok(())
            }
            Err(e) => Promise::err(Error::failed(format!("stat {rel}: {e}"))),
        }
    }

    fn read_file(
        &mut self,
        params: fs_v1::ReadFileParams,
        mut results: fs_v1::ReadFileResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let offset = p.get_offset();
        let limit = p.get_limit();
        let path = pry!(self.resolve(&rel));
        Promise::from_future(async move {
            let (data, total, file_name) = tokio::task::spawn_blocking(move || {
                let meta = std::fs::metadata(&path)?;
                if meta.is_dir() {
                    return Err(std::io::Error::other("is a directory"));
                }
                let total = meta.len();
                if limit == 0 && total > fileio::MAX_FILE_BLOB_BYTES {
                    return Err(std::io::Error::other(format!(
                        "{total} bytes exceeds the {}-byte ceiling — pass offset/limit to \
                         read a range instead",
                        fileio::MAX_FILE_BLOB_BYTES
                    )));
                }
                let want = if limit == 0 {
                    total as usize
                } else {
                    (limit as usize).min(fileio::MAX_FILE_BLOB_BYTES as usize)
                };
                let data = fileio::read_range(&path, offset, want)?;
                let name =
                    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                Ok::<_, std::io::Error>((data, total, name))
            })
            .await
            .map_err(|e| Error::failed(format!("readFile {rel}: {e}")))?
            .map_err(|e| Error::failed(format!("readFile {rel}: {e}")))?;
            let mut r = results.get();
            r.set_total_bytes(total);
            r.set_truncated((data.len() as u64) < total);
            let mut b = r.init_blob();
            b.set_mime_type(fileio::guess_mime(&file_name, &data));
            b.set_file_name(file_name.as_str());
            b.set_data(&data);
            Ok(())
        })
    }

    fn read_lines(
        &mut self,
        params: fs_v1::ReadLinesParams,
        mut results: fs_v1::ReadLinesResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let start_line = p.get_start_line();
        let max_lines = match p.get_max_lines() {
            0 => fileio::READ_LINES_DEFAULT_MAX,
            m => (m as usize).min(fileio::READ_LINES_MAX_MAX),
        };
        let path = pry!(self.resolve(&rel));
        Promise::from_future(async move {
            let read = tokio::task::spawn_blocking(move || {
                let meta = std::fs::metadata(&path)?;
                if meta.is_dir() {
                    return Err(std::io::Error::other("is a directory"));
                }
                fileio::read_lines_range(&path, start_line, max_lines, fileio::READ_LINES_BYTE_CAP)
            })
            .await
            .map_err(|e| Error::failed(format!("readLines {rel}: {e}")))?
            .map_err(|e| Error::failed(format!("readLines {rel}: {e}")))?;
            let mut r = results.get();
            r.set_text(read.text.as_str());
            r.set_byte_offset(read.byte_offset);
            r.set_line_count(read.line_count);
            r.set_more_lines(read.more_lines);
            Ok(())
        })
    }

    fn search(
        &mut self,
        params: fs_v1::SearchParams,
        mut results: fs_v1::SearchResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let req = pry!(pry!(params.get()).get_req());
        let pattern = pry!(pry!(req.get_pattern()).to_str()).to_string();
        if pattern.is_empty() {
            return Promise::err(Error::failed("search: pattern is required".into()));
        }
        let rel = pry!(pry!(req.get_path()).to_str()).to_string();
        let root = pry!(self.resolve(&rel));
        let spec = search::SearchSpec {
            pattern,
            glob: pry!(pry!(req.get_glob()).to_str()).to_string(),
            max_results: match req.get_max_results() {
                0 => search::SEARCH_DEFAULT_MAX,
                m => (m as usize).min(search::SEARCH_MAX_MAX),
            },
            case_insensitive: req.get_case_insensitive(),
            fixed_string: req.get_fixed_string(),
            context_before: (req.get_context_before() as usize).min(search::SEARCH_CONTEXT_MAX),
            context_after: (req.get_context_after() as usize).min(search::SEARCH_CONTEXT_MAX),
            // fs.v1 has no includeIgnored flag (yet): a volume tree is
            // app state, not a git checkout, so the filtered walk stays.
            include_ignored: false,
        };
        Promise::from_future(async move {
            let (matches, truncated) =
                tokio::task::spawn_blocking(move || search::run_search(&root, &spec))
                    .await
                    .map_err(|e| Error::failed(format!("search: {e}")))?
                    .map_err(|e| Error::failed(format!("search: {e}")))?;
            let mut resp = results.get().init_resp();
            resp.set_truncated(truncated);
            let mut list = resp.init_matches(matches.len() as u32);
            for (i, m) in matches.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_path(m.path.as_str());
                b.set_line(m.line);
                b.set_byte_offset(m.byte_offset);
                b.set_text(m.text.as_str());
                fill_text_list(b.reborrow().init_before(m.before.len() as u32), &m.before);
                fill_text_list(b.init_after(m.after.len() as u32), &m.after);
            }
            Ok(())
        })
    }

    fn glob(
        &mut self,
        params: fs_v1::GlobParams,
        mut results: fs_v1::GlobResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let p = pry!(params.get());
        let pattern = pry!(pry!(p.get_pattern()).to_str()).to_string();
        if pattern.is_empty() {
            return Promise::err(Error::failed("glob: pattern is required".into()));
        }
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let root = pry!(self.resolve(&rel));
        let max = match p.get_max_results() {
            0 => search::GLOB_DEFAULT_MAX,
            m => (m as usize).min(search::GLOB_MAX_MAX),
        };
        Promise::from_future(async move {
            let (paths, truncated) =
                tokio::task::spawn_blocking(move || search::run_glob(&root, &pattern, max, false))
                    .await
                    .map_err(|e| Error::failed(format!("glob: {e}")))?
                    .map_err(|e| Error::failed(format!("glob: {e}")))?;
            let mut r = results.get();
            r.set_truncated(truncated);
            let mut list = r.init_paths(paths.len() as u32);
            for (i, path) in paths.iter().enumerate() {
                list.set(i as u32, path.as_str());
            }
            Ok(())
        })
    }

    fn hash(
        &mut self,
        params: fs_v1::HashParams,
        mut results: fs_v1::HashResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        Promise::from_future(async move {
            let (hex, size) = tokio::task::spawn_blocking(move || {
                if std::fs::metadata(&path)?.is_dir() {
                    return Err(std::io::Error::other("is a directory"));
                }
                tree::hash_file(&path)
            })
            .await
            .map_err(|e| Error::failed(format!("hash {rel}: {e}")))?
            .map_err(|e| Error::failed(format!("hash {rel}: {e}")))?;
            let mut r = results.get();
            r.set_sha256(hex.as_str());
            r.set_size_bytes(size);
            Ok(())
        })
    }

    fn du(&mut self, params: fs_v1::DuParams, mut results: fs_v1::DuResults) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        Promise::from_future(async move {
            let sum = tokio::task::spawn_blocking(move || tree::du(&path))
                .await
                .map_err(|e| Error::failed(format!("du {rel}: {e}")))?
                .map_err(|e| Error::failed(format!("du {rel}: {e}")))?;
            let mut r = results.get();
            r.set_apparent_bytes(sum.apparent_bytes);
            r.set_allocated_bytes(sum.allocated_bytes);
            r.set_file_count(sum.file_count);
            r.set_dir_count(sum.dir_count);
            Ok(())
        })
    }

    fn quota(
        &mut self,
        _params: fs_v1::QuotaParams,
        mut results: fs_v1::QuotaResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let limit = crate::volumes::get_volume(&self.db, &self.volume_id)
            .ok()
            .flatten()
            .map(|v| v.quota_bytes.max(0) as u64)
            .unwrap_or(0);
        let root = self.root.clone();
        Promise::from_future(async move {
            let sum = tokio::task::spawn_blocking(move || tree::du(&root))
                .await
                .map_err(|e| Error::failed(format!("quota: {e}")))?
                .map_err(|e| Error::failed(format!("quota: {e}")))?;
            let mut r = results.get();
            r.set_used_bytes(sum.allocated_bytes);
            r.set_limit_bytes(limit);
            Ok(())
        })
    }

    fn open_dir(
        &mut self,
        params: fs_v1::OpenDirParams,
        mut results: fs_v1::OpenDirResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        match std::fs::metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Promise::err(Error::failed(format!("openDir {rel}: not a directory"))),
            Err(e) => return Promise::err(Error::failed(format!("openDir {rel}: {e}"))),
        }
        // Subtree attenuation: the child cap resolves beneath the
        // deeper root; rights still ride the same grant row, so sever
        // and attenuation follow it.
        let client: fs_v1::Client = capnp_rpc::new_client(self.child(path));
        results.get().set_dir(client);
        Promise::ok(())
    }

    fn write_file(
        &mut self,
        params: fs_v1::WriteFileParams,
        _results: fs_v1::WriteFileResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_WRITE));
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let data = pry!(pry!(p.get_blob()).get_data()).to_vec();
        let path = pry!(self.resolve(&rel));
        Promise::from_future(async move {
            tokio::task::spawn_blocking(move || {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, &data)
            })
            .await
            .map_err(|e| Error::failed(format!("writeFile {rel}: {e}")))?
            .map_err(|e| Error::failed(format!("writeFile {rel}: {e}")))?;
            Ok(())
        })
    }

    fn append_file(
        &mut self,
        params: fs_v1::AppendFileParams,
        mut results: fs_v1::AppendFileResults,
    ) -> Promise<(), Error> {
        use std::io::Write;
        pry!(self.require(crate::volumes::RIGHT_WRITE));
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_owned();
        let path = pry!(self.resolve(&rel));
        let offset = p.get_offset();
        let bytes = pry!(pry!(p.get_blob()).get_data());
        if bytes.is_empty() || bytes.len() as u64 > fileio::MAX_FILE_BLOB_BYTES {
            return Promise::err(Error::failed("appendFile requires 1 byte to 16 MiB".into()));
        }
        let data = bytes.to_vec();
        Promise::from_future(async move {
            let size = tokio::task::spawn_blocking(move || {
                // Serialize competing appends to the same inode, including
                // requests via different grants or subtree handles.
                let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
                file.try_lock()?;
                let meta = file.metadata()?;
                if !meta.is_file() || meta.len() != offset {
                    return Err(std::io::Error::other(
                        "expected an existing file of the requested length",
                    ));
                }
                file.write_all(&data)?;
                Ok(offset + data.len() as u64)
            })
            .await
            .map_err(|e| Error::failed(format!("appendFile {rel}: {e}")))?
            .map_err(|e| Error::failed(format!("appendFile {rel}: {e}")))?;
            results.get().set_size_bytes(size);
            Ok(())
        })
    }

    fn mkdir(
        &mut self,
        params: fs_v1::MkdirParams,
        _results: fs_v1::MkdirResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_WRITE));
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        if path.is_file() {
            return Promise::err(Error::failed(format!("mkdir {rel}: exists as a file")));
        }
        match std::fs::create_dir_all(&path) {
            Ok(()) => Promise::ok(()),
            Err(e) => Promise::err(Error::failed(format!("mkdir {rel}: {e}"))),
        }
    }

    fn remove(
        &mut self,
        params: fs_v1::RemoveParams,
        _results: fs_v1::RemoveResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_WRITE));
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let recursive = p.get_recursive();
        let path = pry!(self.resolve(&rel));
        if path == self.root {
            return Promise::err(Error::failed("remove: cannot remove the root".into()));
        }
        Promise::from_future(async move {
            tokio::task::spawn_blocking(move || {
                let meta = std::fs::symlink_metadata(&path)?;
                if meta.is_dir() {
                    if recursive {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_dir(&path)
                    }
                } else {
                    std::fs::remove_file(&path)
                }
            })
            .await
            .map_err(|e| Error::failed(format!("remove {rel}: {e}")))?
            .map_err(|e| Error::failed(format!("remove {rel}: {e}")))?;
            Ok(())
        })
    }

    fn rename(
        &mut self,
        params: fs_v1::RenameParams,
        _results: fs_v1::RenameResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_WRITE));
        let p = pry!(params.get());
        let from_rel = pry!(pry!(p.get_from()).to_str()).to_string();
        let to_rel = pry!(pry!(p.get_to()).to_str()).to_string();
        let from = pry!(self.resolve(&from_rel));
        let to = pry!(self.resolve(&to_rel));
        if let Some(parent) = to.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return Promise::err(Error::failed(format!("rename {to_rel}: mkdir: {e}")));
            }
        }
        // A preflight stat followed by rename would race other volume writers.
        let result = if p.get_no_replace() {
            use rustix::fs::{renameat_with, RenameFlags, CWD};
            renameat_with(CWD, &from, CWD, &to, RenameFlags::NOREPLACE)
                .map_err(std::io::Error::from)
        } else {
            std::fs::rename(&from, &to)
        };
        match result {
            Ok(()) => Promise::ok(()),
            Err(e) => Promise::err(Error::failed(format!("rename {from_rel} -> {to_rel}: {e}"))),
        }
    }

    fn copy(
        &mut self,
        params: fs_v1::CopyParams,
        _results: fs_v1::CopyResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_WRITE));
        let p = pry!(params.get());
        let from_rel = pry!(pry!(p.get_from()).to_str()).to_string();
        let to_rel = pry!(pry!(p.get_to()).to_str()).to_string();
        let from = pry!(self.resolve(&from_rel));
        let to = pry!(self.resolve(&to_rel));
        Promise::from_future(async move {
            tokio::task::spawn_blocking(move || {
                if std::fs::metadata(&from)?.is_dir() {
                    return Err(std::io::Error::other(
                        "is a directory (copy files; use glob + copy for trees)",
                    ));
                }
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                tree::copy_file_reflink(&from, &to)
            })
            .await
            .map_err(|e| Error::failed(format!("copy {from_rel}: {e}")))?
            .map_err(|e| Error::failed(format!("copy {from_rel} -> {to_rel}: {e}")))?;
            Ok(())
        })
    }

    fn changes_since(
        &mut self,
        params: fs_v1::ChangesSinceParams,
        mut results: fs_v1::ChangesSinceResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let p = pry!(params.get());
        let cursor = p.get_cursor();
        let max = match p.get_max_results() {
            0 => 1000,
            m => (m as usize).min(5000),
        };
        // Scoped to this cap's root, so a subtree cap (openDir) only
        // reports changes beneath it — attenuation gives scoping free.
        let root = self.root.clone();
        Promise::from_future(async move {
            let (changes, truncated) =
                tokio::task::spawn_blocking(move || tree::changes_since(&root, cursor, max))
                    .await
                    .map_err(|e| Error::failed(format!("changesSince: {e}")))?
                    .map_err(|e| Error::failed(format!("changesSince: {e}")))?;
            // nextCursor = newest returned mtime (oldest-first, so on a
            // truncated page this is a middle mtime and the caller pages
            // forward); the request cursor unchanged when nothing moved
            // (idempotent drain, memos convention).
            let next = changes.last().map(|c| c.modified_ms).unwrap_or(cursor);
            let mut r = results.get();
            r.set_next_cursor(next);
            r.set_truncated(truncated);
            let mut list = r.init_changes(changes.len() as u32);
            for (i, c) in changes.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_path(c.rel_path.as_str());
                // v1 is mtime-based; creation vs modification isn't
                // distinguished (both bump mtime) — always "modified".
                b.set_kind("modified");
                b.set_modified_ms(c.modified_ms);
                b.set_size_bytes(c.size_bytes);
            }
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: fs_v1::WatchParams,
        mut results: fs_v1::WatchResults,
    ) -> Promise<(), Error> {
        pry!(self.require(crate::volumes::RIGHT_READ));
        let Some(reg) = self.watch_reg.clone() else {
            return Promise::err(Error::unimplemented(
                "fs: watch is unavailable on this handle".into(),
            ));
        };
        // The caller's persistable Trigger. cap.v1 save()ing it mints a
        // durable token (the membrane asks the Sink's Recreatable.key
        // for its recreate key + wakeup policy —
        // docs/durable-held-caps.md), so fires survive the consumer's
        // hibernation.
        let notify = pry!((|| -> Result<_, Error> {
            params
                .get()?
                .get_req()?
                .get_notify_me()
                .get_as_capability::<darude_runtime::cap_v1::Client>()
        })());
        let db = self.db.clone();
        let volume_id = self.volume_id.clone();
        let root = self.root.clone();
        let root_str = root.to_string_lossy().into_owned();
        Promise::from_future(async move {
            let saved = notify.save_request().send().promise.await?;
            let token = std::str::from_utf8(saved.get()?.get_token()?)
                .map_err(|e| Error::failed(format!("watch: token not utf8: {e}")))?
                .to_string();
            // Persist the registration (re-armed across platform restart)
            // and hand it to the live poller.
            let now = crate::auth::wall_clock_millis();
            let row = token.clone();
            db.with(|c| -> anyhow::Result<()> {
                c.execute(
                    "INSERT OR REPLACE INTO volume_watches
                       (token, volume_id, root_path, created_at) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![row, volume_id, root_str, now],
                )?;
                Ok(())
            })
            .map_err(|e| Error::failed(format!("watch: persist: {e}")))?;
            reg.register(token.clone(), root);
            let watch_cap: fs_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token, reg, db, notify });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `fs.v1 watch()`: `stop()` forgets the
/// saved Trigger, drops the platform watch registration, and deletes
/// the persisted row. Idempotent. (Dropping the cap without stop() does
/// NOT end the watch — durability is by save/forget, not refcount.)
pub struct WatchImpl {
    token: String,
    reg: Rc<super::volume_watch::VolumeWatchRegistry>,
    db: Db,
    notify: darude_runtime::cap_v1::Client,
}

impl fs_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: fs_v1::watch::StopParams,
        _results: fs_v1::watch::StopResults,
    ) -> Promise<(), Error> {
        self.reg.deregister(&self.token);
        let token = self.token.clone();
        let db = self.db.clone();
        let notify = self.notify.clone();
        Promise::from_future(async move {
            // forget() routes through the caretaker: deletes the
            // sturdy_ref + saved_cap rows (owner-checked). Idempotent.
            let mut req = notify.forget_request();
            req.get().set_token(token.as_bytes());
            let _ = req.send().promise.await;
            let t = token.clone();
            let _ = db.with(|c| -> anyhow::Result<()> {
                c.execute("DELETE FROM volume_watches WHERE token = ?1", rusqlite::params![t])?;
                Ok(())
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darude_broker::GrantParams;

    fn setup(tag: &str) -> (Arc<Broker>, Db, PathBuf, crate::volumes::VolumeRow) {
        let db = Db::memory().unwrap();
        let broker = Arc::new(Broker::new(db.clone()).unwrap());
        let data_dir = std::env::temp_dir().join(format!("vol-rpc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_dir);
        std::fs::create_dir_all(&data_dir).unwrap();
        db.with(|c| {
            for (id, ty) in [("alice", "user"), ("inst", "app_instance")] {
                c.execute(
                    "INSERT INTO objects (id, type, name, created_at) VALUES (?1, ?2, ?1, 0)",
                    rusqlite::params![id, ty],
                )
                .unwrap();
            }
            c.execute(
                "INSERT INTO users (id, handle, display_name, is_admin, created_at)
                 VALUES ('alice','alice','Alice',0,0)",
                [],
            )
            .unwrap();
        });
        let alice = crate::users::get_user_by_id(&db, "alice").unwrap().unwrap();
        let vol = crate::volumes::create_volume(&broker, &db, &alice, "media", &data_dir).unwrap();
        (broker, db, data_dir, vol)
    }

    fn grant(broker: &Broker, vol: &crate::volumes::VolumeRow, rights: &[&str]) -> String {
        broker
            .grant_capability(&GrantParams {
                subject_id: "inst".into(),
                object_id: vol.id.clone(),
                rights: rights.iter().map(|r| r.to_string()).collect(),
                parent_id: Some(vol.owner_cap.clone()),
                logical: None,
                display_tag: Some("volume-share".into()),
                offerer_username: Some("alice".into()),
                offer_label: Some("media".into()),
                offer_interface: Some(crate::volumes::FS_IFACE.into()),
            })
            .unwrap()
    }

    fn client(
        broker: &Arc<Broker>,
        db: &Db,
        data_dir: &std::path::Path,
        vol: &crate::volumes::VolumeRow,
        cap_id: &str,
    ) -> fs_v1::Client {
        capnp_rpc::new_client(VolumeFsImpl {
            db: db.clone(),
            broker: broker.clone(),
            root: crate::volumes::volume_dir(data_dir, &vol.id),
            volume_id: vol.id.clone(),
            authority_cap_id: cap_id.into(),
            watch_reg: None,
        })
    }

    async fn write(c: &fs_v1::Client, path: &str, data: &[u8]) -> Result<(), Error> {
        let mut req = c.write_file_request();
        {
            let mut p = req.get();
            p.set_path(path);
            let mut b = p.init_blob();
            b.set_mime_type("text/plain");
            b.set_file_name("f");
            b.set_data(data);
        }
        req.send().promise.await.map(|_| ())
    }

    #[tokio::test]
    async fn volume_append_checks_length_and_authority() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, db, dir, vol) = setup("append");
                let cap = grant(&broker, &vol, &["read", "write"]);
                let c = client(&broker, &db, &dir, &vol, &cap);
                let view = grant(&broker, &vol, &["read"]);
                let reader = client(&broker, &db, &dir, &vol, &view);
                async fn append(c: &fs_v1::Client, path: &str, offset: u64) -> Result<u64, Error> {
                    let mut req = c.append_file_request();
                    req.get().set_path(path);
                    req.get().set_offset(offset);
                    req.get().init_blob().set_data(b"XYZ");
                    Ok(req.send().promise.await?.get()?.get_size_bytes())
                }
                assert!(append(&c, "part", 0).await.is_err());
                write(&c, "part", b"abc").await.unwrap();
                assert!(append(&reader, "part", 3).await.is_err());
                assert!(append(&c, "../part", 3).await.is_err());
                assert!(append(&c, "part", 5).await.is_err());
                let (a, b) = tokio::join!(append(&c, "part", 3), append(&c, "part", 3));
                assert_ne!(a.is_ok(), b.is_ok());
                assert_eq!(a.or(b).unwrap(), 6);
                assert!(append(&c, "part", 3).await.is_err());
                let mut req = c.read_file_request();
                req.get().set_path("part");
                let resp = req.send().promise.await.unwrap();
                assert_eq!(resp.get().unwrap().get_blob().unwrap().get_data().unwrap(), b"abcXYZ");
                let _ = std::fs::remove_dir_all(dir);
            })
            .await;
    }

    #[tokio::test]
    async fn exclusive_rename_publishes_only_one_writer() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, db, dir, vol) = setup("publish");
                let cap = grant(&broker, &vol, &["read", "write"]);
                let c = client(&broker, &db, &dir, &vol, &cap);
                write(&c, "first", b"one").await.unwrap();
                write(&c, "second", b"two").await.unwrap();
                let publish = |from: &'static str, exclusive| {
                    let mut req = c.rename_request();
                    req.get().set_from(from);
                    req.get().set_to("published");
                    req.get().set_no_replace(exclusive);
                    req.send().promise
                };
                let (a, b) = tokio::join!(publish("first", true), publish("second", true));
                assert_ne!(a.is_ok(), b.is_ok());
                let root = crate::volumes::volume_dir(&dir, &vol.id);
                let (winner, loser, remaining) =
                    if a.is_ok() { (b"one", b"two", "second") } else { (b"two", b"one", "first") };
                assert_eq!(std::fs::read(root.join("published")).unwrap(), winner);
                assert_eq!(std::fs::read(root.join(remaining)).unwrap(), loser);
                publish(remaining, false).await.unwrap();
                assert_eq!(std::fs::read(root.join("published")).unwrap(), loser);
                let _ = std::fs::remove_dir_all(dir);
            })
            .await;
    }

    // The full loop: write → list/stat → readFile → rename-as-publish →
    // copy → hash → du, all through the capnp surface at write rights.
    #[tokio::test]
    async fn volume_fs_read_write_roundtrip() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, db, dir, vol) = setup("rw");
                let cap = grant(&broker, &vol, &["read", "write"]);
                let c = client(&broker, &db, &dir, &vol, &cap);

                write(&c, "incoming/movie.mkv", b"bytes!").await.unwrap();

                // rename is the publish primitive.
                let mut rn = c.rename_request();
                {
                    let mut p = rn.get();
                    p.set_from("incoming/movie.mkv");
                    p.set_to("complete/movie.mkv");
                }
                rn.send().promise.await.unwrap();

                let mut rd = c.read_file_request();
                rd.get().set_path("complete/movie.mkv");
                let resp = rd.send().promise.await.unwrap();
                let r = resp.get().unwrap();
                assert_eq!(r.get_blob().unwrap().get_data().unwrap(), b"bytes!");
                assert_eq!(r.get_total_bytes(), 6);

                let mut cp = c.copy_request();
                {
                    let mut p = cp.get();
                    p.set_from("complete/movie.mkv");
                    p.set_to("complete/copy.mkv");
                }
                cp.send().promise.await.unwrap();

                let mut h = c.hash_request();
                h.get().set_path("complete/copy.mkv");
                let resp = h.send().promise.await.unwrap();
                assert_eq!(resp.get().unwrap().get_size_bytes(), 6);

                let mut ls = c.list_request();
                ls.get().set_path("complete");
                let resp = ls.send().promise.await.unwrap();
                let names: Vec<String> = resp
                    .get()
                    .unwrap()
                    .get_entries()
                    .unwrap()
                    .iter()
                    .map(|e| e.get_name().unwrap().to_str().unwrap().to_string())
                    .collect();
                assert_eq!(names, vec!["copy.mkv", "movie.mkv"]);

                let du = c.du_request().send().promise.await.unwrap();
                assert_eq!(du.get().unwrap().get_file_count(), 2);

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    // A read grant refuses every mutation with a model-readable error;
    // severing the grant kills the whole surface on the next call.
    #[tokio::test]
    async fn volume_fs_rights_and_sever() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, db, dir, vol) = setup("ro");
                std::fs::write(crate::volumes::volume_dir(&dir, &vol.id).join("a.txt"), b"x")
                    .unwrap();
                let cap = grant(&broker, &vol, &["read"]);
                let c = client(&broker, &db, &dir, &vol, &cap);

                let mut st = c.stat_request();
                st.get().set_path("a.txt");
                assert_eq!(
                    st.send()
                        .promise
                        .await
                        .unwrap()
                        .get()
                        .unwrap()
                        .get_entry()
                        .unwrap()
                        .get_size_bytes(),
                    1
                );

                let err = write(&c, "b.txt", b"nope").await.unwrap_err();
                assert!(err.to_string().contains("does not include 'write'"), "{err}");

                broker.sever(&cap, "test").unwrap();
                let mut st = c.stat_request();
                st.get().set_path("a.txt");
                let err = match st.send().promise.await {
                    Ok(_) => panic!("severed cap must refuse"),
                    Err(e) => e,
                };
                assert!(err.to_string().contains("revoked"), "{err}");

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    // Confinement: absolute / .. / symlink-escape paths are refused,
    // and an openDir subtree cap cannot see outside its root.
    #[tokio::test]
    async fn volume_fs_confines_paths_and_subtrees() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, db, dir, vol) = setup("confine");
                let root = crate::volumes::volume_dir(&dir, &vol.id);
                std::fs::create_dir_all(root.join("sub")).unwrap();
                std::fs::write(root.join("top.txt"), b"top").unwrap();
                std::fs::write(root.join("sub/in.txt"), b"in").unwrap();
                std::os::unix::fs::symlink("/etc", root.join("out")).unwrap();
                let cap = grant(&broker, &vol, &["read", "write"]);
                let c = client(&broker, &db, &dir, &vol, &cap);

                for bad in ["/etc/passwd", "../../etc/passwd", "out/passwd"] {
                    let mut rd = c.read_file_request();
                    rd.get().set_path(bad);
                    assert!(rd.send().promise.await.is_err(), "must refuse {bad}");
                }

                let mut od = c.open_dir_request();
                od.get().set_path("sub");
                let sub = od.send().promise.await.unwrap().get().unwrap().get_dir().unwrap();
                let mut rd = sub.read_file_request();
                rd.get().set_path("in.txt");
                assert_eq!(
                    rd.send()
                        .promise
                        .await
                        .unwrap()
                        .get()
                        .unwrap()
                        .get_blob()
                        .unwrap()
                        .get_data()
                        .unwrap(),
                    b"in"
                );
                // The subtree cap can't reach the volume root's files.
                let mut rd = sub.read_file_request();
                rd.get().set_path("../top.txt");
                assert!(rd.send().promise.await.is_err());

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    // changesSince: the mtime drain — cursor 0 sees new files, the
    // returned nextCursor filters them out next time, and a subtree cap
    // only reports its own subtree.
    #[tokio::test]
    async fn volume_fs_changes_since() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, db, dir, vol) = setup("changes");
                let root = crate::volumes::volume_dir(&dir, &vol.id);
                std::fs::create_dir_all(root.join("complete")).unwrap();
                std::fs::write(root.join("complete/a.mkv"), b"aaa").unwrap();
                std::fs::write(root.join("top.txt"), b"t").unwrap();
                let cap = grant(&broker, &vol, &["read"]);
                let c = client(&broker, &db, &dir, &vol, &cap);

                // From cursor 0: both files, and a usable nextCursor.
                let mut req = c.changes_since_request();
                req.get().set_cursor(0);
                let resp = req.send().promise.await.unwrap();
                let r = resp.get().unwrap();
                let paths: Vec<String> = r
                    .get_changes()
                    .unwrap()
                    .iter()
                    .map(|c| c.get_path().unwrap().to_str().unwrap().to_string())
                    .collect();
                assert!(paths.contains(&"complete/a.mkv".to_string()), "{paths:?}");
                assert!(paths.contains(&"top.txt".to_string()), "{paths:?}");
                let next = r.get_next_cursor();
                assert!(next > 0);

                // From nextCursor: nothing new (idempotent drain).
                let mut req = c.changes_since_request();
                req.get().set_cursor(next);
                let resp = req.send().promise.await.unwrap();
                assert_eq!(resp.get().unwrap().get_changes().unwrap().len(), 0);

                // A subtree cap (openDir complete/) reports only its subtree.
                let mut od = c.open_dir_request();
                od.get().set_path("complete");
                let sub = od.send().promise.await.unwrap().get().unwrap().get_dir().unwrap();
                let mut req = sub.changes_since_request();
                req.get().set_cursor(0);
                let resp = req.send().promise.await.unwrap();
                let paths: Vec<String> = resp
                    .get()
                    .unwrap()
                    .get_changes()
                    .unwrap()
                    .iter()
                    .map(|c| c.get_path().unwrap().to_str().unwrap().to_string())
                    .collect();
                // Rooted at complete/, so the entry is "a.mkv", and top.txt
                // is invisible.
                assert_eq!(paths, vec!["a.mkv".to_string()]);

                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }

    // A context-less handle (watch_reg = None, as in these tests) reports
    // watch unavailable rather than half-registering. The wired path (a
    // real registry + Trigger save) is exercised by the platform, not
    // unit-testable here without the full membrane/sturdy-ref stack.
    #[tokio::test]
    async fn volume_fs_watch_unavailable_without_context() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (broker, db, dir, vol) = setup("watch");
                let cap = grant(&broker, &vol, &["read"]);
                let c = client(&broker, &db, &dir, &vol, &cap);
                let req = c.watch_request();
                let err = match req.send().promise.await {
                    Ok(_) => panic!("watch without context must error"),
                    Err(e) => e,
                };
                assert!(err.to_string().contains("unavailable"), "{err}");
                let _ = std::fs::remove_dir_all(&dir);
            })
            .await;
    }
}
