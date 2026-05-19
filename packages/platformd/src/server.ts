/**
 * platformd HTTP server.
 *
 * Sandstorm-style per-grain subdomain routing. Each grain with HTTP
 * routes has a stable hostname slug (`<app>-<random>.localhost`) stored
 * in app_instances.route_host. A single TCP listener routes by Host
 * header:
 *
 *   localhost / 127.0.0.1          → shell (login, /api, /shell/*, ...)
 *   <slug>.localhost               → grain (proxy to its UDS http.sock)
 *
 * Cookie isolation: `darude_session` is set on the shell domain with
 * no Domain attribute (host-only per RFC 6265), so it is *not* sent to
 * `*.localhost`. A separate `darude_grain` cookie is set on each grain
 * subdomain (host-only there) via a brief handoff dance: the grain
 * subdomain bounces unauth'd requests to the shell's /_handoff endpoint,
 * the shell verifies the user and issues a one-time HMAC token, the
 * grain's /_handoff_redeem validates and sets its own cookie. The grain
 * therefore never sees the shell's session cookie — a malicious grain
 * server cannot impersonate the user against the shell.
 *
 * Identity headers (X-Darude-User-Id, -Username, -Display-Name,
 * -Permissions, -Share-Tag, -Tab-Id) are injected on every proxied
 * request, just as before; only the URL shape changed.
 *
 * Bound to 127.0.0.1 by default. There is no TLS yet — that's for the
 * host reverse proxy (caddy / nginx) to add.
 */

import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { randomBytes, createHmac } from "node:crypto";
import {
  createServer,
  type IncomingMessage,
  type ServerResponse,
  request as httpRequest,
} from "node:http";
import type { Db, AppInstanceRow } from "./db.js";
import type { Broker } from "./broker.js";
import type { Supervisor } from "./supervisor.js";
import { resolve as resolvePath } from "node:path";
import { setInstanceSecret, installApp, createInstance } from "./install.js";
import {
  SESSION_COOKIE_NAME,
  TAB_COOKIE_NAME,
  parseCookies,
  findSession,
  createSession,
  deleteSession,
  ensureSetupToken,
  consumeSetupToken,
  verifyPassword,
} from "./auth.js";
import {
  createUser,
  createAnonymousUser,
  getUserByHandle,
  getUserById,
  getPasswordHash,
  listUsers,
  getOwner,
  setOwner,
  listInstancesForUser,
  computeAppUserId,
  provisionUserChat,
  type UserRow,
} from "./users.js";
import { findEnforcerInstance } from "./seed.js";
import {
  createShareLink,
  redeemShareToken,
  revokeShareLink,
  listShareLinksByCreator,
  findShareToken,
  statusForToken,
} from "./share-links.js";

const __dirname = dirname(fileURLToPath(import.meta.url));

const GRAIN_COOKIE_NAME = "darude_grain";
const GRAIN_COOKIE_TTL_MS = 7 * 24 * 3600 * 1000;
const HANDOFF_TOKEN_TTL_MS = 60 * 1000;

/** Hostnames the platform recognizes as "the shell." Anything else is
 *  treated as a grain subdomain, looked up by route_host. Configured via
 *  DARUDE_SHELL_HOST; defaults to localhost + 127.0.0.1 for local dev. */
function shellHostsFor(opts: ServerOptions): Set<string> {
  const s = new Set(["localhost", "127.0.0.1"]);
  if (opts.shellHost) s.add(opts.shellHost.toLowerCase());
  return s;
}

export type ServerOptions = {
  db: Db;
  broker: Broker;
  supervisor: Supervisor;
  port: number;
  host: string;
  workspaceRoot: string;
  dataDir: string;
  /** Random-but-stable bytes used for HMAC and per-instance user-id derivation. */
  serverSalt: string;
  /** Public-facing shell hostname (e.g. "darude.example.com"). When set,
   *  grain URLs become https://<slug>.<shellHost>/ and the dispatcher
   *  recognises the shell at this host. Defaults to localhost-style URLs. */
  shellHost?: string;
  /** "http" | "https". Drives the scheme in route URLs and in the
   *  handoff redirect target. When behind a TLS-terminating reverse
   *  proxy (Caddy), set DARUDE_PUBLIC_SCHEME=https. */
  publicScheme?: "http" | "https";
  /** Public-facing port to embed in route URLs. Defaults to opts.port;
   *  set to 0 to omit (e.g. behind 80/443 reverse proxy). */
  publicPort?: number;
  /** Trust X-Forwarded-Proto / X-Forwarded-Host from this proxy. Off by
   *  default; in a Docker+Caddy setup, set DARUDE_TRUST_PROXY=1. */
  trustProxy?: boolean;
};

type Ctx = {
  opts: ServerOptions;
  req: IncomingMessage;
  res: ServerResponse;
  url: URL;
  cookies: Record<string, string>;
  user: UserRow | null;
  sessionToken: string | null;
};

export async function startHttpServer(opts: ServerOptions): Promise<void> {
  const server = createServer(async (req, res) => {
    try {
      await dispatch(opts, req, res);
    } catch (e) {
      respondJson(res, 500, { error: (e as Error).message });
    }
  });
  await new Promise<void>((resolve) => server.listen(opts.port, opts.host, () => resolve()));
  process.stdout.write(`platformd: http://${opts.host}:${opts.port}\n`);
  process.stdout.write(`platformd: grain subdomains: *.localhost:${opts.port}\n`);
  const setupToken = ensureSetupToken(opts.db);
  if (setupToken) {
    process.stdout.write(
      `platformd: no admin yet. Visit:\n  http://localhost:${opts.port}/setup?token=${setupToken}\n`,
    );
  }
}

