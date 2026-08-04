// Forgejo bridge — capnp-rpc <-> Forgejo REST API (/api/v1), scoped to
// ONE repository (grain-per-repo).
//
// Trust posture (per-accessor real users):
// Forgejo's NATIVE reverse-proxy auth trusts the X-Darude-Username header
// on both the web UI and the API (app.ini: REVERSE_PROXY_AUTHENTICATION_USER
// + ENABLE_REVERSE_PROXY_AUTHENTICATION_API + auto-registration), so —
// unlike the miniflux bridge, which pins to one owner account — this
// bridge stamps the *calling session's* handle. Forgejo resolves/creates
// that real user, and commits/issues/comments are attributed to them.
//
// Authorization: the bridge ALSO stamps X-Darude-Permissions from the
// grant's rights. Our darude authz patch
// (apps/forgejo/patches/0001-darude-grain-authz.patch) reads that trusted
// header in the reverse-proxy auth path and reconciles the accessor's repo
// collaborator role (read grant → read collaborator, write → write), so
// Forgejo's own ACL enforces what the cap may do. The bridge additionally
// rejects mutating calls through a read-only cap up front (deny_if_readonly)
// for a clean error instead of a downstream 403.
//
// HTTP UI traffic doesn't pass through here: start.sh socats
// http.sock <-> forgejo:3000, and platformd's reverse proxy injects both
// X-Darude-Username and X-Darude-Permissions on UI requests directly.
//
// Egress: a forge holds code, not arbitrary outbound fetches, so the
// grain runs egress:false; the bridge's loopback calls never touch a
// proxy (no_proxy() client).

use anyhow::{anyhow, Result};
use base64::Engine;
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
// forgejo.v1 lives in the shared forgejo-git-shim crate (the bridge + the
// git-shim + workspace-init all link it), not in darude_wire.
use darude_forgejo_git_shim::{forgejo_v1, FORGEJO_V1_SCHEMA};
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::time::Duration;

const FORGEJO_BASE: &str = "http://127.0.0.1:3000";
const USER_HEADER: &str = "X-Darude-Username";
const PERMS_HEADER: &str = "X-Darude-Permissions";
const ANON_USER: &str = "anonymous";
const DEFAULT_LIMIT: u32 = 30;
/// How often the durable-watch poller checks the repo activity feed while
/// the grain is awake (loopback poll is cheap).
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Max activities fetched per changesSince / per watch poll.
const CHANGES_LIMIT: u32 = 100;

struct Inner {
    http: reqwest::Client,
    api_base: String,
    owner: String,
    repo: String,
}

impl Inner {
    fn new(owner: String, repo: String) -> Result<Self> {
        // no_proxy(): loopback calls to Forgejo must never ride HTTPS_PROXY.
        let http = reqwest::Client::builder().no_proxy().build()?;
        Ok(Self {
            http,
            api_base: format!("{FORGEJO_BASE}/api/v1"),
            owner,
            repo,
        })
    }

    /// URL under the grain repo, e.g. repo_url("/branches").
    fn repo_url(&self, suffix: &str) -> String {
        format!("{}/repos/{}/{}{suffix}", self.api_base, self.owner, self.repo)
    }

    /// Git smart-HTTP URL under the grain repo's `.git` dir, e.g.
    /// git_url("/info/refs?service=git-upload-pack").
    fn git_url(&self, suffix: &str) -> String {
        format!("{FORGEJO_BASE}/{}/{}.git{suffix}", self.owner, self.repo)
    }
}

/// The two git smart-HTTP services we proxy. Whitelisted because
/// `service` is interpolated into the upstream URL — never let an
/// arbitrary value through.
fn valid_git_service(service: &str) -> bool {
    matches!(service, "git-upload-pack" | "git-receive-pack")
}

/// Attach the per-session identity + rights headers Forgejo trusts.
fn auth(
    rb: reqwest::RequestBuilder,
    principal: &str,
    perms: &str,
) -> reqwest::RequestBuilder {
    rb.header(USER_HEADER, principal).header(PERMS_HEADER, perms)
}

/// Durable subscriptions (darude_runtime::watch): the shared WatchSet owns
/// persistence to run/watches.json, handshake re-arm, and the poll-and-fire
/// loop. Unlike miniflux (pinned account) this grain is per-accessor, so a
/// watch's probe polls AS the registering principal — the scope freezes the
/// identity + rights headers from the session that called watch().
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone)]
struct WatchScope {
    #[serde(default)]
    principal: String,
    #[serde(default)]
    permissions: String,
}

/// One forgejo.v1 capability for a single session. `principal` is the
/// caller's handle (stamped as the real Forgejo user); `perms` is the
/// comma-joined grant rights (stamped for the authz patch); `can_write`
/// is the same split, used to reject mutations early.
struct ForgejoBridge {
    inner: Rc<Inner>,
    principal: String,
    perms: String,
    can_write: bool,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

impl ForgejoBridge {
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        rights::deny_if_readonly("forgejo", "write", self.can_write)
    }

