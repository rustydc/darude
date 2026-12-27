# Demo video: "Mine, Ours, Everyone's"

A ~3 minute demo video pitch for Darude, told as **three vignettes at
three scales** — your own stuff, your household, and the people you
let in — strung on one through-line: every scene ends with the same
gesture (a grant, an audit row, a sever), because it's the same
machinery at every scale.

## Positioning

**The one-liner:**

> An AI assistant is only useful if you hand it your life — your
> feeds, your photos, your budget, your kids' stuff, your friends'
> weekend plans. Darude is the home server where you can actually do
> that: the agent's entire authority is a set of capabilities you
> granted, every call it makes is a line in the audit log, and any
> grant dies with one click.

**The emotional core** (what the viewer should feel): everyone wants
the sci-fi house computer. Nobody wants to pipe their life through a
SaaS agent with god-mode OAuth scopes. The demo resolves that tension
on screen — the agent does delightful things at each scale of your
life, and each time we *show the leash*.

**Taglines** (pick one for the closer):

- *Yours. Ours. Everyone's. One box, one leash.*
- *An agent you can hire — and fire.*
- *The house computer, finally. With an off switch for every promise.*
- *Your family's AI, on your family's terms.* (if the cut skews family)

**Music:** it would be professional negligence not to. The build-up of
*Sandstorm* under the cold open; the drop lands exactly when the first
agent tool-call fires. (Noisestorm's *Crab Rave* for the blooper reel.)

## Cast & set

- **The narrator** — drives the laptop (the shell). Vignette I is
  theirs alone.
- **The partner** — phone at the grocery store (Mealie UI).
- **The kid** — their own login, their own (budget-capped) agent,
  named **CASE**.
- **The friend** — co-editing the trip doc from their own laptop, via
  a share link.
- **Grandma** — a phone and a share link. No account.
- **The agent** — **TARS**, a named household member (`@tars` is the
  service account `dev-setup.sh` already creates and binds to the
  agent chat), because agents are principals in the users table,
  shareable by handle through the same dialog as a human.

One physical prop shot if possible: a small mini-PC on a bookshelf.
"This is the whole cloud."

## Shot list

### Cold open (0:00–0:20) — the problem

Screen-recorded montage, quick cuts: a generic AI assistant's OAuth
consent screen ("This app can: read all your photos, read and delete
your files, act on your behalf"). Beat. Narrator:

> "To be useful, an assistant needs everything. So the real question
> was never *what can the agent do* — it's *what can it do that you
> didn't say yes to*. We built a home server where that answer is:
> nothing."

Cut to the bookshelf mini-PC. Title card: **Darude**.

### Vignette I — MINE (0:20–1:00) — the chief of staff

Morning light, coffee, one person, one laptop. Log in, land on the
**shelf** — grains visible: *Family Photos*, *Family Recipes*,
*Family Board*, *Family Budget*, *Family Feeds*, *TARS*. One line of
setup: each is a sandboxed grain; the shelf is a live projection of
the capabilities you hold. "And that chat grain is TARS."

Then just… use it, quick cuts, args-preview badges streaming:

> **"Morning. Anything good in the feeds?"** — `miniflux.v1
> listEntries`; xkcd gets its two seconds.
> **"What's on the board for today?"** — the dishwasher-repair note.
> **"How much have we spent eating out this month?"** — TARS runs
> `grist.v1 sql` on the Budget sheet and answers with a number.
> **"Remind me Wednesday night to defrost the chicken."** — the
> `self_notify` tool mints a `schedule.v1` trigger; jump-cut to
> Wednesday, the reminder fires back into the conversation.

**The gesture** (5 seconds): open **Activity**. Every answer it
just gave is a row — tool, grain, timestamp, `@tars`. "It works for
me, and it writes everything down."

### Vignette II — OURS (1:00–1:50) — the household

Hard cut: kitchen chaos. This is the delight beat; give it room.

> **"What should we do with the chicken in the freezer? Pick
> something from our recipes and put what we're missing on the
> grocery list."**

`mealie.v1`: `searchRecipes` → `getRecipe` → `addRecipeToList` (the
recipe→list expansion is one capnp call). Split screen: the items
**appear live on the partner's phone in the grocery aisle** — they
tap items off. TARS posts *"Chicken parm Thursday 🍝"* to the family
board, and the note attributes to **@tars**, right under the kid's
*"pancakes saturday?? 🥞"* — the agent is a real principal posting
next to real people.

Then the kid's login: the kid has *their own* agent, **CASE** — same
package, smaller hands. Its Mealie cap is **read-only** (it can find
recipes; "add candy to the list" gets a polite refusal — rights come
from the grant), and its token budget is a hard ceiling in its own
enforcer grain.

**The gesture**: open **Access → Permissions** and expand CASE's grant. CASE's
authority is a subtree of the kid's, the kid's a subtree of yours.
"Only humans are roots of authority. That's structure, not policy."

### Vignette III — EVERYONE'S (1:50–2:35) — friends & guests

The lake-weekend group chat wants the photos, and the same crew is
planning next summer's reunion.

> **"Make an album of the lake weekend."** — `photoprism.v1`:
> `searchPhotos` → `createAlbum` → `addToAlbum`. The parent shares it
> by URL from the shell (`/shared/<token>`, anonymous redemption).
> Cut to Grandma's phone: tap, album, done. No account, no app.

Then the reunion doc: a HedgeDoc grain, shared by link. Split screen —
**the friend's cursor is typing in the doc** from their own laptop
while the narrator tells TARS:

> **"Start a packing list in the trip doc — camping, five families,
> three days."**

TARS writes into the *same live document* through `hedgedoc.v1`
(`openWriter` — the bridge speaks the app's own realtime protocol), a
section growing paragraph by paragraph under the friend's cursor.
Human and agent, co-editing, each with a revocable grant.

**The gesture**: trip's over. One sever on the share link — every
redemption under it dies at once, the friend's tab politely locks.
"That link was the capability. Every guest who tapped it became a
child grant under it. One click undoes all of them."

### The leash (2:35–2:55) — the trust beat

The money shot; slow down for it. The **audit log**, full screen:
`mealie.v1.addRecipeToList`, `photoprism.v1.searchPhotos`,
`hedgedoc.v1.insertText`, attributed to `@tars` right next to the
humans' actions — and between them, `net.egress` rows from the feeds
grain's polls, because outbound network is a held capability that
audits like any other. "The server knows every host this thing
dialed. It never saw the plaintext — a CONNECT is a blind tunnel —
but nothing leaves this box unlogged."

Then, on camera, **click sever** on TARS's Photos capability. Back in
chat: "add another photo to the album" → a clean error; TARS says it
no longer has photo access.

> "Not a settings page it can route around. The reference itself is
> dead. And it cascades — sever the agent's root and everything it
> was ever given, and everything it delegated onward, dies
> transitively."

Optional 5-second flex for the technical crowd: "plan the whole
week's meals — spawn helpers if you need." `subagent_spawn`; a child
agent grain appears in the shell **nested under the parent**; click
in, read its transcript. "Delegation all the way down, and every
level is a fresh, capped, severable grant."

### Closer (2:55–3:10)

Bookshelf PC again. Rapid-fire text over the shot:

> "One box. Your photos never left it. The API key lives in one
> sandboxed grain and nowhere else. The agent's egress rides a proxy
> that logs every host. Everything it can do, you granted. Everything
> it did, you can read. Everything you granted, you can sever."

Tagline. Logo. *Sandstorm* outro.

## Why each beat is honest (what it proves)

| Scene | Real machinery on screen |
| --- | --- |
| Shelf | `docs/shelf.md` — shelf as projection of the cap lattice |
| I: feeds / board / budget | `miniflux.v1` (`listEntries`, egress-audited polls), `memos.v1` (forward-auth attribution), `grist.v1` (`sql`, `addRecords` — `docs/grist-tool-surface.md`) |
| I: reminder | `self_notify` tool in `basic-chat` + `schedule.v1` (`rpc/schedule.rs`) |
| II: grocery | `mealie-v1.capnp` (`addRecipeToList`, `setItemChecked`); cap offered into the chat via powerbox / `accept_cap.v1` |
| II: kid's agent | read-only grant rights + `llm-enforcer` private-state token ceiling (`e2e-subagent-budget-rs.sh`) |
| III: album link | `photoprism.v1` + share links (`/shared/<token>`, anon redemption, `e2e-share-link-*.sh`) |
| III: trip doc | `hedgedoc.v1` live-text bridge (`openWriter`, `listen`) — agent and human co-edit one realtime doc |
| Leash: audit + sever | broker caretakers: per-call audit rows, `net.egress` rows, transitive sever (`e2e-multiuser-rs.sh`, `e2e-tags-rs.sh`) |
| Leash: subagents | `docs/subagents.md`, `subagent_spawn` (`e2e-subagent-rs.sh`) |

## Prep checklist (augmentations before filming)

Ordered by demo-criticality:

1. **`scripts/demo-seed.sh`** — DONE. Builds the family world on top
   of `dev-setup.sh`: partner + kid users, Family Recipes (Mealie:
   grocery list + a six-recipe box, chicken parm included), Family
   Photos (PhotoPrism: your `DEMO_PHOTOS_DIR` or generated
   lake-weekend placeholders, indexed), Family Board (Memos: four
   notes seeded through each member's own session, so authorship is
   real), Family Budget (Grist: a Budget table with ten July
   entries), Family Feeds (Miniflux: xkcd + Smitten Kitchen + NASA,
   each poll a `net.egress` audit row; a lax-TLS per-feed fallback
   kicks in only behind TLS-intercepting dev proxies), all five caps
   offered into TARS — 8 caps / 60 tools with search+fetch+code —
   family shares (kid's Mealie share is READ-ONLY), the kid's own
   budget-capped agent bound to `@case` with an attenuated read-only
   `mealie.v1`, Grandma's anonymous album link, and the Reunion Trip
   Plan (HedgeDoc, seeded EMPTY on purpose — Vignette III has TARS
   draft it live) with the friend's anonymous co-edit link. Run
   `dev-setup.sh -y`, then `demo-seed.sh`.
2. **Dry-run the cap offers with a real provider key** — the delight
   beats ride on the model picking the tools up cleanly: `mealie.v1
   addRecipeToList` on seeded data (Vignette II), `grist.v1 sql`
   (Vignette I), and `hedgedoc.v1 openWriter` visibly typing into
   the trip doc (Vignette III).
3. **Chat UI tool-call rendering** — DONE. Collapsed badges now show
   a one-line args preview (`note: milk, quantity: 1`) next to the
   tool name, live and in reloaded transcripts, so the audience can
   follow the calls without anyone clicking.
4. **Reminder ergonomics** — machinery verified in code: a fired
   trigger re-enters the conversation as a real turn
   (`run_fired_turn` in `basic-chat`). For filming, mint the trigger
   a minute out rather than days; still worth one live rehearsal
   with a key.
5. **Sever-on-camera path** — confirm **Access → Permissions** labels the
   agent's Photos grant recognizably (delegation `display_tag`
   helps), and that the agent surfaces the post-sever error as a
   polite sentence, not a stack trace.
6. **Hibernation is rehearsal-proof** — verified live: grains
   hibernate between takes and the chat's tool stash replays on wake
   (the replay wakes the source grain too, ~6 s). A Mealie
   wake-boot-loop this dry run surfaced (`ln -sfn` EACCES on a
   911-owned state dir) is fixed in `apps/mealie/start.sh`.
7. **Host-kernel tier for camera speed** — `demo-seed.sh` opts the
   demo packages' content digests into the privileged tier via the
   platform's own admin grant flow (image grains → crun, command
   grains → bwrap; everything else stays on gVisor), then *proves*
   the tier by bouncing the agent cluster — on hosts where crun
   can't run (hybrid cgroups) it auto-revokes and recovers on
   gVisor. `DEMO_HOST_TIER=0` opts out. Bonus narration for the
   leash: the tier grant is itself a revocable, audited, per-digest
   grant.
8. **Budget bar (nice-to-have)** — the enforcer tracks tokens; a tiny
   read-out in the kid's chat header ("12k / 50k this week") makes
   Vignette II's CASE moment land visually with zero narration.
9. **Album share polish (nice-to-have)** — the demo shares the whole
   Photos grain by link; a per-album share would be tighter but is
   *not* required for the script above.

Filming notes: 1080p minimum, dark-mode shell throughout, phone shots
filmed over-the-shoulder (real hands, real store if possible — the
grocery aisle checkoff is the most human 4 seconds in the video).
Record every agent take twice; LLMs improvise.
