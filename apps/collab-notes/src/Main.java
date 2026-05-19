// Collab Notes — a minimal Java HTTP-over-UDS app that demonstrates the
// runtime: command manifest shape AND the X-Aistorm-* identity header
// model end-to-end without any Cap'n Web client.
//
// Per-user attribution: every edit captures the author headers the proxy
// injected. The audit view of the document shows who said what (and via
// which share tag, if they came in through a tagged link). Read-only
// users (those without owner/edit/admin in X-Aistorm-Permissions) get
// 403 on POST.
//
// This is NOT Apache Wave. It's a tiny shim sized to fit the platform's
// generalizations in one file. Wave itself would be ~the same model:
// HTTP+WS for collab, identity from headers, per-grain state in
// /aistorm/state. See README for the gap analysis.

import java.io.*;
import java.net.*;
import java.nio.channels.*;
import java.nio.file.*;
import java.util.*;
import java.util.concurrent.*;

public class Main {
    record Edit(String authorHandle, String authorDisplay, String authorAppUid,
                String shareTag, long ts, String content) {}

    static final List<Edit> EDITS = Collections.synchronizedList(new ArrayList<>());
    static volatile Path STATE_DIR;

    public static void main(String[] args) throws Exception {
        String socketPath = System.getenv("AISTORM_HTTP_SOCKET");
        if (socketPath == null) { System.err.println("collab-notes: AISTORM_HTTP_SOCKET not set"); System.exit(1); }
        String stateDir = System.getenv("AISTORM_STATE_DIR");
        STATE_DIR = stateDir != null ? Path.of(stateDir) : Path.of(".");

        // Restore from disk if we have a previous edits.log
        Path log = STATE_DIR.resolve("edits.log");
        if (Files.exists(log)) {
            try (BufferedReader r = Files.newBufferedReader(log)) {
                String line;
                while ((line = r.readLine()) != null) {
                    Edit e = parseStoredEdit(line);
                    if (e != null) EDITS.add(e);
                }
            } catch (IOException e) { /* tolerate corrupt lines */ }
        }

        Files.deleteIfExists(Path.of(socketPath));
        UnixDomainSocketAddress addr = UnixDomainSocketAddress.of(socketPath);
        ServerSocketChannel server = ServerSocketChannel.open(StandardProtocolFamily.UNIX);
        server.bind(addr);
        System.out.println("collab-notes: serving on " + socketPath);
        ExecutorService pool = Executors.newCachedThreadPool();
        while (true) {
            SocketChannel client = server.accept();
            pool.submit(() -> handle(client));
        }
    }

