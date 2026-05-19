# Collab Notes — and the gap to Apache Wave

This is the demo app for the `runtime: command` manifest shape. It's a
minimal Java HTTP-over-UDS server (~250 lines) that reads `X-Aistorm-*`
identity headers and stores per-user attributed edits.

It is **not** Apache Wave. It's a Wave-shaped stand-in sized to fit the
platform's generalizations in one file. The platform pieces required to
run real Wave on panopticon already exist (generic command runtime,
identity headers, share + sever, audit). What's still missing for real
Wave specifically, in rough effort order:

| missing piece                              | effort | notes |
| ------------------------------------------ | ------ | ----- |
| Maven build for Wave's jar                 | ~1 day | Wave's last release is ancient; expect dep wrangling |
| HTTP→WebSocket upgrade in our proxy        | ~half day | Wave's collab transport is WS; our `proxyToSocket` is HTTP-only. `server.on("upgrade", …)` + matching UDS upgrade dance |
| Map Wave's user model onto headers         | ~half day | Wave expects its own auth, but a small adapter ("trust `X-Aistorm-User-Id` as the federated id") slots in where Wave's IDP would |
| Persistence dir mapping                    | trivial | Wave writes to a configurable data dir; point it at `/aistorm/state` |
| Per-grain = per-wave                       | ~half day | The shell already supports per-grain ownership; just create one grain per wave |

The generalization decisions made for this app (no Cap'n Web handshake
for pure-HTTP apps, host-PATH binary resolution + symlink realpath,
manifest-declared `runtime.binds` for paths like `/etc/java-21-openjdk`)
are exactly what Wave would also need. There's nothing app-specific in
those changes.

## What this app actually does

- Listens on the Unix socket at `AISTORM_HTTP_SOCKET` using
  `java.net.UnixDomainSocketAddress` + `ServerSocketChannel`.
- Persists edits as one-JSON-object-per-line to
  `/aistorm/state/edits.log`, restored on restart.
- Reads `X-Aistorm-Username`, `-Display-Name`, `-User-Id`,
  `-Permissions`, `-Share-Tag` per request; enforces `edit` permission
  for POSTs; tags every edit with the requester's identity.
- Serves a tiny HTML viewer that polls `/api/doc` every 3 seconds
  (Wave proper would use a WebSocket; see the gap table above).

## Manifest highlights

```yaml
runtime:
  type: command
  command: [java, -cp, dist, Main]
  binds:
    - /etc/java-21-openjdk
    - /etc/ssl/certs/java
```

- `type: command` is the generic case. `node` is now just one of many
  possible commands; the platform doesn't privilege either.
- `binds:` is the manifest-declared escape hatch for host config that
  lives outside the JRE/runtime install. Each is `--ro-bind-try`'d
  (silent miss if the path doesn't exist on the host).
- No `requires:` — this app does no RPC. The supervisor signals
  readiness from the appearance of the http socket instead of from a
  Cap'n Web handshake.
