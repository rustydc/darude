/**
 * platformd entrypoint.
 *
 * Boots the control plane: opens the control SQLite DB, instantiates the
 * broker, the supervisor (which manages app subprocesses under bubblewrap),
 * and the HTTP server (which hosts the shell UI, the JSON admin API, and
 * the per-app HTTP reverse proxy).
 */

import { join, resolve } from "node:path";
import { homedir } from "node:os";
import { openDb } from "./db.js";
import { Broker } from "./broker.js";
import { registerCoreCaretakers } from "./caretakers.js";
import { Supervisor } from "./supervisor.js";
import { startHttpServer } from "./server.js";
import { seedIfEmpty } from "./seed.js";

async function main(): Promise<void> {
  const dataDir = process.env["AISTORM_DATA_DIR"] ?? join(homedir(), ".aistorm");
  const port = Number(process.env["AISTORM_PORT"] ?? 7777);
  const workspaceRoot = resolve(
    process.env["AISTORM_WORKSPACE_ROOT"] ?? findWorkspaceRoot(),
  );

  process.stdout.write(`platformd: data dir = ${dataDir}\n`);
  process.stdout.write(`platformd: workspace = ${workspaceRoot}\n`);
  const db = openDb(dataDir);
  const broker = new Broker(db);
  registerCoreCaretakers(broker);

  // Platform-egress sentinel object — capabilities that mean "this app may
  // reach the net" point at this row. The sandbox is the enforcer; the row
  // exists so audit and listing have a referent to join against.
  db.prepare(
    `INSERT OR IGNORE INTO objects (id, type, name, metadata_json, created_at) VALUES (?, ?, ?, '{}', ?)`,
  ).run("platform.egress", "platform_resource", "net.egress", Date.now());

  const seeded = seedIfEmpty({ db, broker, workspaceRoot, dataDir });
  if (seeded.seeded) {
    process.stdout.write(`platformd: seeded MVP apps:\n`);
    for (const [k, v] of Object.entries(seeded.instances)) {
      process.stdout.write(`  ${k} = ${v}\n`);
    }
  }

  const supervisor = new Supervisor({ db, broker, dataDir, workspaceRoot });
  await supervisor.start();

  await startHttpServer({ db, broker, supervisor, port, host: "127.0.0.1" });

  const shutdown = async (signal: string): Promise<void> => {
    process.stdout.write(`\nplatformd: received ${signal}, shutting down\n`);
    await supervisor.stop();
    process.exit(0);
  };
  process.on("SIGINT", () => void shutdown("SIGINT"));
  process.on("SIGTERM", () => void shutdown("SIGTERM"));
}

function findWorkspaceRoot(): string {
  // Walk upward from this module's directory looking for pnpm-workspace.yaml.
  // Falls back to two levels up from dist/ (which is what the build produces).
  const here = resolve(new URL("..", import.meta.url).pathname);
  return resolve(here, "..", "..");
}

main().catch((e) => {
  process.stderr.write(`platformd: fatal: ${(e as Error).stack ?? e}\n`);
  process.exit(1);
});
