# Agent Chat

Open the conversation title to search by title or switch chats. Everyone with
access to the grain can read its conversations. Editors can start a new chat
or rename one for everyone. Model choice, personal instructions and tool step
limits are per user within the grain.

- Choose a starter or select a tool to draft a request. Review it before sending.
- Press Enter to send or Shift+Enter for a new line. Attach up to eight images,
  PDFs or text files per message, each up to 8 MB.
- Switch chats while the agent replies. Each chat keeps its draft and pending
  files in memory until you reload or close the page. The tab remembers which
  conversation you last opened.
- Use **Jump to latest** to follow replies after scrolling up.

## Controlling a task

Open **Tasks** to see active requests and the 60 most recent results across
the conversations in this chat grain. Choose a row to return to the relevant
thread or reply. Closing the tab leaves work running on the server. Only the
person who started the task can control it, and they still need edit access.

- **Steer** adds your direction to the shared transcript and clears pending
  approvals. The agent reads the update at its next planning or dispatch
  checkpoint. You can keep a separate draft in the message box.
- **Review** shows the resource, method and inputs. **Approve once** applies
  to just that call. **Skip** returns the decision to the agent. Multiple
  pending actions need separate decisions.
- **Stop** cancels the turn and pending decisions. An action already sent to
  a tool may still take effect. After a service restart, unfinished tasks are
  marked interrupted and calls without results are marked unconfirmed.
- **Retry this call** requests fresh approval for a single recorded failure.
  It reuses the stored inputs without asking the model to repeat the plan.
  Calls with uncertain outcomes, skipped calls and calls relying on temporary
  file or capability references are ineligible.

The web client opts in with `interactive: true` on a signed-in streaming
send. `GET /api/tasks` provides the current user's task view. The shared
`tasks` event tells clients to refresh. `POST /api/tasks/{id}` accepts a
JSON `action` of `stop`, `steer` (with `text`), `approve` or `skip` (with
the single-use `review` ID). A retry sends `retry: {message, step}` in
place of message content to the conversation's send endpoint.

The provider asks the chat controller before direct external tool calls.
Selected file reads, pinned note reads, web search and web fetch are
automatically allowed. Other methods require review by default. These
controls cover the interactive turn. Delegated work, later reminder turns
and clients using the noninteractive API retain their own execution paths.
Rebuild chat and the providers together. Older providers cannot use the
grants in `controlledTools`.

## Following tool activity

Consecutive calls appear together in the conversation. Each row shows the
action and, when available, the resource name and elapsed time. Several calls
can run at once. Open a row to inspect the exact method, inputs, result and
files. Diagnostics includes the full turn details.

Successful groups fold after the reply. Groups with failures stay visible.
**Unconfirmed** means the provider connection ended before a result arrived.
Check the affected resource before repeating a change. The chat saves these
attempts so the agent can take them into account on the next turn.

The shared agent loop rejects malformed arguments before dispatch. The default
instructions encourage batching independent reads and waiting for results
before dependent actions. Rebuild provider binaries as well as chat to use
the updated loop and record tool labels and timings. Older traces remain
readable with their original fields.

## Local checks

The Rust binary embeds the files under `assets/` at compile time. Rebuild
after changing these files. From this directory, run

```sh
cargo build --locked -p darude-basic-chat
cargo test --locked -p darude-basic-chat -p darude-agent-core
python3 tests/chat_browser.py
```

The browser check needs Python Playwright and either system Chromium or
Playwright's Chromium. It serves the packaged assets with local responses
and a simulated reply stream. The Rust tests use local providers to exercise
real tool calls after the browser disconnects, concurrent approval requests,
access checks, steering, cancellation, retry and restart recovery.
