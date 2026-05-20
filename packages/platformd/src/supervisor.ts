/**
 * Supervisor — owns the lifecycle of app subprocesses.
 *
 * For each installed instance the supervisor:
 *   - prepares the run dir (cap socket lives here),
 *   - listens on the cap socket BEFORE spawning,
 *   - spawns the app under bubblewrap with the manifest's egress policy,
 *   - on connect, runs the Cap'n Web bootstrap handshake:
 *       app -> handshake(provides) -> requires
 *     The supervisor registers the provides in the providers registry, mints
 *     caretakers for the requires (consulting the durable `capabilities`
 *     rows established at wire time), and returns the map.
 *
 * Startup is dependency-ordered: providers come up first. The MVP three-app
 * chain is provider -> enforcer -> chat, in that order.
 *
 * Cap'n Web references are session-scoped, so a session drop tears down the
 * caretaker objects for that session; the durable capability rows survive.
 * On reconnect, the supervisor re-issues fresh caretakers bound to the same
 * rows.
 */

import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, unlinkSync } from "node:fs";
import { join, resolve as resolvePath } from "node:path";
import { spawn, type ChildProcess } from "node:child_process";
import { createServer, type Server, type Socket } from "node:net";
import { RpcSession, RpcStub, RpcTarget } from "capnweb";
import { createStreamTransport } from "@aistorm/runtime";
import type { Manifest } from "@aistorm/runtime";
import type { Db, AppInstanceRow, CapabilityRow } from "./db.js";
import type { Broker } from "./broker.js";
import { ProvidersRegistry } from "./providers-registry.js";
import { buildBwrapArgv } from "./sandbox.js";
import { readInstanceSecrets } from "./install.js";

export type SupervisorOptions = {
  db: Db;
  broker: Broker;
  dataDir: string;
  /** Absolute path to workspace root (bind-mounted into the sandbox). */
  workspaceRoot: string;
};

type InstanceState = {
  row: AppInstanceRow;
  manifest: Manifest;
  appDirRel: string;
  status: "stopped" | "starting" | "ready" | "stopping";
  capServer: Server | null;
  capSocketPath: string;
  httpSocketPath: string | null;
  egress: boolean;
  child: ChildProcess | null;
  session: RpcSession | null;
  /** Resolves on first handshake; rejects on child exit before handshake. */
  readyPromise: Promise<void>;
  readyResolve: (() => void) | null;
  readyReject: ((err: unknown) => void) | null;
  /** Most-recent error message, for the shell UI. */
  lastError: string | null;
};

export class Supervisor {
  private readonly instances = new Map<string, InstanceState>();
  private readonly providers = new ProvidersRegistry();
  /** Resolved at startup so HTTP reverse-proxy can find an instance's socket. */
  getHttpSocket(instanceId: string): string | null {
    return this.instances.get(instanceId)?.httpSocketPath ?? null;
  }
  getStatus(instanceId: string): string {
    return this.instances.get(instanceId)?.status ?? "unknown";
  }

  constructor(private readonly opts: SupervisorOptions) {}

  async start(): Promise<void> {
    const instances = this.opts.db
      .prepare<[], AppInstanceRow>(`SELECT * FROM app_instances ORDER BY created_at ASC`)
      .all();
    const order = topologicalOrder(this.opts.db, instances);
    for (const inst of order) {
      try {
        await this.startInstance(inst);
      } catch (e) {
        process.stderr.write(
          `supervisor: failed to start ${inst.name}: ${(e as Error).message}\n`,
        );
      }
    }
  }

  async stop(): Promise<void> {
    const ids = [...this.instances.keys()];
    await Promise.all(ids.map((id) => this.stopInstance(id)));
  }

