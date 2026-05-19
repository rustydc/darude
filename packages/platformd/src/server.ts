/**
 * platformd HTTP server (multi-user).
 *
 * Auth lives here. Apps see no credentials. Per-request user identity is
 * injected into the /app/<id>/* reverse proxy as Sandstorm-style headers:
 *
 *   X-Aistorm-User-Id      opaque, per-instance, stable (unlinkable across grains)
 *   X-Aistorm-Username     display handle
 *   X-Aistorm-Display-Name display name
 *   X-Aistorm-Permissions  comma-separated; from the http.route.v1 cap's rights
 *   X-Aistorm-Tab-Id       opaque per-browser tab id (cookie-derived)
 *
 * Any inbound X-Aistorm-* headers on the proxied request are stripped before
 * forwarding — defense in depth even though the only path in is this proxy.
 *
 * Bound to 127.0.0.1 by default. There is no TLS yet — that's for the host
 * reverse proxy (caddy / nginx) to add.
 */

import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { randomBytes } from "node:crypto";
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

export type ServerOptions = {
  db: Db;
  broker: Broker;
  supervisor: Supervisor;
  port: number;
  host: string;
  workspaceRoot: string;
  dataDir: string;
  /** Random-but-stable bytes used to derive per-instance user ids. */
  serverSalt: string;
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

/**
 * Per-grain port listeners: instances with HTTP routes that use
 * root-relative URLs (e.g. Wave's /static/, /auth/...) get their own TCP
 * port. Each port is a thin proxy that does the same cookie-auth +
 * identity-header injection as /app/<id>/*, then forwards to the
 * instance's UDS. Cookies are host-scoped (not port-scoped) so the same
 * /login session works across all grain ports on 127.0.0.1.
 */
const grainListeners = new Map<string, { port: number; server: import("node:http").Server }>();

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

  // Bind per-grain ports for every instance with HTTP routes.
  const grains = opts.db
    .prepare<[], AppInstanceRow & { manifest_json: string }>(
      `SELECT i.*, p.manifest_json FROM app_instances i
       JOIN app_packages p ON p.id = i.package_id`,
    )
    .all();
  for (const g of grains) {
    try {
      const manifest = JSON.parse(g.manifest_json) as { routes?: Array<{ type: string }> };
      if (manifest.routes && manifest.routes.length > 0) {
        await ensureGrainListener(opts, g.id);
      }
    } catch {
      /* skip instances with malformed packages */
    }
  }

  const setupToken = ensureSetupToken(opts.db);
  if (setupToken) {
    process.stdout.write(
      `platformd: no admin yet. Visit:\n  http://${opts.host}:${opts.port}/setup?token=${setupToken}\n`,
    );
  }
}

/**
 * Idempotent: ensures there is a TCP listener for this grain on a stable
 * 127.0.0.1 port. Allocates if missing; reuses on second call.
 */
export async function ensureGrainListener(opts: ServerOptions, instanceId: string): Promise<number | null> {
  const existing = grainListeners.get(instanceId);
  if (existing) return existing.port;
  const row = opts.db
    .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE id = ?`)
    .get(instanceId);
  if (!row) return null;

  let port = row.route_port ?? 0;
  const server = createServer(async (req, res) => {
    try {
      await dispatchGrain(opts, instanceId, req, res);
    } catch (e) {
      respondJson(res, 500, { error: (e as Error).message });
    }
  });
  if (!port) {
    // Deterministic preferred port from instance id, fall back if taken.
    let h = 0;
    for (let i = 0; i < instanceId.length; i++) h = (h * 31 + instanceId.charCodeAt(i)) | 0;
    const preferred = 7900 + (Math.abs(h) % 100);
    port = await bindFirstFree(server, preferred);
    opts.db.prepare(`UPDATE app_instances SET route_port = ? WHERE id = ?`).run(port, instanceId);
  } else {
    await new Promise<void>((res, rej) => {
      server.once("error", rej);
      server.listen(port, "127.0.0.1", () => res());
    });
  }
  grainListeners.set(instanceId, { port, server });
  process.stdout.write(`platformd: grain ${instanceId.slice(0, 8)} → http://127.0.0.1:${port}/\n`);
  return port;
}

async function bindFirstFree(server: import("node:http").Server, preferred: number): Promise<number> {
  for (let p = preferred; p < preferred + 50; p++) {
    try {
      await new Promise<void>((resolve, reject) => {
        const onErr = (e: NodeJS.ErrnoException) => { server.off("listening", onListening); reject(e); };
        const onListening = () => { server.off("error", onErr); resolve(); };
        server.once("error", onErr);
        server.once("listening", onListening);
        server.listen(p, "127.0.0.1");
      });
      return p;
    } catch (e) {
      if ((e as NodeJS.ErrnoException).code !== "EADDRINUSE") throw e;
    }
  }
  throw new Error("no free port in range");
}

