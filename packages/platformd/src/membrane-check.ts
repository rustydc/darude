/**
 * Build step 3 — the de-risking slice.
 *
 * Four checks, derived from the broker invariant ("the broker protects
 * exactly the capabilities it granted — and nothing else"):
 *
 *   (a) MINT       — a broker-minted caretaker forwards calls and audits.
 *   (b) SEVER      — severing the caretaker makes the next invoke fail with
 *                    CapabilityRevoked.
 *   (c) TRANSITIVE — a reference returned across the caretaker emerges
 *                    membraned: its calls are audited and severing the
 *                    parent caretaker cuts it.
 *   (d) UNPROTECTED — a peer-to-peer reference handed app-to-app, never
 *                     crossing a broker caretaker, is invisible to the
 *                     broker. No audit, no sever-reach.
 *
 * (a)-(c) witness the invariant. (d) witnesses what the broker is NOT
 * trying to do — the protection is provenance-defined, not type-defined.
 *
 * This script spawns no subprocesses and does no disk I/O. It instantiates
 * a Broker against an in-memory SQLite DB and stands up Cap'n Web sessions
 * via in-memory transports. Every layer the membrane depends on is real;
 * only the network and processes are stubbed.
 */

import { RpcSession, RpcTarget } from "capnweb";
import { createMemoryTransportPair } from "@aistorm/runtime";
import { Broker, CapabilityRevokedError } from "./broker.js";
import { openMemoryDb } from "./db.js";
import { registerCoreCaretakers, type StubV1 } from "./caretakers.js";

/** Minimal StubV1 implementation used as the "real" resource under the caretaker. */
class StubV1Impl extends RpcTarget implements StubV1 {
  private counter = 0;
  constructor(private readonly label: string) {
    super();
  }
  async ping(label: string): Promise<string> {
    this.counter++;
    return `${this.label}#${this.counter}: ${label}`;
  }
  async getChild(): Promise<StubV1> {
    return new StubV1Impl(`${this.label}/child`);
  }
}

type CheckResult = { name: string; pass: boolean; detail: string };

