/**
 * Tracks which app instance has exported which interface impl in the current
 * session. The supervisor populates this on each app's handshake; caretakers
 * for consumers wrap entries looked up from here.
 *
 * Lookups can wait briefly for a provider to come up — useful when consumer
 * and provider handshakes race. Past the timeout, lookup returns null; the
 * caller decides whether to skip the requires entry or fail.
 */

import type { RpcTarget } from "capnweb";

type Pending = {
  resolve: (impl: RpcTarget) => void;
  reject: (err: unknown) => void;
  timer: NodeJS.Timeout;
};

export class ProvidersRegistry {
  private readonly exports = new Map<string, Map<string, RpcTarget>>();
  private readonly waiters = new Map<string, Pending[]>();

  register(instanceId: string, iface: string, impl: RpcTarget): void {
    let m = this.exports.get(instanceId);
    if (!m) {
      m = new Map();
      this.exports.set(instanceId, m);
    }
    m.set(iface, impl);
    const key = this.key(instanceId, iface);
    const pending = this.waiters.get(key);
    if (pending) {
      this.waiters.delete(key);
      for (const p of pending) {
        clearTimeout(p.timer);
        p.resolve(impl);
      }
    }
  }

  unregister(instanceId: string, iface?: string): void {
    const m = this.exports.get(instanceId);
    if (!m) return;
    if (iface) {
      m.delete(iface);
      if (m.size === 0) this.exports.delete(instanceId);
    } else {
      this.exports.delete(instanceId);
    }
  }

  get(instanceId: string, iface: string): RpcTarget | null {
    return this.exports.get(instanceId)?.get(iface) ?? null;
  }

  async resolve(instanceId: string, iface: string, timeoutMs = 15_000): Promise<RpcTarget | null> {
    const existing = this.get(instanceId, iface);
    if (existing) return existing;
    return new Promise<RpcTarget | null>((resolve, reject) => {
      const key = this.key(instanceId, iface);
      const timer = setTimeout(() => {
        const arr = this.waiters.get(key);
        if (arr) {
          const idx = arr.indexOf(pending);
          if (idx >= 0) arr.splice(idx, 1);
          if (arr.length === 0) this.waiters.delete(key);
        }
        resolve(null);
      }, timeoutMs);
      const pending: Pending = { resolve: resolve as (impl: RpcTarget) => void, reject, timer };
      let arr = this.waiters.get(key);
      if (!arr) {
        arr = [];
        this.waiters.set(key, arr);
      }
      arr.push(pending);
    });
  }

  private key(instanceId: string, iface: string): string {
    return `${instanceId}::${iface}`;
  }
}
