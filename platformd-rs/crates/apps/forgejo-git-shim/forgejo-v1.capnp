@0xe7d9c4b3a2f15608;

using Blob = import "/blob.capnp".Blob;
# forgejo.v1 — capnp wrapper around the Forgejo REST API, scoped to ONE
# repository.
#
# Wire model: this grain is ONE git repository (grain-per-repo, the
# grist-per-doc / miniflux-per-feed-list analog) — the grain owner's repo,
# pre-created at boot. Unlike miniflux (single pinned account), Forgejo
# runs with PER-ACCESSOR REAL USERS: the bridge stamps the *calling
# session's* handle on `X-Darude-Username` for every /api/v1 call, and
# Forgejo's native reverse-proxy auth (REVERSE_PROXY_AUTHENTICATION_USER,
# + ENABLE_REVERSE_PROXY_AUTHENTICATION_API + auto-registration) resolves
# / creates that real user. So commits, issues, and comments are
# attributed to whoever actually holds the cap.
#
# Authority model: the bridge also stamps `X-Darude-Permissions` from the
# grant's rights, which our darude authorization patch
# (apps/forgejo/patches/0001-darude-grain-authz.patch) reconciles into the
# accessor's repo *collaborator* role — read grant → read collaborator
# (clone/browse, no push), write grant → write collaborator. Forgejo's own
# ACL then enforces it; the bridge additionally rejects mutating calls made
# through a read-only cap up front, for a clean error. Severing the cap
# from the shell's capabilities tab cuts access at the next call.
#
# Egress: a forge holds code, not arbitrary outbound fetches, so this
# grain runs egress:false — the bridge's loopback calls to Forgejo never
# touch the forward proxy. (Contrast miniflux, whose reason to exist IS
# egress.)
#
# Timestamps are passed through as upstream RFC3339 text (e.g.
# "2026-06-08T12:00:00Z"); empty when Forgejo omits them.

interface ForgejoV1 {
  # === Repository ===

  # Metadata for the one grain repo.
  getRepo @0 () -> (repo :Repo);

  # === Branches ===

  listBranches @1 () -> (branches :List(Branch));
  getBranch @2 (name :Text) -> (branch :Branch);

  # === Files / contents ===

  # One file's decoded bytes at `ref` (branch/tag/sha; empty = default
  # branch). Errors "not found" for a missing path or a directory — use
  # listContents for directories.
  getFile @3 (path :Text, ref :Text) -> (file :FileContent);

  # Directory listing at `path` (empty = repo root) and `ref`.
  listContents @4 (path :Text, ref :Text) -> (entries :List(ContentEntry));

  # Create or update a file in one commit. Empty `sha` creates; a non-empty
  # `sha` (the blob sha being replaced) updates. `branch` empty = default;
  # `newBranch` non-empty commits onto a new branch off `branch`.
  putFile @5 (req :PutFileRequest) -> (commit :CommitInfo);

  # Delete a file in one commit. `sha` (the blob sha) is required.
  deleteFile @6 (req :DeleteFileRequest) -> (commit :CommitInfo);

  # === Commits ===

  listCommits @7 (req :ListCommitsRequest) -> (commits :List(CommitInfo));

  # === Issues ===

  listIssues @8 (req :ListIssuesRequest) -> (issues :List(Issue));
  getIssue @9 (number :Int64) -> (issue :Issue);
  createIssue @10 (req :CreateIssueRequest) -> (issue :Issue);
  commentIssue @11 (number :Int64, body :Text) -> (comment :Comment);

  # Set an issue's state: "open" or "closed".
  setIssueState @12 (number :Int64, state :Text) -> (issue :Issue);

  # === Pull requests ===

  listPullRequests @13 (req :ListPullRequestsRequest) -> (pulls :List(PullRequest));
  getPullRequest @14 (number :Int64) -> (pull :PullRequest);
  createPullRequest @15 (req :CreatePullRequestRequest) -> (pull :PullRequest);

  # Merge a PR. `method` is "merge" | "rebase" | "rebase-merge" |
  # "squash" (empty = "merge"). Errors if the PR isn't mergeable.
  mergePullRequest @16 (req :MergePullRequestRequest) -> ();

