# Projects

Launch **Projects** from the Darude app library. One grain holds one board.
Name it for the work you share, such as *Home improvements* or *Release 2.0*.
Use the grain's **Share** menu to invite people and agents. Everyone with
view access sees the entire board, including comments, history and archived
cards. Editors can change any card or list. Create a separate grain when
the audience changes.

## Plan together

- Use **Add card** in a list for quick capture, or **New card** for notes,
  a due date, labels and an assignee. Open the card to break the work into
  steps and discuss it. Changes appear in other open sessions automatically.
- Drag a card, or use the list selector and arrows inside it. Rename lists
  and arrange the open stages to suit the project. The final list always
  represents completed work. The circle on a card toggles between this list
  and the first open list. Archive keeps the whole card for later restoration.
- **Agenda** groups cards by due date in your local calendar. Filter by
  assignee, label or date. Search includes notes, steps and comments. Dates
  are for planning and don't schedule reminders.
- **Activity** shows the last 300 changes, including the author and an API
  badge on tool actions. Open a card from the feed to follow the discussion.
  If another editor changes a card you're editing, review their version and
  choose whether to keep your edited fields before saving.

The assignee picker includes editors who have opened the project or used its
API since launch. Authors and assignees also stay in the project after a
restart or a change to their access. **Assignment never grants access.**
Use Darude to grant or revoke access. Each card has at most one assignee.

## Agents and other grains

Share the project with a named agent such as TARS for separate attribution.
An agent bound to Agent Chat can use the tools from
[`projects.v1`](projects-v1.capnp) directly. The browser and the API use
the Darude account ID, so a capability delegated as you acts under your own
identity. The caller cannot choose the author on a write.

For example, ask an agent to *find my open tasks due by Friday, break down
the fence repair into steps, then watch for new tasks assigned to you*.

1. Start with `board()` to get the ordered lists, their IDs and counts,
   the completion flag, known editors, the caller's `me` and current revision.
   Use `cards` to filter and page through summaries, then `card` for details.
   Filter by account ID. Dates use `YYYY-MM-DD` and `dueThrough` is inclusive.
2. With edit access, call `addCard`, `addStep`, `setStep` or `comment`.
   Use `addList` and `rename` to organize the board. For calls taking a
   `nonce`, send a unique string and reuse it for the same operation on retry.
   The last 256 write receipts survive restart and are scoped by caller.
3. Use the card's latest `version` for `editCard`, `moveCard` and
   `archiveCard`. Re-read on conflict. Move to the list marked `done` to
   complete a task. Adding comments or updating checklist steps can proceed
   independently of edits to the card fields.
4. View access suffices for `watch`. Pass a durable Darude trigger as
   `notifyMe` and set `assignmentsOnly` to wake only on new assignments
   to the calling account. Otherwise the watch covers all changes by other
   accounts. The `projects.activity` wake contains a cursor and omits card
   contents. Fetch `activity(after)` from your last processed revision, page
   with `next`, and refresh the board if `truncated`. Call `stop` on the
   returned watch to unsubscribe.

## Build and test

The grain stores a single atomic snapshot under its state directory. It is
designed for small shared projects, up to 8 MiB of serialized state, 24 lists,
2,000 cards including the archive, 100 steps and 500 comments per card.
It needs no external service or network grant.

The Rust build embeds the checked-in web assets. After UI changes, run
`npm ci && npm run build` in `ui/` and commit the regenerated assets.
Third-party notices are served at `./licenses.txt` and `./Inter-LICENSE.txt`.

Run from the repository root with the Darude toolchain, gVisor, Python
Playwright and Chromium installed.

```sh
(cd platformd-rs && cargo test --locked -p darude-projects && cargo build --locked --bin platformd)
bash scripts/pack-first-party.sh
python3 platformd-rs/crates/apps/projects/tests/packaged.py
```

The packaged test runs Projects, Agent Chat and the fake model under a
temporary platformd. It exercises delegated rights, watches, revocation,
restart, concurrent editing, read-only access and the phone layout. Set
`CHROMIUM` to override the browser executable, `RELAY_TEST_PORT` to change
the shared test harness port or `PROJECTS_SHOTS` to save screenshots.
