/**
 * The broker is a membrane.
 *
 * It does not check permissions on every call. It is a set of platform-owned
 * caretaker objects through which every capability is vended. Holding a
 * caretaker reference *is* holding the capability — there is no separate
 * grant record to consult at call time. Caretakers are platform-side objects;
 * an app holds only a remote reference into the membrane, so the sever check
 * and the audit log run in trusted code the app cannot tamper with.
 *
 * Invariant: the broker protects exactly the capabilities it granted. A
 * capability is broker-protected iff a broker-minted caretaker is somewhere
 * in its reference chain. Corollaries:
 *
 *   - The membrane is transitive: any reference crossing a broker caretaker
 *     (argument, return value, or nested inside either) comes out still
 *     wrapped. Apps never hold a resource reference without the broker's
 *     caretaker beneath it.
 *   - Severing a caretaker therefore cuts the entire delegation subtree
 *     beneath it, at any depth, and every call to a real resource is audited.
 *
 * One layer split is essential to get right:
 *
 *   - `capabilities` table rows are DURABLE bootstrap-grant records, written
 *     at install/wire time (or when a runtime delegation mints a child via
 *     transitive wrapping). They survive platformd restarts.
 *   - Caretaker objects are LIVE session-time embodiments. On every Cap'n
 *     Web session start, the broker creates fresh caretakers bound to the
 *     existing capability rows; references are session-scoped, but grants
 *     are not.
 */

import { randomUUID } from "node:crypto";
import { RpcTarget } from "capnweb";
import type { Db, CapabilityRow } from "./db.js";

export type GrantParams = {
  subjectId: string;
  objectId: string;
  interface: string;
  rights?: string[];
  parentId?: string;
  logical?: string;
  /** Human-readable label attached to this delegation hop. The audit log
   *  shows it inline; the shell UI joins parent chains to render the full
   *  attribution path. Severable independently of the parent. */
  displayTag?: string | null;
};

export type CaretakerParams = {
  capabilityId: string;
  /** The live reference being wrapped (raw impl, remote stub, or another caretaker). */
  target: unknown;
  /** Session this caretaker is being handed to (for audit). */
  sessionId?: string | null;
};

export type MintParams = GrantParams & {
  target: unknown;
  sessionId?: string | null;
};

export type AuditInput = {
  caretakerId: string;
  subjectId: string;
  sessionId?: string | null;
  interface?: string | null;
  operation: string;
  model?: string | null;
  inputTokens?: number | null;
  outputTokens?: number | null;
  status: "ok" | "error" | "revoked";
  error?: string | null;
};

export type CaretakerContext = {
  capabilityId: string;
  subjectId: string;
  interface: string;
  target: unknown;
  sessionId: string | null;
  /** From the capability row's display_tag. Caretakers include it in their
   *  audit emissions; the shell UI renders it next to the subject name. */
  displayTag: string | null;
};

export type CaretakerFactory = (broker: Broker, ctx: CaretakerContext) => RpcTarget;

export class CapabilityRevokedError extends Error {
  override readonly name = "CapabilityRevokedError";
  constructor(public readonly capabilityId: string) {
    super(`capability ${capabilityId} has been revoked`);
  }
}

export class Broker {
  private readonly factories = new Map<string, CaretakerFactory>();
  private readonly severed = new Set<string>();
  private readonly parentOf = new Map<string, string>();
  private readonly listeners = new Set<(event: BrokerEvent) => void>();

  constructor(
    public readonly db: Db,
    private readonly now: () => number = () => Date.now(),
  ) {
    this.rehydrateFromDb();
  }

  registerInterface(iface: string, factory: CaretakerFactory): void {
    if (this.factories.has(iface)) {
      throw new Error(`broker: interface already registered: ${iface}`);
    }
    this.factories.set(iface, factory);
  }

  /**
   * Write a durable capability row. Used by install/wire and by transitive
   * delegation. Returns the new capability id.
   */
  grantCapability(params: GrantParams): string {
    const id = randomUUID();
    const createdAt = this.now();
    this.db
      .prepare(
        `INSERT INTO capabilities (
          id, subject_id, object_id, interface, rights_json,
          parent_id, logical, display_tag, created_at, expires_at, revoked_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL)`,
      )
      .run(
        id,
        params.subjectId,
        params.objectId,
        params.interface,
        JSON.stringify(params.rights ?? []),
        params.parentId ?? null,
        params.logical ?? null,
        params.displayTag ?? null,
        createdAt,
      );
    if (params.parentId) this.parentOf.set(id, params.parentId);
    this.emit({
      kind: "mint",
      capabilityId: id,
      subjectId: params.subjectId,
      interface: params.interface,
    });
    return id;
  }