async function runChecks(): Promise<CheckResult[]> {
  const results: CheckResult[] = [];

  // -------------------------------------------------------------------------
  // Shared setup: one broker, one in-process "platform-owned" resource.
  // -------------------------------------------------------------------------
  const db = openMemoryDb();
  const broker = new Broker(db);
  registerCoreCaretakers(broker);

  // Two object rows: the subject app and the platform resource it consumes.
  const now = Date.now();
  db.prepare(
    `INSERT INTO objects (id, type, name, metadata_json, created_at) VALUES (?, ?, ?, '{}', ?)`,
  ).run("stub-app", "app_instance", "stub-app", now);
  db.prepare(
    `INSERT INTO objects (id, type, name, metadata_json, created_at) VALUES (?, ?, ?, '{}', ?)`,
  ).run("stub-resource", "platform_resource", "stub-resource", now);

  const resource = new StubV1Impl("resource");

  // -------------------------------------------------------------------------
  // (a) MINT — caretaker forwards calls and audits.
  // -------------------------------------------------------------------------
  {
    const caretaker = broker.mintCaretaker({
      subjectId: "stub-app",
      objectId: "stub-resource",
      interface: "stub.v1",
      logical: "thing",
      target: resource,
      sessionId: "sess-a",
    });
    const capRow = broker
      .listCapabilities()
      .find((c) => c.subject_id === "stub-app");
    const capabilityId = capRow!.id;

    const [appSide, platformSide] = createMemoryTransportPair();
    const _platformSession = new RpcSession(platformSide, caretaker);
    const appSession = new RpcSession<StubV1>(appSide);
    const stub = appSession.getRemoteMain();

    const before = countAudit(broker, capabilityId);
    const reply = await stub.ping("hello");
    const after = countAudit(broker, capabilityId);
    const ok =
      typeof reply === "string" &&
      reply.includes("hello") &&
      after === before + 1;
    results.push({
      name: "(a) MINT — caretaker forwards and audits",
      pass: ok,
      detail: ok
        ? `reply=${JSON.stringify(reply)} audit_delta=+${after - before}`
        : `reply=${JSON.stringify(reply)} audit_delta=+${after - before} (expected +1)`,
    });

    // close session cleanly before next check
    appSession.drain().catch(() => {});
    appSide.abort?.(new Error("end of check (a)"));
  }

  // -------------------------------------------------------------------------
  // (b) SEVER — severed caretaker rejects subsequent calls.
  // -------------------------------------------------------------------------
  {
    const caretaker = broker.mintCaretaker({
      subjectId: "stub-app",
      objectId: "stub-resource",
      interface: "stub.v1",
      target: resource,
      sessionId: "sess-b",
    });
    const capRow = broker
      .listCapabilities()
      .filter((c) => c.subject_id === "stub-app")[0]!; // most-recent first
    const capabilityId = capRow.id;

    const [appSide, platformSide] = createMemoryTransportPair();
    const _ps = new RpcSession(platformSide, caretaker);
    const appSession = new RpcSession<StubV1>(appSide);
    const stub = appSession.getRemoteMain();

    // confirm it works first
    await stub.ping("pre-sever");

    broker.sever(capabilityId, "test");

    let threw = false;
    let errorName = "";
    try {
      await stub.ping("post-sever");
    } catch (e) {
      threw = true;
      errorName = (e as Error).message ?? String(e);
    }

    const revokedAuditRows = db
      .prepare<[string], { c: number }>(
        `SELECT COUNT(*) AS c FROM audit_events WHERE caretaker_id = ? AND status = 'revoked'`,
      )
      .get(capabilityId)!;

    const ok = threw && errorName.toLowerCase().includes("revoke") && revokedAuditRows.c >= 1;
    results.push({
      name: "(b) SEVER — severed caretaker rejects with CapabilityRevoked",
      pass: ok,
      detail: ok
        ? `threw=${threw} revoked_audit_rows=${revokedAuditRows.c}`
        : `threw=${threw} message="${errorName}" revoked_audit_rows=${revokedAuditRows.c}`,
    });

    appSession.drain().catch(() => {});
    appSide.abort?.(new Error("end of check (b)"));
  }

  // -------------------------------------------------------------------------
  // (c) TRANSITIVE — a reference returned through the caretaker emerges
  //                  membraned. Severing the PARENT cuts the CHILD.
  // -------------------------------------------------------------------------
  {
    const caretaker = broker.mintCaretaker({
      subjectId: "stub-app",
      objectId: "stub-resource",
      interface: "stub.v1",
      target: resource,
      sessionId: "sess-c",
    });
    const parentCap = broker
      .listCapabilities()
      .filter((c) => c.subject_id === "stub-app")[0]!;
    const parentId = parentCap.id;

    const [appSide, platformSide] = createMemoryTransportPair();
    const _ps = new RpcSession(platformSide, caretaker);
    const appSession = new RpcSession<StubV1>(appSide);
    const stub = appSession.getRemoteMain();

    const beforeAudits = totalAuditRows(db);

    // App delegates *through* the broker by calling getChild(). Cap'n Web
    // returns a remote stub; on the platform side, our caretaker re-minted
    // the child as a broker caretaker with parentId set. The app sees a
    // membraned reference, by construction.
    const childStub = await stub.getChild();
    const childReply = await childStub.ping("via-child");

    const afterAudits = totalAuditRows(db);

    // Find the child capability id from the DB and confirm it was audited.
    const childCapRow = db
      .prepare<[string], { id: string }>(
        `SELECT id FROM capabilities WHERE parent_id = ? ORDER BY created_at DESC LIMIT 1`,
      )
      .get(parentId);
    const childAuditCount = childCapRow
      ? db
          .prepare<[string], { c: number }>(
            `SELECT COUNT(*) AS c FROM audit_events WHERE caretaker_id = ?`,
          )
          .get(childCapRow.id)!.c
      : 0;

    // Now sever the parent. The child should also become unreachable, since
    // isSevered walks up.
    broker.sever(parentId, "test");

    let childThrew = false;
    let childErr = "";
    try {
      await childStub.ping("after-parent-sever");
    } catch (e) {
      childThrew = true;
      childErr = (e as Error).message ?? String(e);
    }

    const ok =
      !!childCapRow &&
      childAuditCount >= 1 &&
      childReply.includes("via-child") &&
      afterAudits > beforeAudits &&
      childThrew &&
      childErr.toLowerCase().includes("revoke");

    results.push({
      name: "(c) TRANSITIVE — child caretaker minted under parent, severed with it",
      pass: ok,
      detail: ok
        ? `child_cap=${childCapRow!.id.slice(0, 8)} child_audits=${childAuditCount} parent_sever_killed_child=true`
        : `child_cap=${childCapRow?.id ?? "missing"} child_audits=${childAuditCount} child_reply=${JSON.stringify(childReply)} child_threw=${childThrew} msg="${childErr}"`,
    });

    appSession.drain().catch(() => {});
    appSide.abort?.(new Error("end of check (c)"));
  }

  // -------------------------------------------------------------------------
  // (d) UNPROTECTED — a peer-to-peer object handed app-to-app, never
  //                   crossing a broker caretaker, is invisible to the
  //                   broker. Audit log gains no row from these calls.
  // -------------------------------------------------------------------------
  {
    // Two "app" peers with their own session, with no broker present.
    class AppInternalTool extends RpcTarget {
      public calls = 0;
      async run(label: string): Promise<string> {
        this.calls++;
        return `tool: ${label}`;
      }
    }
    class PeerApi extends RpcTarget {
      constructor(private readonly tool: AppInternalTool) {
        super();
      }
      getTool(): AppInternalTool {
        return this.tool;
      }
    }

    const tool = new AppInternalTool();
    const peerMain = new PeerApi(tool);

    const [sideX, sideY] = createMemoryTransportPair();
    const _serverSession = new RpcSession(sideY, peerMain);
    const clientSession = new RpcSession<{ getTool(): AppInternalTool }>(sideX);
    const remote = clientSession.getRemoteMain();
    const toolStub = await remote.getTool();
    const beforeAudits = totalAuditRows(db);
    const reply = await toolStub.run("peer-to-peer");
    const afterAudits = totalAuditRows(db);

    const ok = reply.includes("tool: peer-to-peer") && afterAudits === beforeAudits;
    results.push({
      name: "(d) UNPROTECTED — peer-to-peer reference is invisible to the broker",
      pass: ok,
      detail: ok
        ? `reply=${JSON.stringify(reply)} audit_delta=0`
        : `reply=${JSON.stringify(reply)} audit_delta=${afterAudits - beforeAudits} (expected 0)`,
    });

    clientSession.drain().catch(() => {});
    sideX.abort?.(new Error("end of check (d)"));
  }

  // -------------------------------------------------------------------------
  // (e) TAGGED — withTag() produces a severable child carrying an
  //     attribution label. The child appears in audit_events with its
  //     display_tag joined; severing it alone does NOT break the parent.
  // -------------------------------------------------------------------------
  {
    const caretaker = broker.mintCaretaker({
      subjectId: "stub-app",
      objectId: "stub-resource",
      interface: "stub.v1",
      target: resource,
      sessionId: "sess-e",
    });
    const parentCap = broker
      .listCapabilities()
      .filter((c) => c.subject_id === "stub-app")[0]!;

    const [appSide, platformSide] = createMemoryTransportPair();
    const _ps = new RpcSession(platformSide, caretaker);
    const appSession = new RpcSession<{ ping(l: string): Promise<string>; withTag(t: string): Promise<{ ping(l: string): Promise<string> }> }>(appSide);
    const stub = appSession.getRemoteMain();

    // Get a tagged child. The same call twice with the same tag should reuse
    // the same capability row.
    const taggedA = await stub.withTag("agent");
    const taggedB = await stub.withTag("agent");
    const taggedRows = db
      .prepare<[string, string], { c: number }>(
        `SELECT COUNT(*) AS c FROM capabilities WHERE parent_id = ? AND display_tag = ?`,
      )
      .get(parentCap.id, "agent")!;

    await taggedA.ping("hi from tagged");
    void taggedB; // suppress unused

    // Verify the audit row for the tagged call has the join showing display_tag.
    const tagRow = db
      .prepare<[], { display_tag: string | null; status: string }>(
        `SELECT c.display_tag, e.status
         FROM audit_events e
         LEFT JOIN capabilities c ON c.id = e.caretaker_id
         WHERE c.display_tag = 'agent' AND e.operation = 'ping'
         ORDER BY e.ts DESC LIMIT 1`,
      )
      .get();

    // Sever the tagged child; the untagged parent must still work.
    const childCap = db
      .prepare<[string, string], { id: string }>(
        `SELECT id FROM capabilities WHERE parent_id = ? AND display_tag = ?`,
      )
      .get(parentCap.id, "agent")!;
    broker.sever(childCap.id, "test");

    let taggedThrew = false;
    try { await taggedA.ping("after-sever"); } catch { taggedThrew = true; }

    // Untagged sibling on the parent should still work.
    let parentStillWorks = false;
    try { await stub.ping("parent-check"); parentStillWorks = true; } catch { /* ignore */ }

    const ok =
      taggedRows.c === 1 &&
      !!tagRow && tagRow.display_tag === "agent" && tagRow.status === "ok" &&
      taggedThrew && parentStillWorks;
    results.push({
      name: "(e) TAGGED — withTag mints a severable, cached, attribution-bearing child",
      pass: ok,
      detail: ok
        ? `cap_rows_for_(parent,tag)=${taggedRows.c} audit_tag=${tagRow?.display_tag} tagged_sever_didnt_break_parent=${parentStillWorks}`
        : `cap_rows=${taggedRows.c} audit_tag=${tagRow?.display_tag} taggedThrew=${taggedThrew} parentOk=${parentStillWorks}`,
    });

    appSession.drain().catch(() => {});
    appSide.abort?.(new Error("end of check (e)"));
  }

  return results;
}

function countAudit(broker: Broker, capabilityId: string): number {
  const row = broker.db
    .prepare<[string], { c: number }>(
      `SELECT COUNT(*) AS c FROM audit_events WHERE caretaker_id = ?`,
    )
    .get(capabilityId)!;
  return row.c;
}

function totalAuditRows(db: ReturnType<typeof openMemoryDb>): number {
  return db
    .prepare<[], { c: number }>(`SELECT COUNT(*) AS c FROM audit_events`)
    .get()!.c;
}

async function main(): Promise<void> {
  const results = await runChecks();
  let allPass = true;
  for (const r of results) {
    const tag = r.pass ? "PASS" : "FAIL";
    process.stdout.write(`[${tag}] ${r.name}\n        ${r.detail}\n`);
    if (!r.pass) allPass = false;
  }
  process.stdout.write(
    `\n${allPass ? "membrane invariants hold" : "MEMBRANE INVARIANT VIOLATED"}\n`,
  );
  process.exit(allPass ? 0 : 1);
}

main().catch((e) => {
  process.stderr.write(`membrane-check crashed: ${(e as Error).stack ?? e}\n`);
  process.exit(2);
});