// ---------------------------------------------------------------------
// Routing: classify by Host header and hand off to shell or grain.
// ---------------------------------------------------------------------

async function dispatch(
  opts: ServerOptions,
  req: IncomingMessage,
  res: ServerResponse,
): Promise<void> {
  // When fronted by a TLS reverse proxy (Caddy), trust X-Forwarded-Host
  // and X-Forwarded-Proto so the routing decision and URL generation
  // reflect what the user's browser sees.
  const fwdHost = opts.trustProxy ? (req.headers["x-forwarded-host"] as string | undefined) : undefined;
  const fwdProto = opts.trustProxy ? (req.headers["x-forwarded-proto"] as string | undefined) : undefined;
  const effectiveHost = fwdHost ?? req.headers.host ?? "localhost";
  const rawHost = effectiveHost.split(":")[0]!.toLowerCase();
  const url = new URL(req.url ?? "/", `${fwdProto ?? "http"}://${effectiveHost}`);
  if (shellHostsFor(opts).has(rawHost)) {
    return dispatchShell(opts, req, res, url);
  }
  // Grain hostnames: <slug>.<shellHost> OR <slug>.localhost. Strip the
  // first label; look up by slug.
  const slug = rawHost.split(".")[0]!;
  const instance = opts.db
    .prepare<[string], AppInstanceRow>(
      `SELECT * FROM app_instances WHERE route_host = ?`,
    )
    .get(slug);
  if (instance) return dispatchGrain(opts, instance, req, res, url);
  return dispatchShell(opts, req, res, url);
}

/** Public-facing URL for a grain by slug. Used in API responses and the
 *  shell→grain handoff redirect target. */
function grainUrlFor(opts: ServerOptions, slug: string, path = "/"): string {
  const scheme = opts.publicScheme ?? "http";
  const host = opts.shellHost ?? "localhost";
  const portPart =
    opts.publicPort === 0
      ? ""
      : `:${opts.publicPort ?? opts.port}`;
  return `${scheme}://${slug}.${host}${portPart}${path}`;
}

/** Public-facing URL for the shell itself (used in handoff /login bounces). */
function shellUrlFor(opts: ServerOptions, path = "/"): string {
  const scheme = opts.publicScheme ?? "http";
  const host = opts.shellHost ?? "localhost";
  const portPart =
    opts.publicPort === 0
      ? ""
      : `:${opts.publicPort ?? opts.port}`;
  return `${scheme}://${host}${portPart}${path}`;
}

// ---------------------------------------------------------------------
// Grain dispatch: per-grain cookie auth + UDS proxy.
// ---------------------------------------------------------------------

async function dispatchGrain(
  opts: ServerOptions,
  instance: AppInstanceRow,
  req: IncomingMessage,
  res: ServerResponse,
  url: URL,
): Promise<void> {
  const cookies = parseCookies(req.headers.cookie);

  // Special endpoint: redeem a one-time handoff token issued by the
  // shell. Sets the per-grain cookie on this subdomain.
  if (url.pathname === "/_handoff_redeem") {
    const token = url.searchParams.get("token") ?? "";
    const next = sanitizeNextPath(url.searchParams.get("next")) ?? "/";
    const payload = verifyHandoffToken(opts.serverSalt, token);
    if (!payload || payload.grainId !== instance.id) {
      return respondJson(res, 400, { error: "invalid or expired handoff token" });
    }
    if (!getUserById(opts.db, payload.userId)) {
      return respondJson(res, 400, { error: "no such user" });
    }
    setGrainCookie(res, opts.serverSalt, payload.userId, instance.id);
    res.writeHead(302, { location: next });
    res.end();
    return;
  }

  // Otherwise: extract user from grain cookie. If missing/invalid,
  // bounce to the shell's handoff endpoint with a `next` pointer.
  const grainCookie = cookies[GRAIN_COOKIE_NAME];
  const grainPayload = grainCookie ? verifyGrainCookie(opts.serverSalt, grainCookie) : null;
  const cookieUser =
    grainPayload && grainPayload.grainId === instance.id
      ? getUserById(opts.db, grainPayload.userId)
      : null;
  if (!cookieUser) {
    return bounceToHandoff(opts, req, res, url, instance);
  }

  // Cookie may be older than the access decision. Re-check capabilities.
  const access = checkAppAccess(opts.db, cookieUser, instance.id);
  if (!access) {
    // No longer authorized (share severed, e.g.). Drop the cookie and
    // re-handoff — if the user has shell access AND a still-alive cap,
    // they'll get a fresh cookie; otherwise 403.
    clearCookie(res, GRAIN_COOKIE_NAME);
    return bounceToHandoff(opts, req, res, url, instance);
  }

  // Tab cookie. Per-tab, per-browser; not security-sensitive — useful for
  // the app to distinguish browser tabs.
  if (!cookies[TAB_COOKIE_NAME]) {
    const tabId = randomBytes(12).toString("base64url");
    setCookie(res, TAB_COOKIE_NAME, tabId, {
      httpOnly: false,
      sameSite: "Lax",
      maxAge: 90 * 24 * 3600,
    });
    cookies[TAB_COOKIE_NAME] = tabId;
  }

  const socketPath = opts.supervisor.getHttpSocket(instance.id);
  if (!socketPath || !existsSync(socketPath)) {
    return respondJson(res, 502, { error: "app not serving http yet" });
  }
  proxyToSocket(req, res, socketPath, url.pathname, {
    userId: cookieUser.id,
    username: cookieUser.handle,
    displayName: cookieUser.display_name,
    permissions: access.permissions,
    instanceId: instance.id,
    tabId: cookies[TAB_COOKIE_NAME] ?? "",
    serverSalt: opts.serverSalt,
    shareTag: access.shareTag,
  });
}

