/**
 * First-run seeding for the MVP demo, multi-user variant.
 *
 * On a fresh DB, install the two SHARED apps — provider + enforcer — as
 * platform-owned infrastructure. Chat is per-user and is provisioned at
 * signup time (see users.provisionUserChat).
 *
 * Idempotent: a no-op once the shared infrastructure exists.
 */

import { join } from "node:path";
import type { Db } from "./db.js";
import type { Broker } from "./broker.js";
import { installApp, createInstance, setInstanceSecret } from "./install.js";

export type SeedResult = {
  seeded: boolean;
  provider?: string;
  enforcer?: string;
};

export function seedSharedInfrastructure(opts: {
  db: Db;
  broker: Broker;
  workspaceRoot: string;
  dataDir: string;
}): SeedResult {
  const count = opts.db
    .prepare<[], { c: number }>(`SELECT COUNT(*) AS c FROM app_instances`)
    .get()!.c;
  if (count > 0) return { seeded: false };

  const provPkg = installApp({
    db: opts.db,
    workspaceRoot: opts.workspaceRoot,
    appDir: join(opts.workspaceRoot, "apps/llm-openai-provider"),
  });
  const enfPkg = installApp({
    db: opts.db,
    workspaceRoot: opts.workspaceRoot,
    appDir: join(opts.workspaceRoot, "apps/llm-enforcer"),
  });

  const provider = createInstance({ db: opts.db, pkg: provPkg, dataDir: opts.dataDir });
  const enforcer = createInstance({ db: opts.db, pkg: enfPkg, dataDir: opts.dataDir });

  opts.broker.grantCapability({
    subjectId: provider.instanceId,
    objectId: "platform.egress",
    interface: "egress",
    logical: "net",
  });
  opts.broker.grantCapability({
    subjectId: enforcer.instanceId,
    objectId: provider.instanceId,
    interface: "llm.chat.v1",
    logical: "llm",
  });

  const openaiKey = process.env["AISTORM_OPENAI_KEY"] ?? process.env["OPENAI_API_KEY"];
  if (openaiKey) {
    setInstanceSecret({
      db: opts.db,
      instanceId: provider.instanceId,
      env: "OPENAI_API_KEY",
      kind: "openai_key",
      value: openaiKey,
    });
  }
  if (process.env["AISTORM_FAKE_OPENAI"] === "1") {
    setInstanceSecret({
      db: opts.db,
      instanceId: provider.instanceId,
      env: "AISTORM_FAKE_OPENAI",
      kind: "flag",
      value: "1",
    });
  }

  return {
    seeded: true,
    provider: provider.instanceId,
    enforcer: enforcer.instanceId,
  };
}

/** Find the platform-shared enforcer instance id, or null if not seeded. */
export function findEnforcerInstance(db: Db): string | null {
  const row = db
    .prepare<[], { id: string }>(
      `SELECT i.id FROM app_instances i
       JOIN app_packages p ON p.id = i.package_id
       WHERE p.manifest_json LIKE '%"id":"llm-enforcer"%'
       ORDER BY i.created_at ASC LIMIT 1`,
    )
    .get();
  return row?.id ?? null;
}