async function dispatchGrain(
  opts: ServerOptions,
  instanceId: string,
  req: IncomingMessage,
  res: ServerResponse,
): Promise<void> {
  const url = new URL(req.url ?? "/", `http://${req.headers.host ?? "127.0.0.1"}`);
  const cookies = parseCookies(req.headers.cookie);
  const token = cookies[SESSION_COOKIE_NAME] ?? null;
  const session = token ? findSession(opts.db, token) : null;
  const user = session ? getUserById(opts.db, session.user_id) : null;
  if (!user) {
    // bounce to login on the main shell port, with a return-to-the-port hint
    const next = encodeURIComponent(`http://${url.host}${url.pathname}${url.search}`);
    res.writeHead(302, { location: `http://${opts.host}:${opts.port}/login?next=${next}` });
    res.end();
    return;
  }
  if (!cookies[TAB_COOKIE_NAME]) {
    const tabId = randomBytes(12).toString("base64url");
    setCookie(res, TAB_COOKIE_NAME, tabId, { httpOnly: false, sameSite: "Lax", maxAge: 90 * 24 * 3600 });
    cookies[TAB_COOKIE_NAME] = tabId;
  }
  const access = checkAppAccess(opts.db, user, instanceId);
  if (!access) {
    respondJson(res, 403, { error: "no access to this app" });
    return;
  }
  const socketPath = opts.supervisor.getHttpSocket(instanceId);
  if (!socketPath || !existsSync(socketPath)) {
    respondJson(res, 502, { error: "app not serving http yet" });
    return;
  }
  proxyToSocket(req, res, socketPath, url.pathname, {
    userId: user.id,
    username: user.handle,
    displayName: user.display_name,
    permissions: access.permissions,
    instanceId,
    tabId: cookies[TAB_COOKIE_NAME] ?? "",
    serverSalt: opts.serverSalt,
    shareTag: access.shareTag,
  });
}

