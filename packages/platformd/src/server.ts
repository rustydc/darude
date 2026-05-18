/**
 * platformd HTTP server.
 *
 * Surfaces:
 *   GET  /healthz                       — liveness
 *   GET  /api/instances                 — list app instances
 *   GET  /api/objects                   — list objects
 *   GET  /api/capabilities              — list capabilities (durable rows)
 *   POST /api/capabilities/:id/sever    — revoke
 *   GET  /api/audit                     — audit events (most recent first)
 *   POST /api/instances/:id/restart     — stop+start
 *   POST /api/instances/:id/secrets     — set env-var secrets for an instance
 *   GET  /shell/                        — admin UI (static)
 *   /app/<instance>/...                 — reverse proxy to the instance's
 *                                         own HTTP server, over its
 *                                         /aistorm/run/http.sock socket
 *
 * Bound to 127.0.0.1 by default. There is no platformd authn yet — see the
 * "platformd auth" open item in docs/plan.md.
 */

import { existsSync, readFileSync } from "node:fs";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer, type IncomingMessage, type ServerResponse, request as httpRequest } from "node:http";
import type { Db, AppInstanceRow } from "./db.js";
import type { Broker } from "./broker.js";
import type { Supervisor } from "./supervisor.js";
import { setInstanceSecret } from "./install.js";

const __dirname = dirname(fileURLToPath(import.meta.url));

export type ServerOptions = {
  db: Db;
  broker: Broker;
  supervisor: Supervisor;
  port: number;
  host: string;
};

export async function startHttpServer(opts: ServerOptions): Promise<void> {
  const server = createServer(async (req, res) => {
    try {
      await dispatch(req, res, opts);
    } catch (e) {
      respondJson(res, 500, { error: (e as Error).message });
    }
  });
  await new Promise<void>((resolve) => server.listen(opts.port, opts.host, () => resolve()));
  process.stdout.write(`platformd: http://${opts.host}:${opts.port}\n`);
}

async function dispatch(
  req: IncomingMessage,
  res: ServerResponse,
  opts: ServerOptions,
): Promise<void> {
  const url = new URL(req.url ?? "/", "http://127.0.0.1");
  const path = url.pathname;
  const method = req.method ?? "GET";

  if (path === "/healthz") {
    return respondJson(res, 200, { ok: true });
  }

  if (path === "/api/instances" && method === "GET") {
    const rows = opts.db
      .prepare<[], AppInstanceRow>(`SELECT * FROM app_instances ORDER BY created_at ASC`)
      .all();
    const enriched = rows.map((r) => ({
      ...r,
      status: opts.supervisor.getStatus(r.id),
    }));
    return respondJson(res, 200, enriched);
  }

  if (path === "/api/objects" && method === "GET") {
    const rows = opts.db
      .prepare(`SELECT * FROM objects ORDER BY created_at DESC`)
      .all();
    return respondJson(res, 200, rows);
  }

  if (path === "/api/capabilities" && method === "GET") {
    const rows = opts.broker.listCapabilities();
    return respondJson(res, 200, rows);
  }

  const severMatch = /^\/api\/capabilities\/([^/]+)\/sever$/.exec(path);
  if (severMatch && method === "POST") {
    const id = severMatch[1]!;
    opts.broker.sever(id, "shell");
    return respondJson(res, 200, { ok: true });
  }

  if (path === "/api/audit" && method === "GET") {
    const limit = Math.min(500, Number(url.searchParams.get("limit") ?? 100));
    const rows = opts.db
      .prepare(`SELECT * FROM audit_events ORDER BY ts DESC LIMIT ?`)
      .all(limit);
    return respondJson(res, 200, rows);
  }

  const restartMatch = /^\/api\/instances\/([^/]+)\/restart$/.exec(path);
  if (restartMatch && method === "POST") {
    const id = restartMatch[1]!;
    const row = opts.db
      .prepare<[string], AppInstanceRow>(`SELECT * FROM app_instances WHERE id = ?`)
      .get(id);
    if (!row) return respondJson(res, 404, { error: "no such instance" });
    await opts.supervisor.stopInstance(id);
    await opts.supervisor.startInstance(row);
    return respondJson(res, 200, { ok: true });
  }

  const secretsMatch = /^\/api\/instances\/([^/]+)\/secrets$/.exec(path);
  if (secretsMatch && method === "POST") {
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

  // App reverse proxy: /app/<instance-id>/* -> instance's http.sock
  const appProxyMatch = /^\/app\/([^/]+)(\/.*)?$/.exec(path);
  if (appProxyMatch) {
    const instanceId = appProxyMatch[1]!;
    const rest = appProxyMatch[2] ?? "/";
    const socketPath = opts.supervisor.getHttpSocket(instanceId);
    if (!socketPath || !existsSync(socketPath)) {
      return respondJson(res, 502, { error: "app not serving http yet" });
    }
    return proxyToSocket(req, res, socketPath, rest);
  }

  // Shell UI
  if (path === "/" || path === "/shell" || path === "/shell/") {
    return serveShell(res);
  }
  if (path.startsWith("/shell/")) {
    return serveShellAsset(res, path.slice("/shell/".length));
  }

  respondJson(res, 404, { error: "not found", path });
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

function proxyToSocket(
  req: IncomingMessage,
  res: ServerResponse,
  socketPath: string,
  rest: string,
): void {
  const upstream = httpRequest(
    {
      socketPath,
      path: rest + (req.url?.includes("?") ? req.url.slice(req.url.indexOf("?")) : ""),
      method: req.method,
      headers: { ...req.headers, host: "app.local" },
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

function serveShell(res: ServerResponse): void {
  serveShellAsset(res, "index.html");
}

function serveShellAsset(res: ServerResponse, name: string): void {
  // Try the shell UI bundle in this package's dist dir first, then src.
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
