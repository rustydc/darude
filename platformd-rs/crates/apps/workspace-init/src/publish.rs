// darude-publish — submit an app built in this workspace to the Darude
// server it runs on (docs/grain-updates.md). The same binary under another
// name, like the terminal bridge: a short-lived client of the grain's
// publish.v1 cap, reached over a local socket.
//
// It can also pack the image. A workspace has no Docker and can't run
// one, but a single-layer OCI image is only a tar and three small JSON
// files, so a plain `rootfs/` directory is enough.

use anyhow::{anyhow, bail, Context, Result};
use capnp::capability::FromClientHook;
use capnp_rpc::{rpc_twoparty_capnp, twoparty, RpcSystem};
use darude_runtime::publisher;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

/// The grain's publish.v1 cap, once the platform has delivered it.
pub type Slot = Rc<RefCell<Option<publisher::Client>>>;

const CHUNK: usize = 4 * 1024 * 1024;
const POLL: Duration = Duration::from_secs(5);

const HELP: &str = r#"Submit an app to this Darude server. An admin decides whether to publish it.

usage: darude-publish DIR [--note TEXT] [--new] [--wait]
       darude-publish --status ID

  --note TEXT   tell the admin what this is or what changed
  --new         add a separate app, even if one with this id was uploaded before
  --wait        wait for the decision (exit 0 published, 3 denied or replaced)
  --status ID   what became of an earlier submission

DIR holds:
  darude.app.yaml   the manifest (below)
  rootfs/           the app's whole filesystem; packed into the image for you
                    (or a ready-made OCI archive at the manifest's `archive:`)
  icon.svg          optional, if the manifest says `icon: icon.svg`

If an uploaded app has the same `id`, this is an update to it. Its grains keep
running their current version until their owners update them.

A minimal darude.app.yaml:

  id: my-app
  name: My App
  version: "1.0.0"
  runtime:
    type: image
    image: "darude.local/my-app"
    archive: img.tar
    command: ["/my-app"]        # path inside rootfs/
    port: 8080                  # where it serves HTTP, if it does
  routes:
    - { path: /, type: http }

The app runs from rootfs/ alone: nothing of this workspace is there, so use a
static binary or include everything it needs. It keeps its data in
$DARUDE_STATE_DIR; everything else is reset when it restarts. It has no
internet access unless the manifest asks for it:

  requires:
    net: { egress: true }       # or a list of hosts: { egress: [example.com] }
"#;

pub fn socket_path() -> PathBuf {
    let dir = std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(dir).join("publish.v1.sock")
}

/// Hand the cap to local callers. Reaching the socket takes running a
/// process here, which the workspace already treats as full control of it.
pub async fn serve_local(path: &Path, slot: Slot) -> Result<()> {
    let _ = std::fs::remove_file(path);
    let listener =
        tokio::net::UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    loop {
        let (stream, _) = listener.accept().await?;
        // No cap: hang up, and the client explains.
        let Some(cap) = slot.borrow().clone() else { continue };
        let (read, write) = stream.into_split();
        let network = twoparty::VatNetwork::new(
            futures::io::BufReader::new(read.compat()),
            futures::io::BufWriter::new(write.compat_write()),
            rpc_twoparty_capnp::Side::Server,
            Default::default(),
        );
        let bootstrap = capnp::capability::Client::new(cap.into_client_hook());
        let rpc = RpcSystem::new(Box::new(network), Some(bootstrap));
        tokio::task::spawn_local(async move {
            let _ = rpc.await;
        });
    }
}

#[derive(Debug, Default, PartialEq)]
struct Args {
    dir: Option<PathBuf>,
    note: String,
    as_new: bool,
    wait: bool,
    status: Option<String>,
}

fn parse_args(argv: impl IntoIterator<Item = String>) -> Result<Args> {
    let mut a = Args::default();
    let mut argv = argv.into_iter();
    while let Some(arg) = argv.next() {
        let mut value = || argv.next().ok_or_else(|| anyhow!("{arg} needs a value"));
        match arg.as_str() {
            "--note" => a.note = value()?,
            "--status" => a.status = Some(value()?),
            "--new" => a.as_new = true,
            "--wait" => a.wait = true,
            _ if arg.starts_with('-') => bail!("unknown option {arg} (see --help)"),
            _ if a.dir.is_some() => bail!("one directory at a time (see --help)"),
            _ => a.dir = Some(arg.into()),
        }
    }
    if a.dir.is_some() == a.status.is_some() {
        bail!("say which directory to publish (see --help)");
    }
    Ok(a)
}

/// Entry point under the name `darude-publish`. Returns the exit code.
pub fn run() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() || argv.iter().any(|a| a == "--help" || a == "-h") {
        print!("{HELP}");
        return if argv.is_empty() { 2 } else { 0 };
    }
    let result = parse_args(argv).and_then(|args| {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        tokio::task::LocalSet::new().block_on(&rt, publish(args))
    });
    result.unwrap_or_else(|e| {
        eprintln!("darude-publish: {e:#}");
        1
    })
}

