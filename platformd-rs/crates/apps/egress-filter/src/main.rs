// egress-filter — an egress PROVIDER grain (docs/egress-providers.md).
//
// Serves a CONNECT-over-UDS forward proxy on `egress-out.sock`; when an
// owner routes another grain's egress through this one, the supervisor
// splices the consumer's egress socket to that socket, so the consumer's
// outbound flows here, is checked against this grain's owner-set
// allowlist, and leaves through THIS grain's own egress. Attenuated,
// shareable, severable egress with no consumer manifest change.
//
// Two faces:
//   - egress-out.sock  — the data plane (crate::proxy).
//   - http.sock        — the config UI (the allowlist editor).
//
// No capnp: this grain provides no `api:` (it isn't offered as a
// capability — it's bound as an egress route, a supervisor-side
// directive). It needs its own `net: egress` to reach anything.

mod proxy;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::Result;

/// The owner-set allowlist of hosts this provider will forward to. Empty
/// = allow any host (a pure pass-through provider). Exact match, or a
/// leading-dot / `*.` wildcard for subdomains (the manifest-allowlist
/// syntax).
pub struct Allowlist {
    hosts: RwLock<Vec<String>>,
    path: PathBuf,
}

impl Allowlist {
    fn load(path: PathBuf) -> Arc<Self> {
        let hosts = std::fs::read_to_string(&path)
            .map(|s| parse_hosts(&s))
            .unwrap_or_default();
        Arc::new(Self { hosts: RwLock::new(hosts), path })
    }

    /// Does the allowlist permit `host`? Empty list = any host.
    pub fn permits(&self, host: &str) -> bool {
        let hosts = self.hosts.read().unwrap();
        hosts.is_empty() || hosts.iter().any(|e| host_matches(host, e))
    }

    fn set(&self, text: &str) -> Result<()> {
        let hosts = parse_hosts(text);
        std::fs::write(&self.path, hosts.join("\n"))?;
        *self.hosts.write().unwrap() = hosts;
        Ok(())
    }

    fn snapshot(&self) -> Vec<String> {
        self.hosts.read().unwrap().clone()
    }
}

fn parse_hosts(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// Allowlist match: exact, or a `*.example.com` / `.example.com` wildcard
/// matching the apex and any subdomain.
fn host_matches(host: &str, entry: &str) -> bool {
    let host = host.trim_end_matches('.').to_lowercase();
    if let Some(suffix) = entry.strip_prefix("*.").or_else(|| entry.strip_prefix('.')) {
        host == suffix || host.ends_with(&format!(".{suffix}"))
    } else {
        host == entry
    }
}

/// The run dir (where the platform bind-mounts our sockets). Derived from
/// the session-socket env, else the sandbox default.
fn run_dir() -> PathBuf {
    std::env::var("DARUDE_SESSION_SOCKET")
        .ok()
        .and_then(|s| PathBuf::from(s).parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("/darude/run"))
}

/// This grain's own egress proxy address (its injected HTTPS_PROXY), as
/// host:port — where crate::proxy dials upstream. None in dev/tests.
fn own_proxy() -> Option<String> {
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .filter(|v| !v.is_empty())
        .map(|v| {
            v.trim_start_matches("http://")
                .trim_start_matches("https://")
                .trim_end_matches('/')
                .to_string()
        })
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let state_dir =
            std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/darude/state".into());
        let allow = Allowlist::load(PathBuf::from(&state_dir).join("allow"));

        // The data plane: the forward proxy on egress-out.sock.
        {
            let sock = run_dir().join("egress-out.sock");
            let allow = allow.clone();
            let proxy = own_proxy();
            tokio::spawn(async move {
                if let Err(e) = proxy::serve(&sock, allow, proxy).await {
                    tracing::error!("egress-filter: forward proxy ended: {e}");
                }
            });
        }
        tracing::info!("egress-filter: ready");

        // The config UI on http.sock (readiness signal), served last.
        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            config_ui::serve(socket, allow).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })
}

mod config_ui {
    use std::sync::Arc;

    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Method, Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;

    use crate::Allowlist;

    fn has_write(req: &Request<Incoming>) -> bool {
        req.headers()
            .get("x-darude-permissions")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').map(|p| p.trim()).any(|p| p == "owner" || p == "edit" || p == "admin"))
            .unwrap_or(false)
    }