    static void handle(SocketChannel client) {
        try (client) {
            InputStream in = Channels.newInputStream(client);
            OutputStream out = Channels.newOutputStream(client);
            String requestLine = readLine(in);
            if (requestLine == null) return;
            String[] parts = requestLine.split(" ", 3);
            if (parts.length < 2) return;
            String method = parts[0];
            String path = parts[1];

            Map<String, String> headers = new HashMap<>();
            int contentLength = 0;
            String h;
            while ((h = readLine(in)) != null && !h.isEmpty()) {
                int colon = h.indexOf(':');
                if (colon > 0) {
                    String k = h.substring(0, colon).trim().toLowerCase();
                    String v = h.substring(colon + 1).trim();
                    headers.put(k, v);
                    if (k.equals("content-length")) {
                        try { contentLength = Integer.parseInt(v); } catch (NumberFormatException ignored) {}
                    }
                }
            }
            byte[] body = new byte[contentLength];
            for (int read = 0; read < contentLength; ) {
                int n = in.read(body, read, contentLength - read);
                if (n < 0) break;
                read += n;
            }

            String userHandle  = headers.getOrDefault("x-aistorm-username", "guest");
            String displayName = headers.getOrDefault("x-aistorm-display-name", userHandle);
            String userAppUid  = headers.getOrDefault("x-aistorm-user-id", "anon");
            String shareTag    = headers.get("x-aistorm-share-tag");
            String perms       = headers.getOrDefault("x-aistorm-permissions", "");
            boolean canEdit = containsToken(perms, "owner")
                           || containsToken(perms, "admin")
                           || containsToken(perms, "edit");

            if (path.equals("/") || path.equals("/index.html")) {
                serveFile(out, "public/index.html", "text/html");
            } else if (path.startsWith("/static/")) {
                serveFile(out, "public" + path, mimeOf(path));
            } else if (path.equals("/api/whoami") && method.equals("GET")) {
                StringBuilder sb = new StringBuilder("{");
                sb.append("\"userId\":\"").append(esc(userAppUid)).append("\",");
                sb.append("\"username\":\"").append(esc(userHandle)).append("\",");
                sb.append("\"displayName\":\"").append(esc(displayName)).append("\",");
                sb.append("\"permissions\":\"").append(esc(perms)).append("\",");
                sb.append("\"shareTag\":").append(shareTag == null ? "null" : "\"" + esc(shareTag) + "\"").append(",");
                sb.append("\"canEdit\":").append(canEdit);
                sb.append("}");
                respondJson(out, 200, sb.toString());
            } else if (path.equals("/api/doc") && method.equals("GET")) {
                respondJson(out, 200, docToJson());
            } else if (path.equals("/api/edits") && method.equals("POST")) {
                if (!canEdit) { respondJson(out, 403, "{\"error\":\"read-only\"}"); return; }
                String bodyStr = new String(body);
                String content = extractStringField(bodyStr, "content");
                if (content == null || content.isBlank()) { respondJson(out, 400, "{\"error\":\"empty\"}"); return; }
                Edit edit = new Edit(userHandle, displayName, userAppUid, shareTag, System.currentTimeMillis(), content);
                EDITS.add(edit);
                appendStoredEdit(edit);
                respondJson(out, 200, "{\"ok\":true}");
            } else {
                respondJson(out, 404, "{\"error\":\"not found\"}");
            }
        } catch (Exception e) {
            // per-conn errors silently fail; the supervisor logs the exit
        }
    }

    static String readLine(InputStream in) throws IOException {
        StringBuilder sb = new StringBuilder();
        int last = -1, c;
        while ((c = in.read()) >= 0) {
            if (last == '\r' && c == '\n') { sb.deleteCharAt(sb.length() - 1); return sb.toString(); }
            sb.append((char) c);
            last = c;
        }
        return sb.length() == 0 ? null : sb.toString();
    }

    static void respondJson(OutputStream out, int status, String json) throws IOException {
        respond(out, status, "application/json", json.getBytes("UTF-8"));
    }

    static void respond(OutputStream out, int status, String ctype, byte[] body) throws IOException {
        String head = "HTTP/1.1 " + status + " " + statusText(status) + "\r\n"
                    + "Content-Type: " + ctype + "\r\n"
                    + "Content-Length: " + body.length + "\r\n"
                    + "Connection: close\r\n\r\n";
        out.write(head.getBytes("UTF-8"));
        out.write(body);
        out.flush();
    }

    static void serveFile(OutputStream out, String relPath, String ctype) throws IOException {
        Path p = Path.of(relPath);
        if (!Files.exists(p)) { respondJson(out, 404, "{\"error\":\"not found\"}"); return; }
        respond(out, 200, ctype, Files.readAllBytes(p));
    }

    static String mimeOf(String path) {
        if (path.endsWith(".css")) return "text/css";
        if (path.endsWith(".js")) return "application/javascript";
        if (path.endsWith(".html")) return "text/html";
        return "application/octet-stream";
    }

    static String statusText(int s) {
        return switch (s) {
            case 200 -> "OK";
            case 400 -> "Bad Request";
            case 403 -> "Forbidden";
            case 404 -> "Not Found";
            case 500 -> "Internal Server Error";
            default -> "Status";
        };
    }