async function dispatch(
  opts: ServerOptions,
  req: IncomingMessage,
  res: ServerResponse,
): Promise<void> {
  const url = new URL(req.url ?? "/", `http://${req.headers.host ?? "127.0.0.1"}`);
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

  // Set a tab id cookie if absent, so every authenticated request to /app/*
  // has a stable per-browser identifier to inject as X-Aistorm-Tab-Id.
  if (!cookies[TAB_COOKIE_NAME]) {
    const tabId = randomBytes(12).toString("base64url");
    setCookie(res, TAB_COOKIE_NAME, tabId, { httpOnly: false, sameSite: "Lax", maxAge: 90 * 24 * 3600 });
    cookies[TAB_COOKIE_NAME] = tabId;
  }

  const path = url.pathname;
  const method = req.method ?? "GET";

  // ---- always-open routes ----
  if (path === "/healthz") return respondJson(res, 200, { ok: true });
  if (path === "/setup") return routeSetup(ctx);
  if (path === "/login") return routeLogin(ctx);
  if (path === "/logout" && method === "POST") return routeLogout(ctx);

  // /shared/<token> — entry point for a share URL. The handler branches on
  // the token's allow_anonymous / allow_signup flags:
  //   logged-in       → redeem and 302 /app/<id>/
  //   anon allowed    → create anonymous user + session, redeem, 302
  //   signup allowed  → 302 /signup?token=<token>
  //   neither         → 302 /login?next=/shared/<token>
  const sharedMatch = /^\/shared\/([^/]+)\/?$/.exec(path);
  if (sharedMatch) {
    const token = sharedMatch[1]!;
    if (user) {
      const result = redeemShareToken({ db: opts.db, broker: opts.broker, token, userId: user.id });
      if (!result.ok) return respondJson(res, 400, { error: `share link ${result.reason}` });
      res.writeHead(302, { location: `/app/${result.instanceId}/` });
      res.end();
      return;
    }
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
      res.writeHead(302, { location: `/app/${result.instanceId}/` });
      res.end();
      return;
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

  // /signup — token-gated self-signup. The token must allow_signup; on
  // success we create a real user, log them in, and redeem the token.
  if (path === "/signup") return routeSignup(ctx);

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

  // Install an app package from a local workspace directory AND optionally
  // provision an owned instance in one call. Admin-only. (Install-from-Git
  // and a build sandbox are still deferred; this is the local-workspace path.)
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
    let routePort: number | null = null;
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
      if (pkg.manifest.routes && pkg.manifest.routes.length > 0) {
        routePort = await ensureGrainListener(opts, inst.instanceId);
      }
    }
    return respondJson(res, 200, {
      packageId: pkg.packageId,
      instanceId,
      routePort,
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
    const filtered = user.is_admin ? all : all.filter((c) => userTouchesCap(opts.db, user.id, c.subject_id, c.object_id));
    return respondJson(res, 200, filtered);
  }

  const severMatch = /^\/api\/capabilities\/([^/]+)\/sever$/.exec(path);
  if (severMatch && method === "POST") {
    const id = severMatch[1]!;
    const cap = opts.broker.getCapability(id);
    if (!cap) return respondJson(res, 404, { error: "no such cap" });
    if (!user.is_admin && !userMaySever(opts.db, user.id, cap.subject_id, cap.object_id)) {
      return respondJson(res, 403, { error: "not allowed to sever this cap" });
    }
    opts.broker.sever(id, `user:${user.handle}`);
    return respondJson(res, 200, { ok: true });
  }

  if (path === "/api/audit" && method === "GET") {
    const limit = Math.min(500, Number(url.searchParams.get("limit") ?? 100));
    // Join capabilities to surface display_tag and parent_id alongside each
    // audit row, so the shell can render the full attribution path.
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

  // List share links the current user has created.
  if (path === "/api/share-links" && method === "GET") {
    return respondJson(res, 200, listShareLinksByCreator(opts.db, user.id));
  }

  // Create a share link (URL form of /share — produces a token).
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
    return respondJson(res, 200, {
      token,
      url: `/shared/${token}`,
    });
  }

  // Revoke a share link (also kills every redemption, via the parent cap sever).
  const linkRevokeMatch = /^\/api\/share-links\/([^/]+)$/.exec(path);
  if (linkRevokeMatch && method === "DELETE") {
    const token = linkRevokeMatch[1]!;
    // Only the creator (or admin) may revoke.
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

  // ---- /app/<id>/* reverse proxy with header injection ----
  const appProxyMatch = /^\/app\/([^/]+)(\/.*)?$/.exec(path);
  if (appProxyMatch) {
    const instanceId = appProxyMatch[1]!;
    const rest = appProxyMatch[2] ?? "/";
    const access = checkAppAccess(opts.db, user, instanceId);
    if (!access) return respondJson(res, 403, { error: "no access to this app" });
    const socketPath = opts.supervisor.getHttpSocket(instanceId);
    if (!socketPath || !existsSync(socketPath)) {
      return respondJson(res, 502, { error: "app not serving http yet" });
    }
    return proxyToSocket(req, res, socketPath, rest, {
      userId: user.id,
      username: user.handle,
      displayName: user.display_name,
      permissions: access.permissions,
      instanceId,
      tabId: cookies[TAB_COOKIE_NAME] ?? "",
      serverSalt: opts.serverSalt,
      shareTag: access.shareTag,
    });
  }

  // ---- shell UI ----
  if (path === "/" || path === "/shell" || path === "/shell/") {
    return serveShellAsset(res, "index.html");
  }
  if (path.startsWith("/shell/")) {
    return serveShellAsset(res, path.slice("/shell/".length));
  }

  respondJson(res, 404, { error: "not found", path });
}

// ---------- auth routes ----------

async function routeSetup(ctx: Ctx): Promise<void> {
  const { opts, req, res, url } = ctx;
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
      const next = sanitizeNext(url.searchParams.get("next"));
      res.writeHead(302, { location: next ?? "/shell/" });
      res.end();
      return;
    }
    return serveShellAsset(res, "login.html");
  }
  if (req.method === "POST") {
    const body = (await readJsonBody(req)) as { handle?: string; password?: string; next?: string };
    if (!body?.handle || !body?.password) {
      return respondJson(res, 400, { error: "handle and password required" });
    }
    const u = getUserByHandle(opts.db, body.handle);
    const hash = u ? getPasswordHash(opts.db, u.id) : null;
    // Constant-ish-time: always run verifyPassword to avoid leaking handle existence.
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
      next: sanitizeNext(body.next) ?? "/shell/",
    });
  }
  respondJson(res, 405, { error: "method" });
}

/**
 * Only allow same-origin redirects. Prevents using login's next= as an open
 * redirect; we accept paths starting with a single "/" but not "//".
 */
function sanitizeNext(next: string | null | undefined): string | null {
  if (!next) return null;
  if (!next.startsWith("/")) return null;
  if (next.startsWith("//")) return null;
  return next;
}