    async fn get_json<T: DeserializeOwned>(
        inner: &Inner,
        principal: &str,
        perms: &str,
        url: String,
        ctx: &str,
    ) -> Result<T, capnp::Error> {
        auth(inner.http.get(&url), principal, perms)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("forgejo {ctx}: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("forgejo {ctx} parse: {e}")))
    }
}

impl forgejo_v1::Server for ForgejoBridge {
    // === Repository ===

    fn get_repo(
        &mut self,
        _params: forgejo_v1::GetRepoParams,
        mut results: forgejo_v1::GetRepoResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let r: WireRepo =
                ForgejoBridge::get_json(&inner, &principal, &perms, inner.repo_url(""), "getRepo")
                    .await?;
            write_repo(&r, results.get().init_repo());
            Ok(())
        })
    }

    // === Branches ===

    fn list_branches(
        &mut self,
        _params: forgejo_v1::ListBranchesParams,
        mut results: forgejo_v1::ListBranchesResults,
    ) -> Promise<(), capnp::Error> {
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let branches: Vec<WireBranch> = ForgejoBridge::get_json(
                &inner,
                &principal,
                &perms,
                inner.repo_url("/branches"),
                "listBranches",
            )
            .await?;
            let mut out = results.get().init_branches(branches.len() as u32);
            for (i, b) in branches.iter().enumerate() {
                write_branch(b, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn get_branch(
        &mut self,
        params: forgejo_v1::GetBranchParams,
        mut results: forgejo_v1::GetBranchResults,
    ) -> Promise<(), capnp::Error> {
        let name = pry!(pry!(pry!(params.get()).get_name()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let b: WireBranch = ForgejoBridge::get_json(
                &inner,
                &principal,
                &perms,
                inner.repo_url(&format!("/branches/{}", path_enc(&name))),
                "getBranch",
            )
            .await?;
            write_branch(&b, results.get().init_branch());
            Ok(())
        })
    }

    // === Files / contents ===

    fn get_file(
        &mut self,
        params: forgejo_v1::GetFileParams,
        mut results: forgejo_v1::GetFileResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let path = pry!(pry!(p.get_path()).to_str()).to_string();
        let reff = pry!(pry!(p.get_ref()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let url = inner.repo_url(&format!("/contents/{}{}", path_enc(&path), ref_query(&reff)));
            let c: WireContents =
                ForgejoBridge::get_json(&inner, &principal, &perms, url, "getFile").await?;
            if c.kind != "file" {
                return Err(capnp::Error::failed(format!(
                    "forgejo getFile: {path} is a {} (use listContents)",
                    c.kind
                )));
            }
            write_file_content(&c, results.get().init_file());
            Ok(())
        })
    }

    fn list_contents(
        &mut self,
        params: forgejo_v1::ListContentsParams,
        mut results: forgejo_v1::ListContentsResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let path = pry!(pry!(p.get_path()).to_str()).to_string();
        let reff = pry!(pry!(p.get_ref()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let url = inner.repo_url(&format!("/contents/{}{}", path_enc(&path), ref_query(&reff)));
            let entries: Vec<WireContents> =
                ForgejoBridge::get_json(&inner, &principal, &perms, url, "listContents").await?;
            let mut out = results.get().init_entries(entries.len() as u32);
            for (i, e) in entries.iter().enumerate() {
                let mut d = out.reborrow().get(i as u32);
                d.set_path(&e.path);
                d.set_name(&e.name);
                d.set_type(&e.kind);
                d.set_sha(&e.sha);
                d.set_size(e.size);
            }
            Ok(())
        })
    }

    fn put_file(
        &mut self,
        params: forgejo_v1::PutFileParams,
        mut results: forgejo_v1::PutFileResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let path = pry!(pry!(req.get_path()).to_str()).to_string();
        let content_b64 = base64::engine::general_purpose::STANDARD.encode(pry!(req.get_content()));
        let message = pry!(pry!(req.get_message()).to_str()).to_string();
        let sha = pry!(pry!(req.get_sha()).to_str()).to_string();
        let branch = pry!(pry!(req.get_branch()).to_str()).to_string();
        let new_branch = pry!(pry!(req.get_new_branch()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let mut body = serde_json::Map::new();
            body.insert("content".into(), content_b64.into());
            body.insert("message".into(), message.into());
            if !branch.is_empty() {
                body.insert("branch".into(), branch.into());
            }
            if !new_branch.is_empty() {
                body.insert("new_branch".into(), new_branch.into());
            }
            let url = inner.repo_url(&format!("/contents/{}", path_enc(&path)));
            // Empty sha → create (POST); non-empty sha → update (PUT).
            let rb = if sha.is_empty() {
                inner.http.post(&url)
            } else {
                body.insert("sha".into(), sha.into());
                inner.http.put(&url)
            };
            let resp: WireFileResponse = auth(rb, &principal, &perms)
                .json(&serde_json::Value::Object(body))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("forgejo putFile: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo putFile parse: {e}")))?;
            write_file_commit(&resp.commit, results.get().init_commit());
            Ok(())
        })
    }

    fn delete_file(
        &mut self,
        params: forgejo_v1::DeleteFileParams,
        mut results: forgejo_v1::DeleteFileResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let path = pry!(pry!(req.get_path()).to_str()).to_string();
        let sha = pry!(pry!(req.get_sha()).to_str()).to_string();
        let message = pry!(pry!(req.get_message()).to_str()).to_string();
        let branch = pry!(pry!(req.get_branch()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            if sha.is_empty() {
                return Err(capnp::Error::failed(
                    "forgejo deleteFile: sha is required".into(),
                ));
            }
            let mut body = serde_json::Map::new();
            body.insert("sha".into(), sha.into());
            body.insert("message".into(), message.into());
            if !branch.is_empty() {
                body.insert("branch".into(), branch.into());
            }
            let url = inner.repo_url(&format!("/contents/{}", path_enc(&path)));
            let resp: WireFileResponse = auth(inner.http.delete(&url), &principal, &perms)
                .json(&serde_json::Value::Object(body))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("forgejo deleteFile: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo deleteFile parse: {e}")))?;
            write_file_commit(&resp.commit, results.get().init_commit());
            Ok(())
        })
    }

    // === Commits ===

    fn list_commits(
        &mut self,
        params: forgejo_v1::ListCommitsParams,
        mut results: forgejo_v1::ListCommitsResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let sha = pry!(pry!(req.get_sha()).to_str()).to_string();
        let path = pry!(pry!(req.get_path()).to_str()).to_string();
        let page = match req.get_page() {
            0 => 1,
            n => n,
        };
        let limit = match req.get_limit() {
            0 => DEFAULT_LIMIT,
            n => n,
        };
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let mut q = vec![format!("page={page}"), format!("limit={limit}")];
            if !sha.is_empty() {
                q.push(format!("sha={}", q_enc(&sha)));
            }
            if !path.is_empty() {
                q.push(format!("path={}", q_enc(&path)));
            }
            let url = inner.repo_url(&format!("/commits?{}", q.join("&")));
            let commits: Vec<WireCommit> =
                ForgejoBridge::get_json(&inner, &principal, &perms, url, "listCommits").await?;
            let mut out = results.get().init_commits(commits.len() as u32);
            for (i, c) in commits.iter().enumerate() {
                write_commit(c, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    // === Issues ===

    fn list_issues(
        &mut self,
        params: forgejo_v1::ListIssuesParams,
        mut results: forgejo_v1::ListIssuesResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let state = pry!(pry!(req.get_state()).to_str()).to_string();
        let labels = pry!(pry!(req.get_labels()).to_str()).to_string();
        let query = pry!(pry!(req.get_query()).to_str()).to_string();
        let page = match req.get_page() {
            0 => 1,
            n => n,
        };
        let limit = match req.get_limit() {
            0 => DEFAULT_LIMIT,
            n => n,
        };
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            // type=issues so PRs (which Forgejo also returns here) are excluded.
            let mut q = vec![
                "type=issues".to_string(),
                format!("page={page}"),
                format!("limit={limit}"),
            ];
            if !state.is_empty() {
                q.push(format!("state={}", q_enc(&state)));
            }
            if !labels.is_empty() {
                q.push(format!("labels={}", q_enc(&labels)));
            }
            if !query.is_empty() {
                q.push(format!("q={}", q_enc(&query)));
            }
            let url = inner.repo_url(&format!("/issues?{}", q.join("&")));
            let issues: Vec<WireIssue> =
                ForgejoBridge::get_json(&inner, &principal, &perms, url, "listIssues").await?;
            let mut out = results.get().init_issues(issues.len() as u32);
            for (i, is) in issues.iter().enumerate() {
                write_issue(is, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn get_issue(
        &mut self,
        params: forgejo_v1::GetIssueParams,
        mut results: forgejo_v1::GetIssueResults,
    ) -> Promise<(), capnp::Error> {
        let number = pry!(params.get()).get_number();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let is: WireIssue = ForgejoBridge::get_json(
                &inner,
                &principal,
                &perms,
                inner.repo_url(&format!("/issues/{number}")),
                "getIssue",
            )
            .await?;
            write_issue(&is, results.get().init_issue());
            Ok(())
        })
    }

    fn create_issue(
        &mut self,
        params: forgejo_v1::CreateIssueParams,
        mut results: forgejo_v1::CreateIssueResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let title = pry!(pry!(req.get_title()).to_str()).to_string();
        let body = pry!(pry!(req.get_body()).to_str()).to_string();
        let assignees_r = pry!(req.get_assignees());
        let mut assignees = Vec::with_capacity(assignees_r.len() as usize);
        for i in 0..assignees_r.len() {
            assignees.push(pry!(pry!(assignees_r.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let mut payload = serde_json::json!({ "title": title, "body": body });
            if !assignees.is_empty() {
                payload["assignees"] = serde_json::json!(assignees);
            }
            let is: WireIssue = auth(inner.http.post(inner.repo_url("/issues")), &principal, &perms)
                .json(&payload)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("forgejo createIssue: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo createIssue parse: {e}")))?;
            write_issue(&is, results.get().init_issue());
            Ok(())
        })
    }

    fn comment_issue(
        &mut self,
        params: forgejo_v1::CommentIssueParams,
        mut results: forgejo_v1::CommentIssueResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let number = p.get_number();
        let body = pry!(pry!(p.get_body()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let url = inner.repo_url(&format!("/issues/{number}/comments"));
            let c: WireComment = auth(inner.http.post(url), &principal, &perms)
                .json(&serde_json::json!({ "body": body }))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("forgejo commentIssue: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo commentIssue parse: {e}")))?;
            let mut d = results.get().init_comment();
            d.set_id(c.id);
            d.set_body(&c.body);
            d.set_author(&c.user.login);
            d.set_created_at(&c.created_at);
            d.set_html_url(&c.html_url);
            Ok(())
        })
    }

    fn set_issue_state(
        &mut self,
        params: forgejo_v1::SetIssueStateParams,
        mut results: forgejo_v1::SetIssueStateResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let number = p.get_number();
        let state = pry!(pry!(p.get_state()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let url = inner.repo_url(&format!("/issues/{number}"));
            let is: WireIssue = auth(inner.http.patch(url), &principal, &perms)
                .json(&serde_json::json!({ "state": state }))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("forgejo setIssueState: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo setIssueState parse: {e}")))?;
            write_issue(&is, results.get().init_issue());
            Ok(())
        })
    }

    // === Pull requests ===

    fn list_pull_requests(
        &mut self,
        params: forgejo_v1::ListPullRequestsParams,
        mut results: forgejo_v1::ListPullRequestsResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let state = pry!(pry!(req.get_state()).to_str()).to_string();
        let page = match req.get_page() {
            0 => 1,
            n => n,
        };
        let limit = match req.get_limit() {
            0 => DEFAULT_LIMIT,
            n => n,
        };
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let mut q = vec![format!("page={page}"), format!("limit={limit}")];
            if !state.is_empty() {
                q.push(format!("state={}", q_enc(&state)));
            }
            let url = inner.repo_url(&format!("/pulls?{}", q.join("&")));
            let pulls: Vec<WirePull> =
                ForgejoBridge::get_json(&inner, &principal, &perms, url, "listPullRequests").await?;
            let mut out = results.get().init_pulls(pulls.len() as u32);
            for (i, pr) in pulls.iter().enumerate() {
                write_pull(pr, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn get_pull_request(
        &mut self,
        params: forgejo_v1::GetPullRequestParams,
        mut results: forgejo_v1::GetPullRequestResults,
    ) -> Promise<(), capnp::Error> {
        let number = pry!(params.get()).get_number();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let pr: WirePull = ForgejoBridge::get_json(
                &inner,
                &principal,
                &perms,
                inner.repo_url(&format!("/pulls/{number}")),
                "getPullRequest",
            )
            .await?;
            write_pull(&pr, results.get().init_pull());
            Ok(())
        })
    }

    fn create_pull_request(
        &mut self,
        params: forgejo_v1::CreatePullRequestParams,
        mut results: forgejo_v1::CreatePullRequestResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let title = pry!(pry!(req.get_title()).to_str()).to_string();
        let body = pry!(pry!(req.get_body()).to_str()).to_string();
        let head = pry!(pry!(req.get_head()).to_str()).to_string();
        let base = pry!(pry!(req.get_base()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let mut payload = serde_json::Map::new();
            payload.insert("title".into(), title.into());
            payload.insert("body".into(), body.into());
            payload.insert("head".into(), head.into());
            if !base.is_empty() {
                payload.insert("base".into(), base.into());
            }
            let pr: WirePull = auth(inner.http.post(inner.repo_url("/pulls")), &principal, &perms)
                .json(&serde_json::Value::Object(payload))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("forgejo createPullRequest: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo createPullRequest parse: {e}")))?;
            write_pull(&pr, results.get().init_pull());
            Ok(())
        })
    }

    fn merge_pull_request(
        &mut self,
        params: forgejo_v1::MergePullRequestParams,
        _results: forgejo_v1::MergePullRequestResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let number = req.get_number();
        let method = match pry!(pry!(req.get_method()).to_str()) {
            "" => "merge".to_string(),
            m => m.to_string(),
        };
        let title = pry!(pry!(req.get_title()).to_str()).to_string();
        let message = pry!(pry!(req.get_message()).to_str()).to_string();
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let mut body = serde_json::Map::new();
            body.insert("Do".into(), method.into());
            if !title.is_empty() {
                body.insert("MergeTitleField".into(), title.into());
            }
            if !message.is_empty() {
                body.insert("MergeMessageField".into(), message.into());
            }
            let url = inner.repo_url(&format!("/pulls/{number}/merge"));
            auth(inner.http.post(url), &principal, &perms)
                .json(&serde_json::Value::Object(body))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("forgejo mergePullRequest: {e}")))?;
            Ok(())
        })
    }

    // === Git smart-HTTP transport ===

    fn git_info_refs(
        &mut self,
        params: forgejo_v1::GitInfoRefsParams,
        mut results: forgejo_v1::GitInfoRefsResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let service = pry!(pry!(p.get_service()).to_str()).to_string();
        let protocol = pry!(pry!(p.get_protocol()).to_str()).to_string();
        if !valid_git_service(&service) {
            return Promise::err(capnp::Error::failed(format!(
                "forgejo gitInfoRefs: unsupported service {service:?}"
            )));
        }
        // Advertising receive-pack is the first step of a push, so gate it
        // on the write right — a read-only cap can't even begin one.
        if service == "git-receive-pack" {
            if let Some(e) = self.deny_if_readonly() {
                return Promise::err(e);
            }
        }
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let url = inner.git_url(&format!("/info/refs?service={service}"));
            let mut rb = auth(inner.http.get(&url), &principal, &perms);
            if !protocol.is_empty() {
                rb = rb.header("Git-Protocol", &protocol);
            }
            let resp = rb
                .send()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo gitInfoRefs: {e}")))?;
            let (status, content_type, body) = read_git_response(resp, "gitInfoRefs").await?;
            let mut d = results.get().init_resp();
            d.set_status(status);
            d.set_content_type(&content_type);
            d.set_body(&body);
            Ok(())
        })
    }

    fn git_rpc(
        &mut self,
        params: forgejo_v1::GitRpcParams,
        mut results: forgejo_v1::GitRpcResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let service = pry!(pry!(p.get_service()).to_str()).to_string();
        let protocol = pry!(pry!(p.get_protocol()).to_str()).to_string();
        let request = pry!(p.get_request()).to_vec();
        if !valid_git_service(&service) {
            return Promise::err(capnp::Error::failed(format!(
                "forgejo gitRpc: unsupported service {service:?}"
            )));
        }
        if service == "git-receive-pack" {
            if let Some(e) = self.deny_if_readonly() {
                return Promise::err(e);
            }
        }
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let url = inner.git_url(&format!("/{service}"));
            let mut rb = auth(inner.http.post(&url), &principal, &perms)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("application/x-{service}-request"),
                )
                .body(request);
            if !protocol.is_empty() {
                rb = rb.header("Git-Protocol", &protocol);
            }
            let resp = rb
                .send()
                .await
                .map_err(|e| capnp::Error::failed(format!("forgejo gitRpc: {e}")))?;
            let (status, content_type, body) = read_git_response(resp, "gitRpc").await?;
            let mut d = results.get().init_resp();
            d.set_status(status);
            d.set_content_type(&content_type);
            d.set_body(&body);
            Ok(())
        })
    }

    // === Durable change notifications ===

    fn changes_since(
        &mut self,
        params: forgejo_v1::ChangesSinceParams,
        mut results: forgejo_v1::ChangesSinceResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let since = req.get_since_millis();
        let limit = match req.get_limit() {
            0 => CHANGES_LIMIT,
            n => n.min(CHANGES_LIMIT),
        };
        let inner = self.inner.clone();
        let (principal, perms) = (self.principal.clone(), self.perms.clone());
        Promise::from_future(async move {
            let (changes, next) = fetch_changes(&inner, &principal, &perms, since, limit).await?;
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(changes.len() as u32);
                for (i, a) in changes.iter().enumerate() {
                    write_change(a, list.reborrow().get(i as u32));
                }
            }
            out.set_next_cursor(next);
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: forgejo_v1::WatchParams,
        mut results: forgejo_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (since, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let since = req.get_since_millis();
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::persistent::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((since, hook))
        })());
        // Probe AS the registering caller: freeze this session's identity +
        // rights into the watch's scope, so the poller sees exactly what the
        // watcher may see.
        let scope = WatchScope {
            principal: self.principal.clone(),
            permissions: self.perms.clone(),
        };
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches.register(notify_hook, scope, cursor).await?;
            let watch_cap: forgejo_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

