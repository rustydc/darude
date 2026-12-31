import { useState, useEffect, useRef } from "react";

// getRandomValues also works on a local HTTP development instance.
function nonce() {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
}

export function useProject() {
  const [state, setState] = useState(null);
  const [status, setStatus] = useState("Connecting…");
  const [error, tell] = useState("");
  const [pending, busy] = useState(false);
  const current = useRef(null),
    locked = useRef(false),
    sending = useRef(false);

  function lock() {
    locked.current = true;
    setState(null);
    setStatus("Access changed. Reload to continue.");
  }

  function accept(data) {
    const prev = current.current;
    if (locked.current || (prev && prev.me !== data.me)) {
      lock();
      return false;
    }
    if (prev && data.board && data.board.revision < prev.board.revision) return true;
    const next = { ...data, board: data.board || prev.board };
    current.current = next;
    setState(next);
    setStatus("");
    return true;
  }

  async function read(signal) {
    const rev = current.current?.board.revision;
    const r = await fetch("./state" + (rev == null ? "" : "?revision=" + rev), { signal });
    if ([401, 403].includes(r.status) || r.redirected) {
      lock();
      return;
    }
    if (!r.ok) throw Error();
    accept(await r.json());
  }

  useEffect(() => {
    const ctrl = new AbortController();
    async function follow() {
      while (!ctrl.signal.aborted && !locked.current) {
        try {
          await read(ctrl.signal);
          if (locked.current) break;
          const r = await fetch("./wait?revision=" + current.current.board.revision, {
            signal: ctrl.signal,
          });
          if (!r.ok) throw Error();
        } catch {
          if (ctrl.signal.aborted) return;
          setStatus("Reconnecting…");
          await new Promise((resolve) => setTimeout(resolve, 2200));
        }
      }
    }
    follow();
    return () => ctrl.abort();
  }, []);

  async function submit(change) {
    if (!state?.edit || sending.current || locked.current) return;
    sending.current = true;
    busy(true);
    tell("");
    try {
      const body = JSON.stringify({ change, me: state.me, nonce: nonce() });
      const send = () =>
        fetch("./edit", { method: "POST", headers: { "Content-Type": "application/json" }, body });
      // A lost response can be retried with the same durable operation ID.
      const r = await send().catch(send);
      if ([401, 403].includes(r.status) || r.redirected) {
        lock();
        return;
      }
      const data = await r.json();
      if (!r.ok) {
        tell(data.error || "Could not save.");
        if (r.status === 409) await read();
      } else if (accept(data)) return data.result;
    } catch {
      tell("Could not confirm this change. Check the board before retrying.");
    } finally {
      sending.current = false;
      busy(false);
    }
  }
  return { state, status, error, tell, pending, submit };
}