function bounceToHandoff(
  opts: ServerOptions,
  req: IncomingMessage,
  res: ServerResponse,
  url: URL,
  instance: AppInstanceRow,
): void {
  if (!instance.route_host) {
    respondJson(res, 500, { error: "grain has no route_host" });
    return;
  }
  const nextOnGrain = url.pathname + url.search;
  const handoffUrl =
    shellUrlFor(opts, "/_handoff") +
    `?grain=${encodeURIComponent(instance.route_host)}` +
    `&next=${encodeURIComponent(nextOnGrain)}`;
  res.writeHead(302, { location: handoffUrl });
  res.end();
}

// ---------------------------------------------------------------------
// Shell dispatch: login, admin API, shell UI, handoff issuer.
// ---------------------------------------------------------------------

async function dispatchShell(
  opts: ServerOptions,
  req: IncomingMessage,
  res: ServerResponse,
  url: URL,
): Promise<void> {
  const cookies = parseCookies(req.headers.cookie);
  const token = cookies[SESSION_COOKIE_NAME] ?? null;
  const session = token ? findSession(opts.db, token) : null;
  const user = session ? getUserById(opts.db, session.user_id) : null;
  const ctx: Ctx = {
    opts,
    req,
    res,
    url,
    cookies,
    user,
    sessionToken: session?.id ?? null,
  };

  const path = url.pathname;
  const method = req.method ?? "GET";

  // ---- always-open routes ----
  if (path === "/healthz") return respondJson(res, 200, { ok: true });
  if (path === "/setup") return routeSetup(ctx);
  if (path === "/login") return routeLogin(ctx);
  if (path === "/logout" && method === "POST") return routeLogout(ctx);
  if (path === "/signup") return routeSignup(ctx);

  // /shared/<token> — entry point for a share URL.
  const sharedMatch = /^\/shared\/([^/]+)\/?$/.exec(path);
  if (sharedMatch) return routeSharedRedeem(ctx, sharedMatch[1]!);

  // /_handoff — shell-side issuer of one-time tokens for grain logins.
  if (path === "/_handoff") return routeHandoffIssue(ctx);

  // ---- everything below requires auth ----
  if (!user) {
    if (path === "/" || path.startsWith("/shell")) {
      res.writeHead(302, { location: "/login" });
      res.end();
      return;
    }
    return respondJson(res, 401, { error: "auth required" });
  }

  if (path === "/api/me" && method === "GET") {
    return respondJson(res, 200, sanitizeUser(user));
  }

  if (path === "/api/instances" && method === "GET") {
    const rows = user.is_admin
      ? opts.db
          .prepare<[], AppInstanceRow>(`SELECT * FROM app_instances ORDER BY created_at ASC`)
          .all()
      : listForUser(opts.db, user.id);
    const enriched = rows.map((r) => ({
      ...r,
      status: opts.supervisor.getStatus(r.id),
      owner_id: getOwner(opts.db, r.id),
      route_url: r.route_host ? grainUrlFor(opts, r.route_host) : null,
    }));
    return respondJson(res, 200, enriched);
  }

  if (path === "/api/objects" && method === "GET" && user.is_admin) {
    const rows = opts.db.prepare(`SELECT * FROM objects ORDER BY created_at DESC`).all();
    return respondJson(res, 200, rows);
  }

  if (path === "/api/users" && method === "GET" && user.is_admin) {
    return respondJson(res, 200, listUsers(opts.db).map(sanitizeUser));
  }

  // Install + provision an app from a local workspace dir (admin only).
  if (path === "/api/apps" && method === "POST" && user.is_admin) {
    const body = (await readJsonBody(req)) as {
      appDir?: string;
      ownerId?: string;
      provision?: boolean;
    };
    if (!body?.appDir) return respondJson(res, 400, { error: "appDir required" });
    const wsRoot = resolvePath(opts.workspaceRoot);
    const abs = resolvePath(wsRoot, body.appDir);
    if (!abs.startsWith(wsRoot + "/") && abs !== wsRoot) {
      return respondJson(res, 400, { error: "appDir must be inside workspace" });
    }
    let pkg;
    try {
      pkg = installApp({ db: opts.db, workspaceRoot: wsRoot, appDir: abs });
    } catch (e) {
      return respondJson(res, 400, { error: (e as Error).message });
    }
    let instanceId: string | undefined;
    let routeUrl: string | null = null;
    if (body.provision !== false) {
      const ownerId = body.ownerId ?? user.id;
      const inst = createInstance({ db: opts.db, pkg, dataDir: opts.dataDir });
      setOwner(opts.db, inst.instanceId, ownerId);
      instanceId = inst.instanceId;
      const row = opts.db
        .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE id = ?`)
        .get(inst.instanceId)!;
      try {
        await opts.supervisor.startInstance(row);
      } catch (e) {
        process.stderr.write(`provision: startInstance failed: ${(e as Error).message}\n`);
      }
      if (row.route_host) {
        routeUrl = grainUrlFor(opts, row.route_host);
      }
    }
    return respondJson(res, 200, {
      packageId: pkg.packageId,
      instanceId,
      routeUrl,
      manifest: pkg.manifest,
    });
  }

  if (path === "/api/users" && method === "POST" && user.is_admin) {
    const body = (await readJsonBody(req)) as {
      handle?: string;
      displayName?: string;
      password?: string;
      isAdmin?: boolean;
    };
    if (!body?.handle || !body?.displayName || !body?.password) {
      return respondJson(res, 400, { error: "handle, displayName, password required" });
    }
    try {
      const created = await createUser({
        db: opts.db,
        handle: body.handle,
        displayName: body.displayName,
        password: body.password,
        isAdmin: !!body.isAdmin,
      });
      await ensureUserChat(opts, created.id);
      return respondJson(res, 200, sanitizeUser(created));
    } catch (e) {
      return respondJson(res, 400, { error: (e as Error).message });
    }
  }

  if (path === "/api/capabilities" && method === "GET") {
    const all = opts.broker.listCapabilities();
    const filtered = user.is_admin
      ? all
      : all.filter((c) => userTouchesCap(opts.db, user.id, c.subject_id, c.object_id));
    return respondJson(res, 200, filtered);
  }

  const severMatch = /^\/api\/capabilities\/([^/]+)\/sever$/.exec(path);
  if (severMatch && method === "POST") {
    const id = severMatch[1]!;
    const cap = opts.broker.getCapability(id);
    if (!cap) return respondJson(res, 404, { error: "no such cap" });
    if (
      !user.is_admin &&
      !userMaySever(opts.db, user.id, cap.subject_id, cap.object_id)
    ) {
      return respondJson(res, 403, { error: "not allowed to sever this cap" });
    }
    opts.broker.sever(id, `user:${user.handle}`);
    return respondJson(res, 200, { ok: true });
  }

  if (path === "/api/audit" && method === "GET") {
    const limit = Math.min(500, Number(url.searchParams.get("limit") ?? 100));
    const baseSelect = `
      SELECT e.*, c.display_tag, c.parent_id, c.interface AS cap_interface
      FROM audit_events e
      LEFT JOIN capabilities c ON c.id = e.caretaker_id`;
    if (user.is_admin) {
      const rows = opts.db
        .prepare(`${baseSelect} ORDER BY e.ts DESC LIMIT ?`)
        .all(limit);
      return respondJson(res, 200, rows);
    }
    const visible = listInstancesForUser(opts.db, user.id).map((i) => i.instanceId);
    if (visible.length === 0) return respondJson(res, 200, []);
    const placeholders = visible.map(() => "?").join(",");
    const rows = opts.db
      .prepare(
        `${baseSelect} WHERE e.subject_id IN (${placeholders})
         ORDER BY e.ts DESC LIMIT ?`,
      )
      .all(...visible, limit);
    return respondJson(res, 200, rows);
  }

  // Share-link admin
  if (path === "/api/share-links" && method === "GET") {
    return respondJson(res, 200, listShareLinksByCreator(opts.db, user.id));
  }
  const shareLinkMatch = /^\/api\/instances\/([^/]+)\/share-link$/.exec(path);
  if (shareLinkMatch && method === "POST") {
    const instanceId = shareLinkMatch[1]!;
    const owner = getOwner(opts.db, instanceId);
    if (owner !== user.id && !user.is_admin) {
      return respondJson(res, 403, { error: "not the owner" });
    }
    const body = (await readJsonBody(req)) as {
      permissions?: string[];
      tag?: string;
      expiresInMs?: number;
      maxUses?: number;
      allowAnonymous?: boolean;
      allowSignup?: boolean;
    };
    const linkOpts: Parameters<typeof createShareLink>[0] = {
      db: opts.db,
      broker: opts.broker,
      creatorUserId: user.id,
      instanceId,
      permissions: body?.permissions ?? ["view"],
    };
    if (body?.tag && body.tag.trim()) linkOpts.displayTag = body.tag.trim();
    if (typeof body?.expiresInMs === "number" && body.expiresInMs > 0) linkOpts.expiresInMs = body.expiresInMs;
    if (typeof body?.maxUses === "number" && body.maxUses > 0) linkOpts.maxUses = body.maxUses;
    if (body?.allowAnonymous) linkOpts.allowAnonymous = true;
    if (body?.allowSignup) linkOpts.allowSignup = true;
    const { token } = createShareLink(linkOpts);
    return respondJson(res, 200, { token, url: `/shared/${token}` });
  }
  const linkRevokeMatch = /^\/api\/share-links\/([^/]+)$/.exec(path);
  if (linkRevokeMatch && method === "DELETE") {
    const token = linkRevokeMatch[1]!;
    const row = opts.db
      .prepare<[string], { created_by: string }>(
        `SELECT created_by FROM share_tokens WHERE token = ?`,
      )
      .get(token);
    if (!row) return respondJson(res, 404, { error: "no such link" });
    if (row.created_by !== user.id && !user.is_admin) {
      return respondJson(res, 403, { error: "not yours" });
    }
    revokeShareLink({ db: opts.db, broker: opts.broker, token, by: user.handle });
    return respondJson(res, 200, { ok: true });
  }

  // Direct share to a user handle.
  const shareMatch = /^\/api\/instances\/([^/]+)\/share$/.exec(path);
  if (shareMatch && method === "POST") {
    const instanceId = shareMatch[1]!;
    const owner = getOwner(opts.db, instanceId);
    if (owner !== user.id && !user.is_admin) {
      return respondJson(res, 403, { error: "not the owner" });
    }
    const body = (await readJsonBody(req)) as {
      handle?: string;
      permissions?: string[];
      tag?: string;
    };
    if (!body?.handle) return respondJson(res, 400, { error: "handle required" });
    const target = getUserByHandle(opts.db, body.handle);
    if (!target) return respondJson(res, 404, { error: "no such user" });
    const rights = body.permissions ?? ["view"];
    const grantParams: Parameters<typeof opts.broker.grantCapability>[0] = {
      subjectId: target.id,
      objectId: instanceId,
      interface: "http.route.v1",
      rights,
    };
    if (body.tag && body.tag.trim()) grantParams.displayTag = body.tag.trim();
    opts.broker.grantCapability(grantParams);
    return respondJson(res, 200, { ok: true });
  }

  const restartMatch = /^\/api\/instances\/([^/]+)\/restart$/.exec(path);
  if (restartMatch && method === "POST") {
    const id = restartMatch[1]!;
    const owner = getOwner(opts.db, id);
    if (owner !== user.id && !user.is_admin) {
      return respondJson(res, 403, { error: "not the owner" });
    }
    const row = opts.db
      .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE id = ?`)
      .get(id);
    if (!row) return respondJson(res, 404, { error: "no such instance" });
    await opts.supervisor.stopInstance(id);
    await opts.supervisor.startInstance(row);
    return respondJson(res, 200, { ok: true });
  }

  const secretsMatch = /^\/api\/instances\/([^/]+)\/secrets$/.exec(path);
  if (secretsMatch && method === "POST" && user.is_admin) {
    const id = secretsMatch[1]!;
    const body = (await readJsonBody(req)) as { env: string; kind?: string; value: string };
    if (!body?.env || typeof body.value !== "string") {
      return respondJson(res, 400, { error: "missing env or value" });
    }
    setInstanceSecret({
      db: opts.db,
      instanceId: id,
      env: body.env,
      kind: body.kind ?? "generic",
      value: body.value,
    });
    return respondJson(res, 200, { ok: true });
  }

  // Shell UI
  if (path === "/" || path === "/shell" || path === "/shell/") {
    return serveShellAsset(res, "index.html");
  }
  if (path.startsWith("/shell/")) {
    return serveShellAsset(res, path.slice("/shell/".length));
  }

  respondJson(res, 404, { error: "not found", path });
}