async fn publish(args: Args) -> Result<i32> {
    // Everything local first, so a bad package never starts an upload.
    let package = args.dir.as_deref().map(Package::read).transpose()?;
    let publisher = connect().await?;
    let id = match (package, args.status) {
        (Some(package), _) => {
            let (id, summary) = send(&publisher, &package, &args.note, args.as_new).await?;
            println!("Submitted {summary}.");
            println!("An admin decides under Access → Requests. Submission {id}");
            id
        }
        (None, Some(id)) => {
            println!("{}", status(&publisher, &id).await?);
            id
        }
        (None, None) => unreachable!("parse_args wants one of them"),
    };
    if !args.wait {
        return Ok(0);
    }
    loop {
        match status(&publisher, &id).await?.as_str() {
            "pending" => tokio::time::sleep(POLL).await,
            "published" => {
                println!("Published.");
                return Ok(0);
            }
            other => {
                println!("Not published: {other}.");
                return Ok(3);
            }
        }
    }
}

async fn connect() -> Result<publisher::Client> {
    let path = socket_path();
    let stream = tokio::net::UnixStream::connect(&path)
        .await
        .with_context(|| format!("connect {} (is this a Workspace?)", path.display()))?;
    let (read, write) = stream.into_split();
    let network = twoparty::VatNetwork::new(
        futures::io::BufReader::new(read.compat()),
        futures::io::BufWriter::new(write.compat_write()),
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    );
    let mut rpc = RpcSystem::new(Box::new(network), None);
    let cap: publisher::Client = rpc.bootstrap(rpc_twoparty_capnp::Side::Server);
    tokio::task::spawn_local(async move {
        let _ = rpc.await;
    });
    Ok(cap)
}

/// A dropped connection means the workspace had no cap to give us.
fn explain(e: capnp::Error) -> anyhow::Error {
    if e.kind == capnp::ErrorKind::Disconnected {
        return anyhow!(
            "this Workspace isn’t allowed to publish. Its owner can allow it by accepting \
             the Workspace update in Darude"
        );
    }
    anyhow!("{}", e.extra.trim_start_matches("remote exception: "))
}

async fn status(publisher: &publisher::Client, id: &str) -> Result<String> {
    let mut req = publisher.status_request();
    req.get().set_id(id);
    let reply = req.send().promise.await.map_err(explain)?;
    Ok(reply.get()?.get_status()?.to_str()?.to_string())
}

async fn send(
    publisher: &publisher::Client,
    package: &Package,
    note: &str,
    as_new: bool,
) -> Result<(String, String)> {
    let mut req = publisher.submit_request();
    req.get().set_note(note);
    req.get().set_as_new(as_new);
    let reply = req.send().promise.await.map_err(explain)?;
    let upload = reply.get()?.get_upload()?;
    let mut buf = vec![0; CHUNK];
    for (name, path) in &package.files {
        let mut file =
            std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut req = upload.write_request();
            req.get().set_path(name.as_str());
            req.get().set_data(&buf[..n]);
            req.send().promise.await.map_err(explain)?;
        }
    }
    let reply = upload.finish_request().send().promise.await.map_err(explain)?;
    let r = reply.get()?;
    Ok((r.get_id()?.to_str()?.to_string(), r.get_summary()?.to_str()?.to_string()))
}

#[derive(serde::Deserialize)]
struct Manifest {
    icon: Option<String>,
    runtime: Runtime,
}

#[derive(serde::Deserialize)]
struct Runtime {
    archive: Option<String>,
}

