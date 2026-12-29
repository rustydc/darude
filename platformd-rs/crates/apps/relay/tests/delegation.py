"""End-to-end check with platformd and packaged relay, basic-chat and llm-fake."""
import http.cookiejar
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import time
import urllib.request


ROOT = Path(__file__).resolve().parents[5]
PORT = int(os.environ.get("RELAY_TEST_PORT", "17841"))
BASE = f"http://127.0.0.1:{PORT}"


def check(request, launched):
    packages = {p["app_id"]: p["id"] for p in request("/api/apps")}

    def launch(app):
        grain = request(f"/api/apps/{packages[app]}/launch", {"name": app})["instanceId"]
        launched.append(grain)
        for _ in range(100):
            if any(i["id"] == grain and i["status"] == "ready" for i in request("/api/instances")):
                return grain
            time.sleep(.25)
        raise AssertionError(f"{app} failed to start")

    source = launch("relay")
    model = launch("llm-fake")
    chat = launch("basic-chat")
    request("/api/powerbox/offer", dict(target=chat, source=model, slot="llm", interface="llm.chat.v1"))
    agent = request("/api/service-accounts", dict(handle="tars", displayName="TARS"))["serviceAccount"]
    account = "/api/service-accounts/" + agent["id"]
    request(account + "/bind", dict(instanceId=chat))
    endpoint = f"/app/{source}/api"
    me = request(endpoint, dict(op="join"))["me"]

    def relay(op, **params):
        return request(endpoint, dict(op=op, me=me, **params))

    def tools():
        caps = request(f"/app/{chat}/api/tools")["caps"]
        return next((c for c in caps if c["interface"] in ("relay.v1", "RelayV1")), None)

    def grant(right):
        share = request(f"/api/instances/{source}/share", dict(handle="tars", permissions=[right]))
        assert share["delivered"] == 1 and not share["deliveryErrors"], share
        return share["capabilityId"]

    def revoke(cap):
        request(f"{account}/grants/{cap}", method="DELETE")
        assert tools() is None

    def call(method, **args):
        task = f"!tool {tools()['handle']}_{method} {json.dumps(args)}"
        run = dict(interface="subagent.v1", method="run", params=dict(task=task))
        return request(f"/api/grain/{chat}/invoke", run)["result"]["result"]

    view = grant("view")
    assert len(tools()["tools"]) == 8
    assert "general" in call("conversations")
    assert "edit" in call("post", roomId=1, text="blocked").lower()
    assert not relay("state")["feed"]
    tars = next(p for p in relay("state")["people"] if p.get("apiHandle") == "tars")
    assert tars["name"] == "TARS"
    room = relay("direct", person=tars["id"])["room"]
    first = relay("send", room=room, body="DM just for TARS", nonce="first")["id"]
    assert "DM just for TARS" in call("history", roomId=room)
    revoke(view)

    edit = grant("edit")
    for _ in range(2):
        call("post", roomId=room, text="Got it", nonce="reply", parentId=first)
    thread = relay("state", room=room, parent=first)["thread"]
    assert len(thread) == 2 and thread[-1]["author"] == tars["id"] and thread[-1]["body"] == "Got it"

    # Exercise the callback crossing through the model, with real revocation.
    conversation = f"/app/{chat}/api/conversations/c1"
    args = dict(roomId=0, mentionsOnly=True, notifyMe="cap://trigger_v1")
    task = ('Subscribe to Relay\n!tool self_notify_notifyMe {"memo":"Relay wake","wake":"immediate"}\n'
            f'!tool {tools()["handle"]}_watch {json.dumps(args)}')
    result = request(conversation + "/send", dict(content=task))
    assert "cap://watch" in result["reply"], result

    def wakes():
        return [m["content"] for m in request(conversation)["messages"]
                if m["role"] == "user" and "[notification] Relay wake" in m["content"]]

    relay("send", room=room, body="private contents", nonce="ping")
    for _ in range(50):
        if wakes():
            break
        time.sleep(.2)
    events = wakes()
    assert len(events) == 1 and "relay.message" in events[0] and "private contents" not in events[0]
    revoke(edit)
    relay("send", room=room, body="after revoke", nonce="revoked")
    time.sleep(3)  # Relay polls every second.
    assert wakes() == events

    # The offerer's API identity has its own inbox.
    request("/api/powerbox/offer", dict(target=chat, source=source, interface="relay.v1",
                                       rights=["view"], label="shared"))
    assert '"messages":[]' in call("search", query="DM just")
    assert any(p.get("apiHandle") == "tester" for p in relay("state")["people"])
    print("Relay tools, delegated DMs, callbacks and revocation passed")


def run(directory, check=check):
    env = dict(os.environ, DARUDE_DATA_DIR=str(directory), DARUDE_BIND_HOST="127.0.0.1",
               DARUDE_PORT=str(PORT), DARUDE_PATH_PROXY="1")
    env.setdefault("DARUDE_WORKSPACE", str(ROOT))
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}),
        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))

    def request(path, body=None, method=None):
        data = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(BASE + path, data=data, method=method,
                                     headers={"Content-Type": "application/json"})
        return json.loads(opener.open(req, timeout=15).read() or b"null")

    launched = []
    log = directory / "platformd.log"
    binary = os.environ.get("BIN", ROOT / "platformd-rs/target/debug/platformd")
    with log.open("w") as output, subprocess.Popen([binary], env=env, stdout=output, stderr=output) as server:
        try:
            for _ in range(100):
                token = re.search(r"setup\?token=([A-Za-z0-9_-]+)", log.read_text())
                if token or server.poll() is not None:
                    break
                time.sleep(.15)
            assert token and server.poll() is None, "platformd startup failed"
            request("/setup", dict(token=token[1], handle="tester", displayName="Tester",
                                   password=secrets.token_urlsafe(24)))
            check(request, launched)
        except Exception:
            print("\n".join(line[-300:] for line in log.read_text().splitlines()
                            if "ERROR" in line or "WARN" in line)[-1600:])
            raise
        finally:
            for grain in launched:
                try:
                    request(f"/api/instances/{grain}/stop", {})
                    # Stop is asynchronous. Give the supervisor time to reap
                    # the sandbox before its temporary run directory vanishes.
                    for _ in range(100):
                        if not any(i["id"] == grain and i["status"] != "stopped"
                                   for i in request("/api/instances")):
                            break
                        time.sleep(.1)
                except OSError:
                    pass
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="darude-relay-") as temp:
        run(Path(temp))