// ---------------------------------------------------------------------
// Auth + handoff routes (shell-side).
// ---------------------------------------------------------------------

async function routeSetup(ctx: Ctx): Promise<void> {
  const { opts, req, res } = ctx;
  if (req.method === "GET") {
    const adminCount = opts.db
      .prepare<[], { c: number }>(`SELECT COUNT(*) AS c FROM users WHERE is_admin = 1`)
      .get()!.c;
    if (adminCount > 0) {
      res.writeHead(302, { location: "/login" });
      res.end();
      return;
    }
    return serveShellAsset(res, "setup.html");
  }
  if (req.method === "POST") {
    const body = (await readJsonBody(req)) as {
      token?: string;
      handle?: string;
      displayName?: string;
      password?: string;
    };
    if (!body?.token || !consumeSetupToken(opts.db, body.token)) {
      return respondJson(res, 400, { error: "invalid or expired setup token" });
    }
    if (!body.handle || !body.displayName || !body.password) {
      return respondJson(res, 400, { error: "handle, displayName, password required" });
    }
    try {
      const admin = await createUser({
        db: opts.db,
        handle: body.handle,
        displayName: body.displayName,
        password: body.password,
        isAdmin: true,
      });
      await ensureUserChat(opts, admin.id);
      const session = createSession(opts.db, admin.id, req.headers["user-agent"] ?? null);
      setCookie(res, SESSION_COOKIE_NAME, session.token, {
        httpOnly: true,
        sameSite: "Lax",
        maxAge: 7 * 24 * 3600,
      });
      return respondJson(res, 200, { ok: true, user: sanitizeUser(admin) });
    } catch (e) {
      return respondJson(res, 400, { error: (e as Error).message });
    }
  }
  respondJson(res, 405, { error: "method" });
}

