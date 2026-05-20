/**
 * bubblewrap argv builder.
 *
 * Network is a capability. egress: false yields an empty network namespace
 * (--unshare-net), which means no route out at all — strong, free,
 * impossible to misconfigure. egress: true gets a netns with full outbound
 * internet (honest caveat; the allowlisting forward proxy is deferred).
 *
 * Filesystem: each instance gets a mount namespace containing only its own
 * private state directory and its one cap socket (plus the workspace
 * read-only for the app's code). The control-plane data dir and any secret
 * material are simply not in the namespace.
 *
 * Generic commands: the manifest specifies a command array. We pass it
 * through to bwrap verbatim. If the first element is an absolute path that
 * lives outside /usr (e.g. process.execPath for a dev Node), we bind-mount
 * it at /darude/bin/<name> and rewrite the argv to point there. System
 * binaries in /usr (java, python3, etc.) are already reachable through the
 * read-only /usr bind.
 */

import { basename } from "node:path";
import { existsSync, realpathSync } from "node:fs";

export type SandboxSpec = {
  /**
   * Command to run inside the sandbox. The platform's responsibility is to
   * supply the correct invocation for the runtime kind; the sandbox just
   * builds the namespace and execs.
   */
  command: string[];
  /** Absolute path to the workspace root (read-only inside the sandbox). */
  workspaceRoot: string;
  /** Path inside workspace (relative, e.g. apps/basic-chat) — the cwd. */
  appDir: string;
  /** Writable state dir on the host. */
  stateDir: string;
  /** Run dir containing cap.sock (and optionally http.sock). */
  runDir: string;
  /** Whether the app may reach the network. */
  egress: boolean;
  /** Environment variables to set inside the sandbox. */
  env: Record<string, string>;
  /** Optional extra host paths to bind read-only at the same path inside.
   *  Apps that need host config (e.g. java's /etc/java-21-openjdk) declare
   *  them on `runtime.binds` in the manifest. Missing paths are silently
   *  skipped (via bwrap's --ro-bind-try). */
  extraReadonlyBinds?: string[];
};

export function buildBwrapArgv(spec: SandboxSpec): string[] {
  if (spec.command.length === 0) throw new Error("sandbox: empty command");

  const args: string[] = [
    "--die-with-parent",
    "--new-session",
    "--unshare-user",
    "--unshare-pid",
    "--unshare-ipc",
    "--unshare-uts",
    "--unshare-cgroup-try",
  ];

  if (!spec.egress) {
    args.push("--unshare-net");
    // Apps with --unshare-net land in a fresh netns with `lo` down. They
    // need CAP_NET_ADMIN to bring it up (so things like socat on 127.0.0.1
    // work — see apps/wave/start.sh). bwrap drops all caps by default when
    // run as root (its privileged-mode default), so we have to ask for the
    // one we need back. The cap is scoped to the unshared netns owned by
    // the new userns, so it grants no authority on the host.
    args.push("--cap-add", "CAP_NET_ADMIN");
  }

  args.push(
    "--ro-bind", "/usr", "/usr",
    "--symlink", "usr/lib", "/lib",
    "--symlink", "usr/lib64", "/lib64",
    "--symlink", "usr/bin", "/bin",
    "--symlink", "usr/sbin", "/sbin",
  );

  // Resolve the first arg of the command. Three cases:
  //   1. Absolute path under /usr   — already in the namespace via --ro-bind /usr.
  //   2. Absolute path outside /usr — bind it at /darude/bin/<name> and rewrite.
  //      (handles Node when it's installed at /opt/node22/bin/node, etc.)
  //   3. Bare name (e.g. "java")    — resolve through the host's PATH to an
  //      absolute path, then re-apply the cases above. bwrap's execvp uses the
  //      sandbox env, which can produce confusing "No such file or directory"
  //      errors if the host's java lives outside the sandbox's PATH; resolving
  //      up front sidesteps that.
  const command = [...spec.command];
  let first = command[0]!;
  if (!first.startsWith("/")) {
    const resolved = resolveBinaryFromHostPath(first);
    if (!resolved) {
      throw new Error(`sandbox: cannot resolve command binary "${first}" on host PATH`);
    }
    first = resolved;
    command[0] = resolved;
  }
  if (first.startsWith("/") && !first.startsWith("/usr/")) {
    const binTarget = `/darude/bin/${basename(first)}`;
    args.push("--ro-bind", first, binTarget);
    command[0] = binTarget;
  }

  if (spec.egress) {
    args.push(
      "--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf",
      "--ro-bind-try", "/etc/ssl", "/etc/ssl",
      "--ro-bind-try", "/etc/ca-certificates", "/etc/ca-certificates",
      "--ro-bind-try", "/etc/pki", "/etc/pki",
      "--ro-bind-try", "/etc/hosts", "/etc/hosts",
      "--ro-bind-try", "/etc/nsswitch.conf", "/etc/nsswitch.conf",
    );
  }

  args.push(
    "--proc", "/proc",
    "--dev", "/dev",
    "--tmpfs", "/tmp",
    "--tmpfs", "/run",
    "--tmpfs", "/var/tmp",
    "--ro-bind", spec.workspaceRoot, "/darude/workspace",
    "--bind", spec.stateDir, "/darude/state",
    "--bind", spec.runDir, "/darude/run",
    "--chdir", `/darude/workspace/${spec.appDir}`,
  );

  // Manifest-declared extra read-only binds (e.g. /etc/java-21-openjdk for
  // OpenJDK on Debian/Ubuntu, which symlinks its config out of the JRE).
  for (const p of spec.extraReadonlyBinds ?? []) {
    if (!p.startsWith("/")) continue;     // ignore relative; manifest sanity
    args.push("--ro-bind-try", p, p);
  }

  args.push("--clearenv");
  for (const [k, v] of Object.entries(spec.env)) {
    args.push("--setenv", k, v);
  }
  if (!spec.env["PATH"]) args.push("--setenv", "PATH", "/darude/bin:/usr/bin:/bin");
  if (!spec.env["HOME"]) args.push("--setenv", "HOME", "/darude/state");
  if (!spec.env["NODE_PATH"]) {
    args.push(
      "--setenv",
      "NODE_PATH",
      `/darude/workspace/node_modules:/darude/workspace/${spec.appDir}/node_modules`,
    );
  }

  args.push("--", ...command);
  return args;
}

function resolveBinaryFromHostPath(name: string): string | null {
  const path = process.env["PATH"] ?? "";
  for (const dir of path.split(":")) {
    if (!dir) continue;
    const candidate = `${dir}/${name}`;
    if (existsSync(candidate)) {
      // Resolve symlinks so we don't ask the sandbox to follow a chain
      // through paths we haven't bound (e.g. /usr/bin/java →
      // /etc/alternatives/java → /usr/lib/jvm/.../bin/java; /etc/alternatives
      // isn't in the namespace).
      try { return realpathSync(candidate); } catch { return candidate; }
    }
  }
  return null;
}
