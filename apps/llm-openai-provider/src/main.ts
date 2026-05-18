/**
 * OpenAI provider app.
 *
 * Authority: { secret: openai_key, egress: true, caps: [] }
 *
 * The trust terminus: the secret and outbound network capability live here
 * and nowhere else. Compromise scope is that one key and the prompts that
 * transit through. The chat app and enforcer cannot see this code's process,
 * its env, or anything in /aistorm/state on this instance.
 */

import { RpcTarget } from "capnweb";
import { connectToPlatform } from "@aistorm/runtime";
import type {
  LlmChatRequest,
  LlmChatResponse,
} from "@aistorm/runtime/interfaces/llm-chat-v1";

const DEFAULT_MODEL = "gpt-4o-mini";

class OpenAIProvider extends RpcTarget {
  constructor(
    private readonly apiKey: string,
    private readonly fake: boolean,
  ) {
    super();
  }

  async complete(req: LlmChatRequest): Promise<LlmChatResponse> {
    const model = req.model ?? DEFAULT_MODEL;
    if (this.fake) {
      // Canned response for end-to-end testing without burning a real key.
      // The exact text is matched by tests/e2e-chain.ts.
      const lastUser = [...req.messages].reverse().find((m) => m.role === "user")?.content ?? "";
      return {
        text: `fake-echo: ${lastUser}`,
        model: `${model}-fake`,
        inputTokens: lastUser.length,
        outputTokens: lastUser.length + 11,
        providerResponseId: `fake-${Date.now()}`,
      };
    }
    const body = {
      model,
      messages: req.messages,
      ...(req.temperature !== undefined ? { temperature: req.temperature } : {}),
      ...(req.maxOutputTokens !== undefined ? { max_tokens: req.maxOutputTokens } : {}),
    };
    const res = await fetch("https://api.openai.com/v1/chat/completions", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${this.apiKey}`,
      },
      body: JSON.stringify(body),
    });
    if (!res.ok) {
      const text = await res.text();
      throw new Error(`openai: ${res.status} ${text.slice(0, 500)}`);
    }
    const json = (await res.json()) as {
      id?: string;
      model: string;
      choices: Array<{ message: { content: string } }>;
      usage?: { prompt_tokens?: number; completion_tokens?: number };
    };
    const text = json.choices?.[0]?.message?.content ?? "";
    const out: LlmChatResponse = {
      text,
      model: json.model,
    };
    if (json.usage?.prompt_tokens !== undefined) out.inputTokens = json.usage.prompt_tokens;
    if (json.usage?.completion_tokens !== undefined) out.outputTokens = json.usage.completion_tokens;
    if (json.id !== undefined) out.providerResponseId = json.id;
    return out;
  }
}

async function main(): Promise<void> {
  const key = process.env["OPENAI_API_KEY"];
  const fake = process.env["AISTORM_FAKE_OPENAI"] === "1";
  if (!key && !fake) {
    process.stderr.write("openai-provider: OPENAI_API_KEY not set; provider will refuse requests\n");
  }
  if (fake) process.stdout.write("openai-provider: FAKE mode (no real API calls)\n");
  const provider = new OpenAIProvider(key ?? "", fake);
  await connectToPlatform({
    provides: { "llm.chat.v1": provider },
  });
  process.stdout.write("openai-provider: ready\n");
  // Keep the process alive. The capnweb session lifetime keeps the socket
  // open, but if it ever drops the supervisor will see the exit.
  setInterval(() => {}, 1 << 30);
}

main().catch((e) => {
  process.stderr.write(`openai-provider: fatal: ${(e as Error).stack ?? e}\n`);
  process.exit(1);
});
