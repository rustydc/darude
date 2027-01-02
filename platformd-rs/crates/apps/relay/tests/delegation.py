"""End-to-end check with platformd and packaged relay, basic-chat and llm-fake."""
import base64
import hashlib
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
        wait_for_status(grain, "ready")
        return grain

    def wait_for_status(grain, status):
        for _ in range(100):
            if any(i["id"] == grain and i["status"] == status for i in request("/api/instances")):
                return
            time.sleep(.25)
        raise AssertionError(f"{grain} failed to reach {status}")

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
    assert len(tools()["tools"]) == 11
    assert "general" in call("conversations")
    assert "edit" in call("post", roomId=1, text="blocked").lower()
    assert not relay("state")["feed"]
    tars = next(p for p in relay("state")["people"] if p.get("apiHandle") == "tars")
    assert tars["name"] == "TARS"
    private = relay("channel", name="research", topic="", private=True)["room"]
    relay("send", room=private, body="internal plans", nonce="plans")
    assert "research" not in call("conversations")
    relay("membership", room=private, person=tars["id"], add=True)
    assert "internal plans" in call("history", roomId=private)
    relay("membership", room=private, person=tars["id"], add=False)
    assert "internal plans" not in call("history", roomId=private)
    assert "research" not in call("conversations")
    room = relay("direct", person=tars["id"])["room"]
    first = relay("send", room=room, body="DM just for TARS", nonce="first")["id"]
    assert "DM just for TARS" in call("history", roomId=room)
    if os.environ.get("RELAY_TEST_VOLUME"):
        volume_transfer(request, chat, tools()["handle"], endpoint, me, room)
    revoke(view)

    edit = grant("edit")
    relay("sidebar", layout=dict(revision=0, sections=[
        dict(name="Favorites", rooms=[private, 2]), dict(name="", rooms=[3, 1])]))
    relay("archive", room=2, archived=True)
    assert "archived" in call("post", roomId=2, text="blocked", nonce="archived-test").lower()
    assert not relay("state", room=2)["feed"]
    icon = Path(__file__).resolve().parents[1] / "assets" / "icon-192.png"
    emoji = relay("addEmoji", name="roger", data=base64.b64encode(icon.read_bytes()).decode())
    for _ in range(2):
        call("post", roomId=room, text="Got it :roger:", nonce="reply", parentId=first)
    thread = relay("state", room=room, parent=first)["thread"]
    assert len(thread) == 2 and thread[-1]["author"] == tars["id"] and thread[-1]["body"] == "Got it :roger:"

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

    # A direct connection retains the offerer's browser membership. A
    # separate grant to TARS above never got the owner's private access.
    request("/api/powerbox/offer", dict(target=chat, source=source, interface="relay.v1",
                                       rights=["view"], label="shared"))
    assert "DM just for TARS" in call("search", query="DM just")
    assert "internal plans" in call("history", roomId=private)
    assert "edit" in call("post", roomId=private, text="blocked").lower()
    assert len(relay("state")["people"]) == 2
    # Force fresh sessions on both ends before rediscovering the grant.
    for grain in (chat, source):
        request(f"/api/instances/{grain}/stop", {})
        wait_for_status(grain, "stopped")
    for grain in (source, chat):
        request(f"/api/instances/{grain}/wake", {})
        wait_for_status(grain, "ready")
    assert relay("state")["emoji"] == [emoji]
    assert request(f"/app/{source}/emoji/{emoji['id']}", raw=True).startswith(b"\x89PNG")
    assert "internal plans" in call("history", roomId=private)
    assert "edit" in call("post", roomId=private, text="still blocked").lower()
    assert len(relay("state")["people"]) == 2
    invoke = f"/api/grain/{source}/invoke"

    def direct(method, **args):
        return request(invoke, dict(interface="relay.v1", method=method, params=args))["result"]

    listing = direct("conversations")
    assert int(listing["me"]) == me
    assert next(r for r in listing["rooms"] if int(r["roomId"]) == 2)["archived"]
    assert relay("state")["sidebar"]["sections"][0]["rooms"] == [private, 2]
    relay("archive", room=2, archived=False)
    direct("post", roomId=2, text="Open again", nonce="restored")
    assert relay("state", room=2)["feed"][0]["body"] == "Open again"
    print("Personal sections and archive enforcement survived a grain restart")
    assert int(direct("direct", memberId=tars["id"])["roomId"]) == room
    direct("post", roomId=private, text="Via API", nonce="mine")
    last = relay("state", room=private)["feed"][-1]
    assert last["author"] == me and not last.get("apiHandle") and last["body"] == "Via API"
    print("Relay shared account identity, service account isolation, callbacks and revocation passed")

    # Prompt mode records this attempt before DNS. No Internet is required.
    request("/api/egress/mode", dict(instanceId=source, mode="prompt"))
    assert relay("state")["linkPreviews"]
    relay("send", room=private, body="https://private.example/test", nonce="no-preview")
    relay("send", room=1, body="https://public.example/test", nonce="preview")
    for _ in range(50):
        pending = [p["host"] for p in request("/api/egress/pending")["pending"]
                   if p["instanceId"] == source]
        if pending:
            break
        time.sleep(.1)
    assert pending == ["public.example"], pending
    message = relay("state")["feed"][-1]
    assert message["link"] == "https://public.example/test" and not message.get("linkTitle")
    print("Relay honored Darude egress prompts and kept private links local")


