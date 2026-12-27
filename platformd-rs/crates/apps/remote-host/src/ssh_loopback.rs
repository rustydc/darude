// Loopback integration test for the SSH manager: a real russh handshake,
// key auth, host-key TOFU, live exec, the detached (setsid) launch path
// and the no-SFTP file fallbacks, against an in-process sshd that runs
// each exec request through the test host's /bin/sh.
//
// This is the test the unit tests around build_remote_command cannot be:
// it proves the command strings work when a shell actually runs them,
// that the channel plumbing (data / extended data / exit status / eof /
// close) is read the way russh delivers it, and that the pin file gates
// a changed server key. Nothing here needs network access or an OpenSSH
// install; `setsid` (util-linux) and `sh` are the only host tools.

use super::*;
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{self, Auth, Msg, Session};
use russh::{Channel, ChannelId};
use std::collections::HashMap as StdHashMap;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

/// One fake sshd connection: accepts exactly one user + public key,
/// runs exec requests under `sh -c` with HOME pointed at a scratch dir,
/// and reports "no such subsystem" for SFTP so the exec fallbacks run.
struct FakeSshd {
    user: String,
    authorized: String,
    home: PathBuf,
    stdin: StdHashMap<ChannelId, mpsc::UnboundedSender<Vec<u8>>>,
}

impl server::Handler for FakeSshd {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let presented = key.public_key.to_openssh().unwrap_or_default();
        Ok(if user == self.user && presented == self.authorized {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_failure(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.stdin.get(&channel) {
            let _ = tx.send(data.to_vec());
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.stdin.remove(&channel);
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        session.channel_success(channel)?;
        let handle = session.handle();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        self.stdin.insert(channel, tx);
        let home = self.home.clone();
        tokio::spawn(async move {
            let mut child = match tokio::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&cmd)
                .env("HOME", &home)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    let _ = handle.extended_data(channel, 1, format!("spawn: {e}")).await;
                    let _ = handle.exit_status_request(channel, 127).await;
                    let _ = handle.eof(channel).await;
                    let _ = handle.close(channel).await;
                    return;
                }
            };
            let mut stdin = child.stdin.take().unwrap();
            tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    if stdin.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
                let _ = stdin.shutdown().await;
            });
            let mut stdout = child.stdout.take().unwrap();
            let mut stderr = child.stderr.take().unwrap();
            let h_out = handle.clone();
            let out_task = tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stdout.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = h_out.data(channel, buf[..n].to_vec()).await;
                        }
                    }
                }
            });
            let h_err = handle.clone();
            let err_task = tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = h_err.extended_data(channel, 1, buf[..n].to_vec()).await;
                        }
                    }
                }
            });
            let status = child.wait().await.ok();
            let _ = out_task.await;
            let _ = err_task.await;
            let code = status.and_then(|s| s.code()).unwrap_or(-1) as u32;
            let _ = handle.exit_status_request(channel, code).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });
        Ok(())
    }
}

/// A listening fake sshd. Every connection gets the same policy; the
/// host key is the identity the client pins.
struct Sshd {
    port: u16,
    host_key: PrivateKey,
    _accept: tokio::task::JoinHandle<()>,
}

async fn start_sshd(user: &str, authorized: &str, home: &Path) -> Sshd {
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let config = Arc::new(server::Config {
        keys: vec![host_key.clone()],
        auth_rejection_time: std::time::Duration::from_millis(10),
        auth_rejection_time_initial: Some(std::time::Duration::ZERO),
        ..Default::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (user, authorized, home) = (user.to_string(), authorized.to_string(), home.to_path_buf());
    let accept = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let handler = FakeSshd {
                user: user.clone(),
                authorized: authorized.clone(),
                home: home.clone(),
                stdin: StdHashMap::new(),
            };
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(running) = server::run_stream(config, stream, handler).await {
                    let _ = running.await;
                }
            });
        }
    });
    Sshd { port, host_key, _accept: accept }
}