/// The `Watch` cap returned by `watch()`: `stop()` forgets the saved Trigger
/// and drops the bridge's watch row. Idempotent.
struct WatchImpl {
    token: String,
    watches: Watches,
}

impl forgejo_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: forgejo_v1::watch::StopParams,
        _results: forgejo_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

/// Pure core of changesSince: keep activities whose `created` is after
/// `since`, oldest-first, and compute the next cursor (max created, or
/// `since` when nothing is newer). Forgejo's activity feed pages
/// newest-first with no time filter of its own, so the bridge fetches the
/// newest page and re-filters against the cursor client-side.
fn parse_changes(items: Vec<WireActivity>, since: i64) -> (Vec<WireActivity>, i64) {
    let mut kept: Vec<WireActivity> = items
        .into_iter()
        .filter(|a| parse_rfc3339_millis(&a.created) > since)
        .collect();
    kept.sort_by_key(|a| parse_rfc3339_millis(&a.created));
    let next = kept
        .last()
        .map(|a| parse_rfc3339_millis(&a.created))
        .unwrap_or(since);
    (kept, next)
}

/// Fetch the repo activities since `since` (unix millis) as `principal`.
/// One endpoint — GET /repos/{owner}/{repo}/activities/feeds — covers
/// pushes, issues, comments, and PRs.
async fn fetch_changes(
    inner: &Inner,
    principal: &str,
    perms: &str,
    since: i64,
    limit: u32,
) -> Result<(Vec<WireActivity>, i64), capnp::Error> {
    let url = inner.repo_url(&format!("/activities/feeds?limit={limit}&page=1"));
    let items: Vec<WireActivity> =
        ForgejoBridge::get_json(inner, principal, perms, url, "changesSince").await?;
    Ok(parse_changes(items, since))
}

