/**
 * LLM Enforcer app.
 *
 * Authority: { secret: none, egress: false, caps: [llm.chat.v1 -> provider] }
 *
 * Provides AND consumes llm.chat.v1. The chat app cannot tell whether it is
 * wired to an enforcer or straight to a provider — that is the property
 * that makes enforcers swappable. Anyone can write a different enforcer
 * (per-conversation budgets, fair-share, different accounting) and neither
 * the chat app nor the provider changes.
 *
 * Compromise scope: this app can miscount, lie about budget, deny service.
 * It cannot leak a key or reach OpenAI — physically has no egress.
 */

import { RpcTarget } from "capnweb";
import { connectToPlatform } from "@aistorm/runtime";
import type {
  LlmChatRequest,
  LlmChatResponse,
} from "@aistorm/runtime/interfaces/llm-chat-v1";

// The enforcer's budget ledger is just the enforcer's own private state.
// Future: persist to SQLite in /aistorm/state. For the MVP we keep it
// in-process; restart resets the budget, which is fine for the demo.
type Ledger = {
  totalInputTokens: number;
  totalOutputTokens: number;
  totalCalls: number;
  budgetTokens: number;
};

class EnforcerImpl extends RpcTarget {
  constructor(
    private readonly upstream: { complete(req: LlmChatRequest): Promise<LlmChatResponse> },
    private readonly ledger: Ledger,
  ) {
    super();
  }

  async complete(req: LlmChatRequest): Promise<LlmChatResponse> {
    if (this.ledger.totalInputTokens + this.ledger.totalOutputTokens >= this.ledger.budgetTokens) {
      throw new Error(
        `enforcer: budget exhausted (used ${this.ledger.totalInputTokens + this.ledger.totalOutputTokens}/${this.ledger.budgetTokens})`,
      );
    }
    const resp = await this.upstream.complete(req);
    this.ledger.totalCalls++;
    if (resp.inputTokens) this.ledger.totalInputTokens += resp.inputTokens;
    if (resp.outputTokens) this.ledger.totalOutputTokens += resp.outputTokens;
    return resp;
  }
}

async function main(): Promise<void> {
  // We must publish provides AND consume requires. The bootstrap handshake
  // is bidirectional in one round trip: we give platformd our provided impl
  // and receive our required caretakers back.
  //
  // The chicken-and-egg: we need the upstream caretaker to construct our
  // provided impl. Cap'n Web lets us pass a lazy delegator instead — but
  // simpler is to construct a thin shim that closes over a deferred
  // reference. Here we use a mutable holder.

  type LlmChat = { complete(req: LlmChatRequest): Promise<LlmChatResponse> };
  const upstreamHolder: { ref: LlmChat | null } = { ref: null };
  const lazyUpstream: LlmChat = {
    async complete(req): Promise<LlmChatResponse> {
      if (!upstreamHolder.ref) throw new Error("enforcer: upstream not bound yet");
      return upstreamHolder.ref.complete(req);
    },
  };

  const ledger: Ledger = {
    totalInputTokens: 0,
    totalOutputTokens: 0,
    totalCalls: 0,
    budgetTokens: Number(process.env["AISTORM_BUDGET_TOKENS"] ?? 50_000),
  };

  const impl = new EnforcerImpl(lazyUpstream, ledger);

  const conn = await connectToPlatform({
    provides: { "llm.chat.v1": impl },
  });

  const upstream = conn.requires["llm"] as LlmChat | undefined;
  if (!upstream) {
    process.stderr.write("enforcer: bootstrap missing 'llm' requires\n");
    process.exit(1);
  }
  upstreamHolder.ref = upstream;

  process.stdout.write(`enforcer: ready (budget=${ledger.budgetTokens} tokens)\n`);
  setInterval(() => {
    if (ledger.totalCalls > 0) {
      process.stdout.write(
        `enforcer: ledger calls=${ledger.totalCalls} in=${ledger.totalInputTokens} out=${ledger.totalOutputTokens}\n`,
      );
    }
  }, 30_000).unref();

  // keep alive
  setInterval(() => {}, 1 << 30);
}

main().catch((e) => {
  process.stderr.write(`enforcer: fatal: ${(e as Error).stack ?? e}\n`);
  process.exit(1);
});
