"""Check the standalone model transport with a local OpenAI-compatible test endpoint."""
import json
import tempfile
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from server import Client, serve


class Model(BaseHTTPRequestHandler):
    calls = []

    def do_POST(self):
        assert self.path == "/v1/chat/completions"
        assert self.headers.get("Authorization") == "Bearer test-key"
        Model.calls.append(json.loads(self.rfile.read(int(self.headers["content-length"]))))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps({"choices": [{"message": {"content": "@helper Done"}}]}).encode())


def check(port):
    owner = Client(port, "owner")
    editor = Client(port, "editor")
    assert owner("state")["owner"] and not editor("state")["owner"]
    editor("agents", add="model", handle="helper", status=403)
    assert [a["key"] for a in owner("agents")] == ["model"]
    bot = owner("agents", add="model", handle="helper")["bot"]
    editor("direct", person=bot, status=400)
    dm = editor("direct", person=owner.me)["room"]
    owner("agents", room=dm, add="model", handle="helper", status=403)
    owner.send(dm, "@helper private DM")
    owner.send(2, "@helper in another channel")
    editor.send(1, "@helper owner only")
    assert not Model.calls
    owner("agents", remove=bot)
    owner("agents", add="model", handle="helper", shared=True)
    top = owner.send(1, "Not model context")
    for _ in range(2):
        editor("send", room=1, parent=top, body="@helper one question", nonce="one")
    for _ in range(100):
        messages = owner("state", parent=top)["thread"]
        if len(messages) == 3:
            break
        time.sleep(.03)
    assert messages[-1]["body"] == "@helper Done"
    assert messages[-1]["author"] == bot
    assert messages[-1]["parent"] == top
    assert messages[1]["agentStatus"] == "done"
    owner("agents", remove=bot)
    editor.send(1, "@helper removed")
    assert Model.calls == [{"model": "local", "messages": [{"role": "user", "content": "one question"}]}]
    print("Standalone agent scopes, delivery, payload and deduplication passed")


@contextmanager
def model_server():
    Model.calls.clear()
    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        env = dict(RELAY_AGENT_URL=f"http://127.0.0.1:{server.server_port}/v1/chat/completions",
                   RELAY_AGENT_MODEL="local", RELAY_AGENT_KEY="test-key")
        try:
            yield env
        finally:
            server.shutdown()


if __name__ == "__main__":
    with model_server() as env, tempfile.TemporaryDirectory() as tmp:
        with serve(tmp, False, agent_env=env) as port:
            check(port)
