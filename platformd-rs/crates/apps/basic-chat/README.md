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
and a simulated reply stream. The Rust streaming test uses a local provider
to check that opening another conversation leaves the reply and diagnostics
in the original thread.