async function routeLogin(ctx: Ctx): Promise<void> {
  const { opts, req, res, url } = ctx;
  if (req.method === "GET") {
    const adminCount = opts.db
      .prepare<[], { c: number }>(`SELECT COUNT(*) AS c FROM users WHERE is_admin = 1`)
      .get()!.c;
    if (adminCount === 0) {
      res.writeHead(302, { location: "/setup" });
      res.end();
      return;
    }
    if (ctx.user) {
      const next = sanitizeNextPath(url.searchParams.get("next"));
      res.writeHead(302, { location: next ?? "/shell/" });
      res.end();
      return;
    }
    return serveShellAsset(res, "login.html");
  }
  if (req.method === "POST") {
    const body = (await readJsonBody(req)) as {
      handle?: string;
      password?: string;
      next?: string;
    };
    if (!body?.handle || !body?.password) {
      return respondJson(res, 400, { error: "handle and password required" });
    }
    const u = getUserByHandle(opts.db, body.handle);
    const hash = u ? getPasswordHash(opts.db, u.id) : null;
    const ok = hash ? await verifyPassword(body.password, hash) : false;
    if (!u || !ok) return respondJson(res, 401, { error: "invalid credentials" });
    const session = createSession(opts.db, u.id, req.headers["user-agent"] ?? null);
    setCookie(res, SESSION_COOKIE_NAME, session.token, {
      httpOnly: true,
      sameSite: "Lax",
      maxAge: 7 * 24 * 3600,
    });
    return respondJson(res, 200, {
      ok: true,
      user: sanitizeUser(u),
      next: sanitizeNextPath(body.next) ?? "/shell/",
    });
  }
  respondJson(res, 405, { error: "method" });
}

function routeLogout(ctx: Ctx): void {
  if (ctx.sessionToken) deleteSession(ctx.opts.db, ctx.sessionToken);
  clearCookie(ctx.res, SESSION_COOKIE_NAME);
  // Note: grain cookies on subdomains remain alive until their TTL.
  // checkAppAccess re-runs on every grain request, so a severed share
  // still blocks access; the cookie alone grants nothing.
  respondJson(ctx.res, 200, { ok: true });
}

