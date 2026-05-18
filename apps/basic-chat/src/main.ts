/**
 * Basic Chat app.
 *
 * Authority: { secret: none, egress: false, caps: [llm.chat.v1 -> enforcer] }
 *
 * Pure consumer. Conversation list, history, context are all in private
 * state (an in-memory ring buffer for the MVP; see app's /aistorm/state
 * for the persistent variant in a future revision). No OpenAI SDK lives
 * in this process; the chat app cannot tell whether its `llm` capability
 * resolves to an enforcer, a different provider, or a no-op fake.
 */

import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer } from "node:http";
import { connectToPlatform } from "@aistorm/runtime";
import type {
  LlmChatRequest,
  LlmChatResponse,
  LlmChatMessage,
} from "@aistorm/runtime/interfaces/llm-chat-v1";

const __dirname = dirname(fileURLToPath(import.meta.url));

type LlmChat = { complete(req: LlmChatRequest): Promise<LlmChatResponse> };
type Conversation = {
  id: string;
  title: string;
  messages: LlmChatMessage[];
  createdAt: number;
};

async function main(): Promise<void> {
  const conn = await connectToPlatform();
  const llm = conn.requires["llm"] as LlmChat | undefined;
  if (!llm) {
    process.stderr.write("basic-chat: bootstrap missing 'llm' requires\n");
    process.exit(1);
  }

  const conversations: Conversation[] = [];
  const nextId = (() => {
    let n = 1;
    return () => `c${n++}`;
  })();
  conversations.push({
    id: nextId(),
    title: "new chat",
    messages: [],
    createdAt: Date.now(),
  });

  const socketPath = process.env["AISTORM_HTTP_SOCKET"];
  if (!socketPath) {
    process.stderr.write("basic-chat: AISTORM_HTTP_SOCKET not set\n");
    process.exit(1);
  }

  const server = createServer(async (req, res) => {
    const url = new URL(req.url ?? "/", "http://app.local");
    const path = url.pathname;
    try {
      if (path === "/" || path === "/index.html") {
        return serveStatic(res, "index.html", "text/html");
      }
      if (path === "/api/conversations" && req.method === "GET") {
        const summaries = conversations.map((c) => ({
          id: c.id,
          title: c.title,
          messageCount: c.messages.length,
          createdAt: c.createdAt,
        }));
        return respondJson(res, 200, summaries);
      }
      const cMatch = /^\/api\/conversations\/([^/]+)$/.exec(path);
      if (cMatch && req.method === "GET") {
        const conv = conversations.find((c) => c.id === cMatch[1]);
        if (!conv) return respondJson(res, 404, { error: "not found" });
        return respondJson(res, 200, conv);
      }
      const sendMatch = /^\/api\/conversations\/([^/]+)\/send$/.exec(path);
      if (sendMatch && req.method === "POST") {
        const conv = conversations.find((c) => c.id === sendMatch[1]);
        if (!conv) return respondJson(res, 404, { error: "not found" });
        const body = (await readJsonBody(req)) as { content?: string };
        const content = (body?.content ?? "").toString();
        if (!content.trim()) return respondJson(res, 400, { error: "empty" });
        conv.messages.push({ role: "user", content });
        try {
          const reply = await llm.complete({
            messages: conv.messages,
          });
          conv.messages.push({ role: "assistant", content: reply.text });
          if (conv.title === "new chat") {
            conv.title = content.slice(0, 40);
          }
          return respondJson(res, 200, {
            reply: reply.text,
            model: reply.model,
            inputTokens: reply.inputTokens,
            outputTokens: reply.outputTokens,
          });
        } catch (e) {
          // surface the error to the client; mirror in history as system note
          const msg = (e as Error).message ?? String(e);
          conv.messages.push({ role: "assistant", content: `[error] ${msg}` });
          return respondJson(res, 502, { error: msg });
        }
      }
      if (path === "/api/conversations/new" && req.method === "POST") {
        const conv: Conversation = {
          id: nextId(),
          title: "new chat",
          messages: [],
          createdAt: Date.now(),
        };
        conversations.unshift(conv);
        return respondJson(res, 200, { id: conv.id });
      }
      // try a static file (for /style.css etc.)
      if (path.startsWith("/") && !path.includes("..")) {
        const name = path === "/" ? "index.html" : path.slice(1);
        const candidate = join(__dirname, "public", name);
        if (existsSync(candidate)) {
          const type = name.endsWith(".css")
            ? "text/css"
            : name.endsWith(".js")
            ? "application/javascript"
            : "text/html";
          return serveStatic(res, name, type);
        }
      }
      res.writeHead(404, { "content-type": "text/plain" });
      res.end("not found");
    } catch (e) {
      respondJson(res, 500, { error: (e as Error).message });
    }
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(socketPath, () => resolve());
  });
  process.stdout.write(`basic-chat: serving on ${socketPath}\n`);
}

function respondJson(res: import("node:http").ServerResponse, status: number, body: unknown): void {
  res.writeHead(status, { "content-type": "application/json" });
  res.end(JSON.stringify(body));
}

async function readJsonBody(req: import("node:http").IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  for await (const c of req) chunks.push(c as Buffer);
  const text = Buffer.concat(chunks).toString("utf8");
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function serveStatic(
  res: import("node:http").ServerResponse,
  name: string,
  type: string,
): void {
  const p = join(__dirname, "public", name);
  if (!existsSync(p)) {
    res.writeHead(404, { "content-type": "text/plain" });
    res.end("not found");
    return;
  }
  res.writeHead(200, { "content-type": type });
  res.end(readFileSync(p));
}

main().catch((e) => {
  process.stderr.write(`basic-chat: fatal: ${(e as Error).stack ?? e}\n`);
  process.exit(1);
});