/// Pull the status, Content-Type, and raw body off an upstream git
/// smart-HTTP response. Deliberately does NOT error_for_status: git
/// conveys auth/not-found as HTTP status the shim must relay to the
/// client, so every response (any status) passes through unchanged.
async fn read_git_response(
    resp: reqwest::Response,
    ctx: &str,
) -> Result<(u16, String, Vec<u8>), capnp::Error> {
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = resp
        .bytes()
        .await
        .map_err(|e| capnp::Error::failed(format!("forgejo {ctx}: read body: {e}")))?;
    Ok((status, content_type, body.to_vec()))
}

// === JSON wire types ===

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WireRepo {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    full_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    empty: bool,
    #[serde(default)]
    default_branch: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    clone_url: String,
    #[serde(default)]
    ssh_url: String,
    #[serde(default)]
    stars_count: i64,
    #[serde(default)]
    forks_count: i64,
}

#[derive(Deserialize, Default)]
struct WireBranch {
    #[serde(default)]
    name: String,
    #[serde(default)]
    commit: WireBranchCommit,
    #[serde(default)]
    protected: bool,
}

#[derive(Deserialize, Default)]
struct WireBranchCommit {
    #[serde(default)]
    id: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WireContents {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    size: i64,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    download_url: Option<String>,
}

#[derive(Deserialize, Default)]
struct WireCommit {
    #[serde(default)]
    sha: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    commit: WireCommitDetail,
}

#[derive(Deserialize, Default)]
struct WireCommitDetail {
    #[serde(default)]
    message: String,
    #[serde(default)]
    author: WireGitUser,
}

#[derive(Deserialize, Default)]
struct WireGitUser {
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    date: String,
}

#[derive(Deserialize, Default)]
struct WireFileResponse {
    #[serde(default)]
    commit: WireFileCommit,
}

#[derive(Deserialize, Default)]
struct WireFileCommit {
    #[serde(default)]
    sha: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    author: WireGitUser,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WireIssue {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    user: WireUser,
    #[serde(default)]
    assignees: Option<Vec<WireUser>>,
    #[serde(default)]
    labels: Option<Vec<WireLabel>>,
    #[serde(default)]
    comments: i64,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Deserialize, Default)]
struct WireComment {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    body: String,
    #[serde(default)]
    user: WireUser,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Deserialize, Default)]