  /**
   * Find or create a tagged child capability under `parentCapId`. Tagged
   * children let callers attribute calls ("alice [agent]"), and are
   * severable independently of the parent. We cache by (parent, tag) so
   * the chat app's per-user tagging doesn't spam the DB.
   */
  findOrCreateTaggedChild(params: {
    parentCapId: string;
    tag: string;
    subjectId: string;
    objectId: string;
    interface: string;
  }): string {
    const existing = this.db
      .prepare<[string, string], { id: string; revoked_at: number | null }>(
        `SELECT id, revoked_at FROM capabilities
         WHERE parent_id = ? AND display_tag = ?
         ORDER BY created_at DESC LIMIT 1`,
      )
      .get(params.parentCapId, params.tag);
    if (existing && existing.revoked_at === null) return existing.id;
    return this.grantCapability({
      subjectId: params.subjectId,
      objectId: params.objectId,
      interface: params.interface,
      parentId: params.parentCapId,
      displayTag: params.tag,
    });
  }

  /**
   * Create the live caretaker object for an existing capability row, bound
   * to the given target reference and session.
   */
  createCaretaker(params: CaretakerParams): RpcTarget {
    const row = this.getCapability(params.capabilityId);
    if (!row) throw new Error(`broker: no such capability: ${params.capabilityId}`);
    const factory = this.factories.get(row.interface);
    if (!factory) {
      throw new Error(`broker: no caretaker factory for interface ${row.interface}`);
    }
    return factory(this, {
      capabilityId: row.id,
      subjectId: row.subject_id,
      interface: row.interface,
      target: params.target,
      sessionId: params.sessionId ?? null,
      displayTag: row.display_tag,
    });
  }

  /** Grant + create in one call. Used by the de-risking check and by
   *  caretaker classes when transitively wrapping return values. */
  mintCaretaker(params: MintParams): RpcTarget {
    const id = this.grantCapability(params);
    return this.createCaretaker({
      capabilityId: id,
      target: params.target,
      sessionId: params.sessionId ?? null,
    });
  }

  /**
   * Sever a caretaker. Subsequent invocations of this caretaker, and any
   * caretaker descended from it via delegation, throw CapabilityRevoked.
   * Descendants are not marked individually; isSevered walks the parent chain.
   */
  sever(capabilityId: string, reason = "user"): void {
    if (this.severed.has(capabilityId)) return;
    this.severed.add(capabilityId);
    this.db
      .prepare(`UPDATE capabilities SET revoked_at = ? WHERE id = ?`)
      .run(this.now(), capabilityId);
    this.emit({ kind: "sever", capabilityId, reason });
  }

  isSevered(capabilityId: string): boolean {
    let cur: string | undefined = capabilityId;
    while (cur) {
      if (this.severed.has(cur)) return true;
      cur = this.parentOf.get(cur);
    }
    return false;
  }

  audit(input: AuditInput): void {
    const id = randomUUID();
    this.db
      .prepare(
        `INSERT INTO audit_events (
          id, ts, caretaker_id, subject_id, session_id, interface,
          operation, model, input_tokens, output_tokens, status, error
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      )
      .run(
        id,
        this.now(),
        input.caretakerId,
        input.subjectId,
        input.sessionId ?? null,
        input.interface ?? null,
        input.operation,
        input.model ?? null,
        input.inputTokens ?? null,
        input.outputTokens ?? null,
        input.status,
        input.error ?? null,
      );
    this.emit({
      kind: "audit",
      caretakerId: input.caretakerId,
      operation: input.operation,
      status: input.status,
    });
  }

  getCapability(capabilityId: string): CapabilityRow | null {
    const row = this.db
      .prepare<[string], CapabilityRow>(`SELECT * FROM capabilities WHERE id = ?`)
      .get(capabilityId);
    return row ?? null;
  }

  listCapabilities(): CapabilityRow[] {
    return this.db
      .prepare<[], CapabilityRow>(`SELECT * FROM capabilities ORDER BY created_at DESC`)
      .all();
  }

  listCapabilitiesForSubject(subjectId: string): CapabilityRow[] {
    return this.db
      .prepare<[string], CapabilityRow>(
        `SELECT * FROM capabilities
         WHERE subject_id = ? AND parent_id IS NULL AND revoked_at IS NULL
         ORDER BY created_at ASC`,
      )
      .all(subjectId);
  }

  onEvent(listener: (event: BrokerEvent) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  private emit(event: BrokerEvent): void {
    for (const l of this.listeners) {
      try {
        l(event);
      } catch {
        /* listener errors do not affect the broker */
      }
    }
  }

  private rehydrateFromDb(): void {
    const rows = this.db
      .prepare<[], CapabilityRow>(`SELECT id, parent_id, revoked_at FROM capabilities`)
      .all();
    for (const r of rows) {
      if (r.parent_id) this.parentOf.set(r.id, r.parent_id);
      if (r.revoked_at != null) this.severed.add(r.id);
    }
  }
}

export type BrokerEvent =
  | { kind: "mint"; capabilityId: string; subjectId: string; interface: string }
  | { kind: "sever"; capabilityId: string; reason: string }
  | { kind: "audit"; caretakerId: string; operation: string; status: string };