  # === Git smart-HTTP transport ===
  #
  # Proxies Git's stateless smart-HTTP protocol to THIS grain's repo so a
  # caller can run unmodified `git` (clone/fetch/push) through the cap —
  # no working-tree mount, no git credentials in the caller. A shim in the
  # caller presents a normal localhost git remote and maps git's two HTTP
  # calls onto these two methods:
  #
  #   gitInfoRefs ← GET  /{repo}.git/info/refs?service=<service>
  #   gitRpc      ← POST /{repo}.git/<service>
  #
  # `service` is "git-upload-pack" (fetch/clone) or "git-receive-pack"
  # (push); any other value is rejected. The bridge stamps the same
  # X-Darude-Username / X-Darude-Permissions headers it uses for the REST
  # API, so Forgejo resolves the caller's real user and its own ACL
  # enforces read (clone) vs write (push). A receive-pack through a
  # read-only cap is rejected up front.
  #
  # `protocol` carries git's `Git-Protocol` request header (e.g.
  # "version=2") so protocol v2 negotiation passes through; empty = omit
  # (git falls back to v0). The whole request/response body is buffered in
  # `GitResponse.body` — fine for typical repos; a streaming variant can
  # come later if large clones need it.

  # Ref advertisement. Maps to GET /{repo}.git/info/refs?service=<service>.
  gitInfoRefs @17 (service :Text, protocol :Text) -> (resp :GitResponse);

  # Stateless-RPC turn. Maps to POST /{repo}.git/<service> with `request`
  # as the body (the bridge sets Content-Type
  # application/x-<service>-request).
  gitRpc @18 (service :Text, request :Data, protocol :Text) -> (resp :GitResponse);

  # === Durable change notifications (docs/durable-held-caps.md) ===

  # List repo activities newer than a cursor — pushes, issues, comments,
  # and PRs, all through one feed, oldest-first. Call after a `watch`
  # notification to learn what changed. (require: read)
  #
  # Idempotent drain: returns activities whose `created` is after the
  # cursor (unix millis). The Sink calls this after a `watch`
  # notification because the notification carries only the cursor. Maps
  # onto /repos/{owner}/{repo}/activities/feeds. Read-tier: no write
  # right needed.
  changesSince @19 (req :ChangesSinceRequest) -> (resp :ChangesSinceResponse);

  # Subscribe durably to repo change notifications; `notifyMe` fires
  # (coalesced, with a cursor) on each change until the returned `Watch`
  # is stopped. (require: read)
  #
  # `notifyMe` is a persistable Trigger the CALLER owns (it implements
  # restorable.v1 so the platform can rebuild it on wake). The bridge
  # `save()`s it once — getting a durable token + the caller's wakeup
  # policy — and fires it (with a cursor) on each coalesced change,
  # waking the caller per that policy. NOTE: the bridge probes the
  # activity feed only while this grain is awake, so a hibernated
  # watcher detects new activity on its next wake — pair a watch with a
  # schedule.v1 wake (or UI traffic) for freshness.
  watch @20 (req :WatchRequest) -> (watch :Watch);

  # Handle to a live subscription from `watch`.
  interface Watch {
    # End it: forget the saved Trigger + drop the bridge's watch state.
    # Idempotent.
    stop @0 ();
  }

  struct ChangesSinceRequest {
    sinceMillis @0 :Int64;  # exclusive cursor; 0 = from the beginning
    limit @1 :UInt32;       # 0 = bridge default
  }

  struct ChangesSinceResponse {
    changes @0 :List(Change);
    # Pass back as the next `sinceMillis` (max `at` seen, or the request
    # cursor when nothing changed) — lossless polling.
    nextCursor @1 :Int64;
  }

  # One repo activity, straight off Forgejo's feed. `opType` is Forgejo's
  # action name ("commit_repo", "create_issue", "comment_issue",
  # "create_pull_request", "merge_pull_request", …); `content` is that
  # op's payload (e.g. pushed-commit summaries as JSON), empty when the
  # op carries none.
  struct Change {
    opType @0 :Text;
    actor @1 :Text;          # acting user's handle
    refName @2 :Text;        # branch/tag ref, when the op has one
    content @3 :Text;
    at @4 :Int64;            # `created`, unix millis (the cursor field)
  }

  struct WatchRequest {
    # The caller's persistable Trigger (a bare Capability so this schema
    # needn't import trigger.v1; the bridge casts it).
    notifyMe @0 :Capability;
    sinceMillis @1 :Int64;   # starting cursor; 0 = changes from now
  }

  # === Types ===

  struct GitResponse {
    # Upstream HTTP status (200 on success). The shim relays this to git
    # so auth/not-found errors surface as normal git failures rather than
    # a broken stream.
    status      @0 :UInt16;
    # Forgejo's response Content-Type, echoed verbatim (e.g.
    # application/x-git-upload-pack-advertisement). The shim must pass it
    # back to git unchanged.
    contentType @1 :Text;
    # Raw git protocol bytes (ref advertisement or packfile result).
    body        @2 :Data;
  }

  struct Repo {
    id @0 :Int64;
    name @1 :Text;
    fullName @2 :Text;       # "owner/repo"
    description @3 :Text;
    private @4 :Bool;
    empty @5 :Bool;          # no commits yet
    defaultBranch @6 :Text;
    htmlUrl @7 :Text;        # web UI URL
    cloneUrl @8 :Text;       # https clone URL (grain-host-relative)
    sshUrl @9 :Text;
    stars @10 :Int64;
    forks @11 :Int64;
  }