struct WireUser {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize, Default)]
struct WireLabel {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, Default)]
#[allow(dead_code)]
struct WirePull {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    user: WireUser,
    #[serde(default)]
    head: WirePullRef,
    #[serde(default)]
    base: WirePullRef,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    mergeable: bool,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    html_url: String,
}

#[derive(Deserialize, Default)]
struct WirePullRef {
    #[serde(default, rename = "ref")]
    reff: String,
}

/// One item off /activities/feeds — Forgejo's unified repo activity
/// stream (pushes, issues, comments, PRs).
#[derive(Deserialize, Default)]
struct WireActivity {
    #[serde(default)]
    op_type: String,
    #[serde(default)]
    act_user: WireUser,
    #[serde(default)]
    ref_name: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    created: String,
}

// === capnp writers ===

fn write_repo(src: &WireRepo, mut dest: forgejo_v1::repo::Builder) {
    dest.set_id(src.id);
    dest.set_name(&src.name);
    dest.set_full_name(&src.full_name);
    dest.set_description(&src.description);
    dest.set_private(src.private);
    dest.set_empty(src.empty);
    dest.set_default_branch(&src.default_branch);
    dest.set_html_url(&src.html_url);
    dest.set_clone_url(&src.clone_url);
    dest.set_ssh_url(&src.ssh_url);
    dest.set_stars(src.stars_count);
    dest.set_forks(src.forks_count);
}