    static String docToJson() {
        StringBuilder sb = new StringBuilder("{\"edits\":[");
        synchronized (EDITS) {
            for (int i = 0; i < EDITS.size(); i++) {
                if (i > 0) sb.append(',');
                Edit e = EDITS.get(i);
                sb.append("{")
                  .append("\"author\":\"").append(esc(e.authorDisplay())).append("\",")
                  .append("\"handle\":\"").append(esc(e.authorHandle())).append("\",")
                  .append("\"userId\":\"").append(esc(e.authorAppUid())).append("\",")
                  .append("\"shareTag\":").append(e.shareTag() == null ? "null" : "\"" + esc(e.shareTag()) + "\"").append(',')
                  .append("\"ts\":").append(e.ts()).append(',')
                  .append("\"content\":\"").append(esc(e.content())).append("\"")
                  .append("}");
            }
        }
        sb.append("]}");
        return sb.toString();
    }

    static boolean containsToken(String csv, String token) {
        for (String p : csv.split(",")) if (p.trim().equals(token)) return true;
        return false;
    }

    static String esc(String s) {
        if (s == null) return "";
        StringBuilder sb = new StringBuilder(s.length());
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '\\' -> sb.append("\\\\");
                case '"'  -> sb.append("\\\"");
                case '\n' -> sb.append("\\n");
                case '\r' -> sb.append("\\r");
                case '\t' -> sb.append("\\t");
                default   -> {
                    if (c < 0x20) sb.append(String.format("\\u%04x", (int) c));
                    else sb.append(c);
                }
            }
        }
        return sb.toString();
    }

    // Minimal JSON field extractor for {"content":"..."}; not a general
    // parser, but the chat app uses the same trick.
    static String extractStringField(String json, String field) {
        String key = "\"" + field + "\"";
        int i = json.indexOf(key);
        if (i < 0) return null;
        int colon = json.indexOf(':', i + key.length());
        if (colon < 0) return null;
        int q1 = json.indexOf('"', colon);
        if (q1 < 0) return null;
        StringBuilder sb = new StringBuilder();
        for (int j = q1 + 1; j < json.length(); j++) {
            char c = json.charAt(j);
            if (c == '\\' && j + 1 < json.length()) { sb.append(unesc(json.charAt(++j))); }
            else if (c == '"') return sb.toString();
            else sb.append(c);
        }
        return sb.toString();
    }

    static char unesc(char c) {
        return switch (c) {
            case 'n' -> '\n';
            case 'r' -> '\r';
            case 't' -> '\t';
            default  -> c;
        };
    }

    static void appendStoredEdit(Edit e) {
        try (BufferedWriter w = Files.newBufferedWriter(STATE_DIR.resolve("edits.log"),
                java.nio.file.StandardOpenOption.CREATE,
                java.nio.file.StandardOpenOption.APPEND)) {
            // store as one JSON object per line
            w.write("{\"author\":\"" + esc(e.authorDisplay()) + "\",");
            w.write("\"handle\":\"" + esc(e.authorHandle()) + "\",");
            w.write("\"userId\":\"" + esc(e.authorAppUid()) + "\",");
            w.write("\"shareTag\":" + (e.shareTag() == null ? "null" : "\"" + esc(e.shareTag()) + "\"") + ",");
            w.write("\"ts\":" + e.ts() + ",");
            w.write("\"content\":\"" + esc(e.content()) + "\"}\n");
        } catch (IOException ignored) {}
    }

    static Edit parseStoredEdit(String line) {
        String author = extractStringField(line, "author");
        String handle = extractStringField(line, "handle");
        String userId = extractStringField(line, "userId");
        String shareTag = extractStringField(line, "shareTag");
        String content = extractStringField(line, "content");
        long ts = 0;
        int tsIdx = line.indexOf("\"ts\":");
        if (tsIdx >= 0) {
            int end = line.indexOf(',', tsIdx);
            if (end < 0) end = line.indexOf('}', tsIdx);
            try { ts = Long.parseLong(line.substring(tsIdx + 5, end).trim()); } catch (Exception ignored) {}
        }
        if (handle == null || content == null) return null;
        return new Edit(handle, author == null ? handle : author, userId == null ? "" : userId, shareTag, ts, content);
    }
}
