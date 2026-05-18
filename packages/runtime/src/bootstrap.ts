/**
 * App-side connection helper. An app subprocess uses `connect()` to:
 *  1. Open a Unix socket connection to platformd at AISTORM_SOCKET.
 *  2. Establish a Cap'n Web session.
 *  3. Hand the platform its provided impls AND receive its required
 *     capabilities (the bootstrap set) in one round trip.
 *
 * Platformd's main interface is BootstrapApi, with a single `handshake`
 * method. Apps never call any other platform RPC: there is no ambient
 * platform API.
 */

import { connect, type Socket } from "node:net";
import { RpcSession, type RpcTarget } from "capnweb";
import { createStreamTransport } from "./transport.js";

export type ProvidesMap = Record<string, RpcTarget>;
export type RequiresMap = Record<string, unknown>;

export type BootstrapApi = {
  handshake(provides: ProvidesMap): Promise<RequiresMap>;
};

export type AppConnection = {
  /** Capabilities the app required, indexed by logical name. */
  requires: RequiresMap;
  /** Underlying Cap'n Web session — drain() before clean exit. */
  session: RpcSession<BootstrapApi>;
  /** Underlying socket — destroy() to disconnect. */
  socket: Socket;
};

export type ConnectOptions = {
  /** Override AISTORM_SOCKET (mainly for tests). */
  socketPath?: string;
  /** Provided impls — Cap'n Web will pass each as a stub. */
  provides?: ProvidesMap;
};

export async function connectToPlatform(
  opts: ConnectOptions = {},
): Promise<AppConnection> {
  const socketPath = opts.socketPath ?? process.env["AISTORM_SOCKET"];
  if (!socketPath) {
    throw new Error("connectToPlatform: AISTORM_SOCKET not set");
  }

  const socket: Socket = await new Promise((resolve, reject) => {
    const s = connect(socketPath);
    s.once("connect", () => resolve(s));
    s.once("error", reject);
  });

  const transport = createStreamTransport(socket);
  const session = new RpcSession<BootstrapApi>(transport);
  const main = session.getRemoteMain();
  const handshakeResult = (await main.handshake(opts.provides ?? {})) as Record<string, unknown>;

  // Cap'n Web disposes the return payload (and the stubs inside it) when the
  // call completes. We dup each stub here so our handles outlive the payload
  // disposer. The dup must run before any microtask boundary that could let
  // the payload's disposer fire — which is why we do it synchronously
  // immediately after the await.
  const requires: RequiresMap = {};
  for (const k of Object.keys(handshakeResult ?? {})) {
    const v = handshakeResult[k];
    if (v && typeof (v as { dup?: () => unknown }).dup === "function") {
      requires[k] = (v as { dup: () => unknown }).dup();
    } else {
      requires[k] = v;
    }
  }

  return { requires, session, socket };
}
