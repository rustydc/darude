// Auto-login injector for the Outline grain.
//
// Outline's plugin Hook set has no middleware hook, so a trusted-header provider
// alone still leaves the user on the login page to click "Proxy" once. This
// injects a redirect at the top of the application catch-all route
// (server/routes/index.ts): a request carrying X-Darude-Username but no
// accessToken cookie is a principal the reverse proxy already authenticated but
// Outline hasn't signed in — bounce it through /auth/proxy, which mints the
// cookie and returns here. Gated to top-level HTML navigations so asset/XHR
// requests never loop.
//
// Idempotent: guarded by a marker comment. Run by fetch.sh against the extracted
// source tree (which is a tarball, not a git checkout, so a node injector is
// used instead of `git apply`).

import { readFileSync, writeFileSync } from "node:fs";

const file = process.argv[2];
if (!file) {
  console.error("usage: node 0001-proxy-autologin.mjs <path to server/routes/index.ts>");
  process.exit(1);
}

const MARKER = "darude-proxy-autologin";
let src = readFileSync(file, "utf8");

if (src.includes(MARKER)) {
  console.log("outline: autologin already injected; skipping.");
  process.exit(0);
}

const anchor = 'router.get("*", async (ctx, next) => {';
const idx = src.indexOf(anchor);
if (idx === -1) {
  console.error("outline: autologin anchor not found in " + file + " — re-roll against this version.");
  process.exit(1);
}

const insertion = `
    // ${MARKER}: a trusted identity header with no session cookie means the
    // reverse proxy authenticated a principal Outline hasn't signed in yet —
    // bounce through the proxy auth provider, which mints the cookie and returns
    // here. Top-level HTML navigations only, to avoid asset/XHR loops.
    if (
      process.env.PROXY_AUTH_ENABLED === "true" &&
      ctx.get("x-darude-username") &&
      !ctx.cookies.get("accessToken") &&
      ctx.accepts("html")
    ) {
      ctx.redirect("/auth/proxy");
      return;
    }
`;

const at = idx + anchor.length;
src = src.slice(0, at) + insertion + src.slice(at);
writeFileSync(file, src);
console.log("outline: autologin redirect injected into " + file);
