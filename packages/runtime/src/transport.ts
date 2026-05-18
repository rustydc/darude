/**
 * Newline-delimited JSON transport for Cap'n Web over a Node Duplex stream
 * (e.g. a Unix domain socket). Cap'n Web messages are JSON strings; we frame
 * each message as one line.
 */

import type { Duplex } from "node:stream";
import type { RpcTransport } from "capnweb";

type Waiter = {
  resolve: (msg: string) => void;
  reject: (err: unknown) => void;
};

export function createStreamTransport(stream: Duplex): RpcTransport {
  let buffer = "";
  const queue: string[] = [];
  const waiters: Waiter[] = [];
  let terminal: { reason: unknown } | null = null;

  const deliver = (msg: string) => {
    const w = waiters.shift();
    if (w) w.resolve(msg);
    else queue.push(msg);
  };

  const fail = (reason: unknown) => {
    if (terminal) return;
    terminal = { reason };
    while (waiters.length > 0) {
      const w = waiters.shift()!;
      w.reject(reason);
    }
  };

  stream.setEncoding("utf8");
  stream.on("data", (chunk: string) => {
    buffer += chunk;
    let idx: number;
    while ((idx = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, idx);
      buffer = buffer.slice(idx + 1);
      if (line.length > 0) deliver(line);
    }
  });
  stream.on("end", () => fail(new Error("transport: stream ended")));
  stream.on("close", () => fail(new Error("transport: stream closed")));
  stream.on("error", (err) => fail(err));

  return {
    async send(message: string): Promise<void> {
      if (terminal) throw terminal.reason;
      await new Promise<void>((resolve, reject) => {
        stream.write(message + "\n", (err) => (err ? reject(err) : resolve()));
      });
    },
    async receive(): Promise<string> {
      if (queue.length > 0) return queue.shift()!;
      if (terminal) throw terminal.reason;
      return new Promise<string>((resolve, reject) => {
        waiters.push({ resolve, reject });
      });
    },
    abort(reason: unknown): void {
      fail(reason);
      try {
        stream.destroy(reason instanceof Error ? reason : new Error(String(reason)));
      } catch {
        // ignore
      }
    },
  };
}

type Channel = { queue: string[]; waiters: Waiter[] };

function makeChannel(): Channel {
  return { queue: [], waiters: [] };
}

function makeSide(
  outbox: Channel,
  inbox: Channel,
  abortState: { reason: unknown | null },
): RpcTransport {
  return {
    async send(message: string): Promise<void> {
      if (abortState.reason) throw abortState.reason;
      const w = outbox.waiters.shift();
      if (w) w.resolve(message);
      else outbox.queue.push(message);
    },
    async receive(): Promise<string> {
      if (inbox.queue.length > 0) return inbox.queue.shift()!;
      if (abortState.reason) throw abortState.reason;
      return new Promise<string>((resolve, reject) => {
        inbox.waiters.push({ resolve, reject });
      });
    },
    abort(reason: unknown): void {
      if (abortState.reason) return;
      abortState.reason = reason ?? new Error("aborted");
      for (const w of outbox.waiters.splice(0)) w.reject(abortState.reason);
      for (const w of inbox.waiters.splice(0)) w.reject(abortState.reason);
    },
  };
}

/**
 * An in-memory transport pair for tests. `a.send(m)` -> `b.receive()` and
 * vice versa. Used by the de-risking membrane checks so they can exercise
 * the full Cap'n Web session machinery without spawning a process.
 */
export function createMemoryTransportPair(): [RpcTransport, RpcTransport] {
  const aToB = makeChannel();
  const bToA = makeChannel();
  const abortState: { reason: unknown | null } = { reason: null };
  return [
    makeSide(aToB, bToA, abortState),
    makeSide(bToA, aToB, abortState),
  ];
}
