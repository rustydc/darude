/**
 * platformd entrypoint.
 *
 * Boots the control plane: opens the control SQLite DB, instantiates the
 * broker, the supervisor (which manages app subprocesses under bubblewrap),
 * and the HTTP server (which hosts the shell UI, the JSON admin API, and
 * the per-app HTTP reverse proxy with Sandstorm-style identity headers).
 */

import { join, resolve } from "node:path";
import { homedir } from "node:os";
import { randomBytes } from "node:crypto";
import { openDb } from "./db.js";
import { Broker } from "./broker.js";
import { registerCoreCaretakers } from "./caretakers.js";
import { Supervisor } from "./supervisor.js";
import { startHttpServer } from "./server.js";
import { seedSharedInfrastructure } from "./seed.js";

async function main(): Promise<void> {
  const dataDir = process.env["DARUDE_DATA_DIR"] ?? join(homedir(), ".darude");
  const port = Number(process.env["DARUDE_PORT"] ?? 7777);
  const workspaceRoot = resolve(
    process.env["DARUDE_WORKSPACE_ROOT"] ?? findWorkspaceRoot(),
  );

  // Public-facing config (for hosted deployment).
  //   DARUDE_SHELL_HOST     — e.g. "darude.example.com"
  //   DARUDE_PUBLIC_SCHEME  — "http" | "https"
  //   DARUDE_PUBLIC_PORT    — public port (set to 0 to omit, e.g. 80/443)
  //   DARUDE_TRUST_PROXY    — "1" to honor X-Forwarded-Host / -Proto
  //   DARUDE_BIND_HOST      — bind address for the listener (default 127.0.0.1)
  const shellHost = process.env["DARUDE_SHELL_HOST"];
  const publicScheme = (process.env["DARUDE_PUBLIC_SCHEME"] === "https" ? "https" : "http") as
    | "http"
    | "https";
  const publicPortEnv = process.env["DARUDE_PUBLIC_PORT"];
  const publicPort = publicPortEnv !== undefined ? Number(publicPortEnv) : undefined;
  const trustProxy = process.env["DARUDE_TRUST_PROXY"] === "1";
  const bindHost = process.env["DARUDE_BIND_HOST"] ?? "127.0.0.1";

  process.stdout.write(`platformd: data dir = ${dataDir}\n`);
  process.stdout.write(`platformd: workspace = ${workspaceRoot}\n`);
  if (shellHost) {
    process.stdout.write(`platformd: shell host = ${shellHost} (scheme=${publicScheme}, trustProxy=${trustProxy})\n`);
  }
  const db = openDb(dataDir);
  const broker = new Broker(db);
  registerCoreCaretakers(broker);

  // Platform-egress sentinel object
  db.prepare(
    `INSERT OR IGNORE INTO objects (id, type, name, metadata_json, created_at) VALUES (?, ?, ?, '{}', ?)`,
  ).run("platform.egress", "platform_resource", "net.egress", Date.now());

  const serverSalt = ensureServerSalt(db);

  const seeded = seedSharedInfrastructure({ db, broker, workspaceRoot, dataDir });
  if (seeded.seeded) {
    process.stdout.write(
      `platformd: seeded shared infrastructure (provider=${seeded.provider?.slice(0, 8)}, enforcer=${seeded.enforcer?.slice(0, 8)})\n`,
    );
  }

  const supervisor = new Supervisor({ db, broker, dataDir, workspaceRoot });
  await supervisor.start();

  const serverOpts: Parameters<typeof startHttpServer>[0] = {
    db,
    broker,
    supervisor,
    port,
    host: bindHost,
    workspaceRoot,
    dataDir,
    serverSalt,
    publicScheme,
    trustProxy,
  };
  if (shellHost) serverOpts.shellHost = shellHost;
  if (publicPort !== undefined) serverOpts.publicPort = publicPort;
  await startHttpServer(serverOpts);

  const shutdown = async (signal: string): Promise<void> => {
    process.stdout.write(`\nplatformd: received ${signal}, shutting down\n`);
    await supervisor.stop();
    process.exit(0);
  };
  process.on("SIGINT", () => void shutdown("SIGINT"));
  process.on("SIGTERM", () => void shutdown("SIGTERM"));
}

function ensureServerSalt(db: ReturnType<typeof openDb>): string {
  const existing = db
    .prepare<[], { value: string }>(`SELECT value FROM schema_meta WHERE key = 'server_salt'`)
    .get();
  if (existing) return existing.value;
  const salt = randomBytes(32).toString("base64url");
  db.prepare(`INSERT INTO schema_meta (key, value) VALUES ('server_salt', ?)`).run(salt);
  return salt;
}

function findWorkspaceRoot(): string {
  const here = resolve(new URL("..", import.meta.url).pathname);
  return resolve(here, "..", "..");
}

main().catch((e) => {
  process.stderr.write(`platformd: fatal: ${(e as Error).stack ?? e}\n`);
  process.exit(1);
});
