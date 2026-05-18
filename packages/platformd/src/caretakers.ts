/**
 * Concrete caretaker classes — the wrapping sites that constitute the
 * membrane. Each interface has its own class because Cap'n Web's RpcTarget
 * exposes declared methods (not a forwarding proxy), and because the set of
 * argument and return positions that must be re-wrapped is interface-specific.
 *
 * The catastrophic bug class is a transitivity leak: one wrapping site that
 * forgets a reference nested in an argument or return value. Every method
 * below explicitly does:
 *
 *   1. checkSevered() — throws CapabilityRevoked if this caretaker or any
 *      ancestor has been severed.
 *   2. forward to target.
 *   3. re-mint a child caretaker for any RpcTarget reference returned.
 *   4. audit the call (status: ok | error | revoked).
 *
 * New interfaces add a new caretaker class; they never bypass step 3.
 */

import { RpcTarget } from "capnweb";
import type { Broker, CaretakerContext } from "./broker.js";
import { CapabilityRevokedError } from "./broker.js";
import type {
  LlmChatRequest,
  LlmChatResponse,
} from "@aistorm/runtime/interfaces/llm-chat-v1";

// ---------- stub.v1 (de-risking interface; not used by real apps) ----------

export type StubV1 = {
  ping(label: string): Promise<string>;
  getChild(): Promise<StubV1>;
};

export class StubV1Caretaker extends RpcTarget {
  constructor(
    private readonly broker: Broker,
    private readonly ctx: CaretakerContext,
  ) {
    super();
  }

  async ping(label: string): Promise<string> {
    this.checkSevered("ping");
    try {
      const result = await (this.ctx.target as StubV1).ping(label);
      this.audit("ping", "ok");
      return result;
    } catch (e) {
      this.audit("ping", "error", String(e));
      throw e;
    }
  }

  async getChild(): Promise<StubV1Caretaker> {
    this.checkSevered("getChild");
    const rawChild = (await (this.ctx.target as StubV1).getChild()) as unknown as StubV1;
    // Transitivity: re-wrap the returned reference before it emerges back to
    // the app. The child caretaker descends from this one (parentId), so
    // severing this one transitively severs the child.
    const child = this.broker.mintCaretaker({
      subjectId: this.ctx.subjectId,
      objectId: this.ctx.capabilityId,
      interface: "stub.v1",
      parentId: this.ctx.capabilityId,
      target: rawChild,
      sessionId: this.ctx.sessionId,
    }) as StubV1Caretaker;
    this.audit("getChild", "ok");
    return child;
  }

  private checkSevered(operation: string): void {
    if (this.broker.isSevered(this.ctx.capabilityId)) {
      this.audit(operation, "revoked", "capability severed");
      throw new CapabilityRevokedError(this.ctx.capabilityId);
    }
  }

  private audit(
    operation: string,
    status: "ok" | "error" | "revoked",
    error?: string,
  ): void {
    this.broker.audit({
      caretakerId: this.ctx.capabilityId,
      subjectId: this.ctx.subjectId,
      sessionId: this.ctx.sessionId,
      interface: "stub.v1",
      operation,
      status,
      ...(error !== undefined ? { error } : {}),
    });
  }
}

// ---------- llm.chat.v1 (the real MVP interface) ----------

export type LlmChatV1 = {
  complete(req: LlmChatRequest): Promise<LlmChatResponse>;
};

export class LlmChatV1Caretaker extends RpcTarget {
  constructor(
    private readonly broker: Broker,
    private readonly ctx: CaretakerContext,
  ) {
    super();
  }

  async complete(req: LlmChatRequest): Promise<LlmChatResponse> {
    if (this.broker.isSevered(this.ctx.capabilityId)) {
      this.broker.audit({
        caretakerId: this.ctx.capabilityId,
        subjectId: this.ctx.subjectId,
        sessionId: this.ctx.sessionId,
        interface: "llm.chat.v1",
        operation: "complete",
        status: "revoked",
        error: "capability severed",
      });
      throw new CapabilityRevokedError(this.ctx.capabilityId);
    }
    try {
      const result = await (this.ctx.target as LlmChatV1).complete(req);
      this.broker.audit({
        caretakerId: this.ctx.capabilityId,
        subjectId: this.ctx.subjectId,
        sessionId: this.ctx.sessionId,
        interface: "llm.chat.v1",
        operation: "complete",
        model: result.model,
        inputTokens: result.inputTokens ?? null,
        outputTokens: result.outputTokens ?? null,
        status: "ok",
      });
      // Response is plain data; nothing to re-wrap. If streaming or tool-use
      // stubs are added to the interface, they must be re-wrapped here.
      return result;
    } catch (e) {
      this.broker.audit({
        caretakerId: this.ctx.capabilityId,
        subjectId: this.ctx.subjectId,
        sessionId: this.ctx.sessionId,
        interface: "llm.chat.v1",
        operation: "complete",
        status: "error",
        error: String(e),
      });
      throw e;
    }
  }
}

export function registerCoreCaretakers(broker: Broker): void {
  broker.registerInterface("stub.v1", (b, ctx) => new StubV1Caretaker(b, ctx));
  broker.registerInterface("llm.chat.v1", (b, ctx) => new LlmChatV1Caretaker(b, ctx));
}