  async startInstance(row: AppInstanceRow): Promise<void> {
    if (this.instances.has(row.id)) {
      const existing = this.instances.get(row.id)!;
      if (existing.status === "ready" || existing.status === "starting") return;
    }

    const pkg = this.opts.db
      .prepare<[string], { manifest_json: string }>(
        `SELECT manifest_json FROM app_packages WHERE id = ?`,
      )
      .get(row.package_id);
    if (!pkg) throw new Error(`supervisor: missing package for instance ${row.id}`);
    const manifest = JSON.parse(pkg.manifest_json) as Manifest;

    const appDirRel = await this.locateAppDir(manifest);
    const runDir = join(this.opts.dataDir, "instances", row.id, "run");
    mkdirSync(runDir, { recursive: true });
    const capSocketPath = join(runDir, "cap.sock");
    const httpSocketPath = manifest.routes.length > 0 ? join(runDir, "http.sock") : null;
    if (existsSync(capSocketPath)) {
      try {
        unlinkSync(capSocketPath);
      } catch {
        /* ignore */
      }
    }
    if (httpSocketPath && existsSync(httpSocketPath)) {
      try {
        unlinkSync(httpSocketPath);
      } catch {
        /* ignore */
      }
    }

    const egress = manifestEgress(manifest);

    let readyResolve: (() => void) | null = null;
    let readyReject: ((e: unknown) => void) | null = null;
    const readyPromise = new Promise<void>((res, rej) => {
      readyResolve = res;
      readyReject = rej;
    });

    const state: InstanceState = {
      row,
      manifest,
      appDirRel,
      status: "starting",
      capServer: null,
      capSocketPath,
      httpSocketPath,
      egress,
      child: null,
      session: null,
      readyPromise,
      readyResolve,
      readyReject,
      lastError: null,
    };
    this.instances.set(row.id, state);

    const server = createServer((socket) => this.handleAppConnection(state, socket));
    await new Promise<void>((res, rej) => {
      server.once("error", rej);
      server.listen(capSocketPath, () => res());
    });
    state.capServer = server;

    const env: Record<string, string> = {
      AISTORM_SOCKET: "/aistorm/run/cap.sock",
      AISTORM_STATE_DIR: "/aistorm/state",
      AISTORM_INSTANCE_ID: row.id,
      ...readInstanceSecrets(this.opts.db, row.id),
    };
    if (httpSocketPath) env["AISTORM_HTTP_SOCKET"] = "/aistorm/run/http.sock";

    const command = manifestCommand(manifest);
    const argv = buildBwrapArgv({
      command,
      workspaceRoot: this.opts.workspaceRoot,
      appDir: appDirRel,
      stateDir: row.state_path,
      runDir,
      egress,
      env,
      ...(manifest.runtime.binds ? { extraReadonlyBinds: manifest.runtime.binds } : {}),
    });

    process.stdout.write(
      `supervisor: starting ${manifest.id} (${row.id.slice(0, 8)}) egress=${egress}\n`,
    );
    const child = spawn("bwrap", argv, { stdio: ["ignore", "pipe", "pipe"] });
    state.child = child;

    const prefix = `[${manifest.id}]`;
    child.stdout?.setEncoding("utf8");
    child.stderr?.setEncoding("utf8");
    child.stdout?.on("data", (chunk: string) => {
      for (const line of chunk.split("\n")) if (line) process.stdout.write(`${prefix} ${line}\n`);
    });
    child.stderr?.on("data", (chunk: string) => {
      for (const line of chunk.split("\n")) if (line) process.stderr.write(`${prefix} ${line}\n`);
    });

    child.on("exit", (code, signal) => {
      this.providers.unregister(row.id);
      state.status = "stopped";
      state.lastError = `exited code=${code} signal=${signal}`;
      process.stderr.write(`${prefix} exited code=${code} signal=${signal}\n`);
      if (state.readyReject) {
        state.readyReject(new Error(state.lastError));
        state.readyResolve = null;
        state.readyReject = null;
      }
    });

    // Readiness: apps with provides or non-egress requires must complete a
    // Cap'n Web handshake (BootstrapApi.handshake fires readyResolve). Apps
    // with neither — pure HTTP apps like collab-notes — can't do that
    // handshake (no RPC client) so we instead poll for their HTTP socket.
    const needsHandshake = manifestNeedsRpc(manifest);
    let httpReadyTimer: NodeJS.Timeout | null = null;
    if (!needsHandshake && httpSocketPath) {
      httpReadyTimer = setInterval(() => {
        if (existsSync(httpSocketPath)) {
          state.status = "ready";
          if (state.readyResolve) {
            state.readyResolve();
            state.readyResolve = null;
            state.readyReject = null;
          }
          if (httpReadyTimer) clearInterval(httpReadyTimer);
        }
      }, 200);
    }
    const timeout = setTimeout(() => {
      if (state.status === "starting" && state.readyReject) {
        state.readyReject(new Error(needsHandshake ? "handshake timeout" : "http socket never appeared"));
        state.readyResolve = null;
        state.readyReject = null;
      }
    }, 30_000);
    try {
      await readyPromise;
    } finally {
      clearTimeout(timeout);
      if (httpReadyTimer) clearInterval(httpReadyTimer);
    }
  }

