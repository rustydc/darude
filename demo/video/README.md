# Demo video production (docs/demo-video.md)

Fully scripted, keyless recording of "Mine, Ours, Everyone's" against
the real platform. Every reply on screen is llm-fake's demo-script
mode driving the REAL agent loop — the tool badges, grocery items,
board posts, audit rows, read-only refusals, and severed-cap errors
are genuine platform behavior; only the model is scripted.

## Pipeline

```sh
scripts/dev-setup.sh -y            # boot + agent cluster
scripts/demo-seed.sh               # the family world (docs/demo-video.md)
demo/video/stage-video-world.sh    # keyless TARS + CASE, offers, @tars rebind
demo/video/make-narration.py       # VO via edge-tts -> vo/*.mp3
demo/video/reset-take.sh           # pristine state (run between takes)
node demo/video/record.mjs         # Playwright -> takes/*.webm (per scene)
python3 demo/video/assemble.py     # fit to VO, mux, concat -> out/darude-demo.mp4
```

`npm install playwright` in this directory first (Chromium comes from
the preinstalled /opt/pw-browsers).

## Pieces

- `narration.json` / `make-narration.py` — the VO script and its
  generator (Azure neural voice via edge-tts; behind a TLS-intercepting
  proxy, append its CA to certifi's bundle first).
- `demo-script-tars.json` / `demo-script-case.json` — the scripted
  turns (`match` substring → real tool `steps` → streamed `say`).
  **Baked ids**: the mealie list id, chicken-parm recipe id, album uid
  and photo uids are per-deployment — re-bake them after reseeding
  (grep for `listId` / `albumUid`).
- `stage-video-world.sh` — fresh basic-chat+llm-fake pair per agent
  (installed from the CURRENT tree, since the catalog pins packages at
  install), cap offers, `@tars` rebound so board posts attribute to
  the agent, avatars, shelf curation is manual (PATCH /api/shelf).
- `reset-take.sh` — trip doc emptied, chat transcripts wiped, grocery
  list / board / album reseeded, and a gate that waits for the offer
  replay to repopulate the toolboxes (recording must not race it).
- `record.mjs` — one .webm per scene; scenes s01..s13 match
  docs/demo-video.md. Scene order matters (s12 severs the photos cap);
  full retakes = reset-take + re-offer photos (or restage).
- `assemble.py` — per-scene fit to narration (speed-up capped 2.8x,
  else hold last frame), 1080p H.264 + AAC concat.

## Caveats

- Music: assemble.py beds `music/sandstorm.mp3` (gitignored — supply
  your own licensed copy) under the narration: louder over the title
  card, ducked through the body, swelling for the closer.
- The Vignette I reminder line narrates `self_notify` minting the
  trigger (real); the fired-reminder jump-cut is not staged.
- takes/, vo/, out/, world.env are environment artifacts — gitignored.
