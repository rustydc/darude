"""Exercise the same binary on loopback TCP and Darude's HTTP socket."""
import base64
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import contextmanager

BINARY = Path(sys.argv[1] if len(sys.argv) > 1 else "../../../target/debug/relay").resolve()


@contextmanager
def serve(directory, grain, port=0, invite=None, agent_env=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DARUDE_", "RELAY_"))}
    env.update(agent_env or {})
    path = str(Path(directory) / "http.sock")
    if grain:
        env.update(DARUDE_HTTP_SOCKET=path, DARUDE_STATE_DIR=directory)
    else:
        env.update(RELAY_BIND=f"127.0.0.1:{port}", RELAY_DATA=directory)
        if invite:
            env.update(RELAY_INVITE=invite)
    proc = subprocess.Popen([BINARY], env=env, stdout=subprocess.PIPE, text=True)
    try:
        if grain:
            for _ in range(100):
                if os.path.exists(path) and proc.poll() is None:
                    break
                time.sleep(.025)
            yield path
        else:
            yield int(proc.stdout.readline().split("http://127.0.0.1:")[1].split()[0])
    finally:
        proc.terminate()
        proc.wait(timeout=5)
        if grain:
            Path(path).unlink(missing_ok=True)


class Client:
    def __init__(self, target, name, permissions="edit", invite=""):
        self.headers = {"Content-Type": "application/json",
                        "X-Darude-User-Id": name, "X-Darude-Display-Name": name,
                        "X-Darude-Permissions": permissions}
        self.target = target
        self.me = None
        self.me = self("join", invite=invite)["me"]

    def __call__(self, op, status=200, **fields):
        conn = http.client.HTTPConnection("127.0.0.1", self.target, timeout=3)
        if isinstance(self.target, str):
            conn.sock = socket.socket(socket.AF_UNIX)
            conn.sock.connect(self.target)
        if op == "file":
            conn.request("GET", "/files/" + str(fields["id"]), headers=self.headers)
        else:
            conn.request("POST", "/api", json.dumps(dict(op=op, me=self.me, **fields)), self.headers)
        res = conn.getresponse()
        cookie = res.getheader("Set-Cookie")
        if cookie:
            self.headers["Cookie"] = cookie.split(";")[0]
        data = res.read()
        conn.close()
        assert res.status == status, (op, res.status, data[:200])
        return data if op == "file" else json.loads(data)

    def send(self, room, body, **args):
        return self("send", room=room, body=body, nonce=str(uuid.uuid4()), **args)["id"]


def check(grain):
    with tempfile.TemporaryDirectory() as directory:
        with serve(directory, grain) as target:
            a = Client(target, "Aria", "owner")
            if grain:
                a("agents", status=400)
                assert a("state")["agents"] == []
            else:
                assert a("agents") == []
            a("agents", add="scout", handle="old", status=400)
            b = Client(target, "Blair")
            c = Client(target, "Cara", "view")
            if grain:
                assert Client(target, "Aria").me == a.me
                b.headers["X-Darude-Display-Name"] = "Blair Lee"
                b("state")
                members = {p["name"]: p["darudeId"] for p in c("state")["people"]}
                assert members == {"Aria": "Aria", "Blair Lee": "Blair", "Cara": "Cara"}
                c("channel", name="no", topic="", status=403)
                c("send", room=1, body="hi", nonce="x", status=403)
                c("direct", person=a.me, status=403)
                a("profile", name="Cara", avatar=1, status=403)
                c.headers["X-Darude-Permissions"] = "review"
                c("state", status=403)
                c.headers["X-Darude-Permissions"] = "view"
            else:
                assert Client(target, "Aria", "owner").me != a.me
                a("profile", name="Aria", avatar=4)
                people = b("state")["people"]
                assert all(p["darudeId"] is None for p in people)
                assert a.headers["Cookie"].split("=", 1)[1] not in json.dumps(people)
                assert next(p for p in people if p["id"] == a.me)["avatar"] == 4
            room = a("channel", name="Test team", topic="Team chat")["room"]
            a("channel", name="test-team", topic="", status=400)
            root = a.send(room, "Hello world")
            b("react", id=root, emoji="🚀")
            b("edit", id=root, body="nope", status=403)
            a("edit", id=root, body="Hello team")
            b("pin", id=root)
            c("save", id=root)
            assert not a("find", kind="saved")
            assert c("find", kind="saved")[0]["id"] == root
            assert b("find", kind="pins", room=room)[0]["reactions"][0]["emoji"] == "🚀"
            reply = b.send(room, "Reply", parent=root)
            assert a("find", kind="threads")[0]["replies"] == 1
            assert a("state", room=room, parent=root)["thread"][1]["id"] == reply
            assert c("state")["rooms"][-1]["unread"] == 2
            c("read", room=room, through=reply)
            assert not c("state")["rooms"][-1]["unread"]
            dm = b("direct", person=a.me)["room"]
            assert dm == a("direct", person=b.me)["room"]
            secret = b.send(dm, "Confidential", file=dict(name="gift.txt", data=base64.b64encode(b"gift").decode()))
            assert a("file", id=secret) == b"gift"
            assert b("find", kind="search", query="confid")[0]["id"] == secret
            assert dm not in [r["id"] for r in c("state")["rooms"]]
            c("state", room=dm, status=403)
            c("file", id=secret, status=403)
            c("save", id=secret, status=403)
            assert not c("find", kind="search", query="confid")
            assert not c("state", room=room, parent=secret)["thread"]
            b("send", room=room, body="test", parent=secret, nonce="abc", status=400)
            b("send", room=dm, body="invalid", file=dict(name="x", data="%"), nonce="bad", status=400)
            assert len(a("state", room=dm)["feed"]) == 1
            b("delete", id=secret)
            a("file", id=secret, status=403)
            a("delete", id=root)
            assert a("state", room=room)["feed"][0]["deleted"]
            b("delete", id=reply)
            assert not a("state", room=room)["feed"]
            for _ in range(2):
                a("send", room=room, body="once", nonce="retry")
        with serve(directory, grain, target) as restarted:
            a.target = restarted
            assert len(a("state", room=room)["feed"]) == 1
            assert a("state", room=room)["feed"][0]["body"] == "once"
            print("Grain" if grain else "Standalone", "passed, including restart")


if __name__ == "__main__":
    check(True)
    check(False)
    with tempfile.TemporaryDirectory() as tmp, serve(tmp, False, invite="private") as target:
        member = Client(target, "Alice", invite="private")
        member.headers.pop("Cookie")
        member("join", invite="wrong", status=401)
        print("Invite check passed")
