export * from "./interfaces/llm-chat-v1.js";
export * from "./manifest.js";
export * from "./transport.js";
export * from "./bootstrap.js";

export class CapabilityRevokedError extends Error {
  override readonly name = "CapabilityRevokedError";
  constructor(public readonly capabilityId: string) {
    super(`capability ${capabilityId} has been revoked`);
  }
}
