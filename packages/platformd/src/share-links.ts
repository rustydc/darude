/**
 * URL-based share links (Sandstorm-style sharing-by-URL).
 *
 * The URL itself is the capability. A token's row in the capabilities table
 * is what carries authority; the share_tokens row holds the URL suffix plus
 * usage metadata. When recipient visits /shared/<token>:
 *
 *   1. they log in (or are already logged in)
 *   2. we INSERT a CHILD capability row: subject = redeemer, object =
 *      instance, parent_id = the token's cap. The redeemer now has access
 *      through their own user-subject cap.
 *   3. redirect to /app/<instance>/
 *
 * Revocation is just the existing broker.sever():
 *   - sever a redemption's cap → that one user loses access
 *   - sever the token's parent cap → every redemption dies (transitive)
 *
 * Attenuation: the redemption's rights are inherited from the parent token;
 * re-sharing a redemption (future work) must check the new rights are a
 * subset of the redemption's rights.
 */

import { randomBytes } from "node:crypto";
import type { Db } from "./db.js";
import type { Broker } from "./broker.js";

export type ShareTokenRow = {
  token: string;
  capability_id: string;
  created_by: string;
  expires_at: number | null;
  max_uses: number | null;
  uses: number;
  created_at: number;
  revoked_at: number | null;
  allow_anonymous: number;
  allow_signup: number;
};

export type CreateShareLinkOpts = {
  db: Db;
  broker: Broker;
  creatorUserId: string;
  instanceId: string;
  permissions: string[];
  displayTag?: string;
  expiresInMs?: number;
  maxUses?: number;
  /** Logged-out visitors get an ephemeral anonymous user + session. */
  allowAnonymous?: boolean;
  /** Logged-out visitors are offered a signup form scoped to this link. */
  allowSignup?: boolean;
  now?: () => number;
};

export function createShareLink(opts: CreateShareLinkOpts): {
  token: string;
  capabilityId: string;
} {
  const now = (opts.now ?? Date.now)();
  const token = randomBytes(24).toString("base64url");
  const capabilityId = opts.broker.grantCapability({
    subjectId: opts.creatorUserId,
    objectId: opts.instanceId,
    interface: "http.route.v1",
    rights: opts.permissions,
    ...(opts.displayTag ? { displayTag: opts.displayTag } : {}),
  });
  opts.db
    .prepare(
      `INSERT INTO share_tokens (
        token, capability_id, created_by, expires_at, max_uses, uses, created_at, revoked_at,
        allow_anonymous, allow_signup
      ) VALUES (?, ?, ?, ?, ?, 0, ?, NULL, ?, ?)`,
    )
    .run(
      token,
      capabilityId,
      opts.creatorUserId,
      opts.expiresInMs ? now + opts.expiresInMs : null,
      opts.maxUses ?? null,
      now,
      opts.allowAnonymous ? 1 : 0,
      opts.allowSignup ? 1 : 0,
    );
  return { token, capabilityId };
}

export function findShareToken(db: Db, token: string): ShareTokenRow | null {
  const row = db
    .prepare<[string], ShareTokenRow>(`SELECT * FROM share_tokens WHERE token = ?`)
    .get(token);
  return row ?? null;
}

export type TokenStatus = "ok" | "revoked" | "expired" | "exhausted" | "unknown";

export function statusForToken(
  row: ShareTokenRow | null,
  now = Date.now(),
): TokenStatus {
  if (!row) return "unknown";
  if (row.revoked_at != null) return "revoked";
  if (row.expires_at != null && row.expires_at < now) return "expired";
  if (row.max_uses != null && row.uses >= row.max_uses) return "exhausted";
  return "ok";
}

/**
 * Redeem a share token for a user. Creates a child capability row whose
 * subject is the redeemer; severing the token's parent cap (or this child)
 * revokes access. Idempotent: redeeming twice with the same user yields
 * the same alive child cap (we look up first).
 */
export function redeemShareToken(opts: {
  db: Db;
  broker: Broker;
  token: string;
  userId: string;
  now?: () => number;
}): { ok: true; instanceId: string; capabilityId: string } | { ok: false; reason: TokenStatus } {
  const tokenRow = findShareToken(opts.db, opts.token);
  const status = statusForToken(tokenRow, (opts.now ?? Date.now)());
  if (!tokenRow || status !== "ok") return { ok: false, reason: status };

  const parentCap = opts.broker.getCapability(tokenRow.capability_id);
  if (!parentCap) return { ok: false, reason: "unknown" };
  // If the parent token cap is severed, the token is effectively dead.
  if (parentCap.revoked_at != null) return { ok: false, reason: "revoked" };

  // Self-redemption (the creator clicking their own link) just sends them
  // to the grain — they already have access; no need to create a child row.
  if (opts.userId === parentCap.subject_id) {
    return { ok: true, instanceId: parentCap.object_id, capabilityId: parentCap.id };
  }

  // Idempotent: if this user already redeemed (alive child cap exists), reuse it.
  const existing = opts.db
    .prepare<[string, string, string], { id: string }>(
      `SELECT id FROM capabilities
       WHERE subject_id = ? AND object_id = ? AND parent_id = ?
         AND revoked_at IS NULL
       ORDER BY created_at DESC LIMIT 1`,
    )
    .get(opts.userId, parentCap.object_id, parentCap.id);
  let capabilityId: string;
  if (existing) {
    capabilityId = existing.id;
  } else {
    const rights = JSON.parse(parentCap.rights_json) as string[];
    capabilityId = opts.broker.grantCapability({
      subjectId: opts.userId,
      objectId: parentCap.object_id,
      interface: parentCap.interface,
      rights,
      parentId: parentCap.id,
    });
    opts.db
      .prepare(`UPDATE share_tokens SET uses = uses + 1 WHERE token = ?`)
      .run(opts.token);
  }
  return { ok: true, instanceId: parentCap.object_id, capabilityId };
}

/**
 * Revoke a link (and transitively every redemption beneath it).
 * Marks share_tokens.revoked_at AND severs the token's parent cap, which
 * via isSevered's parent-chain walk takes every redemption down with it.
 */
export function revokeShareLink(opts: {
  db: Db;
  broker: Broker;
  token: string;
  by: string;
  now?: () => number;
}): boolean {
  const row = findShareToken(opts.db, opts.token);
  if (!row) return false;
  const now = (opts.now ?? Date.now)();
  opts.db.prepare(`UPDATE share_tokens SET revoked_at = ? WHERE token = ?`).run(now, opts.token);
  opts.broker.sever(row.capability_id, `share-link revoked by ${opts.by}`);
  return true;
}

/** All share links created by a given user, with derived status. */
export function listShareLinksByCreator(
  db: Db,
  userId: string,
  now = Date.now(),
): Array<ShareTokenRow & { status: TokenStatus; instance_id: string; display_tag: string | null; rights_json: string }> {
  const rows = db
    .prepare<[string], ShareTokenRow & { object_id: string; display_tag: string | null; rights_json: string }>(
      `SELECT t.*, c.object_id, c.display_tag, c.rights_json
       FROM share_tokens t JOIN capabilities c ON c.id = t.capability_id
       WHERE t.created_by = ? ORDER BY t.created_at DESC`,
    )
    .all(userId);
  return rows.map((r) => ({
    ...r,
    instance_id: r.object_id,
    status: statusForToken(r, now),
  }));
}
