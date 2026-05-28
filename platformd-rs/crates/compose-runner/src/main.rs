// compose-runner — the process behind a `runtime: compose` grain.
//
// darude treats a whole docker-compose / podman-compose project as a
// single grain. This binary is that grain's process. It:
//   1. brings the compose project up,
//   2. discovers the ingress service's published address,
//   3. proxies the grain's http.sock (UDS, where darude's reverse
//      proxy connects) to that address,
//   4. on SIGTERM (hibernation) tears the project down cleanly and
//      exits — darude's graceful-shutdown window covers this.
//
// SECURITY: the engine SHOULD be rootless podman-compose so the
// containers are confined to this grain's sandbox (its userns, its
// egress policy). The daemon-based `docker compose` fallback talks
// to a root daemon and therefore escapes the grain sandbox — it's a
// convenience for dev hosts without podman, NOT the production
// isolation model. Engine::detect prefers podman-compose.
//
// What's unit-tested here: compose argv construction (compose_argv)
// and the UDS↔TCP proxy bridge (proxy_uds_to_tcp). What ISN'T
// (requires a real host with a rootless container engine + userns
// prerequisites): the live `up`/`stop`/`port` invocations.

use anyhow::{anyhow, Context, Result};
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::{TcpStream, UnixListener};

struct Args {
    file: String,
    ingress_service: String,
    ingress_port: u16,
}

fn parse_args() -> Result<Args> {
    let mut file = None;
    let mut ingress_service = None;
    let mut ingress_port = None;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--file" => file = it.next(),
            "--ingress-service" => ingress_service = it.next(),
            "--ingress-port" => ingress_port = it.next().and_then(|s| s.parse().ok()),
            other => return Err(anyhow!("compose-runner: unknown arg {other}")),
        }
    }
    Ok(Args {
        file: file.ok_or_else(|| anyhow!("--file required"))?,
        ingress_service: ingress_service.ok_or_else(|| anyhow!("--ingress-service required"))?,
        ingress_port: ingress_port.ok_or_else(|| anyhow!("--ingress-port required"))?,
    })
}

/// Container-compose engine. podman-compose is rootless (preserves
/// the grain sandbox); docker compose is daemon-based (privileged
/// fallback for dev hosts without podman).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    PodmanCompose,
    DockerCompose,
}

impl Engine {
    fn detect() -> Result<Engine> {
        if which("podman-compose") {
            Ok(Engine::PodmanCompose)
        } else if which("docker") {
            tracing::warn!(
                "compose-runner: podman-compose not found; falling back to \
                 daemon-based `docker compose`. This does NOT preserve the \
                 grain sandbox — install podman-compose for rootless isolation."
            );
            Ok(Engine::DockerCompose)
        } else {
            Err(anyhow!("no compose engine found (need podman-compose or docker)"))
        }
    }
}