    fn page(allow: &Arc<Allowlist>) -> String {
        let hosts = allow.snapshot().join("\n");
        let esc = hosts.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let empty_note = if allow.snapshot().is_empty() {
            "<p class=\"warn\">The allowlist is empty — this provider currently forwards to <em>any</em> host a routed grain asks for (a pure pass-through). Add hosts to restrict it.</p>"
        } else {
            ""
        };
        format!(
            r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Egress filter</title>
<style>
 body {{ font-family: system-ui, sans-serif; max-width: 36rem; margin: 3rem auto; padding: 0 1rem; }}
 textarea {{ width: 100%; height: 12rem; font: 13px monospace; box-sizing: border-box; }}
 button {{ padding: .5rem 1rem; font: inherit; }}
 .warn {{ color: #b3261e; }} .muted {{ color: #5f6368; font-size: .9rem; }}
 #result {{ margin-top: .6rem; }}
</style></head><body>
 <h1>Egress filter — allowlist</h1>
 <p class="muted">Grains routed through this provider (shell → egress tab)
 reach only the hosts listed here, and only through <em>this</em> grain's
 own egress. One host per line: an exact name (<code>home-nas</code>), an
 IP, or a <code>*.example.com</code> wildcard. Empty = allow any host.</p>
 {empty_note}
 <textarea id="hosts" placeholder="home-nas&#10;*.internal.example.com&#10;100.64.0.5">{esc}</textarea>
 <div><button id="save">Save allowlist</button></div>
 <div id="result"></div>
<script>
 const result = document.getElementById("result");
 document.getElementById("save").addEventListener("click", async () => {{
   result.textContent = "saving...";
   const r = await fetch("api/allow", {{ method: "POST",
     headers: {{ "content-type": "text/plain" }},
     body: document.getElementById("hosts").value }});
   result.textContent = r.ok ? "Saved. Applies to the next connection." : "Failed: " + (await r.text());
 }});
</script>
</body></html>
"#
        )
    }

    fn full(b: impl Into<Bytes>) -> Full<Bytes> {
        Full::new(b.into())
    }

    async fn handle(
        allow: Arc<Allowlist>,
        req: Request<Incoming>,
    ) -> Result<Response<Full<Bytes>>, std::convert::Infallible> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        if method == Method::GET && (path == "/" || path == "/index.html") {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/html; charset=utf-8")
                .body(full(page(&allow)))
                .unwrap());
        }
        if method == Method::GET && path == "/api/allow" {
            let body = serde_json::json!({ "hosts": allow.snapshot() }).to_string();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(full(body))
                .unwrap());
        }
        if method == Method::POST && path == "/api/allow" {
            if !has_write(&req) {
                return Ok(reply(StatusCode::FORBIDDEN, "edit permission required"));
            }
            let body = match req.collect().await {
                Ok(b) => b.to_bytes(),
                Err(_) => return Ok(reply(StatusCode::BAD_REQUEST, "bad body")),
            };
            let text = String::from_utf8_lossy(&body);
            return Ok(match allow.set(&text) {
                Ok(()) => reply(StatusCode::OK, "ok"),
                Err(e) => reply(StatusCode::INTERNAL_SERVER_ERROR, &format!("persist: {e}")),
            });
        }
        Ok(reply(StatusCode::NOT_FOUND, "not found"))
    }

    fn reply(status: StatusCode, msg: &str) -> Response<Full<Bytes>> {
        Response::builder()
            .status(status)
            .header("content-type", "text/plain; charset=utf-8")
            .body(full(msg.to_string()))
            .unwrap()
    }

    pub async fn serve(socket_path: String, allow: Arc<Allowlist>) -> anyhow::Result<()> {
        let _ = std::fs::remove_file(&socket_path);
        let listener = tokio::net::UnixListener::bind(&socket_path)?;
        tracing::info!("egress-filter: config UI on {socket_path}");
        loop {
            let (stream, _) = listener.accept().await?;
            let allow = allow.clone();
            let io = TokioIo::new(stream);
            tokio::spawn(async move {
                if let Err(e) = http1::Builder::new()
                    .serve_connection(io, service_fn(move |req| handle(allow.clone(), req)))
                    .await
                {
                    tracing::debug!("egress-filter config UI conn: {e}");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_allowlist_permits_any() {
        let d = std::env::temp_dir().join(format!("ef-empty-{}", std::process::id()));
        let a = Allowlist::load(d);
        assert!(a.permits("anything.example.com"));
        assert!(a.permits("10.0.0.1"));
    }

    #[test]
    fn allowlist_exact_and_wildcard() {
        let d = std::env::temp_dir().join(format!("ef-set-{}", std::process::id()));
        let a = Allowlist::load(d);
        a.set("home-nas\n*.internal.example.com\n# a comment\n100.64.0.5").unwrap();
        assert!(a.permits("home-nas"));
        assert!(!a.permits("other-host"));
        // Wildcard matches apex + subdomains, not a lookalike.
        assert!(a.permits("internal.example.com"));
        assert!(a.permits("db.internal.example.com"));
        assert!(!a.permits("notinternal.example.com"));
        assert!(a.permits("100.64.0.5"));
        // Case + trailing dot are normalized.
        assert!(a.permits("HOME-NAS"));
        assert!(a.permits("home-nas."));
    }

    #[test]
    fn parse_hosts_drops_comments_and_blanks() {
        let h = parse_hosts("a.com\n\n  # note\n  B.COM  \n");
        assert_eq!(h, vec!["a.com".to_string(), "b.com".to_string()]);
    }
}
