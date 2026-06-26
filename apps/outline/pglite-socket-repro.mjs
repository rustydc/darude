// Minimal repro of the pglite-socket failure that ruled out the PGlite Postgres
// approach for the Outline grain (see README "Spike results").
//
// pglite-socket terminates a client connection whenever ANOTHER client is
// mid-transaction and queries — its own documented "no interleaving during a
// transaction" caveat, which its multiplexer does not actually enforce safely.
// Sequelize requires >=2 pooled connections and uses transactions, so it hits
// this on every write/migration; no pool size avoids it (1 deadlocks, >=2 dies).
//
// Run from a dir with @electric-sql/pglite, @electric-sql/pglite-socket, pg:
//   node pglite-socket-repro.mjs
// Expected (the bug): "Connection terminated unexpectedly" at step B.
//
// Versions when observed: pglite 0.5.3, pglite-socket 0.2.5 (the socket's own
// pinned peer pglite version), pg 8.x, Node 22.

import { PGlite } from "@electric-sql/pglite";
import { PGLiteSocketServer } from "@electric-sql/pglite-socket";
import pg from "pg";

const db = await PGlite.create();
await db.waitReady;
const server = new PGLiteSocketServer({ db, host: "127.0.0.1", port: 5610 });
await server.start();

const connect = async () => {
  const c = new pg.Client({
    connectionString: "postgres://x@127.0.0.1:5610/postgres",
    ssl: false,
  });
  await c.connect();
  return c;
};

const A = await connect();
const B = await connect();

// pg surfaces a dropped socket as an async 'error' event (not just a query
// rejection); handle it so the repro reports cleanly instead of crashing.
A.on("error", (e) => console.log("A connection error:", e.message));
B.on("error", (e) => console.log("B connection error:", e.message));

await A.query("CREATE TABLE t (id int)");

// A holds an open (uncommitted) transaction.
await A.query("START TRANSACTION");
await A.query("ALTER TABLE t ADD COLUMN x int");

// B queries while A is mid-transaction. With a single backend behind the socket,
// pglite-socket must serialize this — instead it terminates the connection.
try {
  await B.query("SELECT count(*) FROM t");
  console.log("UNEXPECTED: interleaved query succeeded (bug fixed upstream?)");
} catch (e) {
  console.log("REPRO CONFIRMED:", e.message); // "Connection terminated unexpectedly"
}

try {
  await A.query("COMMIT");
} catch {
  // A's connection may also be gone.
}
try { await A.end(); } catch {}
try { await B.end(); } catch {}
await server.stop();
await db.close();
