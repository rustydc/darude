/**
 * User + grain ownership helpers.
 *
 * A user is a row in the unified `objects` table (type='user') with a
 * matching row in `users`. Capabilities reference users by their object id,
 * so a sharing grant looks exactly like an app-to-app grant:
 *   subject = user:<uuid>, object = instance:<uuid>, interface = http.route.v1.
 */

import { randomUUID, createHash } from "node:crypto";
import type { Db } from "./db.js";
import { hashPassword } from "./auth.js";
import { installApp, createInstance, type InstalledPackage } from "./install.js";
import type { Broker } from "./broker.js";
import { join } from "node:path";

export type UserRow = {
  id: string;
  handle: string;
  display_name: string;
  is_admin: number;
  is_anonymous: number;
  created_at: number;
};

export async function createUser(opts: {
  db: Db;
  handle: string;
  displayName: string;
  password: string;
  isAdmin: boolean;
  now?: () => number;
}): Promise<UserRow> {
  const now = (opts.now ?? Date.now)();
  const id = randomUUID();
  const handle = opts.handle.trim().toLowerCase();
  if (!/^[a-z0-9_-]{2,32}$/.test(handle)) {
    throw new Error("handle must be 2-32 chars of [a-z0-9_-]");
  }
  if (opts.password.length < 8) {
    throw new Error("password must be at least 8 characters");
  }
  const existing = opts.db
    .prepare<[string], { c: number }>(`SELECT COUNT(*) AS c FROM users WHERE handle = ?`)
    .get(handle)!;
  if (existing.c > 0) throw new Error(`handle ${handle} is taken`);

  const tx = opts.db.transaction(() => {
    opts.db
      .prepare(
        `INSERT INTO objects (id, type, name, metadata_json, created_at) VALUES (?, 'user', ?, '{}', ?)`,
      )
      .run(id, opts.displayName, now);
    opts.db
      .prepare(
        `INSERT INTO users (id, handle, display_name, is_admin, created_at) VALUES (?, ?, ?, ?, ?)`,
      )
      .run(id, handle, opts.displayName, opts.isAdmin ? 1 : 0, now);
  });
  tx();

  const hashed = await hashPassword(opts.password);
  opts.db
    .prepare(
      `INSERT INTO user_credentials (user_id, kind, identifier, secret_blob, created_at)
       VALUES (?, 'password', '', ?, ?)`,
    )
    .run(id, hashed, now);

  return {
    id,
    handle,
    display_name: opts.displayName,
    is_admin: opts.isAdmin ? 1 : 0,
    is_anonymous: 0,
    created_at: now,
  };
}

/**
 * Create an ephemeral anonymous user — no creds, no admin. Used when a
 * logged-out visitor redeems a share link marked allow_anonymous. The
 * handle is a random opaque suffix; the display name is "Anonymous".
 * The audit log and capability table treat anonymous users uniformly
 * with real ones, so attribution chains render normally
 * ("Anonymous → review → call").
 */
export function createAnonymousUser(opts: {
  db: Db;
  now?: () => number;
}): UserRow {
  const now = (opts.now ?? Date.now)();
  const id = randomUUID();
  // Use a base32-ish random suffix for the handle so it stays URL-safe
  // and distinct.
  const handle = "anon-" + randomUUID().slice(0, 12).replace(/-/g, "");
  const tx = opts.db.transaction(() => {
    opts.db
      .prepare(
        `INSERT INTO objects (id, type, name, metadata_json, created_at) VALUES (?, 'user', ?, '{"anonymous":true}', ?)`,
      )
      .run(id, "Anonymous", now);
    opts.db
      .prepare(
        `INSERT INTO users (id, handle, display_name, is_admin, is_anonymous, created_at) VALUES (?, ?, ?, 0, 1, ?)`,
      )
      .run(id, handle, "Anonymous", now);
  });
  tx();
  return {
    id,
    handle,
    display_name: "Anonymous",
    is_admin: 0,
    is_anonymous: 1,
    created_at: now,
  };
}

export function getUserByHandle(db: Db, handle: string): UserRow | null {
  const row = db
    .prepare<[string], UserRow>(`SELECT * FROM users WHERE handle = ?`)
    .get(handle.trim().toLowerCase());
  return row ?? null;
}

