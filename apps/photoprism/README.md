# PhotoPrism grain

Self-hosted photo library (https://www.photoprism.app) as a darude
image grain. This is the catalog's photos app; it replaced the
immich compose experiment (since removed), which
needed the multi-container compose runtime and a Postgres/Redis/ML
service stack. PhotoPrism is one Go binary with an SQLite index and
bundled CPU libtensorflow, so the whole app fits in one grain.

## Setup

```sh
apps/photoprism/fetch.sh   # pulls upstream's pinned image (~1 GB)
                           # and packs img.tar
```

PhotoPrism comes from the official `photoprism/photoprism` Docker Hub image,
pinned by release tag and digest in `fetch.sh` (amd64/arm64). Upstream's
`dl.photoprism.app` tarball is not used because it is only ever "latest", so a
checksum on it breaks with every release. Nothing is built and nothing is
patched. To upgrade, change `PINNED_VERSION` and `PINNED_DIGEST` together.

## Packaging

`fetch.sh` ends by packing a self-contained OCI archive with
`scripts/pack-app-image.sh` (daemonless — skopeo + umoci, no Docker), so the
grain binds **no host `/usr`** and runs under gVisor with nothing
host-specific. What goes in the image:

- `bin/photoprism` and `bin/ffmpeg`, the bundled `lib/` (libtensorflow,
  onnxruntime) and `assets/`
- `syslib/` + the ELF interpreter: the shared-lib closure of both binaries
  (glibc, `libvips`, codecs), **from the pinned image rather than the build
  host**, whose glibc may be older than the one PhotoPrism was built against
- `photoprism-bridge` (the `photoprism.v1` capnp sidecar) when it's been built
- a static busybox `/bin/sh` for `start.sh`

**Known gap:** `exiftool`, `darktable` and `rawtherapee` are **not** bundled.
The old command grain probed them on the host `/usr`; an image would have to
carry a whole perl tree for exiftool and two large RAW toolchains, so for now
extended metadata and RAW conversion fall back to photoprism's internal
decoders. Everything else — indexing, thumbnails, TensorFlow labelling, search
— is unaffected.

## Networking

The manifest declares `port: 2342`, so the platform runs the grain behind the
static ingress bridge: it binds `$DARUDE_HTTP_SOCKET` and forwards to
`127.0.0.1:2342`. `start.sh` needs no socat shim and no `/sbin/ip link set lo
up` (the same path wave and rustpad take).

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