fn write_branch(src: &WireBranch, mut dest: forgejo_v1::branch::Builder) {
    dest.set_name(&src.name);
    dest.set_commit_id(&src.commit.id);
    dest.set_commit_message(&src.commit.message);
    dest.set_protected(src.protected);
}

fn write_file_content(src: &WireContents, mut dest: forgejo_v1::file_content::Builder) {
    dest.set_path(&src.path);
    dest.set_name(&src.name);
    dest.set_sha(&src.sha);
    dest.set_size(src.size);
    let decoded = src
        .content
        .as_deref()
        .map(decode_b64)
        .unwrap_or_default();
    dest.set_content(&decoded);
    dest.set_html_url(&src.html_url);
    dest.set_download_url(src.download_url.as_deref().unwrap_or(""));
}

fn write_commit(src: &WireCommit, mut dest: forgejo_v1::commit_info::Builder) {
    dest.set_sha(&src.sha);
    dest.set_message(&src.commit.message);
    dest.set_author_name(&src.commit.author.name);
    dest.set_author_email(&src.commit.author.email);
    dest.set_author_date(&src.commit.author.date);
    dest.set_html_url(&src.html_url);
}

fn write_file_commit(src: &WireFileCommit, mut dest: forgejo_v1::commit_info::Builder) {
    dest.set_sha(&src.sha);
    dest.set_message(&src.message);
    dest.set_author_name(&src.author.name);
    dest.set_author_email(&src.author.email);
    dest.set_author_date(&src.author.date);
    dest.set_html_url(&src.html_url);
}

