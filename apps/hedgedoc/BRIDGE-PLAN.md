# hedgedoc.v1 bridge — implementation plan (IMPLEMENTED)

> **Status: implemented.** This bridge now exists at
> `platformd-rs/crates/apps/hedgedoc-bridge`. The realized surface is a
> content API (`getText`/`getLength`/`getRange` + `insertText`/
> `deleteRange`/`appendText`/`replaceAll` + `TextWriter`/`ChangeListener`)
> rather than rustpad's cursor/selection/search surface — see
> `schemas/hedgedoc-v1.capnp` and the README. The notes below are kept as
> the design record; the OFFLINE open issue at the bottom was resolved by
> the cross-site cookie fix in `platformd/src/http.rs`.

Design notes for a future write-capable `hedgedoc.v1` capability bridge,
so agent grains can read/append the note through the broker. The grain
itself (HedgeDoc 1.10.8) works without this; the bridge is additive.

Modeled on `crates/apps/rustpad-bridge` (OT/socket machinery) with the
cleaner session wiring from `crates/apps/grist-bridge` (shared `Inner` +
per-session principal + direct `serve_sessions().await`).

## Files to create
- `platformd-rs/crates/apps/hedgedoc-bridge/{Cargo.toml,src/main.rs}`
  - package `darude-hedgedoc-bridge`, bin `hedgedoc-bridge`.
  - deps like rustpad-bridge **minus** `tokio-tungstenite`, **plus** a
    socket.io v4 client crate (e.g. `rust-socketio`, async). Keep
    `operational-transform = { version = "0.6", features = ["serde"] }`,
    `reqwest`, `serde`/`serde_json`, `darude-runtime`, `darude-wire`,
    `capnp`/`capnp-rpc`/`tokio`/`futures`/`anyhow`/`tracing`.
