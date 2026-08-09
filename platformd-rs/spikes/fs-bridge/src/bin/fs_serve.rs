// A standalone fs.v1 server over a UDS, backed by a real directory —
// the same read surface VolumeFsImpl serves in the platform, using the
// same darude-fs engine, but without the broker/rights plumbing. Stands
// in for a provider grain so the bridge can be proven against REAL fs.v1
// wire calls. Read methods are implemented; the rest error (the bridge
// is read-only v1).

use anyhow::{anyhow, Context, Result};
use capnp::capability::Promise;
use capnp_rpc::{pry, rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_fs::{fileio, tree};
use fs_bridge_spike::fs_v1_capnp::fs_v1;
use std::path::PathBuf;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

struct FsServe {
    root: PathBuf,
}

impl FsServe {
    fn resolve(&self, rel: &str) -> Result<PathBuf, capnp::Error> {
        tree::resolve_beneath(&self.root, rel).map_err(capnp::Error::failed)
    }
}

fn fill_entry(mut b: fs_v1::entry::Builder, e: &tree::Entry) {
    b.set_name(e.name.as_str());
    b.set_kind(e.kind);
    b.set_size_bytes(e.size_bytes);
    b.set_allocated_bytes(e.allocated_bytes);
    b.set_modified_ms(e.modified_ms);
}

fn unimpl<T>() -> Promise<T, capnp::Error> {
    Promise::err(capnp::Error::unimplemented("fs-serve: read-only test server".into()))
}

impl fs_v1::Server for FsServe {
    fn stat(
        &mut self,
        params: fs_v1::StatParams,
        mut results: fs_v1::StatResults,
    ) -> Promise<(), capnp::Error> {
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        match tree::stat_entry(&path) {
            Ok(e) => {
                fill_entry(results.get().init_entry(), &e);
                Promise::ok(())
            }
            Err(e) => Promise::err(capnp::Error::failed(format!("stat {rel}: {e}"))),
        }
    }

    fn list(
        &mut self,
        params: fs_v1::ListParams,
        mut results: fs_v1::ListResults,
    ) -> Promise<(), capnp::Error> {
        let rel = pry!(pry!(pry!(params.get()).get_path()).to_str()).to_string();
        let path = pry!(self.resolve(&rel));
        match tree::list_dir(&path) {
            Ok(entries) => {
                let mut r = results.get();
                r.set_next_page_token("");
                let mut list = r.init_entries(entries.len() as u32);
                for (i, e) in entries.iter().enumerate() {
                    fill_entry(list.reborrow().get(i as u32), e);
                }
                Promise::ok(())
            }
            Err(e) => Promise::err(capnp::Error::failed(format!("list {rel}: {e}"))),
        }
    }

    fn read_file(
        &mut self,
        params: fs_v1::ReadFileParams,
        mut results: fs_v1::ReadFileResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let rel = pry!(pry!(p.get_path()).to_str()).to_string();
        let offset = p.get_offset();
        let limit = p.get_limit();
        let path = pry!(self.resolve(&rel));
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => return Promise::err(capnp::Error::failed(format!("readFile {rel}: {e}"))),
        };
        if meta.is_dir() {
            return Promise::err(capnp::Error::failed(format!("readFile {rel}: is a directory")));
        }
        let total = meta.len();
        let want = if limit == 0 {
            total as usize
        } else {
            (limit as usize).min(fileio::MAX_FILE_BLOB_BYTES as usize)
        };
        let data = match fileio::read_range(&path, offset, want) {
            Ok(d) => d,
            Err(e) => return Promise::err(capnp::Error::failed(format!("readFile {rel}: {e}"))),
        };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut r = results.get();
        r.set_total_bytes(total);
        r.set_truncated((data.len() as u64) < total);
        let mut b = r.init_blob();
        b.set_mime_type(fileio::guess_mime(&name, &data));
        b.set_file_name(name.as_str());
        b.set_data(&data);
        Promise::ok(())
    }

    // --- unused by the read-only bridge; error cleanly ---
    fn read_lines(&mut self, _: fs_v1::ReadLinesParams, _: fs_v1::ReadLinesResults) -> Promise<(), capnp::Error> { unimpl() }
    fn search(&mut self, _: fs_v1::SearchParams, _: fs_v1::SearchResults) -> Promise<(), capnp::Error> { unimpl() }
    fn glob(&mut self, _: fs_v1::GlobParams, _: fs_v1::GlobResults) -> Promise<(), capnp::Error> { unimpl() }
    fn hash(&mut self, _: fs_v1::HashParams, _: fs_v1::HashResults) -> Promise<(), capnp::Error> { unimpl() }
    fn du(&mut self, _: fs_v1::DuParams, _: fs_v1::DuResults) -> Promise<(), capnp::Error> { unimpl() }
    fn quota(&mut self, _: fs_v1::QuotaParams, _: fs_v1::QuotaResults) -> Promise<(), capnp::Error> { unimpl() }
    fn open_dir(&mut self, _: fs_v1::OpenDirParams, _: fs_v1::OpenDirResults) -> Promise<(), capnp::Error> { unimpl() }
    fn write_file(&mut self, _: fs_v1::WriteFileParams, _: fs_v1::WriteFileResults) -> Promise<(), capnp::Error> { unimpl() }
    fn mkdir(&mut self, _: fs_v1::MkdirParams, _: fs_v1::MkdirResults) -> Promise<(), capnp::Error> { unimpl() }
    fn remove(&mut self, _: fs_v1::RemoveParams, _: fs_v1::RemoveResults) -> Promise<(), capnp::Error> { unimpl() }
    fn rename(&mut self, _: fs_v1::RenameParams, _: fs_v1::RenameResults) -> Promise<(), capnp::Error> { unimpl() }
    fn copy(&mut self, _: fs_v1::CopyParams, _: fs_v1::CopyResults) -> Promise<(), capnp::Error> { unimpl() }
    fn changes_since(&mut self, _: fs_v1::ChangesSinceParams, _: fs_v1::ChangesSinceResults) -> Promise<(), capnp::Error> { unimpl() }
    fn watch(&mut self, _: fs_v1::WatchParams, _: fs_v1::WatchResults) -> Promise<(), capnp::Error> { unimpl() }
}

async fn run_one(stream: tokio::net::UnixStream, root: PathBuf) -> Result<()> {
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        rpc_twoparty_capnp::Side::Server,
        Default::default(),
    );
    let client: fs_v1::Client = capnp_rpc::new_client(FsServe { root });
    RpcSystem::new(Box::new(network), Some(client.client)).await?;
    Ok(())
}

fn main() -> Result<()> {
    let sock = std::env::args().nth(1).ok_or_else(|| anyhow!("usage: fs-serve <sock> <root>"))?;
    let root = PathBuf::from(std::env::args().nth(2).ok_or_else(|| anyhow!("root required"))?);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).with_context(|| format!("bind {sock}"))?;
        eprintln!("SERVE: fs.v1 on {sock} root={}", root.display());
        loop {
            let (stream, _) = listener.accept().await.context("accept")?;
            let root = root.clone();
            tokio::task::spawn_local(async move {
                if let Err(e) = run_one(stream, root).await {
                    eprintln!("SERVE: conn ended: {e}");
                }
            });
        }
    })
}