/// Make podman usable inside the grain sandbox before we shell out to
/// podman-compose. The sandbox mounts only /usr (ro) and the writable
/// /darude dirs, so podman's defaults — /var/lib/containers storage,
/// the overlay driver, the crun runtime, the systemd cgroup manager —
/// aren't available, and `podman ps` dies at store-init with a bare
/// "no such file or directory". We write:
///   - storage.conf: vfs driver (overlay needs fuse-overlayfs + a
///     writable upper the userns can't provide), with graphroot under
///     the persistent state dir and runroot under the per-boot run dir;
///   - containers.conf: runc runtime (crun is usually absent) and the
///     cgroupfs manager (no systemd session in the sandbox).
/// and export CONTAINERS_STORAGE_CONF / CONTAINERS_CONF so every podman
/// child (spawned by podman-compose) picks them up.
fn setup_podman_env() -> Result<()> {
    let state = std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/darude/state".into());
    // The run dir is the parent of the sockets the sandbox mounts; fall
    // back to the sandbox's fixed /darude/run.
    let run = std::env::var("DARUDE_HTTP_SOCKET")
        .ok()
        .and_then(|s| {
            std::path::Path::new(&s)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "/darude/run".into());
    let graphroot = format!("{state}/containers/storage");
    let runroot = format!("{run}/containers");
    let _ = std::fs::create_dir_all(&graphroot);
    let _ = std::fs::create_dir_all(&runroot);

    let storage_conf = format!("{state}/storage.conf");
    std::fs::write(
        &storage_conf,
        format!("[storage]\ndriver = \"vfs\"\ngraphroot = \"{graphroot}\"\nrunroot = \"{runroot}\"\n"),
    )
    .with_context(|| format!("write {storage_conf}"))?;

    let containers_conf = format!("{state}/containers.conf");
    std::fs::write(
        &containers_conf,
        "[engine]\ncgroup_manager = \"cgroupfs\"\nruntime = \"runc\"\n",
    )
    .with_context(|| format!("write {containers_conf}"))?;

    // edition 2021: set_var is safe (single-threaded at this point).
    std::env::set_var("CONTAINERS_STORAGE_CONF", &storage_conf);
    std::env::set_var("CONTAINERS_CONF", &containers_conf);
    tracing::info!(%graphroot, %runroot, "compose-runner: podman storage relocated (vfs)");
    Ok(())
}

fn which(prog: &str) -> bool {
    std::process::Command::new(prog)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Build the (program, argv) for a compose subcommand. Pure — the
/// unit tests pin the exact shape per engine. `sub` is the
/// subcommand + its args, e.g. ["up", "-d"] or ["port", svc, port].
fn compose_argv(engine: Engine, file: &str, project: &str, sub: &[&str]) -> (String, Vec<String>) {
    match engine {
        Engine::PodmanCompose => {
            let mut a = vec![
                "-f".to_string(),
                file.to_string(),
                "-p".to_string(),
                project.to_string(),
            ];
            a.extend(sub.iter().map(|s| s.to_string()));
            ("podman-compose".to_string(), a)
        }
        Engine::DockerCompose => {
            let mut a = vec![
                "compose".to_string(),
                "-f".to_string(),
                file.to_string(),
                "-p".to_string(),
                project.to_string(),
            ];
            a.extend(sub.iter().map(|s| s.to_string()));
            ("docker".to_string(), a)
        }
    }
}

/// Run a compose subcommand to completion, returning stdout. Errors
/// if the engine exits non-zero. This is the live-engine seam — not
/// unit tested.
fn run_compose(engine: Engine, file: &str, project: &str, sub: &[&str]) -> Result<String> {
    let (prog, args) = compose_argv(engine, file, project, sub);
    let out = std::process::Command::new(&prog)
        .args(&args)
        .output()
        .with_context(|| format!("spawn {prog}"))?;
    if !out.status.success() {
        return Err(anyhow!(
            "{prog} {sub:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parse `compose port <svc> <port>` output ("0.0.0.0:49153" or
/// "[::]:49153") into a loopback dial target ("127.0.0.1:49153").
fn published_target(port_output: &str) -> Result<String> {
    let line = port_output
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| anyhow!("compose port returned nothing"))?;
    let published_port = line
        .rsplit(':')
        .next()
        .ok_or_else(|| anyhow!("malformed port output: {line}"))?;
    let _: u16 = published_port
        .parse()
        .with_context(|| format!("port not numeric in {line}"))?;
    Ok(format!("127.0.0.1:{published_port}"))
}

/// Resolve the published host:port for a compose service via podman
/// directly (avoiding podman-compose 1.0.6's broken `port` subcommand).
/// Returns `podman port`'s output ("0.0.0.0:49154"), which `published_target`
/// already knows how to parse.
fn podman_lookup_port(project: &str, service: &str, port: u16) -> Result<String> {
    // List every container (running or not) in the project. We pull the
    // service identity out of THREE places because podman-compose's
    // labeling has shifted across versions: docker-compose-style label
    // (com.docker.compose.service), podman-native label
    // (io.podman.compose.service), and the container-name convention
    // (`<project>_<service>_N` or `<project>-<service>-N`). Any one
    // match wins, and the listing is folded into the failure message so
    // a mismatch tells us what podman *did* label them.
    let out = std::process::Command::new("podman")
        .args([
            "ps",
            "-a",
            "--format",
            r#"{{.ID}}|{{.Names}}|{{ index .Labels "io.podman.compose.project" }}|{{ index .Labels "com.docker.compose.service" }}|{{ index .Labels "io.podman.compose.service" }}|{{.Status}}"#,
        ])
        .output()
        .context("podman ps")?;
    if !out.status.success() {
        return Err(anyhow!(
            "podman ps failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let listing = String::from_utf8_lossy(&out.stdout).into_owned();
    let rows: Vec<Vec<&str>> = listing
        .lines()
        .map(|l| l.splitn(6, '|').collect::<Vec<_>>())
        .filter(|r| r.len() == 6)
        .collect();
    let project_rows: Vec<&Vec<&str>> = rows.iter().filter(|r| r[2] == project).collect();
    if project_rows.is_empty() {
        let all: Vec<String> = rows
            .iter()
            .map(|r| format!("{} [proj={}]", r[1], r[2]))
            .collect();
        return Err(anyhow!(
            "no containers found for compose project {project}; visible containers: {}",
            if all.is_empty() { "(none)".into() } else { all.join(", ") }
        ));
    }
    let svc_under = format!("_{service}_");
    let svc_dash = format!("-{service}-");
    let row = project_rows
        .iter()
        .find(|r| {
            r[3] == service
                || r[4] == service
                || r[1].contains(&svc_under)
                || r[1].contains(&svc_dash)
        })
        .ok_or_else(|| {
            let dump: Vec<String> = project_rows
                .iter()
                .map(|r| format!("{}[docker-svc={:?} podman-svc={:?} status={:?}]", r[1], r[3], r[4], r[5]))
                .collect();
            anyhow!(
                "service {service} not found in project {project}; project containers: {}",
                dump.join("; ")
            )
        })?;
    let cid = row[0];
    // Ask for the FULL mapping (no port filter) and pick out the line
    // for our target ourselves. `podman port <cid> 2283/tcp` returning
    // empty stdout is the symptom we just hit and gives no signal about
    // whether the port truly isn't published vs. some podman quirk.
    // Listing all mappings + including them in the error makes the next
    // failure self-diagnosing.
    let out = std::process::Command::new("podman")
        .args(["port", cid])
        .output()
        .context("podman port")?;
    if !out.status.success() {
        return Err(anyhow!(
            "podman port {cid} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let needle = format!("{port}/tcp");
    for line in stdout.lines() {
        if let Some((lhs, rhs)) = line.split_once("->") {
            if lhs.trim() == needle {
                return Ok(rhs.trim().to_string());
            }
        }
    }
    Err(anyhow!(
        "port {port}/tcp not published on {} ({}, status={:?}); podman reports: {}",
        row[1],
        cid,
        row[5],
        if stdout.trim().is_empty() {
            "(no published ports)".into()
        } else {
            stdout.trim().replace('\n', " | ")
        }
    ))
}

/// Bridge: accept connections on the grain's http.sock (UDS) and
/// splice each to a fresh TCP connection to `target`. This is what
/// lets darude's reverse proxy (which only knows how to reach a
/// grain via http.sock) talk to a compose service that listens on
/// TCP. Loops until the listener fails.
async fn proxy_uds_to_tcp(sock: PathBuf, target: String) -> Result<()> {
    if sock.exists() {
        let _ = std::fs::remove_file(&sock);
    }
    let listener = UnixListener::bind(&sock)
        .with_context(|| format!("bind http.sock at {}", sock.display()))?;
    tracing::info!(sock = %sock.display(), %target, "compose-runner: proxying");
    loop {
        let (mut uds, _) = listener.accept().await?;
        let target = target.clone();
        tokio::spawn(async move {
            match TcpStream::connect(&target).await {
                Ok(mut tcp) => {
                    let _ = tokio::io::copy_bidirectional(&mut uds, &mut tcp).await;
                }
                Err(e) => tracing::warn!(%target, "compose-runner: dial failed: {e}"),
            }
        });
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = parse_args()?;
    let engine = Engine::detect()?;
    // Relocate podman's storage/runtime into the sandbox-writable dirs
    // before any podman invocation (docker has its own daemon/storage).
    if engine == Engine::PodmanCompose {
        setup_podman_env()?;
    }
    // Project name = the instance id, so each grain's compose
    // project is isolated (own network, own volumes namespace).
    let project = std::env::var("DARUDE_INSTANCE_ID").unwrap_or_else(|_| "compose-grain".into());
    let http_sock = std::env::var("DARUDE_HTTP_SOCKET")
        .map(PathBuf::from)
        .map_err(|_| anyhow!("DARUDE_HTTP_SOCKET not set — compose grains need an http route"))?;

    tracing::info!(?engine, %project, file = %args.file, "compose-runner: bringing project up");
    run_compose(engine, &args.file, &project, &["up", "-d"])?;

    // Discover the ingress service's published address. We can't just
    // call `compose port` for podman: podman-compose 1.0.6's port
    // subcommand parses the result as if it were a compose-style ports
    // spec (`split(":")[-2:]`), which crashes on the auto-allocated
    // single-port form (`"2283"` → "2283/tcp" → ValueError). Ask podman
    // directly instead — same answer, no buggy parser in the middle.
    let port_out = match engine {
        Engine::PodmanCompose => podman_lookup_port(&project, &args.ingress_service, args.ingress_port)?,
        Engine::DockerCompose => run_compose(
            engine,
            &args.file,
            &project,
            &["port", &args.ingress_service, &args.ingress_port.to_string()],
        )?,
    };
    let target = published_target(&port_out)?;

    // Wait until the ingress accepts connections (the container may
    // still be starting after `up` returns).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        if TcpStream::connect(&target).await.is_ok() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("ingress {target} never became reachable"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // Graceful shutdown: on SIGTERM, stop the project (volumes
    // persist) and exit. darude's hibernation grace window covers
    // this; the project comes back via `up` on the next wake.
    let shutdown_file = args.file.clone();
    let shutdown_project = project.clone();
    tokio::spawn(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        term.recv().await;
        tracing::info!("compose-runner: SIGTERM — stopping project");
        let _ = run_compose(engine, &shutdown_file, &shutdown_project, &["stop"]);
        std::process::exit(0);
    });

    proxy_uds_to_tcp(http_sock, target).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn podman_compose_argv() {
        let (prog, args) = compose_argv(Engine::PodmanCompose, "c.yml", "proj", &["up", "-d"]);
        assert_eq!(prog, "podman-compose");
        assert_eq!(args, vec!["-f", "c.yml", "-p", "proj", "up", "-d"]);
    }

    #[test]
    fn docker_compose_argv() {
        let (prog, args) =
            compose_argv(Engine::DockerCompose, "c.yml", "proj", &["port", "web", "8080"]);
        assert_eq!(prog, "docker");
        assert_eq!(
            args,
            vec!["compose", "-f", "c.yml", "-p", "proj", "port", "web", "8080"]
        );
    }

    #[test]
    fn parses_published_port() {
        assert_eq!(published_target("0.0.0.0:49153\n").unwrap(), "127.0.0.1:49153");
        assert_eq!(published_target("[::]:8080").unwrap(), "127.0.0.1:8080");
        assert!(published_target("").is_err());
        assert!(published_target("garbage").is_err());
    }

    /// The UDS↔TCP bridge actually splices bytes: stand up a TCP
    /// echo server (the stand-in for a compose ingress service),
    /// point the proxy at it, connect a client to the UDS, and
    /// verify a round-trip. No container engine involved.
    #[tokio::test]
    async fn uds_to_tcp_bridge_round_trips() {
        // TCP echo backend.
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = tcp.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if s.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("compose-runner-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("http.sock");

        let proxy_sock = sock.clone();
        tokio::spawn(async move {
            let _ = proxy_uds_to_tcp(proxy_sock, addr).await;
        });
        // Wait for the UDS to appear.
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut client = tokio::net::UnixStream::connect(&sock).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping", "bytes round-tripped UDS→TCP→echo→back");
    }
}