def volume_transfer(request, chat, relay, endpoint, me, room):
    # A fake model emits two real tool calls per turn. Derive the same
    # content-addressed ref as agent_core::content_blob_id so the scripted
    # second call can name the first call's blob without a model provider.
    def ref(chunk):
        value = 0xcbf29ce484222325
        for byte in base64.b64encode(chunk):
            value = ((value ^ byte) * 0x100000001b3) & 0xffffffffffffffff
        return f"blob://f{value:016x}"

    def invoke(*steps):
        steps = (("expand", dict(handle=relay)), ("expand", dict(handle=fs)), *steps)
        task = "\n".join(f"!tool {method} {json.dumps(args)}" for method, args in steps)
        run = dict(interface="subagent.v1", method="run", params=dict(task=task))
        return request(f"/api/grain/{chat}/invoke", run)["result"]["result"]

    volume = request("/api/volumes", dict(name="transfers"))["id"]
    grant = request(f"/api/volumes/{volume}/share", dict(instanceId=chat, rights=["read", "write"]))
    caps = request(f"/app/{chat}/api/tools")["caps"]
    fs = next(c["handle"] for c in caps if c["interface"] in ("fs.v1","FsV1"))
    size = 4 * 1024 * 1024
    raw = b"".join(bytes([i])*size for i in range(25))
    meta = dict(op="send", me=me, nonce="binary", body="", room=room, file=dict(name="clip.bin"))
    msg = request(endpoint, json.dumps(meta).encode()+b"\n"+raw)["id"]
    assert request(endpoint.removesuffix("api")+f"files/{msg}",raw=True) == raw
    path = "incoming/clip.part"
    for offset in range(0,len(raw),size):
        blob = ref(raw[offset:offset+size])
        read = (relay+"_attachment", dict(messageId=msg, offset=offset, limit=size))
        write = ((fs+"_appendFile", dict(path=path,blob=blob,offset=offset)) if offset else
                 (fs+"_writeFile", dict(path=path,blob=blob)))
        reply = invoke(read,write)
        assert blob in reply and '"error":' not in reply, reply[-800:]
    reply = invoke((fs+"_rename", {"from":path, "to":"clip.bin"}))
    assert '"error":' not in reply, reply[-800:]
    # The volume browser caps one HTTP download at 64 MiB. Check the
    # entire file via the volume API, then read back the final range.
    reply = invoke((fs+"_hash",dict(path="clip.bin")))
    assert hashlib.sha256(raw).hexdigest() in reply, reply[-800:]
    reply = invoke((fs+"_readFile",dict(path="clip.bin",offset=len(raw)-size,limit=size)))
    assert blob in reply, reply
    request(f"/api/volumes/{volume}/shares/{grant['capabilityId']}", method="DELETE")
    print("100 MB sent through Relay and reassembled byte for byte by agent tools on a volume")


def run(directory, check=check):
    env = dict(os.environ, DARUDE_DATA_DIR=str(directory), DARUDE_BIND_HOST="127.0.0.1",
               DARUDE_PORT=str(PORT), DARUDE_PATH_PROXY="1")
    env.setdefault("DARUDE_WORKSPACE", str(ROOT))
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}),
        urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))

    def request(path, body=None, method=None, raw=False, headers=None):
        binary = isinstance(body,bytes)
        data = body if binary or body is None else json.dumps(body).encode()
        req = urllib.request.Request(BASE + path, data=data, method=method,
            headers={"Content-Type": "application/octet-stream" if binary else "application/json",
                     **(headers or {})})
        result = opener.open(req, timeout=45).read()
        return result if raw else json.loads(result or b"null")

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