async function routeSignup(ctx: Ctx): Promise<void> {
  const { opts, req, res, url } = ctx;
  if (req.method === "GET") {
    const token = url.searchParams.get("token") ?? "";
    const row = findShareToken(opts.db, token);
    const status = statusForToken(row);
    if (!row || status !== "ok" || !row.allow_signup) {
      return respondJson(res, 400, { error: `signup not allowed for this link (${status})` });
    }
    return serveShellAsset(res, "signup.html");
  }
  if (req.method === "POST") {
    const body = (await readJsonBody(req)) as {
      token?: string;
      handle?: string;
      displayName?: string;
      password?: string;
    };
    if (!body?.token || !body.handle || !body.displayName || !body.password) {
      return respondJson(res, 400, { error: "token, handle, displayName, password required" });
    }
    const row = findShareToken(opts.db, body.token);
    const status = statusForToken(row);
    if (!row || status !== "ok" || !row.allow_signup) {
      return respondJson(res, 400, { error: `signup not allowed (${status})` });
    }
    let u: UserRow;
    try {
      u = await createUser({
        db: opts.db,
        handle: body.handle,
        displayName: body.displayName,
        password: body.password,
        isAdmin: false,
      });
    } catch (e) {
      return respondJson(res, 400, { error: (e as Error).message });
    }
    const result = redeemShareToken({
      db: opts.db,
      broker: opts.broker,
      token: body.token,
      userId: u.id,
    });
    if (!result.ok) return respondJson(res, 400, { error: `share link ${result.reason}` });
    const session = createSession(opts.db, u.id, req.headers["user-agent"] ?? null);
    setCookie(res, SESSION_COOKIE_NAME, session.token, {
      httpOnly: true,
      sameSite: "Lax",
      maxAge: 7 * 24 * 3600,
    });
    const inst = opts.db
      .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE id = ?`)
      .get(result.instanceId);
    return respondJson(res, 200, {
      ok: true,
      instanceId: result.instanceId,
      routeUrl: inst?.route_host ? grainUrlFor(opts, inst.route_host) : null,
    });
  }
  respondJson(res, 405, { error: "method" });
}

async function routeSharedRedeem(ctx: Ctx, token: string): Promise<void> {
  const { opts, req, res } = ctx;
  if (!ctx.user) {
    // Anonymous & signup branches.
    const tokenRow = findShareToken(opts.db, token);
    const status = statusForToken(tokenRow);
    if (!tokenRow || status !== "ok") {
      return respondJson(res, 400, { error: `share link ${status}` });
    }
    if (tokenRow.allow_anonymous) {
      const anon = createAnonymousUser({ db: opts.db });
      const session = createSession(opts.db, anon.id, req.headers["user-agent"] ?? null);
      setCookie(res, SESSION_COOKIE_NAME, session.token, {
        httpOnly: true,
        sameSite: "Lax",
        maxAge: 7 * 24 * 3600,
      });
      const result = redeemShareToken({ db: opts.db, broker: opts.broker, token, userId: anon.id });
      if (!result.ok) return respondJson(res, 400, { error: `share link ${result.reason}` });
      return redirectToGrain(opts, res, result.instanceId, anon.id);
    }
    if (tokenRow.allow_signup) {
      res.writeHead(302, { location: `/signup?token=${encodeURIComponent(token)}` });
      res.end();
      return;
    }
    const next = encodeURIComponent(`/shared/${token}`);
    res.writeHead(302, { location: `/login?next=${next}` });
    res.end();
    return;
  }
  const result = redeemShareToken({
    db: opts.db,
    broker: opts.broker,
    token,
    userId: ctx.user.id,
  });
  if (!result.ok) return respondJson(res, 400, { error: `share link ${result.reason}` });
  return redirectToGrain(opts, res, result.instanceId, ctx.user.id);
}

function redirectToGrain(
  opts: ServerOptions,
  res: ServerResponse,
  instanceId: string,
  userId: string,
): void {
  const inst = opts.db
    .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE id = ?`)
    .get(instanceId);
  if (!inst || !inst.route_host) {
    return respondJson(res, 500, { error: "grain has no route_host" });
  }
  // Issue a one-time handoff token directly so the recipient lands
  // straight in the grain (no detour via /_handoff).
  const handoff = signHandoffToken(opts.serverSalt, userId, instanceId);
  const target = grainUrlFor(opts, inst.route_host, `/_handoff_redeem?token=${handoff}&next=/`);
  res.writeHead(302, { location: target });
  res.end();
}

