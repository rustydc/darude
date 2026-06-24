// PGlite-backed Postgres for the Outline grain.
//
// !!! SPIKE RESULT — NOT A WORKING CONFIG. PGlite itself holds Outline's full
// schema (verified via the JS API), but the pglite-socket wire bridge (0.2.5)
// terminates a connection whenever another connection is mid-transaction, which
// Sequelize's pool triggers constantly — so this cannot carry Outline's
// migrations or runtime. Kept as the record of what was tried. The working path
// is a bundled Postgres (miniflux pattern). See apps/outline/README.md.
//
// Outline is Postgres-only (Sequelize + the `pg` driver). Rather than bundle a
// full PostgreSQL server per grain (a heavyweight, fork-per-connection, shared-
// memory process that is a poor fit for the gVisor default tier), we run an
// embedded PGlite (WASM Postgres) and expose it over the Postgres wire protocol
// on loopback via @electric-sql/pglite-socket. Outline's DATABASE_URL points at
// 127.0.0.1:5432 and is none the wiser.
//
// Single backend, many clients: pglite-socket multiplexes Outline's connection
// pool over PGlite's single backend through a serialized query queue. At single-
// workspace grain concurrency this is fine; the only ceiling is serialized
// throughput, never a connection-count limit (see docs discussion).
//
// Extensions: PGlite ships contrib extensions as separately-imported modules
// that must be loaded at instantiation. Outline's migrations issue
// `CREATE EXTENSION` for uuid-ossp, pg_trgm and unaccent (the latter two drive
// trigram search indexes and the tsvector search trigger), so all three are
// loaded here. CREATE EXTENSION IF NOT EXISTS then succeeds against the
// preloaded module.
//
// State: the data dir lives under $DARUDE_STATE_DIR so it persists across
// hibernation and is sealed into the package's state template (package-generic
// schema/migrations, no per-instance secret — see docs/grain-templates.md).

import { PGlite } from "@electric-sql/pglite";
import { PGLiteSocketServer } from "@electric-sql/pglite-socket";
import { uuid_ossp } from "@electric-sql/pglite/contrib/uuid_ossp";
import { pg_trgm } from "@electric-sql/pglite/contrib/pg_trgm";
import { unaccent } from "@electric-sql/pglite/contrib/unaccent";

const dataDir = process.env.PGLITE_DATA_DIR;
const host = process.env.PGLITE_HOST || "127.0.0.1";
const port = Number(process.env.PGLITE_PORT || "5432");

if (!dataDir) {
  console.error("pglite-server: PGLITE_DATA_DIR is required");
  process.exit(1);
}

const db = await PGlite.create({
  dataDir,
  // Loaded at instantiation so the migrations' CREATE EXTENSION calls resolve.
  extensions: { uuid_ossp, pg_trgm, unaccent },
});
await db.waitReady;

const server = new PGLiteSocketServer({ db, host, port });
await server.start();
console.error(`pglite-server: listening on ${host}:${port} (data=${dataDir})`);

// Clean shutdown: flush PGlite so clones boot without recovery, then exit 0.
// The platform delivers SIGTERM for hibernation and template-build stop, and a
// signal death reads as an unclean stop (a template build refuses to seal one).
let closing = false;
async function shutdown() {
  if (closing) {
    return;
  }
  closing = true;
  try {
    await server.stop();
    await db.close();
  } catch {
    // best-effort
  }
  process.exit(0);
}
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
