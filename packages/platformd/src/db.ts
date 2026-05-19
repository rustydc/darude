import Database from "better-sqlite3";
import { readFileSync, readdirSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = dirname(fileURLToPath(import.meta.url));
const MIGRATIONS_DIR = join(__dirname, "migrations");

export type Db = Database.Database;

export type AppInstanceRow = {
  id: string;
  package_id: string;
  name: string;
  state_path: string;
  route_path: string;
  status: string;
  created_at: number;
  /** Stable hostname slug for grains with HTTP routes; null otherwise.
   *  Set on instance creation (see install.createInstance). */
  route_host: string | null;
  /** Deprecated: previously used for per-grain port routing. */
  route_port: number | null;
};

export type CapabilityRow = {
  id: string;
  subject_id: string;
  object_id: string;
  interface: string;
  rights_json: string;
  parent_id: string | null;
  logical: string | null;
  display_tag: string | null;
  created_at: number;
  expires_at: number | null;
  revoked_at: number | null;
};

export type AuditEventRow = {
  id: string;
  ts: number;
  caretaker_id: string;
  subject_id: string;
  session_id: string | null;
  interface: string | null;
  operation: string;
  model: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  status: string;
  error: string | null;
};

export function openDb(dataDir: string): Db {
  mkdirSync(dataDir, { recursive: true });
  const path = join(dataDir, "control.sqlite");
  const db = new Database(path);
  db.pragma("journal_mode = WAL");
  db.pragma("foreign_keys = ON");
  runMigrations(db);
  return db;
}

/** In-memory DB for the de-risking membrane check; no file on disk. */
export function openMemoryDb(): Db {
  const db = new Database(":memory:");
  db.pragma("foreign_keys = ON");
  runMigrations(db);
  return db;
}

function runMigrations(db: Db): void {
  const hasMeta = db
    .prepare<[], { name: string }>(
      "SELECT name FROM sqlite_master WHERE type='table' AND name='schema_meta'",
    )
    .get();
  const currentVersion = hasMeta
    ? Number(
        db
          .prepare<[], { value: string }>(
            "SELECT value FROM schema_meta WHERE key='version'",
          )
          .get()?.value ?? "0",
      )
    : 0;

  const files = readdirSync(MIGRATIONS_DIR)
    .filter((f) => f.endsWith(".sql"))
    .sort();

  for (const f of files) {
    const matched = /^(\d+)_/.exec(f);
    if (!matched) continue;
    const version = Number(matched[1]);
    if (version <= currentVersion) continue;
    const sql = readFileSync(join(MIGRATIONS_DIR, f), "utf8");
    db.exec("BEGIN");
    try {
      db.exec(sql);
      db.exec("COMMIT");
    } catch (e) {
      db.exec("ROLLBACK");
      throw new Error(`migration ${f} failed: ${(e as Error).message}`);
    }
  }
}