  async stopInstance(instanceId: string): Promise<void> {
    const state = this.instances.get(instanceId);
    if (!state) return;
    state.status = "stopping";
    this.providers.unregister(instanceId);
    if (state.session) {
      try {
        await state.session.drain();
      } catch {
        /* ignore */
      }
    }
    if (state.child && state.child.exitCode == null) {
      state.child.kill("SIGTERM");
      await new Promise<void>((res) => {
        const t = setTimeout(() => {
          state.child?.kill("SIGKILL");
          res();
        }, 3_000);
        state.child!.once("exit", () => {
          clearTimeout(t);
          res();
        });
      });
    }
    if (state.capServer) {
      state.capServer.close();
      state.capServer = null;
    }
    try {
      if (existsSync(state.capSocketPath)) unlinkSync(state.capSocketPath);
    } catch {
      /* ignore */
    }
    state.status = "stopped";
  }

  private handleAppConnection(state: InstanceState, socket: Socket): void {
    const transport = createStreamTransport(socket);
    const sessionId = randomUUID();
    const bootstrapApi = new BootstrapApi(
      state,
      this.opts.broker,
      this.providers,
      sessionId,
    );
    const session = new RpcSession(transport, bootstrapApi);
    state.session = session;
  }

  private async locateAppDir(manifest: Manifest): Promise<string> {
    // The MVP installs from a local workspace path; the package row's
    // source_url is `file://<absolute>`. We resolve relative to workspaceRoot.
    const row = this.opts.db
      .prepare<[string], { source_url: string }>(
        `SELECT source_url FROM app_packages
         WHERE manifest_json LIKE ?
         ORDER BY created_at DESC LIMIT 1`,
      )
      .get(`%"id":"${manifest.id}"%`);
    if (!row) throw new Error(`supervisor: no package row for ${manifest.id}`);
    const abs = row.source_url.replace(/^file:\/\//, "");
    const workspace = resolvePath(this.opts.workspaceRoot);
    const absResolved = resolvePath(abs);
    if (!absResolved.startsWith(workspace)) {
      throw new Error(`supervisor: app dir ${absResolved} is outside workspace`);
    }
    return absResolved.slice(workspace.length + 1);
  }

  /** Called by BootstrapApi.handshake to signal the app is ready. */
  signalReady(state: InstanceState): void {
    state.status = "ready";
    if (state.readyResolve) {
      state.readyResolve();
      state.readyResolve = null;
      state.readyReject = null;
    }
  }
}

/**
 * Cap'n Web main interface that platformd exposes to each app on connect.
 * Apps never see any other platform RPC: there is no ambient platform API.
 *
 * Lifetime note: Cap'n Web disposes the return-payload's export hooks when a
 * call completes. To keep a caretaker reachable past the handshake call (we
 * want it alive for the session), we instantiate `new RpcStub(caretaker)`
 * and store it in `sessionStubs`; the dup() we hand to the payload is
 * disposed harmlessly, while the persistent stub keeps the export alive.
 * Similarly we dup the incoming provides stubs before registering them so
 * the broker's reference outlives the payload disposer on this call.
 */
class BootstrapApi extends RpcTarget {
  /** Persistent JS refs to the per-session exports — kept alive by the
   *  session itself, released when the session drops. */
  private readonly sessionStubs: RpcStub<unknown>[] = [];

  constructor(
    private readonly state: InstanceState,
    private readonly broker: Broker,
    private readonly providers: ProvidersRegistry,
    private readonly sessionId: string,
  ) {
    super();
  }