function routeHandoffIssue(ctx: Ctx): void {
  const { opts, req, res, url, user } = ctx;
  if (req.method !== "GET") return respondJson(res, 405, { error: "method" });
  const slug = url.searchParams.get("grain") ?? "";
  const next = sanitizeNextPath(url.searchParams.get("next")) ?? "/";
  const inst = opts.db
    .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE route_host = ?`)
    .get(slug);
  if (!inst) return respondJson(res, 404, { error: "no such grain" });
  if (!user) {
    const reentry = `/_handoff?grain=${encodeURIComponent(slug)}&next=${encodeURIComponent(next)}`;
    res.writeHead(302, { location: `/login?next=${encodeURIComponent(reentry)}` });
    res.end();
    return;
  }
  const access = checkAppAccess(opts.db, user, inst.id);
  if (!access) return respondJson(res, 403, { error: "no access to this grain" });
  const token = signHandoffToken(opts.serverSalt, user.id, inst.id);
  const target = grainUrlFor(opts, slug, `/_handoff_redeem?token=${token}&next=${encodeURIComponent(next)}`);
  res.writeHead(302, { location: target });
  res.end();
}

// ---------------------------------------------------------------------
// Helpers shared by shell and grain dispatch.
// ---------------------------------------------------------------------

function listForUser(db: Db, userId: string): AppInstanceRow[] {
  const visible = listInstancesForUser(db, userId).map((i) => i.instanceId);
  if (visible.length === 0) return [];
  const placeholders = visible.map(() => "?").join(",");
  return db
    .prepare<unknown[], AppInstanceRow>(
      `SELECT * FROM app_instances WHERE id IN (${placeholders}) ORDER BY created_at ASC`,
    )
    .all(...visible);
}

function userTouchesCap(db: Db, userId: string, subjectId: string, objectId: string): boolean {
  if (subjectId === userId || objectId === userId) return true;
  const userInstances = listInstancesForUser(db, userId).map((i) => i.instanceId);
  return userInstances.includes(subjectId) || userInstances.includes(objectId);
}

function userMaySever(db: Db, userId: string, subjectId: string, objectId: string): boolean {
  if (subjectId === userId) return true;
  const owned = listInstancesForUser(db, userId)
    .filter((i) => i.role === "owner")
    .map((i) => i.instanceId);
  return owned.includes(subjectId) || owned.includes(objectId);
}

type AppAccess = { permissions: string[]; shareTag: string | null };

function checkAppAccess(db: Db, user: UserRow, instanceId: string): AppAccess | null {
  if (user.is_admin) return { permissions: ["admin", "edit", "view"], shareTag: null };
  if (getOwner(db, instanceId) === user.id)
    return { permissions: ["owner", "edit", "view"], shareTag: null };
  const row = db
    .prepare<[string, string], { id: string; rights_json: string; display_tag: string | null; parent_id: string | null; revoked_at: number | null }>(
      `SELECT id, rights_json, display_tag, parent_id, revoked_at FROM capabilities
       WHERE subject_id = ? AND object_id = ? AND interface = 'http.route.v1'
       ORDER BY created_at DESC LIMIT 1`,
    )
    .get(user.id, instanceId);
  if (!row) return null;
  if (row.revoked_at != null) return null;
  let shareTag = row.display_tag;
  let cur: string | null = row.parent_id;
  while (cur) {
    const parent = db
      .prepare<[string], { display_tag: string | null; parent_id: string | null; revoked_at: number | null }>(
        `SELECT display_tag, parent_id, revoked_at FROM capabilities WHERE id = ?`,
      )
      .get(cur);
    if (!parent) break;
    if (parent.revoked_at != null) return null;
    if (!shareTag) shareTag = parent.display_tag;
    cur = parent.parent_id;
  }
  try {
    return {
      permissions: JSON.parse(row.rights_json) as string[],
      shareTag,
    };
  } catch {
    return { permissions: ["view"], shareTag };
  }
}

async function ensureUserChat(opts: ServerOptions, userId: string): Promise<void> {
  const enforcer = findEnforcerInstance(opts.db);
  if (!enforcer) {
    process.stderr.write("ensureUserChat: enforcer not found; skipping\n");
    return;
  }
  const existing = listInstancesForUser(opts.db, userId).filter((i) => i.role === "owner");
  for (const e of existing) {
    const inst = opts.db
      .prepare<[string], { package_id: string }>(`SELECT package_id FROM app_instances WHERE id = ?`)
      .get(e.instanceId);
    if (!inst) continue;
    const pkg = opts.db
      .prepare<[string], { manifest_json: string }>(
        `SELECT manifest_json FROM app_packages WHERE id = ?`,
      )
      .get(inst.package_id);
    if (pkg && pkg.manifest_json.includes('"id":"basic-chat"')) return;
  }
  const instanceId = provisionUserChat({
    db: opts.db,
    broker: opts.broker,
    workspaceRoot: opts.workspaceRoot,
    dataDir: opts.dataDir,
    userId,
    enforcerInstanceId: enforcer,
  });
  const row = opts.db
    .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE id = ?`)
    .get(instanceId);
  if (row) {
    try {
      await opts.supervisor.startInstance(row);
    } catch (e) {
      process.stderr.write(`ensureUserChat: startInstance failed: ${(e as Error).message}\n`);
    }
  }
}

function sanitizeUser(u: UserRow): unknown {
  return {
    id: u.id,
    handle: u.handle,
    display_name: u.display_name,
    is_admin: !!u.is_admin,
    created_at: u.created_at,
  };
}

function respondJson(res: ServerResponse, status: number, body: unknown): void {
  res.writeHead(status, { "content-type": "application/json" });
  res.end(JSON.stringify(body, null, 2));
}

