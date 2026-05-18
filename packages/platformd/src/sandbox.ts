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
 * read-only for node_modules and the app's own code). The control-plane
 * data dir and any secret material are simply not in the namespace.
 */

export type SandboxSpec = {
  /** Absolute path to Node.js binary on the host (bind-mounted in). */
  nodeBinary: string;
  /** Absolute path to the workspace root (read-only inside the sandbox). */
  workspaceRoot: string;
  /** Path inside workspace (relative, e.g. apps/basic-chat) that is the app's dir. */
  appDir: string;
  /** Relative path inside appDir to the entrypoint (e.g. dist/server.js). */
  entrypoint: string;
  /** Writable state dir on the host. */
  stateDir: string;
  /** Run dir containing cap.sock (and optionally http.sock). */
  runDir: string;
  /** Whether the app may reach the network. */
  egress: boolean;
  /** Environment variables to set inside the sandbox. */
  env: Record<string, string>;
};

export function buildBwrapArgv(spec: SandboxSpec): string[] {
  const args: string[] = [
    "--die-with-parent",
    "--new-session",
    "--unshare-user",
    "--unshare-pid",
    "--unshare-ipc",
    "--unshare-uts",
    "--unshare-cgroup-try",
  ];

  // egress: false => empty network namespace. egress: true => share host net.
  if (!spec.egress) args.push("--unshare-net");

  // System read-only mounts. /usr is the big one; bind the host node binary
  // at a known path inside the sandbox so we don't depend on a system-wide
  // `node` (matters in dev when node is in nvm/asdf).
  args.push(
    "--ro-bind", "/usr", "/usr",
    "--symlink", "usr/lib", "/lib",
    "--symlink", "usr/lib64", "/lib64",
    "--symlink", "usr/bin", "/bin",
    "--symlink", "usr/sbin", "/sbin",
    "--ro-bind", spec.nodeBinary, "/aistorm/bin/node",
  );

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
    "--ro-bind", spec.workspaceRoot, "/aistorm/workspace",
    "--bind", spec.stateDir, "/aistorm/state",
    "--bind", spec.runDir, "/aistorm/run",
    "--chdir", `/aistorm/workspace/${spec.appDir}`,
  );

  args.push("--clearenv");
  for (const [k, v] of Object.entries(spec.env)) {
    args.push("--setenv", k, v);
  }
  if (!spec.env["PATH"]) args.push("--setenv", "PATH", "/aistorm/bin:/usr/bin:/bin");
  if (!spec.env["HOME"]) args.push("--setenv", "HOME", "/aistorm/state");
  if (!spec.env["NODE_PATH"]) {
    args.push(
      "--setenv",
      "NODE_PATH",
      `/aistorm/workspace/node_modules:/aistorm/workspace/${spec.appDir}/node_modules`,
    );
  }

  args.push("--", "/aistorm/bin/node", spec.entrypoint);
  return args;
}
