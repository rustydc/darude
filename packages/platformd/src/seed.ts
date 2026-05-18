/**
 * First-run seeding for the MVP demo.
 *
 * If the control DB has no app instances, install the three MVP apps from
 * the workspace `apps/` directory, wire them in the expected chain
 * (chat -> enforcer -> provider), and bind the OpenAI key for the provider
 * if AISTORM_OPENAI_KEY is present in platformd's env.
 *
 * Idempotent: a no-op once instances exist.
 */

import { join } from "node:path";
import type { Db } from "./db.js";
import type { Broker } from "./broker.js";
import { installApp, createInstance, setInstanceSecret } from "./install.js";

export function seedIfEmpty(opts: {
  db: Db;
  broker: Broker;
  workspaceRoot: string;
  dataDir: string;
}): { seeded: boolean; instances: Record<string, string> } {
  const count = opts.db
    .prepare<[], { c: number }>(`SELECT COUNT(*) AS c FROM app_instances`)
    .get()!.c;
  if (count > 0) return { seeded: false, instances: {} };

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
  const chatPkg = installApp({
    db: opts.db,
    workspaceRoot: opts.workspaceRoot,
    appDir: join(opts.workspaceRoot, "apps/basic-chat"),
  });

  const provider = createInstance({ db: opts.db, pkg: provPkg, dataDir: opts.dataDir });
  const enforcer = createInstance({ db: opts.db, pkg: enfPkg, dataDir: opts.dataDir });
  const chat = createInstance({ db: opts.db, pkg: chatPkg, dataDir: opts.dataDir });

  // Wire the chain. Egress for provider only.
  // provider gets net.egress -> platform.egress (no caretaker; sandbox enforces).
  opts.broker.grantCapability({
    subjectId: provider.instanceId,
    objectId: "platform.egress",
    interface: "egress",
    logical: "net",
  });
  // enforcer requires llm.chat.v1 from provider
  opts.broker.grantCapability({
    subjectId: enforcer.instanceId,
    objectId: provider.instanceId,
    interface: "llm.chat.v1",
    logical: "llm",
  });
  // chat requires llm.chat.v1 from enforcer
  opts.broker.grantCapability({
    subjectId: chat.instanceId,
    objectId: enforcer.instanceId,
    interface: "llm.chat.v1",
    logical: "llm",
  });

  // OpenAI key (if provided)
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
    instances: {
      provider: provider.instanceId,
      enforcer: enforcer.instanceId,
      chat: chat.instanceId,
    },
  };
}
