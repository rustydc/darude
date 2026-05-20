/**
 * Shell auth: passwords (scrypt), cookie sessions, single-use setup tokens.
 *
 * The shell owns all of this. Apps never see credentials. Per-request user
 * identity reaches apps as HTTP headers injected by the /app reverse proxy
 * (see server.ts), exactly like Sandstorm's grain proxy.
 *
 * Hashing: Node's built-in scrypt. Stored as `scrypt$N$r$p$saltHex$hashHex`.
 *
 * Sessions: random 32-byte token is the cookie value AND the session row id.
 * A production deployment would store sha256(token) so a DB read does not
 * hand over live sessions; noted in docs/plan.md.
 */

import { randomBytes, scrypt, timingSafeEqual } from "node:crypto";
import { promisify } from "node:util";
import type { Db } from "./db.js";

const scryptAsync = promisify(scrypt) as (
  password: string | Buffer,
  salt: Buffer,
  keylen: number,
  options: { N: number; r: number; p: number; maxmem?: number },
) => Promise<Buffer>;

const SCRYPT_N = 1 << 15; // 32768
const SCRYPT_R = 8;
const SCRYPT_P = 1;
const SCRYPT_KEYLEN = 32;
const SCRYPT_MAXMEM = 64 * 1024 * 1024;

/** Returns a string we can store in user_credentials.secret_blob. */
export async function hashPassword(password: string): Promise<string> {
  const salt = randomBytes(16);
  const hash = await scryptAsync(password, salt, SCRYPT_KEYLEN, {
    N: SCRYPT_N,
    r: SCRYPT_R,
    p: SCRYPT_P,
    maxmem: SCRYPT_MAXMEM,
  });
  return `scrypt$${SCRYPT_N}$${SCRYPT_R}$${SCRYPT_P}$${salt.toString("hex")}$${hash.toString("hex")}`;
}

export async function verifyPassword(password: string, encoded: string): Promise<boolean> {
  const parts = encoded.split("$");
  if (parts.length !== 6 || parts[0] !== "scrypt") return false;
  const N = Number(parts[1]);
  const r = Number(parts[2]);
  const p = Number(parts[3]);
  const salt = Buffer.from(parts[4]!, "hex");
  const expected = Buffer.from(parts[5]!, "hex");
  const actual = await scryptAsync(password, salt, expected.length, {
    N,
    r,
    p,
    maxmem: SCRYPT_MAXMEM,
  });
  if (actual.length !== expected.length) return false;
  return timingSafeEqual(actual, expected);
}

export type SessionRow = {
  id: string;
  user_id: string;
  created_at: number;
  last_used_at: number;
  expires_at: number;
  user_agent: string | null;
};

const SESSION_TTL_MS = 7 * 24 * 60 * 60 * 1000;

export function createSession(
  db: Db,
  userId: string,
  userAgent: string | null,
  now = Date.now(),
): { token: string; row: SessionRow } {
  const token = randomBytes(32).toString("base64url");
  const expires = now + SESSION_TTL_MS;
  db.prepare(
    `INSERT INTO sessions (id, user_id, created_at, last_used_at, expires_at, user_agent)
     VALUES (?, ?, ?, ?, ?, ?)`,
  ).run(token, userId, now, now, expires, userAgent);
  return {
    token,
    row: {
      id: token,
      user_id: userId,
      created_at: now,
      last_used_at: now,
      expires_at: expires,
      user_agent: userAgent,
    },
  };
}

export function findSession(db: Db, token: string, now = Date.now()): SessionRow | null {
  const row = db
    .prepare<[string], SessionRow>(`SELECT * FROM sessions WHERE id = ?`)
    .get(token);
  if (!row) return null;
  if (row.expires_at < now) {
    db.prepare(`DELETE FROM sessions WHERE id = ?`).run(token);
    return null;
  }
  db.prepare(`UPDATE sessions SET last_used_at = ? WHERE id = ?`).run(now, token);
  return row;
}

export function deleteSession(db: Db, token: string): void {
  db.prepare(`DELETE FROM sessions WHERE id = ?`).run(token);
}

/**
 * Single-use setup token. Generated when there is no admin user yet.
 * Printed to platformd's stdout; the operator visits the URL to create
 * the first admin.
 */
export function ensureSetupToken(db: Db, now = Date.now()): string | null {
  const adminCount = db
    .prepare<[], { c: number }>(`SELECT COUNT(*) AS c FROM users WHERE is_admin = 1`)
    .get()!.c;
  if (adminCount > 0) return null;
  // Reuse an existing unused token if still valid.
  const existing = db
    .prepare<[], { token: string; expires_at: number; used_at: number | null }>(
      `SELECT token, expires_at, used_at FROM setup_tokens ORDER BY created_at DESC LIMIT 1`,
    )
    .get();
  if (existing && existing.used_at === null && existing.expires_at > now) {
    return existing.token;
  }
  const token = randomBytes(24).toString("base64url");
  const expires = now + 24 * 60 * 60 * 1000;
  db.prepare(
    `INSERT INTO setup_tokens (token, created_at, expires_at, used_at) VALUES (?, ?, ?, NULL)`,
  ).run(token, now, expires);
  return token;
}

export function consumeSetupToken(db: Db, token: string, now = Date.now()): boolean {
  const row = db
    .prepare<[string], { token: string; expires_at: number; used_at: number | null }>(
      `SELECT token, expires_at, used_at FROM setup_tokens WHERE token = ?`,
    )
    .get(token);
  if (!row || row.used_at !== null || row.expires_at < now) return false;
  db.prepare(`UPDATE setup_tokens SET used_at = ? WHERE token = ?`).run(now, token);
  return true;
}

/**
 * Parse a Cookie header into a map. We only care about our session cookie.
 */
export function parseCookies(header: string | undefined): Record<string, string> {
  const out: Record<string, string> = {};
  if (!header) return out;
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq < 0) continue;
    const k = part.slice(0, eq).trim();
    const v = part.slice(eq + 1).trim();
    if (k) out[k] = decodeURIComponent(v);
  }
  return out;
}

export const SESSION_COOKIE_NAME = "aistorm_session";
export const TAB_COOKIE_NAME = "aistorm_tab";