/// The files to send: only what the manifest names. An app directory is
/// often a source tree too, with things nobody meant to upload.
struct Package {
    files: Vec<(String, PathBuf)>,
    /// Holds a packed image until it has been sent.
    _scratch: Option<Scratch>,
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Package {
    fn read(dir: &Path) -> Result<Self> {
        const MANIFEST: &str = "darude.app.yaml";
        let yaml = std::fs::read_to_string(dir.join(MANIFEST))
            .with_context(|| format!("read {}", dir.join(MANIFEST).display()))?;
        let manifest: Manifest =
            serde_yaml::from_str(&yaml).with_context(|| format!("parse {MANIFEST}"))?;
        let archive = manifest
            .runtime
            .archive
            .ok_or_else(|| anyhow!("{MANIFEST} needs `archive: img.tar` under `runtime:`"))?;
        let inside = |p: &str| Path::new(p).components().all(|c| matches!(c, Component::Normal(_)));
        let mut files = vec![(MANIFEST.to_string(), dir.join(MANIFEST))];
        if let Some(icon) = manifest.icon {
            if !inside(&icon) {
                bail!("`icon:` must be inside {}", dir.display());
            }
            files.push((icon.clone(), dir.join(icon)));
        }
        if !inside(&archive) {
            bail!("`archive:` must be inside {}", dir.display());
        }
        let rootfs = dir.join("rootfs");
        let mut scratch = None;
        let image = if rootfs.is_dir() {
            let tmp = std::env::temp_dir().join(format!("darude-publish-{}", std::process::id()));
            std::fs::create_dir(&tmp).with_context(|| format!("create {}", tmp.display()))?;
            let tmp = scratch.insert(Scratch(tmp));
            eprintln!("Packing {}…", rootfs.display());
            pack(&rootfs, &tmp.0)?
        } else {
            dir.join(&archive)
        };
        if !image.is_file() {
            bail!("{} has neither rootfs/ nor {archive}", dir.display());
        }
        files.push((archive, image));
        Ok(Self { files, _scratch: scratch })
    }
}

/// Pack a directory into a single-layer OCI archive. The same files always
/// give the same image, so republishing an unchanged app is recognized.
fn pack(rootfs: &Path, tmp: &Path) -> Result<PathBuf> {
    let blobs = tmp.join("oci/blobs/sha256");
    std::fs::create_dir_all(&blobs)?;
    let layer = tmp.join("layer.tar");
    tar(rootfs, &layer, &["."])?;
    let mut hash = Sha256::new();
    let layer_size = std::io::copy(&mut std::fs::File::open(&layer)?, &mut hash)?;
    let layer_digest = format!("{:x}", hash.finalize());
    std::fs::rename(&layer, blobs.join(&layer_digest))?;

    let blob = |v: &serde_json::Value| -> Result<(String, usize)> {
        let bytes = serde_json::to_vec(v)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        std::fs::write(blobs.join(&digest), &bytes)?;
        Ok((format!("sha256:{digest}"), bytes.len()))
    };
    let (config, config_size) = blob(&serde_json::json!({
        "architecture": if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" },
        "os": "linux",
        "config": {},
        "rootfs": { "type": "layers", "diff_ids": [format!("sha256:{layer_digest}")] },
    }))?;
    let (manifest, manifest_size) = blob(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config, "size": config_size,
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": format!("sha256:{layer_digest}"), "size": layer_size,
        }],
    }))?;
    let index = serde_json::json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "digest": manifest, "size": manifest_size,
        }],
    });
    let oci = tmp.join("oci");
    std::fs::write(oci.join("index.json"), serde_json::to_vec(&index)?)?;
    std::fs::write(oci.join("oci-layout"), br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    let image = tmp.join("img.tar");
    tar(&oci, &image, &["oci-layout", "index.json", "blobs"])?;
    Ok(image)
}

fn tar(dir: &Path, out: &Path, members: &[&str]) -> Result<()> {
    let run = Command::new("tar")
        .args(["--sort=name", "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner"])
        .args(["--format=gnu", "-C"])
        .arg(dir)
        .arg("-cf")
        .arg(out)
        .args(members)
        .output()
        .context("run tar")?;
    if !run.status.success() {
        bail!("pack {}: {}", dir.display(), String::from_utf8_lossy(&run.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Result<Args> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn arguments() {
        let a = args(&["app", "--note", "fixes login", "--wait"]).unwrap();
        assert_eq!(a.dir.as_deref(), Some(Path::new("app")));
        assert_eq!((a.note.as_str(), a.wait, a.as_new), ("fixes login", true, false));
        assert_eq!(args(&["--status", "x"]).unwrap().status.as_deref(), Some("x"));
        for bad in
            [&["a", "b"][..], &["--note"], &["--frob", "a"], &["--new"], &["a", "--status", "x"]]
        {
            assert!(args(bad).is_err(), "{bad:?}");
        }
    }

    /// Sends what the manifest names and nothing else in the directory, and
    /// packs the same files to the same bytes.
    #[test]
    fn packages_are_minimal_and_repeatable() {
        let dir = Scratch(std::env::temp_dir().join(format!("pubtest-{}", std::process::id())));
        std::fs::create_dir_all(dir.0.join("rootfs/bin")).unwrap();
        std::fs::write(dir.0.join("rootfs/bin/app"), "v1").unwrap();
        std::fs::write(dir.0.join("secrets.env"), "KEY=1").unwrap();
        std::fs::write(dir.0.join("icon.svg"), "<svg/>").unwrap();
        let yaml = "id: a\nicon: icon.svg\nruntime: { type: image, archive: img.tar }\n";
        std::fs::write(dir.0.join("darude.app.yaml"), yaml).unwrap();
        let read = || {
            let p = Package::read(&dir.0).unwrap();
            let names: Vec<_> = p.files.iter().map(|(n, _)| n.clone()).collect();
            assert_eq!(names, ["darude.app.yaml", "icon.svg", "img.tar"]);
            std::fs::read(&p.files[2].1).unwrap()
        };
        let first = read();
        assert!(first == read(), "unchanged files pack identically");
        std::fs::write(dir.0.join("rootfs/bin/app"), "v2").unwrap();
        assert!(first != read());

        std::fs::write(dir.0.join("darude.app.yaml"), yaml.replace("icon.svg", "../x")).unwrap();
        assert!(Package::read(&dir.0).is_err());
    }
}
