/**
 * Basic Chat app — multi-user variant.
 *
 * Authority: { secret: none, egress: false, caps: [llm.chat.v1 -> enforcer] }
 *
 * The platform's reverse proxy authenticates the user and injects:
 *
 *   X-Aistorm-User-Id        opaque, per-instance, stable
 *   X-Aistorm-Username       short handle
 *   X-Aistorm-Display-Name   display name
 *   X-Aistorm-Permissions    comma-separated rights, e.g. "owner,edit,view"
 *   X-Aistorm-Tab-Id         per-browser-tab id
 *
 * This app does no auth of its own. It keys conversations by the opaque
 * per-instance user id (unlinkable across grains) and never persists names —
 * the platform owns identity. Compromise of this app cannot leak account
 * data because this app never had any.
 */

import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { connectToPlatform } from "@aistorm/runtime";
import type {
  LlmChatRequest,
  LlmChatResponse,
  LlmChatMessage,
} from "@aistorm/runtime/interfaces/llm-chat-v1";

const __dirname = dirname(fileURLToPath(import.meta.url));

type LlmChat = {
  complete(req: LlmChatRequest): Promise<LlmChatResponse>;
  /** Returns a child caretaker that attributes calls with the given tag.
   *  See packages/platformd/src/caretakers.ts; cached server-side so per-user
   *  tagging doesn't spam the capability table. */
  withTag(tag: string): Promise<LlmChat>;
};
type Conversation = {
  id: string;
  title: string;
  messages: LlmChatMessage[];
  createdAt: number;
};
type HeaderUser = {
  userId: string;
  username: string;
  displayName: string;
  permissions: string[];
  /** From X-Aistorm-Share-Tag — present when accessing through a tagged share. */
  shareTag: string | null;
};

async function main(): Promise<void> {
  const conn = await connectToPlatform();
  const llm = conn.requires["llm"] as LlmChat | undefined;
  if (!llm) {
    process.stderr.write("basic-chat: bootstrap missing 'llm' requires\n");
    process.exit(1);
  }
  const rootLlm: LlmChat = llm; // narrowed after the guard above

  // Per-user state, keyed by the opaque per-instance user id from the proxy.
  const conversationsByUser = new Map<string, Conversation[]>();
  const nextIdByUser = new Map<string, () => string>();

  function ensureUser(userId: string): Conversation[] {
    let convs = conversationsByUser.get(userId);
    if (!convs) {
      let n = 1;
      const nextId = (): string => `c${n++}`;
      nextIdByUser.set(userId, nextId);
      convs = [
        { id: nextId(), title: "new chat", messages: [], createdAt: Date.now() },
      ];
      conversationsByUser.set(userId, convs);
    }
    return convs;
  }

  function headerUser(req: IncomingMessage): HeaderUser {
    return {
      userId: (req.headers["x-aistorm-user-id"] as string) || "anonymous",
      username: (req.headers["x-aistorm-username"] as string) || "guest",
      displayName: (req.headers["x-aistorm-display-name"] as string) || "guest",
      permissions: ((req.headers["x-aistorm-permissions"] as string) || "")
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean),
      shareTag: (req.headers["x-aistorm-share-tag"] as string) || null,
    };
  }

  // Cache tagged caretakers per-user so repeat calls reuse the same child
  // caretaker (the broker also caches server-side by (parent, tag), but
  // avoiding the round-trip is nicer).
  const taggedLlmCache = new Map<string, LlmChat>();
  async function llmFor(u: HeaderUser): Promise<LlmChat> {
    const tag = u.shareTag ? `${u.username} [${u.shareTag}]` : u.username;
    if (tag === "guest") return rootLlm;
    let tagged = taggedLlmCache.get(tag);
    if (!tagged) {
      const got = await rootLlm.withTag(tag);
      // dup so the broker's return-payload disposer doesn't kill our cached handle
      tagged = (got as unknown as { dup: () => LlmChat }).dup();
      taggedLlmCache.set(tag, tagged);
    }
    return tagged;
  }

  function hasWrite(u: HeaderUser): boolean {
    return u.permissions.some((p) => p === "owner" || p === "edit" || p === "admin");
  }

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

      if (path === "/api/whoami" && req.method === "GET") {
        return respondJson(res, 200, headerUser(req));
      }

      const u = headerUser(req);
      const convs = ensureUser(u.userId);

      if (path === "/api/conversations" && req.method === "GET") {
        return respondJson(
          res,
          200,
          convs.map((c) => ({
            id: c.id,
            title: c.title,
            messageCount: c.messages.length,
            createdAt: c.createdAt,
          })),
        );
      }
      const cMatch = /^\/api\/conversations\/([^/]+)$/.exec(path);
      if (cMatch && req.method === "GET") {
        const conv = convs.find((c) => c.id === cMatch[1]);
        if (!conv) return respondJson(res, 404, { error: "not found" });
        return respondJson(res, 200, conv);
      }
      const sendMatch = /^\/api\/conversations\/([^/]+)\/send$/.exec(path);
      if (sendMatch && req.method === "POST") {
        if (!hasWrite(u)) return respondJson(res, 403, { error: "read-only access" });
        const conv = convs.find((c) => c.id === sendMatch[1]);
        if (!conv) return respondJson(res, 404, { error: "not found" });
        const body = (await readJsonBody(req)) as { content?: string };
        const content = (body?.content ?? "").toString();
        if (!content.trim()) return respondJson(res, 400, { error: "empty" });
        conv.messages.push({ role: "user", content });
        try {
          const llmForUser = await llmFor(u);
          const reply = await llmForUser.complete({ messages: conv.messages });
          conv.messages.push({ role: "assistant", content: reply.text });
          if (conv.title === "new chat") conv.title = content.slice(0, 40);
          return respondJson(res, 200, {
            reply: reply.text,
            model: reply.model,
            inputTokens: reply.inputTokens,
            outputTokens: reply.outputTokens,
          });
        } catch (e) {
          const msg = (e as Error).message ?? String(e);
          conv.messages.push({ role: "assistant", content: `[error] ${msg}` });
          return respondJson(res, 502, { error: msg });
        }
      }
      if (path === "/api/conversations/new" && req.method === "POST") {
        if (!hasWrite(u)) return respondJson(res, 403, { error: "read-only access" });
        const nextId = nextIdByUser.get(u.userId)!;
        const conv: Conversation = {
          id: nextId(),
          title: "new chat",
          messages: [],
          createdAt: Date.now(),
        };
        convs.unshift(conv);
        return respondJson(res, 200, { id: conv.id });
      }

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

function respondJson(res: ServerResponse, status: number, body: unknown): void {
  res.writeHead(status, { "content-type": "application/json" });
  res.end(JSON.stringify(body));
}

async function readJsonBody(req: IncomingMessage): Promise<unknown> {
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

function serveStatic(res: ServerResponse, name: string, type: string): void {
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