/**
 * Token-gated self-signup. GET serves the form (only if token allows
 * signup). POST creates a real user, sets a session cookie, and redeems
 * the same token in one shot — so the new account lands directly in the
 * shared grain.
 */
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
    const result = redeemShareToken({ db: opts.db, broker: opts.broker, token: body.token, userId: u.id });
    if (!result.ok) return respondJson(res, 400, { error: `share link ${result.reason}` });
    const session = createSession(opts.db, u.id, req.headers["user-agent"] ?? null);
    setCookie(res, SESSION_COOKIE_NAME, session.token, {
      httpOnly: true,
      sameSite: "Lax",
      maxAge: 7 * 24 * 3600,
    });
    return respondJson(res, 200, { ok: true, instanceId: result.instanceId });
  }
  respondJson(res, 405, { error: "method" });
}

function routeLogout(ctx: Ctx): void {
  if (ctx.sessionToken) deleteSession(ctx.opts.db, ctx.sessionToken);
  clearCookie(ctx.res, SESSION_COOKIE_NAME);
  respondJson(ctx.res, 200, { ok: true });
}

// ---------- helpers ----------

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
  // A user may sever a capability if they own the instance that is the
  // subject OR the object. (Owners can revoke shares; consumers can drop
  // unwanted access. Admin gating is checked one level up.)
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
  // Shared via http.route.v1 capability. Two parent-chain walks happen here:
  //   1. transitive revocation — if any ancestor (e.g. the share token cap)
  //      is revoked, deny access just like broker.isSevered would for an RPC
  //      caretaker. Severing the token kills every redemption.
  //   2. tag resolution — the redemption row (subject=user) typically has
  //      display_tag=null because the tag lives on the parent token cap;
  //      walk up to find the nearest non-null tag for X-Aistorm-Share-Tag.
  const row = db
    .prepare<[string, string], { id: string; rights_json: string; display_tag: string | null; parent_id: string | null; revoked_at: number | null }>(
      `SELECT id, rights_json, display_tag, parent_id, revoked_at FROM capabilities
       WHERE subject_id = ? AND object_id = ? AND interface = 'http.route.v1'
       ORDER BY created_at DESC LIMIT 1`,
    )
    .get(user.id, instanceId);
  if (!row) return null;
  if (row.revoked_at != null) return null;
  // Walk parents for both revocation and tag.
  let shareTag = row.display_tag;
  let cur: string | null = row.parent_id;
  while (cur) {
    const parent = db
      .prepare<[string], { display_tag: string | null; parent_id: string | null; revoked_at: number | null }>(
        `SELECT display_tag, parent_id, revoked_at FROM capabilities WHERE id = ?`,
      )
      .get(cur);
    if (!parent) break;
    if (parent.revoked_at != null) return null; // transitive sever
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
  // Skip if user already has a chat owned grain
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

type ProxyIdentity = {
  userId: string;
  username: string;
  displayName: string;
  permissions: string[];
  instanceId: string;
  tabId: string;
  serverSalt: string;
  /** Delegation tag from the share capability, if this is a shared access.
   *  Apps use it to tag their downstream RPC calls (e.g. llm.withTag()). */
  shareTag: string | null;
};

function proxyToSocket(
  req: IncomingMessage,
  res: ServerResponse,
  socketPath: string,
  rest: string,
  identity: ProxyIdentity,
): void {
  // Strip any X-Aistorm-* on the way in, then inject our authoritative
  // versions. The app's only network input is this proxy, so a malicious
  // client cannot forge identity, but we strip defensively anyway.
  const headers: Record<string, string | string[]> = {};
  for (const [k, v] of Object.entries(req.headers)) {
    if (v === undefined) continue;
    if (k.toLowerCase().startsWith("x-aistorm-")) continue;
    headers[k] = v as string | string[];
  }
  headers["x-aistorm-user-id"] = computeAppUserId(
    identity.serverSalt,
    identity.instanceId,
    identity.userId,
  );
  headers["x-aistorm-username"] = identity.username;
  headers["x-aistorm-display-name"] = identity.displayName;
  headers["x-aistorm-permissions"] = identity.permissions.join(",");
  headers["x-aistorm-tab-id"] = identity.tabId;
  if (identity.shareTag) headers["x-aistorm-share-tag"] = identity.shareTag;
  // Preserve the incoming Host so the app's URL generation (Jetty's
  // sendRedirect, Wave's HTML self-references) targets the same host:port
  // the browser used. Only fall back to a synthetic host if none was sent.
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