- `platformd-rs/schemas/hedgedoc-v1.capnp`
  - fresh unique `@0x...;` id (generate with `capnp id` — do NOT reuse
    rustpad's `0xa8b3d5e7c1f49e62`).
  - `interface HedgedocV1` — clone rustpad's surface or a trimmed
    read/append subset; reuse `text-writer.capnp` + `change-listener.capnp`.

## Files to modify
- `platformd-rs/Cargo.toml` — add `"crates/apps/hedgedoc-bridge"` to
  `[workspace] members`.
- `platformd-rs/crates/wire/build.rs` — add `"hedgedoc-v1.capnp"` to the
  `files` array (stem `hedgedoc-v1` → module `hedgedoc_v1_capnp`, blob
  `/hedgedoc-v1.schema.bin`).
- `platformd-rs/crates/wire/src/lib.rs` — add
  `pub mod hedgedoc_v1_capnp { include!(concat!(env!("OUT_DIR"), "/hedgedoc_v1_capnp.rs")); }`,
  `pub const HEDGEDOC_V1_SCHEMA = include_bytes!(.../hedgedoc-v1.schema.bin)`,
  and arms in `schema_for_interface("hedgedoc.v1")` + `schema_for_interface_id`.
- `platformd-rs/crates/runtime/src/lib.rs` — (optional) re-export
  `pub use darude_wire::hedgedoc_v1_capnp::hedgedoc_v1;`.
- `apps/hedgedoc/darude.app.yaml` — replace the deferred-bridge note with
  `provides: [{ interface: hedgedoc.v1, rights: [read, write] }]`.
- `apps/hedgedoc/start.sh` — after the port-up wait, before socat, launch
  the bridge if present (rustpad pattern):
  `BRIDGE=/darude/workspace/platformd-rs/target/release/hedgedoc-bridge`;
  `if [ -x "$BRIDGE" ]; then "$BRIDGE" & BRIDGE_PID=$!; fi`; include
  `$BRIDGE_PID` in the `wait -n` / `kill` lines.

## Session API (runtime/src/sessions.rs)
```rust
pub async fn serve_sessions(factory: SessionFactory) -> Result<()>; // reads DARUDE_SESSION_SOCKET
pub type SessionFactory =
  Rc<dyn Fn(SessionContext) -> Pin<Box<dyn Future<Output = Result<SessionProvides>>>> + 'static>;
pub struct SessionContext { pub principal: PrincipalInfo, pub rights: Vec<String>, pub requires: SessionRequires }
pub struct PrincipalInfo { pub username: String, pub display_name: String } // .display() falls back to username
SessionProvides::new().add("hedgedoc.v1", client.into_client_hook())
```
`main`: current-thread tokio runtime + `LocalSet`, `local.block_on`.
Build a process-wide `Rc<Inner>` (HTTP client + fixed note id), then a
factory that derives `principal` from `ctx.principal` and returns a
`HedgedocCap`; `serve_sessions(factory).await`.

## HedgeDoc 1.10.8 realtime protocol (the bridge's hard part)

### Auth — the key gotcha (differs from rustpad, which has none)
`io.use(realtime.secure)` (app.js) runs FIRST and **hard-rejects a
cookieless socket** ("AUTH failed: No cookie transmitted"). passport's
`onAuthorizeFail` then accepts anonymously, but only if `secure` passed.
So the bridge's socket.io client **must carry a valid signed `connect.sid`
cookie**. Simplest: `GET http://127.0.0.1:3000/` with reqwest, capture
`Set-Cookie: connect.sid=...`, and send it on the socket.io handshake
`Cookie` header. With `CMD_DEFAULT_PERMISSION=freely`, an anonymous
(non-logged-in) socket may still edit (`ifMayEdit`: `freely` blocks no one).

### noteId
Query param on the handshake: connect with `?noteId=<fixed note id>`
(the grain pins the note to `note` via the single-document patch).

### Connect → edit sequence
1. `GET /` → grab `connect.sid` cookie.
2. socket.io connect to `http://127.0.0.1:3000`, query `noteId=note`,
   `Cookie: connect.sid=...` on handshake.
3. Wait for **`doc`** event: `{ str, revision, clients }`. Seed mirror
   from `str`, set `rev = revision`.
4. Keep mirror live: listen for incoming **`operation`** (4 args:
   `clientId, revision, opJson, selection`) and **`ack`** (1 arg:
   `revision`); apply `opJson`, update `rev`.
5. Build append op against mirror UTF-16 length `L`: `retain(L); insert(text)`
   (JSON `[L, text]`, or `[text]` when L==0).
6. Emit **`operation`** with 3 args: `emit('operation', rev, opJson, null)`.
7. Await **`ack`** → set `rev = newRevision`. SQLite persistence is on
   HedgeDoc's ~1s dirty timer.

### TextOperation wire format
Flat JSON array: positive int = retain N, negative int = delete |N|,
string = insert. e.g. `[5, "hello", -3, 10]`. **This matches the Rust
`operational-transform` crate's serde encoding exactly**, so
`serde_json::to_value(&op_seq)` produces a valid `operation` arg and
`from_value` parses an incoming one.

### UTF-16 length caveat (real divergence from rustpad)
HedgeDoc counts lengths in **UTF-16 code units** (JS `str.length`);
`operational-transform` counts **unicode scalars** (`chars().count()`).
ASCII/BMP coincide; astral chars (emoji) diverge. The bridge must count
retains/inserts/deletes in UTF-16, and `baseLength` must equal the
document's UTF-16 length or the server throws "base length must be equal
to the string's length".

### Read path (no socket.io needed)
`GET http://127.0.0.1:3000/<noteId>/download` → raw markdown
(`Content-Type: text/markdown`), via `downloadMarkdown` (note.content).
Simplest `getText`. Caveat: returns last-persisted content (lags live
edits by the ~1s flush); for live reads, mirror the socket.io stream.

## Open issue to resolve first
The browser **OFFLINE** spinner was never root-caused. Confirm the grain's
own socket.io path works end-to-end on 1.10.8 before/while building the
bridge against the same channel — they share the auth/handshake path.
