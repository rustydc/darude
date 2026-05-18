/**
 * llm.chat.v1 — the only interface in the MVP.
 *
 * Wire signature only. No constraint schema: limits (model allowlist,
 * budget, rate) are private to whatever component enforces them.
 */

export type LlmChatMessage = {
  role: "system" | "user" | "assistant";
  content: string;
};

export type LlmChatRequest = {
  messages: LlmChatMessage[];
  model?: string;
  temperature?: number;
  maxOutputTokens?: number;
};

export type LlmChatResponse = {
  text: string;
  model: string;
  inputTokens?: number;
  outputTokens?: number;
  providerResponseId?: string;
};

export const LLM_CHAT_V1 = "llm.chat.v1" as const;
