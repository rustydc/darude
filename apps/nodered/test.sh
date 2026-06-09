#!/usr/bin/env bash
# Verify the darude Node-RED integration.
#
# There is no source patch — the integration is settings.cjs (a header
# Passport strategy for the editor + header-token auth for the Admin API).
# So this is where the real test lives: it loads settings.cjs and exercises
# DarudeStrategy's identity + read/write mapping directly, without
# launching Node-RED. (The capnp bridge is built/checked via
# `cargo build -p darude-nodered-bridge`.)
#
# Requires on PATH: node.
set -euo pipefail
cd "$(dirname "$0")"

echo "nodered-test: syntax-checking settings.cjs + the darude-call node ..."
node --check settings.cjs
node --check darude-node/darude-call.js
node -e 'JSON.parse(require("fs").readFileSync("darude-node/package.json","utf8"))' \
  && echo "nodered-test: darude-node/package.json is valid JSON"

echo "nodered-test: exercising DarudeStrategy auth mapping ..."
node -e '
const assert = require("assert");
const s = require("./settings.cjs");
const Strategy = s.__darudeStrategy;
assert(typeof Strategy === "function", "DarudeStrategy must be exported for tests");

// Run the strategy with a fake request; verify passes the profile through,
// exactly like adminAuth.authenticate does in Node-RED.
function run(headers) {
  return new Promise((resolve) => {
    const strat = new Strategy({}, (profile, cb) => cb(null, profile));
    strat.success = (user) => resolve({ ok: true, user });
    strat.fail = (code) => resolve({ ok: false, code });
    strat.error = (e) => resolve({ ok: false, error: String(e) });
    strat.authenticate({ headers });
  });
}

(async () => {
  let r;

  r = await run({});
  assert(r.ok === false, "missing X-Darude-Username must fail auth");

  r = await run({ "x-darude-username": "alice", "x-darude-permissions": "read" });
  assert(r.ok && r.user.username === "alice" && r.user.permissions === "read",
    "read grant -> read-only editor");

  r = await run({ "x-darude-username": "bob", "x-darude-permissions": "read,write" });
  assert(r.ok && r.user.permissions === "*", "write grant -> full editor");

  r = await run({ "x-darude-username": "owner", "x-darude-permissions": "owner" });
  assert(r.ok && r.user.permissions === "*", "owner -> full editor");

  r = await run({ "x-darude-username": "carol" });
  assert(r.ok && r.user.permissions === "read", "no permissions header -> read-only");

  // Admin API (bridge) path config.
  assert(s.adminAuth.type === "strategy", "adminAuth.type must be strategy");
  assert(s.adminAuth.strategy.autoLogin === true, "autoLogin must be on (passwordless)");
  assert(s.adminAuth.tokenHeader === "x-darude-username", "tokenHeader must trust the handle");
  const tok = await s.adminAuth.tokens("dave");
  assert(tok.username === "dave" && tok.permissions === "*",
    "tokens() must grant the bridge full runtime perms");

  console.log("nodered-test: auth logic OK");
})().catch((e) => { console.error(e); process.exit(1); });
'

echo "nodered-test: OK"
