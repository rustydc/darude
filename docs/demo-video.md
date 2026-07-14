# Demo video: "The Family Agent"

A ~3 minute demo video pitch for Darude. The angle: **not** another
AI-platform infra demo — a *home*. One box in the closet, one family,
one agent that's genuinely a member of the household, with membership
the family controls.

## Positioning

**The one-liner:**

> An AI assistant is only useful if you hand it your life — your
> photos, your grocery list, your notes, your kids' stuff. Darude is
> the home server where you can actually do that: the agent's entire
> authority is a set of capabilities you granted, every call it makes
> is a line in the audit log, and any grant dies with one click.

**The emotional core** (what the viewer should feel): everyone wants
the sci-fi house computer. Nobody wants to pipe their family's photo
library through a SaaS agent with god-mode OAuth scopes. The demo
resolves that tension on screen — the agent does delightful family
things, and then we *show the leash*.

**Taglines** (pick one for the closer):

- *Your family's AI, on your family's terms.*
- *An agent you can hire — and fire.*
- *The house computer, finally. With an off switch for every promise.*

**Music:** it would be professional negligence not to. The build-up of
*Sandstorm* under the cold open; the drop lands exactly when the first
agent tool-call fires. (Noisestorm's *Crab Rave* for the blooper reel.)

## Cast & set

- **The narrator/parent** — drives the laptop (the shell).
- **The partner** — phone at the grocery store (Mealie UI).
- **The kid** — their own login, their own (budget-capped) agent,
  named **CASE**.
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

### Beat 1 (0:20–0:40) — the shelf

Log in, land on the **shelf** — the family's home screen. Grains
visible: *Family Photos* (PhotoPrism), *Family Recipes* (Mealie),
*Family Board* (Memos), *Family Budget* (Grist), *TARS*. Point out,
quickly: each of these is a per-user grain in its own sandbox; the
shelf isn't a folder, it's a live projection of the capabilities you
hold.

> "Everyone in the family logs into their own shelf. The apps have no
> passwords — the shell owns identity. And that chat grain? That's
> our house agent. Meet TARS."

### Beat 2 (0:40–1:20) — Thursday dinner (the delight beat)

In the agent chat, typed live:

> **"What should we do with the chicken in the freezer this week?
> Pick something from our recipes and put everything we don't have on
> the grocery list."**

The agent calls `mealie.v1`: `searchRecipes` → `getRecipe` →
`addRecipeToList` (the recipe→list expansion is one capnp call).
Split screen: as the tool calls stream in the chat, the items **appear
live in the Mealie shopping list** on the partner's phone in the
grocery aisle — they tap items off (`setItemChecked`, "the
grocery-aisle action", per the schema comment).

Then the kicker, still in chat:

> **"Remind me Wednesday night to defrost the chicken."**

The agent's `self_notify` tool mints a scheduled trigger
(`schedule.v1`); jump-cut to "Wednesday 6pm", the reminder fires back
into the conversation. Narrator: "It can plan across days — the
schedule is a capability too, and revoking the cap cancels the timer."

### Beat 2½ (optional 10-second montage) — the household hum

Quick cuts, no narration, just the args-preview badges streaming:

> **"What's new on the family board?"** — TARS reads the Memos grain;
> the kid's *"pancakes saturday?? 🥞"* gets its beat of screen time.
> **"How much have we spent eating out this month?"** — TARS runs
> `grist.v1 sql` against the Budget sheet and answers with a number.
> **"Add the $84 Costco run to the budget."** — `addRecords`; the row
> appears in the Grist UI.
> **"Anything good in the feeds this morning?"** — TARS reads the
> Miniflux grain (`listEntries`); xkcd gets its two seconds.

More apps, zero new concepts — same offers, same audit rows, and the
board post attributes to **@tars** because the agent is a real
principal. (Memos is patched to trust the proxy's identity header, so
every note on the board carries its true author — the kid's note says
the kid wrote it.) The feeds grain quietly sets up Beat 4: it's the
catalog's egress demo, so by the time the audit log is on screen it's
full of `net.egress` rows from feed polls.

### Beat 3 (1:20–1:50) — Grandma (the sharing beat)

> **"Make an album of last weekend at the lake and send it to
> Grandma."**

Agent calls `photoprism.v1`: `searchPhotos` → `createAlbum` →
`addToAlbum`. Then the *human* does the send — the parent shares the
Photos grain by URL from the shell (`/shared/<token>`, anonymous
redemption on). Cut to Grandma's phone: taps the link, sees the album.
No account, no app install.

> "That link *is* the capability. Every person who redeems it becomes
> a child grant under the link — revoke one grandkid-in-law, or the
> whole link, with a single sever."

### Beat 4 (1:50–2:20) — the leash (the trust beat)

This is the money shot; slow down for it. Open the shell's
**capabilities tab**: the live delegation forest — the agent's entire
authority visible as a subtree under the parent's own root cap ("only
humans are roots of authority" is a *structural* rule, not a policy).
Open the **audit log**: every `mealie.v1.addRecipeToList`, every
`photoprism.v1.searchPhotos` the agent made, attributed to the agent's
handle, right next to the humans' actions — and between them, the
`net.egress` rows from the feeds grain's polls, because outbound
network is a held capability that audits like any other. "The server
knows every host this thing dialed. It never saw the plaintext — a
CONNECT is a blind tunnel — but nothing leaves this box unlogged."

Then, on camera, **click sever** on the agent's Photos capability. Back
in chat: "add another photo to Grandma's album" → the agent gets a
clean error and says it no longer has photo access.

> "Not a settings page it can route around. The reference itself is
> dead. And it cascades — sever the agent's root and everything it was
> ever given, and everything it delegated onward, dies transitively."

### Beat 5 (2:20–2:45) — the kid (the attenuation beat)

The kid's login. The kid has *their own* agent — same package, but:

- its Mealie cap is **read-only** (rights come from the grant, so it
  can find recipes but can't touch the list),
- its **token budget** is a hard ceiling in its own enforcer grain
  (`init.dat` `budgetTokens`, seeded by `scripts/demo-seed.sh`) — show
  the budget bar, or a friendly "budget exhausted" refusal after a
  homework-avoidance marathon.

Optional flex for the technical audience, 5 seconds: the parent asks
their agent to plan the whole week's meals; it calls
`subagent_spawn`, and a **child agent grain appears in the shell
nested under the parent** — click into it, read its full transcript.
"Delegation all the way down, and every level is a fresh, capped,
severable grant."

### Closer (2:45–3:00)

Bookshelf PC again. Rapid-fire text over the shot:

> "One box. Your photos never left it. The API key lives in one
> sandboxed grain and nowhere else. The agent's egress rides a proxy
> that logs every host. Everything it can do, you granted. Everything
> it did, you can read. Everything you granted, you can sever."

Tagline. Logo. *Sandstorm* outro.

## Why each beat is honest (what it proves)

| Beat | Real machinery on screen |
| --- | --- |
| Shelf | `docs/shelf.md` — shelf as projection of the cap lattice |
| Grocery | `mealie-v1.capnp` (`addRecipeToList`, `setItemChecked`); cap offered into the chat via powerbox / `accept_cap.v1` |
| Reminder | `self_notify` tool in `basic-chat` + `schedule.v1` (`rpc/schedule.rs`) |
| Board / Budget | `memos.v1` (forward-auth attribution) + `grist.v1` (`sql`, `addRecords` — `docs/grist-tool-surface.md`) |
| Grandma | `photoprism.v1` + share links (`/shared/<token>`, `e2e-share-link-*.sh`) |
| Audit + sever | broker caretakers: per-call audit rows, transitive sever (`e2e-multiuser-rs.sh`, `e2e-tags-rs.sh`) |
| Kid's budget | `llm-enforcer` private-state token ceiling (`e2e-subagent-budget-rs.sh`) |
| Subagents | `docs/subagents.md`, `subagent_spawn` (`e2e-subagent-rs.sh`) |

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
   `mealie.v1`, and Grandma's anonymous share link. Run
   `dev-setup.sh -y`, then `demo-seed.sh`.
2. **Dry-run the two cap offers** (`mealie.v1`/`photoprism.v1` →
   agent chat via `accept_cap.v1`) with a real provider key — the
   whole delight section rides on the model picking these tools up
   cleanly, and on `addRecipeToList` behaving on seeded data.
3. **Chat UI tool-call rendering** — DONE. Collapsed badges now show
   a one-line args preview (`note: milk, quantity: 1`) next to the
   tool name, live and in reloaded transcripts, so the audience can
   follow the calls without anyone clicking.
4. **Reminder ergonomics** — machinery verified in code: a fired
   trigger re-enters the conversation as a real turn
   (`run_fired_turn` in `basic-chat`). For filming, mint the trigger
   a minute out rather than days; still worth one live rehearsal
   with a key.
5. **Sever-on-camera path** — confirm the capabilities tab labels the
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
   gVisor. `DEMO_HOST_TIER=0` opts out. Bonus narration for Beat 4:
   the tier grant is itself a revocable, audited, per-digest grant.
8. **Budget bar (nice-to-have)** — the enforcer tracks tokens; a tiny
   read-out in the kid's chat header ("12k / 50k this week") makes
   Beat 5 land visually with zero narration.
9. **Album share polish (nice-to-have)** — the demo shares the whole
   Photos grain by link; a per-album share would be tighter but is
   *not* required for the script above.

Filming notes: 1080p minimum, dark-mode shell throughout, phone shots
filmed over-the-shoulder (real hands, real store if possible — the
grocery aisle checkoff is the most human 4 seconds in the video).
Record every agent take twice; LLMs improvise.