  async handshake(provides: Record<string, RpcTarget>): Promise<Record<string, RpcTarget>> {
    for (const [iface, impl] of Object.entries(provides ?? {})) {
      // dup so the broker's reference survives this call's payload disposer
      const dup = (impl as unknown as { dup: () => RpcTarget }).dup();
      this.providers.register(this.state.row.id, iface, dup);
    }

    const caps = this.listBootstrapCaps();
    const requires: Record<string, RpcTarget> = {};
    for (const cap of caps) {
      if (!cap.logical) continue;
      if (cap.interface === "egress") {
        // Egress is enforced by the sandbox (no netns route), not by a
        // caretaker. We still emit a placeholder so the app can detect the
        // grant if it wants to.
        continue;
      }
      const providerImpl = await this.providers.resolve(cap.object_id, cap.interface, 15_000);
      if (!providerImpl) {
        process.stderr.write(
          `bootstrap: provider ${cap.object_id} did not export ${cap.interface} in time\n`,
        );
        continue;
      }
      const caretaker = this.broker.createCaretaker({
        capabilityId: cap.id,
        target: providerImpl,
        sessionId: this.sessionId,
      });
      // Hold a persistent RpcStub so the export survives the call's payload
      // disposer. Hand the dup to the payload; it gets disposed harmlessly.
      const stub = new RpcStub(caretaker as unknown as object) as unknown as {
        dup: () => unknown;
      };
      this.sessionStubs.push(stub as unknown as RpcStub<unknown>);
      requires[cap.logical] = stub.dup() as RpcTarget;
    }
    // mark instance ready; the supervisor was awaiting this.
    this.state.status = "ready";
    if (this.state.readyResolve) {
      this.state.readyResolve();
      this.state.readyResolve = null;
      this.state.readyReject = null;
    }
    return requires;
  }

  private listBootstrapCaps(): CapabilityRow[] {
    return this.broker.listCapabilitiesForSubject(this.state.row.id);
  }
}

function manifestEgress(manifest: Manifest): boolean {
  const net = manifest.requires?.["net"];
  return net?.kind === "egress" && net.enabled === true;
}

/** Translate the manifest's runtime spec into the argv that bwrap will exec. */
function manifestCommand(manifest: Manifest): string[] {
  if (manifest.runtime.type === "node") {
    return [process.execPath, manifest.runtime.entrypoint];
  }
  return manifest.runtime.command;
}

/** True iff the app needs to do a Cap'n Web handshake on the cap socket
 *  — i.e. it provides an interface OR requires one (egress doesn't count;
 *  it's enforced by the sandbox, not a caretaker). Pure-HTTP apps that
 *  don't need RPC return false; the supervisor signals readiness from
 *  the appearance of their http socket instead. */
function manifestNeedsRpc(manifest: Manifest): boolean {
  if ((manifest.provides ?? []).length > 0) return true;
  for (const r of Object.values(manifest.requires ?? {})) {
    if (r.kind === "interface") return true;
  }
  return false;
}

function topologicalOrder(db: Db, instances: AppInstanceRow[]): AppInstanceRow[] {
  // For each instance, find the instances it depends on via its capability
  // rows (object_id is another instance for interface caps). Topo-sort with
  // a deterministic tiebreaker by created_at.
  const byId = new Map<string, AppInstanceRow>();
  for (const i of instances) byId.set(i.id, i);
  const deps = new Map<string, Set<string>>();
  for (const i of instances) deps.set(i.id, new Set());
  const rows = db
    .prepare<[], { subject_id: string; object_id: string; interface: string }>(
      `SELECT subject_id, object_id, interface FROM capabilities WHERE parent_id IS NULL`,
    )
    .all();
  for (const r of rows) {
    if (r.interface === "egress") continue;
    if (byId.has(r.object_id) && byId.has(r.subject_id)) {
      deps.get(r.subject_id)!.add(r.object_id);
    }
  }
  const out: AppInstanceRow[] = [];
  const visited = new Set<string>();
  const visiting = new Set<string>();
  const visit = (id: string): void => {
    if (visited.has(id)) return;
    if (visiting.has(id)) return; // cycle; we'll just emit
    visiting.add(id);
    for (const dep of deps.get(id) ?? []) visit(dep);
    visiting.delete(id);
    visited.add(id);
    const row = byId.get(id);
    if (row) out.push(row);
  };
  for (const i of instances) visit(i.id);
  return out;
}