export function getUserById(db: Db, id: string): UserRow | null {
  return (
    db.prepare<[string], UserRow>(`SELECT * FROM users WHERE id = ?`).get(id) ?? null
  );
}

export function getPasswordHash(db: Db, userId: string): string | null {
  const row = db
    .prepare<[string], { secret_blob: string | null }>(
      `SELECT secret_blob FROM user_credentials WHERE user_id = ? AND kind = 'password'`,
    )
    .get(userId);
  return row?.secret_blob ?? null;
}

export function listUsers(db: Db): UserRow[] {
  return db.prepare<[], UserRow>(`SELECT * FROM users ORDER BY created_at ASC`).all();
}

/** Set ownership of an instance. Replaces any existing row for that instance. */
export function setOwner(db: Db, instanceId: string, userId: string, now = Date.now()): void {
  db.prepare(`DELETE FROM instance_owners WHERE instance_id = ?`).run(instanceId);
  db.prepare(
    `INSERT INTO instance_owners (instance_id, user_id, created_at) VALUES (?, ?, ?)`,
  ).run(instanceId, userId, now);
}

export function getOwner(db: Db, instanceId: string): string | null {
  const row = db
    .prepare<[string], { user_id: string }>(
      `SELECT user_id FROM instance_owners WHERE instance_id = ?`,
    )
    .get(instanceId);
  return row?.user_id ?? null;
}

export function listInstancesForUser(
  db: Db,
  userId: string,
): { instanceId: string; role: "owner" | "shared" }[] {
  const owned = db
    .prepare<[string], { instance_id: string }>(
      `SELECT instance_id FROM instance_owners WHERE user_id = ?`,
    )
    .all(userId)
    .map((r) => ({ instanceId: r.instance_id, role: "owner" as const }));
  // Shared: capabilities row where subject is this user and interface is
  // http.route.v1 (and not revoked).
  const shared = db
    .prepare<[string], { object_id: string }>(
      `SELECT object_id FROM capabilities
       WHERE subject_id = ? AND interface = 'http.route.v1' AND revoked_at IS NULL`,
    )
    .all(userId)
    .map((r) => ({ instanceId: r.object_id, role: "shared" as const }));
  return [...owned, ...shared];
}

/**
 * Compute a per-instance opaque user id. Two instances cannot collude to
 * track that the same user accessed both — exactly Sandstorm's unlinkability
 * property. Derived from a server salt + instance id + user id.
 */
export function computeAppUserId(serverSalt: string, instanceId: string, userId: string): string {
  return createHash("sha256")
    .update("aistorm-app-user-id")
    .update("\0")
    .update(serverSalt)
    .update("\0")
    .update(instanceId)
    .update("\0")
    .update(userId)
    .digest("base64url")
    .slice(0, 22);
}

/**
 * Create a per-user chat instance, wire it to the platform-shared enforcer,
 * and record ownership. Returns the new instance id.
 */
export function provisionUserChat(opts: {
  db: Db;
  broker: Broker;
  workspaceRoot: string;
  dataDir: string;
  userId: string;
  enforcerInstanceId: string;
}): string {
  // Reuse the existing chat package row if any.
  const existing = opts.db
    .prepare<[string], { id: string; manifest_json: string }>(
      `SELECT id, manifest_json FROM app_packages
       WHERE manifest_json LIKE ?
       ORDER BY created_at DESC LIMIT 1`,
    )
    .get(`%"id":"basic-chat"%`);
  let pkg: InstalledPackage;
  if (existing) {
    pkg = {
      packageId: existing.id,
      manifest: JSON.parse(existing.manifest_json),
      appDir: join(opts.workspaceRoot, "apps/basic-chat"),
      appDirRel: "apps/basic-chat",
    };
  } else {
    pkg = installApp({
      db: opts.db,
      workspaceRoot: opts.workspaceRoot,
      appDir: join(opts.workspaceRoot, "apps/basic-chat"),
    });
  }
  const inst = createInstance({ db: opts.db, pkg, dataDir: opts.dataDir });
  setOwner(opts.db, inst.instanceId, opts.userId);
  opts.broker.grantCapability({
    subjectId: inst.instanceId,
    objectId: opts.enforcerInstanceId,
    interface: "llm.chat.v1",
    logical: "llm",
  });
  return inst.instanceId;
}