  struct Branch {
    name @0 :Text;
    commitId @1 :Text;       # head commit sha
    commitMessage @2 :Text;
    protected @3 :Bool;
  }

  struct FileContent {
    path @0 :Text;
    name @1 :Text;
    sha @2 :Text;            # blob sha (pass back to putFile/deleteFile)
    size @3 :Int64;
    # The contents: `text` for a UTF-8 text file (source, Markdown,
    # config), `file` for anything else (an image, a PDF, a binary),
    # typed by sniffing — images and PDFs by their bytes.
    union {
      text @7 :Text;
      file @4 :Blob;
    }
    htmlUrl @5 :Text;
    downloadUrl @6 :Text;
  }

  struct ContentEntry {
    path @0 :Text;
    name @1 :Text;
    # "file" | "dir" | "symlink" | "submodule".
    type @2 :Text;
    sha @3 :Text;
    size @4 :Int64;
  }

  struct CommitInfo {
    sha @0 :Text;
    message @1 :Text;
    authorName @2 :Text;
    authorEmail @3 :Text;
    authorDate @4 :Text;     # RFC3339
    htmlUrl @5 :Text;
  }

  struct PutFileRequest {
    path @0 :Text;
    # The new contents: `text` for a text file you've written, `file`
    # for one you hold as a blob (a photo, a PDF).
    union {
      text @6 :Text;
      file @1 :Blob;
    }
    message @2 :Text;        # commit message
    # Empty = create a new file; the replaced blob's sha = update it.
    sha @3 :Text;
    # Target branch. Empty = repo default branch.
    branch @4 :Text;
    # When non-empty, commit onto this NEW branch created off `branch`.
    newBranch @5 :Text;
  }

  struct DeleteFileRequest {
    path @0 :Text;
    sha @1 :Text;            # required: blob sha being removed
    message @2 :Text;
    branch @3 :Text;         # empty = default
  }

  struct ListCommitsRequest {
    # Branch/tag/sha to start from. Empty = default branch.
    sha @0 :Text;
    # Limit to commits touching this path. Empty = whole repo.
    path @1 :Text;
    # 1-based page; 0 → 1. Page size capped server-side.
    page @2 :UInt32;
    limit @3 :UInt32;
  }

  struct Issue {
    number @0 :Int64;        # per-repo index (the #N in the UI)
    title @1 :Text;
    body @2 :Text;
    # "open" | "closed".
    state @3 :Text;
    author @4 :Text;         # creator's handle
    assignees @5 :List(Text);
    labels @6 :List(Text);
    comments @7 :Int64;      # comment count
    createdAt @8 :Text;
    updatedAt @9 :Text;
    htmlUrl @10 :Text;
  }

  struct Comment {
    id @0 :Int64;
    body @1 :Text;
    author @2 :Text;
    createdAt @3 :Text;
    htmlUrl @4 :Text;
  }

  struct ListIssuesRequest {
    # "open" | "closed" | "all". Empty = "open".
    state @0 :Text;
    # Comma-separated label names to filter by. Empty = any.
    labels @1 :Text;
    # Full-text query over title/body. Empty = no text filter.
    query @2 :Text;
    page @3 :UInt32;
    limit @4 :UInt32;
  }

  struct CreateIssueRequest {
    title @0 :Text;
    body @1 :Text;
    # Handles to assign. Empty list = unassigned.
    assignees @2 :List(Text);
  }

  struct PullRequest {
    number @0 :Int64;
    title @1 :Text;
    body @2 :Text;
    # "open" | "closed".
    state @3 :Text;
    author @4 :Text;
    headBranch @5 :Text;
    baseBranch @6 :Text;
    merged @7 :Bool;
    # Forgejo's mergeability check (false while still computing or in
    # conflict).
    mergeable @8 :Bool;
    createdAt @9 :Text;
    htmlUrl @10 :Text;
  }

  struct ListPullRequestsRequest {
    # "open" | "closed" | "all". Empty = "open".
    state @0 :Text;
    page @1 :UInt32;
    limit @2 :UInt32;
  }

  struct CreatePullRequestRequest {
    title @0 :Text;
    body @1 :Text;
    # Source branch (in this same repo — the grain is one repo).
    head @2 :Text;
    # Target branch. Empty = default branch.
    base @3 :Text;
  }

  struct MergePullRequestRequest {
    number @0 :Int64;
    # "merge" | "rebase" | "rebase-merge" | "squash". Empty = "merge".
    method @1 :Text;
    # Optional override of the merge commit title/message.
    title @2 :Text;
    message @3 :Text;
  }
}