async function readJsonBody(req: IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  for await (const c of req) chunks.push(c as Buffer);
  const text = Buffer.concat(chunks).toString("utf8");
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function setCookie(
  res: ServerResponse,
  name: string,
  value: string,
  opts: { httpOnly?: boolean; sameSite?: "Lax" | "Strict" | "None"; maxAge?: number; path?: string },
): void {
  const parts = [`${name}=${encodeURIComponent(value)}`];
  parts.push(`Path=${opts.path ?? "/"}`);
  if (opts.httpOnly) parts.push("HttpOnly");
  if (opts.sameSite) parts.push(`SameSite=${opts.sameSite}`);
  if (typeof opts.maxAge === "number") parts.push(`Max-Age=${opts.maxAge}`);
  appendSetCookie(res, parts.join("; "));
}

function clearCookie(res: ServerResponse, name: string): void {
  appendSetCookie(res, `${name}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax`);
}

function appendSetCookie(res: ServerResponse, value: string): void {
  const existing = res.getHeader("set-cookie");
  if (!existing) {
    res.setHeader("set-cookie", [value]);
  } else if (Array.isArray(existing)) {
    res.setHeader("set-cookie", [...(existing as string[]), value]);
  } else {
    res.setHeader("set-cookie", [String(existing), value]);
  }
}

function sanitizeNextPath(next: string | null | undefined): string | null {
  if (!next) return null;
  if (!next.startsWith("/")) return null;
  if (next.startsWith("//")) return null;
  return next;
}

// ---------------------------------------------------------------------
// Grain cookie + handoff tokens (HMAC-SHA256 over the server salt).
// ---------------------------------------------------------------------

type GrainPayload = { userId: string; grainId: string; exp: number };

function signPayload(secret: string, payload: GrainPayload): string {
  const data = Buffer.from(JSON.stringify(payload)).toString("base64url");
  const hmac = createHmac("sha256", secret).update(data).digest("base64url");
  return `${data}.${hmac}`;
}

function verifyPayload(secret: string, token: string): GrainPayload | null {
  const dot = token.indexOf(".");
  if (dot < 0) return null;
  const data = token.slice(0, dot);
  const hmac = token.slice(dot + 1);
  const expected = createHmac("sha256", secret).update(data).digest("base64url");
  if (hmac.length !== expected.length) return null;
  // constant-time compare; Buffer.equals is fine for fixed-length strings
  if (Buffer.from(hmac).equals(Buffer.from(expected)) === false) return null;
  try {
    const payload = JSON.parse(Buffer.from(data, "base64url").toString("utf8")) as GrainPayload;
    if (typeof payload.userId !== "string" || typeof payload.grainId !== "string") return null;
    if (typeof payload.exp !== "number" || payload.exp < Date.now()) return null;
    return payload;
  } catch {
    return null;
  }
}

function signHandoffToken(secret: string, userId: string, grainId: string): string {
  return signPayload(secret, { userId, grainId, exp: Date.now() + HANDOFF_TOKEN_TTL_MS });
}

function verifyHandoffToken(secret: string, token: string): GrainPayload | null {
  return verifyPayload(secret, token);
}

function signGrainCookie(secret: string, userId: string, grainId: string): string {
  return signPayload(secret, { userId, grainId, exp: Date.now() + GRAIN_COOKIE_TTL_MS });
}

function verifyGrainCookie(secret: string, cookie: string): GrainPayload | null {
  return verifyPayload(secret, cookie);
}

function setGrainCookie(
  res: ServerResponse,
  secret: string,
  userId: string,
  grainId: string,
): void {
  const v = signGrainCookie(secret, userId, grainId);
  setCookie(res, GRAIN_COOKIE_NAME, v, {
    httpOnly: true,
    sameSite: "Lax",
    maxAge: GRAIN_COOKIE_TTL_MS / 1000,
  });
}

// ---------------------------------------------------------------------
// HTTP proxy (UDS) + identity header injection.
// ---------------------------------------------------------------------

type ProxyIdentity = {
  userId: string;
  username: string;
  displayName: string;
  permissions: string[];
  instanceId: string;
  tabId: string;
  serverSalt: string;
  shareTag: string | null;
};

function proxyToSocket(
  req: IncomingMessage,
  res: ServerResponse,
  socketPath: string,
  rest: string,
  identity: ProxyIdentity,
): void {
  const headers: Record<string, string | string[]> = {};
  for (const [k, v] of Object.entries(req.headers)) {
    if (v === undefined) continue;
    if (k.toLowerCase().startsWith("x-darude-")) continue;
    headers[k] = v as string | string[];
  }
  headers["x-darude-user-id"] = computeAppUserId(
    identity.serverSalt,
    identity.instanceId,
    identity.userId,
  );
  headers["x-darude-username"] = identity.username;
  headers["x-darude-display-name"] = identity.displayName;
  headers["x-darude-permissions"] = identity.permissions.join(",");
  headers["x-darude-tab-id"] = identity.tabId;
  if (identity.shareTag) headers["x-darude-share-tag"] = identity.shareTag;
  // Preserve the incoming Host (e.g. wave-c1eb8f9.localhost:7803) so the
  // app's URL generation (Jetty's sendRedirect, Wave's HTML self-refs)
  // targets the same host the browser used.
  if (!headers["host"]) headers["host"] = "app.local";

  const upstream = httpRequest(
    {
      socketPath,
      path: rest + (req.url?.includes("?") ? req.url.slice(req.url.indexOf("?")) : ""),
      method: req.method,
      headers,
    },
    (upRes) => {
      res.writeHead(upRes.statusCode ?? 502, upRes.headers);
      upRes.pipe(res);
    },
  );
  upstream.on("error", (err) => {
    respondJson(res, 502, { error: "upstream", detail: err.message });
  });
  req.pipe(upstream);
}

function serveShellAsset(res: ServerResponse, name: string): void {
  const candidates = [
    join(__dirname, "shell", name),
    join(__dirname, "..", "src", "shell", name),
  ];
  for (const p of candidates) {
    if (existsSync(p)) {
      const ext = p.slice(p.lastIndexOf(".") + 1);
      const type =
        ext === "html" ? "text/html" :
        ext === "css"  ? "text/css"  :
        ext === "js"   ? "application/javascript" :
        ext === "json" ? "application/json" :
        "application/octet-stream";
      res.writeHead(200, { "content-type": type });
      res.end(readFileSync(p));
      return;
    }
  }
  res.writeHead(404, { "content-type": "text/plain" });
  res.end("shell asset not found: " + name);
}