fn write_issue(src: &WireIssue, mut dest: forgejo_v1::issue::Builder) {
    dest.set_number(src.number);
    dest.set_title(&src.title);
    dest.set_body(&src.body);
    dest.set_state(&src.state);
    dest.set_author(&src.user.login);
    dest.set_comments(src.comments);
    dest.set_created_at(&src.created_at);
    dest.set_updated_at(&src.updated_at);
    dest.set_html_url(&src.html_url);
    let assignees = src.assignees.as_deref().unwrap_or(&[]);
    let mut a_out = dest.reborrow().init_assignees(assignees.len() as u32);
    for (i, a) in assignees.iter().enumerate() {
        a_out.set(i as u32, a.login.as_str());
    }
    let labels = src.labels.as_deref().unwrap_or(&[]);
    let mut l_out = dest.init_labels(labels.len() as u32);
    for (i, l) in labels.iter().enumerate() {
        l_out.set(i as u32, l.name.as_str());
    }
}

fn write_pull(src: &WirePull, mut dest: forgejo_v1::pull_request::Builder) {
    dest.set_number(src.number);
    dest.set_title(&src.title);
    dest.set_body(&src.body);
    dest.set_state(&src.state);
    dest.set_author(&src.user.login);
    dest.set_head_branch(&src.head.reff);
    dest.set_base_branch(&src.base.reff);
    dest.set_merged(src.merged);
    dest.set_mergeable(src.mergeable);
    dest.set_created_at(&src.created_at);
    dest.set_html_url(&src.html_url);
}

fn write_change(src: &WireActivity, mut dest: forgejo_v1::change::Builder) {
    dest.set_op_type(&src.op_type);
    dest.set_actor(&src.act_user.login);
    dest.set_ref_name(&src.ref_name);
    dest.set_content(&src.content);
    dest.set_at(parse_rfc3339_millis(&src.created));
}

// === helpers ===

/// Decode Forgejo's base64 file content (which may carry embedded
/// newlines) into raw bytes.
fn decode_b64(s: &str) -> Vec<u8> {
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .unwrap_or_default()
}

/// Parse an RFC3339 timestamp to unix millis. Reads the leading
/// `YYYY-MM-DDTHH:MM:SS` as civil-UTC fields (the trailing zone offset
/// is ignored — same approximation the memos bridge makes; good enough
/// for cursor ordering). Too-short values map to 0.
fn parse_rfc3339_millis(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return 0;
    }
    let parse = |start: usize, end: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[start..end]).ok()?.parse().ok()
    };
    let year = parse(0, 4).unwrap_or(0);
    let month = parse(5, 7).unwrap_or(0);
    let day = parse(8, 10).unwrap_or(0);
    let hour = parse(11, 13).unwrap_or(0);
    let min = parse(14, 16).unwrap_or(0);
    let sec = parse(17, 19).unwrap_or(0);
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86400 + hour * 3600 + min * 60 + sec) * 1000
}

