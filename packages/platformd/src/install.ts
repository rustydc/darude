/**
 * Install + wire flow for the MVP.
 *
 * Install-from-Git is deferred (it is arbitrary code execution and needs its
 * own sandbox), so installs are from a local workspace directory. The flow:
 *
 *   1. readManifest(dir): parse aistorm.app.yaml into a Manifest.
 *   2. installApp(dir): write app_packages + app_instances rows; create the
 *      instance's run + state dirs on disk.
 *   3. wireApp(...): for each `requires:` entry, write a capabilities row
 *      with subject = this instance, object = the chosen provider instance
 *      (or the platform-egress object for net.egress). This is the durable
 *      bootstrap-grant record.
 *
 * What this MVP does not do: any consent UI flow for dynamic introductions,
 * version checks, signed manifests, or `app.spawn.v1`. All of those are
 * deferred milestones.
 */

import { randomUUID, randomBytes } from "node:crypto";
import { readFileSync, mkdirSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { parse as parseYaml } from "yaml";
import { validateManifest, type Manifest } from "@aistorm/runtime";
import type { Db } from "./db.js";

export type InstalledPackage = {
  packageId: string;
  manifest: Manifest;
  /** Absolute path on host. */
  appDir: string;
  /** Path relative to workspace root (matches sandbox.appDir). */
  appDirRel: string;
};

export type InstalledInstance = {
  instanceId: string;
  packageId: string;
  manifest: Manifest;
  appDirRel: string;
  appDirAbs: string;
  stateDir: string;
  runDir: string;
};

export function readManifest(appDir: string): Manifest {
  const raw = readFileSync(join(appDir, "aistorm.app.yaml"), "utf8");
  const parsed = parseYaml(raw) as unknown;
  return validateManifest(parsed);
}

/** Reduce a manifest id to characters safe in a hostname. */
function slugifyAppId(id: string): string {
  return id.toLowerCase().replace(/[^a-z0-9-]+/g, "-").replace(/^-+|-+$/g, "") || "app";
}

export function installApp(opts: {
  db: Db;
  workspaceRoot: string;
  /** Absolute path to the app's directory. Must be inside workspaceRoot. */
  appDir: string;
  now?: () => number;
}): InstalledPackage {
  const now = (opts.now ?? Date.now)();
  const manifest = readManifest(opts.appDir);
  const absoluteAppDir = resolve(opts.appDir);
  const appDirRel = relative(opts.workspaceRoot, absoluteAppDir);
  if (appDirRel.startsWith("..")) {
    throw new Error(`installApp: app dir ${absoluteAppDir} is not inside workspace`);
  }
  const packageId = randomUUID();
  opts.db
    .prepare(
      `INSERT INTO app_packages (id, source_url, source_ref, resolved_commit, manifest_json, created_at)
       VALUES (?, ?, ?, ?, ?, ?)`,
    )
    .run(packageId, `file://${absoluteAppDir}`, "local", "local", JSON.stringify(manifest), now);
  return { packageId, manifest, appDir: absoluteAppDir, appDirRel };
}

export function createInstance(opts: {
  db: Db;
  pkg: InstalledPackage;
  dataDir: string;
  name?: string;
  now?: () => number;
}): InstalledInstance {
  const now = (opts.now ?? Date.now)();
  const instanceId = randomUUID();
  const stateDir = join(opts.dataDir, "instances", instanceId, "state");
  const runDir = join(opts.dataDir, "instances", instanceId, "run");
  mkdirSync(stateDir, { recursive: true });
  mkdirSync(runDir, { recursive: true });

  const name = opts.name ?? opts.pkg.manifest.id;
  const routePath = `/app/${instanceId}/`;
  // Only grains with HTTP routes get a hostname slug. Background apps
  // (provider, enforcer) don't need one.
  const hasHttp = (opts.pkg.manifest.routes ?? []).some((r) => r.type === "http");
  const slug = hasHttp
    ? `${slugifyAppId(opts.pkg.manifest.id)}-${randomBytes(4).toString("hex")}`
    : null;
  opts.db
    .prepare(
      `INSERT INTO app_instances
        (id, package_id, name, state_path, route_path, status, created_at, route_host)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?)`,
    )
    .run(instanceId, opts.pkg.packageId, name, stateDir, routePath, "installed", now, slug);
  opts.db
    .prepare(
      `INSERT INTO objects (id, type, name, metadata_json, created_at) VALUES (?, ?, ?, ?, ?)`,
    )
    .run(instanceId, "app_instance", name, JSON.stringify({ packageId: opts.pkg.packageId }), now);

  return {
    instanceId,
    packageId: opts.pkg.packageId,
    manifest: opts.pkg.manifest,
    appDirRel: opts.pkg.appDirRel,
    appDirAbs: opts.pkg.appDir,
    stateDir,
    runDir,
  };
}

/** Bind a single secret value to an instance's env var. Stored in secrets
 *  table with name = `<instance>:<env>`. */
export function setInstanceSecret(opts: {
  db: Db;
  instanceId: string;
  env: string;
  kind: string;
  value: string;
  now?: () => number;
}): void {
  const id = randomUUID();
  const now = (opts.now ?? Date.now)();
  // For the MVP we store the value as plain bytes. See the secret-sealing
  // open item in docs/plan.md.
  const existing = opts.db
    .prepare<[string], { id: string }>(`SELECT id FROM secrets WHERE name = ?`)
    .get(`${opts.instanceId}:${opts.env}`);
  if (existing) {
    opts.db
      .prepare(`UPDATE secrets SET encrypted_value = ?, kind = ? WHERE id = ?`)
      .run(Buffer.from(opts.value, "utf8"), opts.kind, existing.id);
  } else {
    opts.db
      .prepare(
        `INSERT INTO secrets (id, name, kind, encrypted_value, created_at)
         VALUES (?, ?, ?, ?, ?)`,
      )
      .run(id, `${opts.instanceId}:${opts.env}`, opts.kind, Buffer.from(opts.value, "utf8"), now);
  }
}

export function readInstanceSecrets(db: Db, instanceId: string): Record<string, string> {
  const rows = db
    .prepare<[string], { name: string; encrypted_value: Buffer }>(
      `SELECT name, encrypted_value FROM secrets WHERE name LIKE ? || ':%'`,
    )
    .all(instanceId);
  const out: Record<string, string> = {};
  for (const r of rows) {
    const env = r.name.slice(instanceId.length + 1);
    out[env] = Buffer.from(r.encrypted_value).toString("utf8");
  }
  return out;
}