fn scratch(tag: &str) -> PathBuf {
    let nanos =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let d = std::env::temp_dir().join(format!("darude-remote-host-{tag}-{nanos}"));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A configured manager: minted key, config pointing at `sshd`, and the
/// authorized line the sshd expects. Returns (manager, state_dir).
async fn client_for(state: &Path, port: u16, user: &str) -> Arc<RemoteManager> {
    config::save(state, "127.0.0.1", port, user, AuthMode::Key).unwrap();
    RemoteManager::new(state.to_path_buf(), None)
}

fn authorized_line(state: &Path) -> String {
    let key = config::load_or_mint_key(state).unwrap();
    key.public_key().to_openssh().unwrap()
}

fn spec(argv: &[&str]) -> LaunchSpec {
    LaunchSpec {
        argv: argv.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        env: Vec::new(),
        pty: false,
        cols: 0,
        rows: 0,
        principal: "tester@local".into(),
    }
}

async fn with_local<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::LocalSet::new().run_until(f).await
}

#[tokio::test]
async fn probe_exec_and_host_key_pin_over_a_real_handshake() {
    let state = scratch("state");
    let home = scratch("home");
    let authorized = authorized_line(&state);
    let sshd = start_sshd("tester", &authorized, &home).await;
    with_local(async {
        let mgr = client_for(&state, sshd.port, "tester").await;
        assert!(config::read_pinned_host_key(&state).is_none());

        // probe = `uname -sr` on the "remote" (this host).
        let probe = mgr.probe().await.unwrap();
        assert!(probe.starts_with("Linux"), "probe: {probe:?}");

        // First contact pinned the sshd's key.
        let pinned = config::read_pinned_host_key(&state).expect("host key pinned on first use");
        assert!(pinned.contains(&sshd.host_key.public_key().to_openssh().unwrap()));

        // A live exec: stdout + stderr both land in the spool, the exit
        // code comes through, env and cwd are applied.
        let mut s = spec(&["sh", "-c", "echo out-$FOO; pwd; echo err >&2; exit 3"]);
        s.env = vec![("FOO".into(), "bar".into())];
        s.cwd = Some(home.to_string_lossy().into_owned());
        let id = mgr.launch(s).await.unwrap();
        let exit = mgr.wait(&id).await.unwrap();
        assert_eq!(exit, Exit { code: 3, signal: 0 });
        let out = mgr.read_output(&id, 0, 1 << 20).await.unwrap();
        let text = String::from_utf8_lossy(&out.data);
        assert!(text.contains("out-bar"), "{text}");
        assert!(text.contains("err"), "{text}");
        assert!(text.contains(home.file_name().unwrap().to_str().unwrap()), "{text}");
        assert!(!out.running);
        assert_eq!(mgr.state(&id), ProcState::Exited(exit));
        assert_eq!(mgr.list().len(), 1);
    })
    .await;
    let _ = std::fs::remove_dir_all(&state);
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn wrong_user_or_unenrolled_key_is_refused_before_any_command() {
    let state = scratch("state-auth");
    let home = scratch("home-auth");
    // The sshd authorizes a DIFFERENT key than the one this grain minted.
    let other = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let sshd = start_sshd("tester", &other.public_key().to_openssh().unwrap(), &home).await;
    with_local(async {
        let mgr = client_for(&state, sshd.port, "tester").await;
        let err = mgr.probe().await.unwrap_err().to_string();
        assert!(err.contains("authentication refused"), "{err}");
        // Even a refused auth pinned the host key: the transport was real.
        assert!(config::read_pinned_host_key(&state).is_some());
    })
    .await;
    let _ = std::fs::remove_dir_all(&state);
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn a_changed_host_key_is_refused_until_the_pin_is_cleared() {
    let state = scratch("state-pin");
    let home = scratch("home-pin");
    let authorized = authorized_line(&state);
    let first = start_sshd("tester", &authorized, &home).await;
    with_local(async {
        let mgr = client_for(&state, first.port, "tester").await;
        mgr.probe().await.unwrap();
        let pinned = config::read_pinned_host_key(&state).unwrap();

        // Same address family, a different sshd with a different host key
        // (a MITM, or a reinstalled box): the pin must refuse the handshake.
        let second = start_sshd("tester", &authorized, &home).await;
        assert_ne!(first.host_key.public_key(), second.host_key.public_key());
        let mgr2 = client_for(&state, second.port, "tester").await;
        let err = mgr2.probe().await.unwrap_err().to_string();
        assert!(err.contains("ssh handshake"), "{err}");
        assert_eq!(config::read_pinned_host_key(&state).unwrap(), pinned, "pin untouched");

        // The operator re-accepts in the config UI = clear the pin; the
        // next contact pins the new key.
        config::clear_host_key(&state);
        let mgr3 = client_for(&state, second.port, "tester").await;
        mgr3.probe().await.unwrap();
        let repinned = config::read_pinned_host_key(&state).unwrap();
        assert!(repinned.contains(&second.host_key.public_key().to_openssh().unwrap()));
    })
    .await;
    let _ = std::fs::remove_dir_all(&state);
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn files_round_trip_over_the_exec_fallback_when_sftp_is_missing() {
    let state = scratch("state-files");
    let home = scratch("home-files");
    let authorized = authorized_line(&state);
    let sshd = start_sshd("tester", &authorized, &home).await;
    with_local(async {
        let mgr = client_for(&state, sshd.port, "tester").await;
        let path = home.join("nested/dir/it's a file.txt");
        let path = path.to_string_lossy().into_owned();
        let body = b"hello over ssh\n\x00\xffbinary tail".to_vec();
        mgr.write_file(&path, &body).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body, "written through sh on the host");
        let (data, total) = mgr.read_file(&path, 0, 0).await.unwrap();
        assert_eq!(total, body.len() as u64);
        assert_eq!(data, body);
        let (page, total) = mgr.read_file(&path, 6, 4).await.unwrap();
        assert_eq!(total, body.len() as u64);
        assert_eq!(page, b"over");
        // fs.v1 ops need SFTP proper and must say so, not hang or lie.
        let err = match mgr.list_dir(&home.to_string_lossy()).await {
            Ok(_) => panic!("list_dir succeeded without an SFTP subsystem"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("SFTP"), "{err}");
    })
    .await;
    let _ = std::fs::remove_dir_all(&state);
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn detached_launch_runs_under_setsid_and_survives_a_manager_restart() {
    let state = scratch("state-detached");
    let home = scratch("home-detached");
    let authorized = authorized_line(&state);
    let sshd = start_sshd("tester", &authorized, &home).await;
    with_local(async {
        let mgr = client_for(&state, sshd.port, "tester").await;
        let id = mgr
            .launch_detached(spec(&["sh", "-c", "echo started; sleep 1; echo finished; exit 4"]))
            .await
            .unwrap();
        let info = mgr.info(&id).unwrap();
        assert!(info.pid > 0, "remote pid recorded: {info:?}");
        assert!(info.running);
        // The persisted row is what a restarted grain re-adopts.
        assert!(std::fs::read_to_string(mgr.detached_file()).unwrap().contains(&id));

        // A "hibernation": a fresh manager over the same state re-adopts
        // the row, its poller reaches the still-running process, and the
        // exit code lands when the host says so.
        drop(mgr);
        let mgr2 = client_for(&state, sshd.port, "tester").await;
        mgr2.reload_detached();
        assert_eq!(mgr2.list().len(), 1, "re-adopted after restart");
        let exit = tokio::time::timeout(std::time::Duration::from_secs(20), mgr2.wait(&id))
            .await
            .expect("detached poller noticed the exit")
            .unwrap();
        assert_eq!(exit, Exit { code: 4, signal: 0 });
        let out = mgr2.read_output(&id, 0, 1 << 20).await.unwrap();
        let text = String::from_utf8_lossy(&out.data);
        assert!(text.contains("started") && text.contains("finished"), "{text}");
        assert!(!out.running);
        // Exited rows are pruned from the persistence file.
        assert!(!std::fs::read_to_string(mgr2.detached_file()).unwrap_or_default().contains(&id));
    })
    .await;
    let _ = std::fs::remove_dir_all(&state);
    let _ = std::fs::remove_dir_all(&home);
}