/// `?ref=<branch>` query, or empty when no ref was given.
fn ref_query(reff: &str) -> String {
    if reff.is_empty() {
        String::new()
    } else {
        format!("?ref={}", q_enc(reff))
    }
}

/// Percent-encode a path, preserving `/` separators.
fn path_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Percent-encode a query-parameter value.
fn q_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // Grain-per-repo: this grain is ONE repo, owner/repo below, where
        // "owner" is the constant namespace account start.sh pre-creates
        // (FORGEJO_NS_USER; dotted so it can never collide with a platform
        // handle). Unlike miniflux we DON'T pin identity — each session
        // acts as its own real Forgejo user (per-accessor), with the
        // grant's rights driving the collaborator role (via the authz
        // patch) and the read-only guard here.
        let owner = std::env::var("FORGEJO_NS_USER")
            .ok()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "forgejo.grain".to_string());
        let repo = std::env::var("DARUDE_GRAIN_REPO")
            .ok()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "repo".to_string());
        let inner = Rc::new(Inner::new(owner.clone(), repo.clone())?);

        // Durable watches: persisted rows reload cap-less; each is re-armed
        // from ctx.restored at the next handshake. The poller probes the
        // repo activity feed AS each watch's registering principal and
        // fires on a cursor advance. (The bridge polls only while awake —
        // see the schema note on `watch`.)
        let watches: Watches =
            WatchSet::load("forgejo.changed", darude_runtime::watch::default_run_dir());
        {
            let inner = inner.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                POLL_INTERVAL,
                move |scope: WatchScope, cursor| {
                    let inner = inner.clone();
                    async move {
                        let (changes, next) = fetch_changes(
                            &inner,
                            &scope.principal,
                            &scope.permissions,
                            cursor,
                            CHANGES_LIMIT,
                        )
                        .await
                        .map_err(|e| anyhow!("{e}"))?;
                        Ok((!changes.is_empty() && next > cursor).then(|| Hit::cursor(next)))
                    }
                },
            ));
        }

        tracing::info!(%owner, %repo, "forgejo-bridge: ready");
        let factory: darude_runtime::sessions::SessionFactory = {
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let inner = inner.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    let can_write = rights::allow_write(&ctx.rights);
                    // Stamp the caller's real handle + their grant rights;
                    // Forgejo's reverse-proxy auth + our authz patch turn
                    // these into a real user with the matching repo role.
                    let principal = if ctx.principal.username.is_empty() {
                        ANON_USER.to_string()
                    } else {
                        ctx.principal.username.clone()
                    };
                    let perms = ctx.rights.join(",");

                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token (Mechanism 2). Bind each back to its watch.
                    // PULL-FIRST re-arm (docs/self-discovery.md step 5):
                    // re-derive each saved token's durable Trigger via
                    // Self.restore. The pushed `restored` re-vend below
                    // stays as the fallback until every consumer is
                    // migrated and the push arm is deleted.
                    if let Some(sc) =
                        ctx.requires.take::<darude_runtime::self_::Client>("self")
                    {
                        watches.rearm_from_self(&sc).await;
                    }
                    watches.rearm(&mut ctx.restored);

                    let bridge = ForgejoBridge {
                        inner: inner.clone(),
                        principal,
                        perms,
                        can_write,
                        watches: watches.clone(),
                    };
                    let cap: forgejo_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "forgejo.v1",
                        cap.into_client_hook(),
                        <forgejo_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        FORGEJO_V1_SCHEMA.to_vec(),
                    ))
                })
            })
        };
        serve_sessions(factory)
            .await
            .map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(op: &str, created: &str) -> WireActivity {
        WireActivity { op_type: op.into(), created: created.into(), ..Default::default() }
    }

    #[test]
    fn parse_changes_filters_orders_and_cursors() {
        // Feed order is newest-first; parse_changes flips to oldest-first.
        let items = vec![
            act("create_issue", "2024-01-01T00:00:30Z"),
            act("comment_issue", "2024-01-01T00:00:20Z"),
            act("commit_repo", "2024-01-01T00:00:05Z"), // at cursor boundary: excluded
        ];
        let since = parse_rfc3339_millis("2024-01-01T00:00:05Z");
        let (changes, next) = parse_changes(items, since);
        let ops: Vec<&str> = changes.iter().map(|a| a.op_type.as_str()).collect();
        assert_eq!(ops, ["comment_issue", "create_issue"]); // oldest-first, boundary excluded
        assert_eq!(next, parse_rfc3339_millis("2024-01-01T00:00:30Z"));
        // Nothing newer -> cursor held, no changes.
        let (none, n2) = parse_changes(vec![], next);
        assert!(none.is_empty());
        assert_eq!(n2, next);
    }
}
