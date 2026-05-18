/**
 * App manifest (aistorm.app.yaml) schema. Heterogeneous `requires:` is
 * intentional — interface capabilities and platform capabilities (currently
 * just `net.egress`) are treated uniformly.
 */

export type RuntimeSpec = {
  type: "node";
  entrypoint: string;
};

export type HttpRoute = {
  path: string;
  type: "http";
};

export type StorageSpec = {
  sqlite?: { migrations: string };
};

export type ProvidesEntry = {
  interface: string;
  rights: string[];
};

export type RequiresInterface = {
  kind: "interface";
  interface: string;
  rights: string[];
};

export type RequiresEgress = {
  kind: "egress";
  /** MVP: `true` = full outbound, `false`/absent = empty netns. */
  enabled: boolean;
};

export type Requirement = RequiresInterface | RequiresEgress;

export type Manifest = {
  id: string;
  name: string;
  version: string;
  runtime: RuntimeSpec;
  routes: HttpRoute[];
  storage?: StorageSpec;
  provides?: ProvidesEntry[];
  /**
   * Logical name -> requirement. Logical names are local to the app; the
   * shell binds them to concrete providers at wiring time.
   */
  requires?: Record<string, Requirement>;
};

/**
 * Parse and validate a parsed-YAML object as a Manifest. Throws on missing
 * required fields. No external dependency (yaml/zod) so the runtime stays
 * thin; callers parse YAML themselves.
 */
export function validateManifest(raw: unknown): Manifest {
  if (!raw || typeof raw !== "object") throw new Error("manifest: not an object");
  const o = raw as Record<string, unknown>;

  const req = <T>(k: string): T => {
    const v = o[k];
    if (v === undefined || v === null) throw new Error(`manifest: missing ${k}`);
    return v as T;
  };

  const runtime = req<Record<string, unknown>>("runtime");
  if (runtime["type"] !== "node") throw new Error("manifest: runtime.type must be 'node'");
  if (typeof runtime["entrypoint"] !== "string") {
    throw new Error("manifest: runtime.entrypoint missing");
  }

  const rawRoutes = (o["routes"] ?? []) as unknown[];
  const routes: HttpRoute[] = rawRoutes.map((r, i) => {
    const ro = r as Record<string, unknown>;
    if (typeof ro["path"] !== "string") throw new Error(`manifest: routes[${i}].path`);
    if (ro["type"] !== "http") throw new Error(`manifest: routes[${i}].type must be 'http'`);
    return { path: ro["path"] as string, type: "http" };
  });

  const rawProvides = (o["provides"] ?? []) as unknown[];
  const provides: ProvidesEntry[] = rawProvides.map((p, i) => {
    const po = p as Record<string, unknown>;
    if (typeof po["interface"] !== "string") {
      throw new Error(`manifest: provides[${i}].interface`);
    }
    const rights = (po["rights"] ?? []) as string[];
    return { interface: po["interface"], rights };
  });

  const requires: Record<string, Requirement> = {};
  const rawRequires = (o["requires"] ?? {}) as Record<string, unknown>;
  for (const [logical, value] of Object.entries(rawRequires)) {
    const v = value as Record<string, unknown>;
    if (logical === "net" || v["egress"] !== undefined) {
      const enabled = v["egress"] === true;
      requires[logical] = { kind: "egress", enabled };
    } else if (typeof v["interface"] === "string") {
      requires[logical] = {
        kind: "interface",
        interface: v["interface"] as string,
        rights: ((v["rights"] ?? []) as string[]),
      };
    } else {
      throw new Error(`manifest: requires.${logical} unrecognized`);
    }
  }

  const storage = (o["storage"] as StorageSpec | undefined) ?? undefined;

  return {
    id: req<string>("id"),
    name: req<string>("name"),
    version: req<string>("version"),
    runtime: { type: "node", entrypoint: runtime["entrypoint"] as string },
    routes,
    storage,
    provides,
    requires,
  };
}
