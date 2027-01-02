# Agent Chat

Open the conversation title to search by title or switch chats.

## Sharing a chat

- **View** opens the shared conversation history, including tool activity.
- **Run** lets the recipient use this agent's model and connected tools.
  With just `run`, a caller can submit fresh tasks via `subagent.v1.run`
  and `start`. Their transcripts are visible to everyone who can view the chat.
- **View + run** lets someone participate in the browser and continue existing
  conversations by ID through the API. Participants can choose whether to
  review tool actions on their own interactive tasks.
- **Edit** includes view and allows creating and renaming conversations and
  changing personal settings such as model, instructions and tool step limits.
  It grants no execution permission on its own.

The owner has every right. When upgrading, add `run` to existing editor shares
that should still send messages or run tools.

## Using the chat

- Choose a starter or select a tool to draft a request. Review it before sending.
- Press Enter to send or Shift+Enter for a new line. Attach up to eight images,
  PDFs or text files per message, each up to 8 MB.
- Switch chats while the agent replies. Each chat keeps its draft and pending
  files in memory until you reload or close the page. The tab remembers which
  conversation you last opened.
- Use **Jump to latest** to follow replies after scrolling up.

## Controlling a task

By default, Agent Chat uses its granted tools without asking for approval,
including tools that make changes. This also applies to existing chats after
an upgrade. Tool permissions and step limits still apply.

Turn on **Chat settings → Review tool actions** to approve individual actions
before they run. Selected file and pinned note reads, web searches and web
fetches still run automatically. This setting applies to new tasks you start
across conversations in this grain. Changing it leaves running tasks, pending
decisions and other participants’ settings alone.

Open **Tasks** to see active requests and the 60 most recent results across
the conversations in this chat grain. Choose a row to return to the relevant
thread or reply. Closing the tab leaves work running on the server. Only the
person who started the task can control it, and they still need run access.

- **Steer** adds your direction to the shared transcript and clears pending
  approvals. The agent reads the update at its next planning or dispatch
  checkpoint. You can keep a separate draft in the message box.
- **Review** shows the resource, method and inputs. **Approve once** applies
  to just that call. **Skip** returns the decision to the agent. Multiple
  pending actions need separate decisions.
- **Stop** cancels the turn and pending decisions. An action already sent to
  a tool may still take effect. After a service restart, unfinished tasks are
  marked interrupted and calls without results are marked unconfirmed.
- **Retry this call** repeats a single recorded failure with its original
  inputs. It runs immediately by default. With review on, every retry needs
  fresh approval. Calls with uncertain outcomes, skipped calls and calls
  relying on temporary file or capability references are ineligible.

The web client opts in with `interactive: true` on a signed-in streaming
send. `GET /api/tasks` provides the current user's task view. The shared
`tasks` event tells clients to refresh. `POST /api/tasks/{id}` accepts a
JSON `action` of `stop`, `steer` (with `text`), `approve` or `skip` (with
the single-use `review` ID). A retry sends `retry: {message, step}` in
place of message content to the conversation's send endpoint.

`GET /api/settings` returns the personal `reviewTools` flag. Participants
with view and run can send `{"reviewTools":true}` or `{"reviewTools":false}`
to `PUT /api/settings`. Omitted fields keep their values. Changing personal
instructions or the step limit still requires edit permission.

The provider checks with the chat controller before direct external tool
calls in both modes. These controls cover the interactive turn. Delegated
work, later reminder turns and clients using the noninteractive API retain
their own execution paths.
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
