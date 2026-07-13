# PhotoPrism grain

Self-hosted photo library (https://www.photoprism.app) as a darude
process grain. This is the catalog's photos app; it replaced the
immich compose experiment (`platformd-rs/crates/apps/immich`), which
needed the multi-container compose runtime and a Postgres/Redis/ML
service stack. PhotoPrism is one Go binary with an SQLite index and
bundled CPU libtensorflow, so it runs in the ordinary bwrap sandbox.

## Setup

```sh
apps/photoprism/fetch.sh   # downloads upstream's prebuilt package (~400 MB)
```

The package comes from `https://dl.photoprism.app/pkg/linux/<arch>.tar.gz`
(amd64/arm64; glibc >= 2.35). Nothing is built and nothing is patched.

The binary links `libvips` from the host (`libvips42`,
installed by `scripts/setup-ubuntu.sh` and reached through the
sandbox's read-only `/usr` bind) — without it photoprism won't start.
Optional host packages photoprism probes at runtime: `ffmpeg` (video
transcoding), `exiftool` (metadata extraction), `darktable` or
`rawtherapee` (RAW conversion). Missing tools disable the matching
feature only.

## Model

- **Auth**: `PHOTOPRISM_AUTH_MODE=public` — the shell authenticates,
  the grain boundary isolates. One grain = one private library.
- **Sharing**: `owner` and `edit` only — no `view` level. PhotoPrism
  ignores the proxy's `X-Darude-Permissions` header, so any HTTP
  share gets the full mutable UI; offering a "view" share would be
  cosmetic. Read-only sharing that actually holds is a `read` cap on
  `photoprism.v1` (the bridge enforces it).
  TODO: re-add `view` once PhotoPrism enforces it — a darude-trust
  patch mapping `X-Darude-Permissions` to per-request read-only (the
  forgejo treatment), at the cost of this port's unpatched-upstream
  property.
- **State**: everything (SQLite index, thumbnails, sidecars,
  originals, imports) lives under the per-instance state dir.
- **Egress**: none. Reverse geocoding ("Places") is disabled because
  it dials `places.photoprism.app`; all ML runs locally on CPU.
- **GPU**: not used. Classification/face detection run on the bundled
  CPU tensorflow — slower than a GPU box, fully functional.
- **Capability surface**: `photoprism.v1`
  (`platformd-rs/crates/apps/photoprism-bridge`, launched from
  start.sh) — search/getPhoto/thumbnail/download with `read`;
  upload, metadata edits, labels, and album curation with `write`.
  Uploads ride capnp `Data` (practical cap ~60 MB per file — fine
  for photos; oversize videos error rather than truncate) and land
  via the import dir, so indexing completes asynchronously a few
  seconds after the call returns.
