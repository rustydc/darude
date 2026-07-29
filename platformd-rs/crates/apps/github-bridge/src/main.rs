// github-bridge — capnp forgejo.v1 <-> ONE repository on github.com.
//
// GitHub itself does not run here; like ha-bridge this grain is the
// trust terminus for a remote service the user already has. It serves
// the SAME interface as the local Forgejo grain — forgejo.v1, shipped
// from the shared shim crate — so a private GitHub repo binds anywhere
// a forgejo grain does (the workspace's `repos` slot, the git shim's
// smart-HTTP loopback remotes, agent tools) with zero consumer
// changes: Forgejo's REST API is a GitHub API clone, so the mapping
// back is nearly 1:1.
//
// Trust posture (ha-bridge, not forgejo):
//   - The owner/repo + personal access token are entered through the
//     grain's own web UI and live only in this grain's private state.
//     Grain-per-repo is the attenuation: the cap is "this one repo",
//     and a fine-grained PAT scoped to the same repo keeps the held
//     secret no wider than the claim.
//   - SINGLE PINNED IDENTITY (the miniflux posture): every call acts
//     as the token's account, whoever holds the cap — GitHub can't be
//     taught the per-accessor reverse-proxy auth the Forgejo grain
//     uses. Rights still gate read vs write at the bridge
//     (deny_if_readonly), but attribution collapses to the token owner.
//   - Egress rides the per-grain proxy, pinned to api.github.com +
//     github.com in the manifest (unlike ha-bridge's egress:true, the
//     hosts here are known at package time).
//
// Divergences from the forgejo bridge, all doc-level (the wire
// contract is identical):
//   - changesSince/watch drain GET /repos/{o}/{r}/events; `opType`
//     carries GitHub event names (PushEvent, IssuesEvent, …), not
//     Forgejo action names. The feed is ETag-revalidated (a 304 is
//     free against the 5k/hour rate limit) and polled at a
//     remote-polite interval, not the 5s loopback cadence.
//   - mergePullRequest: GitHub has no "rebase-merge" method; it is
//     rejected with a clear error.
//   - putFile's newBranch is a bridge-side two-step (resolve base head,
//     mint the ref) — GitHub's contents API has no new_branch field.

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
use darude_forgejo_git_shim::{forgejo_v1, FORGEJO_V1_SCHEMA};
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

mod config_ui;
mod github;

use github::{
    decode_b64, path_enc, q_enc, ref_query, GhClient, WireRepo, CHANGES_LIMIT,
};

/// How often the durable-watch poller revalidates the events feed while
/// the grain is awake. Remote + rate-limited (5k/hour per token, shared
/// across every grain using the same account's PATs), so nothing like
/// the 5s loopback cadence — and the ETag cache makes the quiet-repo
/// steady state free anyway.
const POLL_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_LIMIT: u32 = 30;
/// GitHub caps per_page at 100.
const MAX_PAGE: u32 = 100;

/// Durable subscriptions (darude_runtime::watch). One pinned identity —
/// the token — so unlike the forgejo bridge there is nothing
/// per-accessor to freeze into the scope.
type Watches = WatchSet<WatchScope>;

#[derive(Serialize, Deserialize, Clone, Default)]
struct WatchScope {}

/// One forgejo.v1 capability for a single session. `can_write` is
/// frozen from the grant's rights at handshake — the only per-session
/// fact (identity is pinned to the token).
struct GithubBridge {
    client: Rc<GhClient>,
    can_write: bool,
    /// Shared durable-subscription registry (process-global).
    watches: Watches,
}

impl GithubBridge {
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        if self.can_write {
            None
        } else {
            Some(capnp::Error::failed(
                "github: read-only cap — this method needs the `write` right".into(),
            ))
        }
    }
}

/// The two git smart-HTTP services we proxy. Whitelisted because
/// `service` is interpolated into the upstream URL — never let an
/// arbitrary value through.
fn valid_git_service(service: &str) -> bool {
    matches!(service, "git-upload-pack" | "git-receive-pack")
}

/// Map forgejo.v1's merge methods onto GitHub's. "rebase-merge"
/// (Forgejo's rebase-then-merge-commit) has no GitHub equivalent.
fn map_merge_method(method: &str) -> Result<&'static str, capnp::Error> {
    match method {
        "" | "merge" => Ok("merge"),
        "squash" => Ok("squash"),
        "rebase" => Ok("rebase"),
        "rebase-merge" => Err(capnp::Error::failed(
            "github mergePullRequest: GitHub has no \"rebase-merge\" method — use \
             \"merge\", \"squash\", or \"rebase\""
                .into(),
        )),
        other => Err(capnp::Error::failed(format!(
            "github mergePullRequest: unknown method {other:?}"
        ))),
    }
}

impl forgejo_v1::Server for GithubBridge {
    // === Repository ===

    fn get_repo(
        &mut self,
        _params: forgejo_v1::GetRepoParams,
        mut results: forgejo_v1::GetRepoResults,
    ) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            let r = client.repo_info().await?;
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
        let client = self.client.clone();
        Promise::from_future(async move {
            // The list endpoint carries only the head sha (no message —
            // getBranch fills that in per branch).
            let branches: Vec<WireBranchShort> = client
                .get_json(&format!("/branches?per_page={MAX_PAGE}"), "listBranches")
                .await?;
            let mut out = results.get().init_branches(branches.len() as u32);
            for (i, b) in branches.iter().enumerate() {
                let mut d = out.reborrow().get(i as u32);
                d.set_name(&b.name);
                d.set_commit_id(&b.commit.sha);
                d.set_commit_message("");
                d.set_protected(b.protected);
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let b: WireBranchFull = client
                .get_json(&format!("/branches/{}", path_enc(&name)), "getBranch")
                .await?;
            let mut d = results.get().init_branch();
            d.set_name(&b.name);
            d.set_commit_id(&b.commit.sha);
            d.set_commit_message(&b.commit.commit.message);
            d.set_protected(b.protected);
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let url = format!("/contents/{}{}", path_enc(&path), ref_query(&reff));
            let v: Value = client.get_json(&url, "getFile").await?;
            if v.is_array() {
                return Err(capnp::Error::failed(format!(
                    "github getFile: {path} is a dir (use listContents)"
                )));
            }
            let c: WireContents = serde_json::from_value(v)
                .map_err(|e| capnp::Error::failed(format!("github getFile parse: {e}")))?;
            if c.kind != "file" {
                return Err(capnp::Error::failed(format!(
                    "github getFile: {path} is a {} (use listContents)",
                    c.kind
                )));
            }
            let mut content = c.content.as_deref().map(decode_b64).unwrap_or_default();
            if content.is_empty() && c.size > 0 && !c.sha.is_empty() {
                // The contents API omits blobs over 1 MiB (encoding
                // "none"); the blob endpoint serves up to 100 MiB.
                let b: WireBlob = client
                    .get_json(&format!("/git/blobs/{}", c.sha), "getFile blob")
                    .await?;
                content = decode_b64(&b.content);
            }
            let mut d = results.get().init_file();
            d.set_path(&c.path);
            d.set_name(&c.name);
            d.set_sha(&c.sha);
            d.set_size(c.size);
            d.set_content(&content);
            d.set_html_url(&c.html_url);
            d.set_download_url(c.download_url.as_deref().unwrap_or(""));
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let url = format!("/contents/{}{}", path_enc(&path), ref_query(&reff));
            let v: Value = client.get_json(&url, "listContents").await?;
            if !v.is_array() {
                return Err(capnp::Error::failed(format!(
                    "github listContents: {path} is a file (use getFile)"
                )));
            }
            let entries: Vec<WireContents> = serde_json::from_value(v)
                .map_err(|e| capnp::Error::failed(format!("github listContents parse: {e}")))?;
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
        let content_b64 = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(pry!(req.get_content()))
        };
        let message = pry!(pry!(req.get_message()).to_str()).to_string();
        let sha = pry!(pry!(req.get_sha()).to_str()).to_string();
        let branch = pry!(pry!(req.get_branch()).to_str()).to_string();
        let new_branch = pry!(pry!(req.get_new_branch()).to_str()).to_string();
        let client = self.client.clone();
        Promise::from_future(async move {
            // Forgejo's contents API mints the new branch itself; GitHub's
            // doesn't, so do the two-step here and commit onto it.
            let target = if new_branch.is_empty() {
                branch
            } else {
                let base = client.resolve_branch(&branch).await?;
                client.create_branch(&new_branch, &base).await?;
                new_branch
            };
            let mut body = serde_json::Map::new();
            body.insert("message".into(), message.into());
            body.insert("content".into(), content_b64.into());
            if !target.is_empty() {
                body.insert("branch".into(), target.into());
            }
            // Empty sha → create; non-empty sha (the replaced blob) →
            // update. GitHub uses PUT for both.
            if !sha.is_empty() {
                body.insert("sha".into(), sha.into());
            }
            let resp: WireFileResponse = client
                .send_json(
                    Method::PUT,
                    &format!("/contents/{}", path_enc(&path)),
                    Some(Value::Object(body)),
                    "putFile",
                )
                .await?;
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
        let client = self.client.clone();
        Promise::from_future(async move {
            if sha.is_empty() {
                return Err(capnp::Error::failed(
                    "github deleteFile: sha is required".into(),
                ));
            }
            let mut body = serde_json::Map::new();
            body.insert("message".into(), message.into());
            body.insert("sha".into(), sha.into());
            if !branch.is_empty() {
                body.insert("branch".into(), branch.into());
            }
            let resp: WireFileResponse = client
                .send_json(
                    Method::DELETE,
                    &format!("/contents/{}", path_enc(&path)),
                    Some(Value::Object(body)),
                    "deleteFile",
                )
                .await?;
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
            n => n.min(MAX_PAGE),
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            let mut q = vec![format!("page={page}"), format!("per_page={limit}")];
            if !sha.is_empty() {
                q.push(format!("sha={}", q_enc(&sha)));
            }
            if !path.is_empty() {
                q.push(format!("path={}", q_enc(&path)));
            }
            let commits: Vec<WireCommit> = client
                .get_json(&format!("/commits?{}", q.join("&")), "listCommits")
                .await?;
            let mut out = results.get().init_commits(commits.len() as u32);
            for (i, c) in commits.iter().enumerate() {
                let mut d = out.reborrow().get(i as u32);
                d.set_sha(&c.sha);
                d.set_message(&c.commit.message);
                d.set_author_name(&c.commit.author.name);
                d.set_author_email(&c.commit.author.email);
                d.set_author_date(&c.commit.author.date);
                d.set_html_url(&c.html_url);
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
            n => n.min(MAX_PAGE),
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            let issues = if query.is_empty() {
                // GitHub's /issues also returns PRs; drop them (the
                // page may then come back short — harmless for paging).
                let mut q = vec![format!("page={page}"), format!("per_page={limit}")];
                if !state.is_empty() {
                    q.push(format!("state={}", q_enc(&state)));
                }
                if !labels.is_empty() {
                    q.push(format!("labels={}", q_enc(&labels)));
                }
                let all: Vec<WireIssue> = client
                    .get_json(&format!("/issues?{}", q.join("&")), "listIssues")
                    .await?;
                all.into_iter().filter(|i| i.pull_request.is_none()).collect::<Vec<_>>()
            } else {
                // Full-text queries go through the search API (the list
                // endpoint has no text filter). Search has its own,
                // tighter rate limit — fine for interactive use.
                let (repo, token) = client.repo_and_token()?;
                let mut q = format!("{query} repo:{repo} is:issue");
                match state.as_str() {
                    "" | "open" => q.push_str(" state:open"),
                    "closed" => q.push_str(" state:closed"),
                    _ => {} // "all": no state qualifier
                }
                for l in labels.split(',').map(str::trim).filter(|l| !l.is_empty()) {
                    q.push_str(&format!(" label:\"{l}\""));
                }
                let url = format!(
                    "https://api.github.com/search/issues?q={}&page={page}&per_page={limit}&advanced_search=true",
                    q_enc(&q)
                );
                let found: WireSearchIssues = client
                    .send_json_abs(Method::GET, &url, None, &token, "listIssues search")
                    .await?;
                found.items
            };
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let is: WireIssue = client
                .get_json(&format!("/issues/{number}"), "getIssue")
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let mut payload = json!({ "title": title, "body": body });
            if !assignees.is_empty() {
                payload["assignees"] = json!(assignees);
            }
            let is: WireIssue = client
                .send_json(Method::POST, "/issues", Some(payload), "createIssue")
                .await?;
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let c: WireComment = client
                .send_json(
                    Method::POST,
                    &format!("/issues/{number}/comments"),
                    Some(json!({ "body": body })),
                    "commentIssue",
                )
                .await?;
            let mut d = results.get().init_comment();
            d.set_id(c.id);
            d.set_body(c.body.as_deref().unwrap_or(""));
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let is: WireIssue = client
                .send_json(
                    Method::PATCH,
                    &format!("/issues/{number}"),
                    Some(json!({ "state": state })),
                    "setIssueState",
                )
                .await?;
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
            n => n.min(MAX_PAGE),
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            let mut q = vec![format!("page={page}"), format!("per_page={limit}")];
            if !state.is_empty() {
                q.push(format!("state={}", q_enc(&state)));
            }
            let pulls: Vec<WirePull> = client
                .get_json(&format!("/pulls?{}", q.join("&")), "listPullRequests")
                .await?;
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let pr: WirePull = client
                .get_json(&format!("/pulls/{number}"), "getPullRequest")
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
        let client = self.client.clone();
        Promise::from_future(async move {
            // GitHub requires an explicit base; empty = default branch.
            let base = client.resolve_branch(&base).await?;
            let pr: WirePull = client
                .send_json(
                    Method::POST,
                    "/pulls",
                    Some(json!({ "title": title, "body": body, "head": head, "base": base })),
                    "createPullRequest",
                )
                .await?;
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
        let method = pry!(map_merge_method(pry!(pry!(req.get_method()).to_str())));
        let title = pry!(pry!(req.get_title()).to_str()).to_string();
        let message = pry!(pry!(req.get_message()).to_str()).to_string();
        let client = self.client.clone();
        Promise::from_future(async move {
            let mut body = serde_json::Map::new();
            body.insert("merge_method".into(), method.into());
            if !title.is_empty() {
                body.insert("commit_title".into(), title.into());
            }
            if !message.is_empty() {
                body.insert("commit_message".into(), message.into());
            }
            client
                .send_unit(
                    Method::PUT,
                    &format!("/pulls/{number}/merge"),
                    Value::Object(body),
                    "mergePullRequest",
                )
                .await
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
                "github gitInfoRefs: unsupported service {service:?}"
            )));
        }
        // Advertising receive-pack is the first step of a push, so gate it
        // on the write right — a read-only cap can't even begin one.
        if service == "git-receive-pack" {
            if let Some(e) = self.deny_if_readonly() {
                return Promise::err(e);
            }
        }
        let client = self.client.clone();
        Promise::from_future(async move {
            let (status, content_type, body) = client
                .git_request(
                    Method::GET,
                    &format!("/info/refs?service={service}"),
                    &protocol,
                    None,
                    "gitInfoRefs",
                )
                .await?;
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
                "github gitRpc: unsupported service {service:?}"
            )));
        }
        if service == "git-receive-pack" {
            if let Some(e) = self.deny_if_readonly() {
                return Promise::err(e);
            }
        }
        let client = self.client.clone();
        Promise::from_future(async move {
            let (status, content_type, body) = client
                .git_request(
                    Method::POST,
                    &format!("/{service}"),
                    &protocol,
                    Some((format!("application/x-{service}-request"), request)),
                    "gitRpc",
                )
                .await?;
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
        let client = self.client.clone();
        Promise::from_future(async move {
            let events = client.events().await?;
            let (changes, next) = github::parse_changes(&events, since, limit);
            let mut out = results.get().init_resp();
            {
                let mut list = out.reborrow().init_changes(changes.len() as u32);
                for (i, c) in changes.iter().enumerate() {
                    let mut d = list.reborrow().get(i as u32);
                    d.set_op_type(&c.op_type);
                    d.set_actor(&c.actor);
                    d.set_ref_name(&c.ref_name);
                    d.set_content(&c.content);
                    d.set_at(c.at);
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
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // register() saves the captured Trigger -> a durable token (the
            // caretaker forwards save() to the Sink, which returns its wakeup
            // policy), persists the row, and keeps the live wrapper firing
            // until the next handshake upgrades it to the durable re-vend.
            let cursor = if since > 0 { since } else { now_millis() };
            let tok = watches.register(notify_hook, WatchScope {}, cursor).await?;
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

// === JSON wire types (GitHub-specific shapes; the client-shared ones
// live in github.rs) ===

#[derive(Deserialize, Default)]
struct WireBranchShort {
    #[serde(default)]
    name: String,
    #[serde(default)]
    commit: WireShaOnly,
    #[serde(default)]
    protected: bool,
}

#[derive(Deserialize, Default)]
struct WireShaOnly {
    #[serde(default)]
    sha: String,
}

#[derive(Deserialize, Default)]
struct WireBranchFull {
    #[serde(default)]
    name: String,
    #[serde(default)]
    commit: WireCommit,
    #[serde(default)]
    protected: bool,
}

#[derive(Deserialize, Default)]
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
struct WireBlob {
    #[serde(default)]
    content: String,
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

/// PUT/DELETE /contents responses: {content, commit} where commit is a
/// full git commit object (message + author inline, unlike Forgejo's
/// nested shape).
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
struct WireIssue {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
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
    /// Present when the "issue" is actually a PR (GitHub's /issues
    /// returns both) — used to filter, never written to the wire.
    #[serde(default)]
    pull_request: Option<Value>,
}

#[derive(Deserialize, Default)]
struct WireSearchIssues {
    #[serde(default)]
    items: Vec<WireIssue>,
}

#[derive(Deserialize, Default)]
struct WireComment {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    body: Option<String>,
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
struct WirePull {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    user: WireUser,
    #[serde(default)]
    head: WirePullRef,
    #[serde(default)]
    base: WirePullRef,
    /// Only the single-PR endpoint carries `merged`; list items carry
    /// `merged_at` instead — either signals merged.
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    merged_at: Option<String>,
    /// Null while GitHub is still computing (and absent in lists) —
    /// maps to the schema's "false while still computing".
    #[serde(default)]
    mergeable: Option<bool>,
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

// === capnp writers ===

fn write_repo(src: &WireRepo, mut dest: forgejo_v1::repo::Builder) {
    dest.set_id(src.id);
    dest.set_name(&src.name);
    dest.set_full_name(&src.full_name);
    dest.set_description(src.description.as_deref().unwrap_or(""));
    dest.set_private(src.private);
    dest.set_empty(src.size == 0);
    dest.set_default_branch(&src.default_branch);
    dest.set_html_url(&src.html_url);
    dest.set_clone_url(&src.clone_url);
    dest.set_ssh_url(&src.ssh_url);
    dest.set_stars(src.stargazers_count);
    dest.set_forks(src.forks_count);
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
    dest.set_body(src.body.as_deref().unwrap_or(""));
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
    dest.set_body(src.body.as_deref().unwrap_or(""));
    dest.set_state(&src.state);
    dest.set_author(&src.user.login);
    dest.set_head_branch(&src.head.reff);
    dest.set_base_branch(&src.base.reff);
    dest.set_merged(src.merged || src.merged_at.is_some());
    dest.set_mergeable(src.mergeable.unwrap_or(false));
    dest.set_created_at(&src.created_at);
    dest.set_html_url(&src.html_url);
}

/// Whether a grant's rights allow mutations. "owner" (the supervisor's
/// owner-session grant) implies write.
fn rights_allow_write<S: AsRef<str>>(rights: &[S]) -> bool {
    rights.iter().any(|r| r.as_ref() == "write" || r.as_ref() == "owner")
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // The connection config is grain-private state: it comes only
        // from the state-dir files (set through the web UI, or seeded
        // once from init.dat) and lives in this grain alone.
        let state_dir = std::env::var("DARUDE_STATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        config_ui::seed_from_init(&state_dir);
        let initial = config_ui::load_persisted(&state_dir);
        if !initial.configured() {
            tracing::info!(
                "github-bridge: not configured yet; set the repository + token via the grain's web UI"
            );
        }
        let cfg: github::SharedConfig = Rc::new(RefCell::new(initial));
        let client = Rc::new(GhClient::new(cfg.clone())?);

        // Durable watches: persisted rows reload cap-less; each is
        // re-armed from ctx.restored at the next handshake. The poller
        // revalidates the events feed (ETag — a quiet repo costs no rate
        // limit) and fires on a cursor advance. Unconfigured/unreachable
        // probes just log and retry — the subscription outlives an
        // outage. Same payload kind as the forgejo bridge, so Sinks
        // drain both forges identically.
        let watches: Watches =
            WatchSet::load("forgejo.changed", darude_runtime::watch::default_run_dir());
        {
            let client = client.clone();
            let cfg = cfg.clone();
            tokio::task::spawn_local(watches.clone().poll_loop(
                POLL_INTERVAL,
                move |_scope: WatchScope, cursor| {
                    let client = client.clone();
                    let cfg = cfg.clone();
                    async move {
                        if !cfg.borrow().configured() {
                            return Ok(None); // quiet until the UI is filled in
                        }
                        let events = client.events().await.map_err(|e| anyhow!("{e}"))?;
                        let (changes, next) = github::parse_changes(&events, cursor, CHANGES_LIMIT);
                        Ok((!changes.is_empty() && next > cursor).then(|| Hit::cursor(next)))
                    }
                },
            ));
        }

        let factory: darude_runtime::sessions::SessionFactory = {
            let client = client.clone();
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let client = client.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    // The one per-session fact: whether the grant's rights
                    // allow mutations. Identity is pinned to the token
                    // (single-account posture), so nothing else varies.
                    let can_write = rights_allow_write(&ctx.rights);

                    // Re-arm: the platform re-vends a durable Trigger per
                    // saved token. Bind each back to its watch.
                    watches.rearm(&mut ctx.restored);

                    let bridge = GithubBridge { client, can_write, watches };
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
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("github-bridge: serve_sessions ended: {e}");
            }
        });
        tracing::info!("github-bridge: ready");

        // Serve the config UI last, so http.sock readiness implies the
        // capnp side is already up (the ha-bridge ordering).
        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            config_ui::serve(socket, cfg, client, state_dir).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rights_allow_write_needs_write_or_owner() {
        assert!(rights_allow_write(&["write"]));
        assert!(rights_allow_write(&["owner"]));
        assert!(rights_allow_write(&["read", "write"]));
        assert!(!rights_allow_write(&["read"]));
        assert!(!rights_allow_write::<&str>(&[]));
        // No substring/prefix leniency: rights match exactly.
        assert!(!rights_allow_write(&["writer", "read-write"]));
    }

    #[test]
    fn merge_methods_map_to_github() {
        assert_eq!(map_merge_method("").unwrap(), "merge");
        assert_eq!(map_merge_method("merge").unwrap(), "merge");
        assert_eq!(map_merge_method("squash").unwrap(), "squash");
        assert_eq!(map_merge_method("rebase").unwrap(), "rebase");
        assert!(map_merge_method("rebase-merge").is_err());
        assert!(map_merge_method("octopus").is_err());
    }
}
