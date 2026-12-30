"""Exercise the same binary on loopback TCP and Darude's HTTP socket."""
import base64
import http.client
import json
import os
import sqlite3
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
        conn = http.client.HTTPConnection("127.0.0.1", self.target, timeout=20)
        if isinstance(self.target, str):
            conn.sock = socket.socket(socket.AF_UNIX)
            conn.sock.connect(self.target)
        if op in ("file", "emoji"):
            path = "/files/" if op == "file" else "/emoji/"
            conn.request("GET", path + str(fields["id"]), headers=self.headers)
        elif op == "upload":
            raw = fields.pop("raw")
            meta = json.dumps(dict(op="send", me=self.me, **fields)).encode() + b"\n"
            headers = {**self.headers, "Content-Type": "application/octet-stream"}
            conn.request("POST", "/api", meta + raw, headers=headers)
        else:
            conn.request("POST", "/api", json.dumps(dict(op=op, me=self.me, **fields)), self.headers)
        res = conn.getresponse()
        cookie = res.getheader("Set-Cookie")
        if cookie:
            self.headers["Cookie"] = cookie.split(";")[0]
        data = res.read()
        conn.close()
        assert res.status == status, (op, res.status, data[:200])
        return data if op in ("file", "emoji") else json.loads(data)

    def send(self, room, body, **args):
        return self("send", room=room, body=body, nonce=str(uuid.uuid4()), **args)["id"]


def channels(grain):
    with tempfile.TemporaryDirectory() as directory:
        with serve(directory, grain) as target:
            owner = Client(target, "Owner", "owner")
            a, b = Client(target, "Ada"), Client(target, "Bea")
            private = a("channel", name="launch", topic="", private=True, members=[b.me, owner.me])["room"]
            public = a("channel", name="team", topic="")["room"]
            dm = a("direct", person=b.me)["room"]
            group = a("group", members=[owner.me, b.me])["room"]
            layout = dict(revision=0, sections=[
                dict(name="Projects", rooms=[private, public], collapsed=True),
                dict(name="", rooms=[2, 1])])
            b("sidebar", layout=layout)
            b("sidebar", layout=layout, status=409)
            sections = b("state")["sidebar"]["sections"]
            assert sections[0] == layout["sections"][0] and sections[1]["rooms"] == [2, 1, 3]
            assert a("state")["sidebar"]["sections"][0]["rooms"] == [1, 2, 3, private, public]
            for rooms in [[dm], [group], [1, 1], [12345]]:
                b("sidebar", layout=dict(revision=1, sections=[dict(name="", rooms=rooms)]), status=400)
            if grain:
                reader = Client(target, "Bea", "view")
                reader("sidebar", layout=dict(revision=1, sections=sections))
                reader("archive", room=public, archived=True, status=403)

            for r in (1, dm, group, private):
                owner("archive", room=r, archived=True, status=403)
            a("archive", room=dm, archived=True, status=403)
            owner("archive", room=2, archived=True)
            owner("archive", room=2, archived=False)
            assert a("state", room=public)["canArchive"] and not b("state", room=public)["canArchive"]
            b("archive", room=public, archived=True, owner=True, status=403)
            msg = b.send(public, "archived-history", file=dict(name="log.txt", data="YWJj"))
            b("call", room=public, action="join")
            a("archive", room=public, archived=True)
            snapshot = a("state", room=public)
            assert str(public) not in snapshot["calls"]
            assert next(r for r in snapshot["rooms"] if r["id"] == public)["unread"] == 0
            assert snapshot["feed"][0]["id"] == msg
            assert b("find", kind="search", query="archived-history")[0]["id"] == msg
            assert a("file", id=msg) == b"abc"
            b("save", id=msg)
            for op, data in [
                ("send", dict(body="blocked", nonce="blocked")),
                ("send", dict(body="reply", nonce="reply", parent=msg)),
                ("upload", dict(file=dict(name="test"), raw=b"abc", body="", nonce="file")),
                ("edit", dict(id=msg, body="changed")), ("delete", dict(id=msg)),
                ("react", dict(id=msg, emoji="👍")), ("pin", dict(id=msg)),
                ("topic", dict(topic="changed")), ("call", dict(action="join")), ("typing", {}),
                ("removePreview", dict(id=msg)),
            ]:
                assert "archived" in b(op, room=public, status=400, **data)["error"]
            a("archive", room=private, archived=True)
            a("membership", room=private, person=b.me, add=False)
            a("membership", room=private, person=b.me, add=True, status=400)
            b("state", room=private, status=403)
            assert b("state")["sidebar"]["sections"][0]["rooms"] == [public]
        with serve(directory, grain, target) as restarted:
            owner.target = a.target = b.target = restarted
            assert b("state")["sidebar"]["sections"][0]["rooms"] == [public]
            b("send", room=public, body="still archived", nonce="late", status=400)
            b("archive", room=public, archived=False, status=403)
            owner("archive", room=public, archived=False)
            b.send(public, "restored", parent=msg)
            assert a("state", room=public, parent=msg)["thread"][1]["body"] == "restored"
            a("archive", room=private, archived=False)
            print("Grain" if grain else "Standalone", "personal sections, archiving and restore passed")


def custom_emoji(grain):
    image = (Path(__file__).resolve().parents[1] / "assets" / "icon-192.png").read_bytes()
    data = base64.b64encode(image).decode()
    with tempfile.TemporaryDirectory() as directory:
        with serve(directory, grain) as target:
            owner = Client(target, "Owner", "owner")
            creator, other = Client(target, "Creator"), Client(target, "Other")
            added = creator("addEmoji", name="Big_Win", data=data)
            assert added["name"] == "big_win" and added["creator"] == creator.me
            assert other("state")["emoji"] == [added]
            owner("addEmoji", name="big_win", data=data, status=409)
            owner("addEmoji", name="bad/code", data=data, status=400)
            owner("addEmoji", name="oops", data=base64.b64encode(b"<svg/>").decode(), status=400)
            owner("addEmoji", name="large", data="A"*3000000, status=400)
            eid = added["id"]
            other("removeEmoji", id=eid, owner=True, status=403)
            if grain:
                reader = Client(target, "Reader", "view")
                reader("addEmoji", name="other", data=data, status=403)
                reader("removeEmoji", id=eid, status=403)
                assert reader("emoji", id=eid).startswith(b"\x89PNG")
                reader.headers["X-Darude-Permissions"] = ""
                reader("emoji", id=eid, status=403)
            else:
                guest = Client(target, "Guest")
                del guest.headers["Cookie"]
                guest("emoji", id=eid, status=401)
            msg = creator.send(1, "Thanks :big_win:")
            other("react", id=msg, emoji=":unknown:", status=400)
            creator("react", id=msg, emoji=":big_win:")
            other("react", id=msg, emoji=":big_win:")
            other("react", id=msg, emoji=":big_win:")
            assert owner("state")["feed"][0]["reactions"] == [{"emoji": ":big_win:", "people": str(creator.me)}]
        with serve(directory, grain, target) as restarted:
            owner.target = creator.target = restarted
            assert owner("state")["emoji"] == [added]
            png = owner("emoji", id=eid)
            assert int.from_bytes(png[16:20], "big") == 128
            owner("removeEmoji", id=eid)
            assert [e["kind"] for e in creator("activity")["events"]] == ["sent"]
            owner("emoji", id=eid, status=404)
            old = creator("state")["feed"][0]
            assert old["body"] == "Thanks :big_win:" and not old["reactions"]
            new = creator("addEmoji", name="tiny", data=data)
            assert new["id"] != eid
            creator("removeEmoji", id=new["id"])
            assert not owner("state")["emoji"]
    print("Custom emoji passed in", "grain" if grain else "standalone")


def private_conversations(grain):
    with tempfile.TemporaryDirectory() as directory:
        with serve(directory, grain) as target:
            a, b, c, d = [Client(target, name) for name in ("Ari", "Ben", "Cam", "Dee")]
            group = a("group", members=[c.me, b.me, b.me])["room"]
            assert c("group", members=[b.me, a.me, c.me])["room"] == group
            assert a("group", members=[b.me, d.me])["room"] != group
            b("group", members=[a.me, a.me, b.me], status=400)
            a("group", members=[b.me, 999], status=400)
            a("membership", room=group, person=d.me, add=True, status=403)
            a("topic", room=group, topic="not a channel", status=403)
            a("membership", room=1, person=b.me, add=False, status=403)
            a("channel", name="vault", topic="", private=True, members=[999], status=400)
            private = a("channel", name="vault", topic="private", private=True, members=[b.me])["room"]
            a("topic", room=private, topic="confidential")
            if not grain:
                for room in (private, group):
                    a("agents", room=room, status=403)
            for room in (private, group):
                msg = a.send(room, "Only insiders", file=dict(name="memo.txt", data="YWJj"))
                b("save", id=msg)
                b.send(room, "Reply", parent=msg)
                assert b("file", id=msg) == b"abc"
                assert room not in [r["id"] for r in d("state")["rooms"]]
                d("state", room=room, parent=msg, status=403)
                d("topic", room=room, topic="intruder", status=403)
                d("file", id=msg, status=403)
                d("alerts", room=room, level="all", status=403)
                d("typing", room=room, status=403)
                d("call", room=room, action="join", status=403)
                d("send", room=room, nonce="x", body="no", status=403)
                d("react", id=msg, emoji="x", status=403)
                assert not d("find", kind="search", query="insiders")
                assert not d("find", kind="search", query="memo.txt")
            assert "group:" not in json.dumps(a("state"))
            b("membership", room=private, person=d.me, add=True, status=403)
            b("membership", room=private, person=a.me, add=False, status=403)
            a("membership", room=private, person=a.me, add=False, status=403)
            d("membership", room=private, person=d.me, add=True, status=403)
            a("membership", room=private, person=c.me, add=True)
            assert c("state", room=private)["feed"][0]["body"] == "Only insiders"
            c("membership", room=private, person=c.me, add=False)
            c("state", room=private, status=403)
            first = a("call", room=private, action="join")["session"]
            second = b("call", room=private, action="join")["session"]
            b("call", room=private, action="sync", session=second,
              signals=[dict(to=first, kind="offer", data="sdp")])
            b("typing", room=private)
            assert str(private) not in d("state").get("calls", {})
            a("membership", room=private, person=b.me, add=False)
            assert a("state", room=private)["typing"] == []
            sync = a("call", room=private, action="sync", session=first)
            assert not sync["peers"] and not sync["signals"]
            b("call", room=private, action="sync", session=second, status=403)
            b("state", room=private, status=403)
            for kind in ("saved", "threads", "search"):
                assert [m["room"] for m in b("find", kind=kind, query="insiders")] == [group]
            if grain:
                b.headers["X-Darude-Permissions"] = "view"
                b("group", members=[a.me, c.me], status=403)
                b("send", room=group, body="no", nonce="read-only", status=403)
        with serve(directory, grain, target) as restarted:
            a.target = b.target = restarted
            assert a("group", members=[b.me, c.me])["room"] == group
            assert b("state", room=group)["feed"][0]["body"] == "Only insiders"
            b("state", room=private, status=403)
            print("Private channels and group DMs passed", "in grain" if grain else "standalone")


def upload_limit():
    with tempfile.TemporaryDirectory() as directory, serve(directory, True) as target:
        a, b = Client(target, "Alice"), Client(target, "Bob")
        room = a("channel", name="large", topic="", private=True)["room"]
        data = bytes(range(256)) * (100 * 4096)
        meta = dict(room=room, body="Large", nonce="large", file=dict(name="file.bin"))
        msg = a("upload", **meta, raw=data)["id"]
        assert a("file", id=msg) == data
        b("file", id=msg, status=403)
        b("upload", **meta, raw=b"hidden", status=403)
        a("upload", **{**meta, "nonce":"overflow"}, raw=data + b"x", status=413)
        assert len(a("state", room=room)["feed"]) == 1
        print("100 MB attachment round trip and rejection above limit passed")


def activity(grain):
    with tempfile.TemporaryDirectory() as directory:
        with serve(directory, grain) as target:
            a, b, c = [Client(target, name) for name in ("Alex", "Bella", "Chen")]
            handle = next(p["mentionHandle"] for p in a("state")["people"] if p["id"] == a.me)
            def events(client=a):
                return client("activity")["events"]
            a("alerts", room=1, level="off")
            assert not events()
            b.send(1, f"Ordinary chat: name@{handle} @{handle}2")
            root = a.send(1, "Planning")
            reply = b.send(1, "Our plan", parent=root)
            tag = c.send(1, f"@{handle.lower()} @{handle}!", parent=root)
            dm = a("direct", person=b.me)["room"]
            incoming = b.send(dm, "Private")
            group = a("group", members=[b.me,c.me])["room"]
            group_msg = b.send(group, "", file={"name":"map.txt", "data":"YWJj"})
            a("react", id=reply, emoji="👍")
            b("react", id=root, emoji="🌮")
            stream = events()
            assert [(e["kind"], e["id"]) for e in stream] == [
                ("reaction",root),("reaction",reply),("dm",group_msg),("dm",incoming),
                ("mention",tag),("reply",reply),("sent",root)]
            assert stream[0]["actor"] == b.me and stream[0]["emoji"] == "🌮"
            assert stream[1]["actor"] == a.me and stream[1]["parent"] == root
            assert stream[2]["filename"] == "map.txt"
            assert events(c)[0]["id"] == group_msg and all(e["room"] != dm for e in events(c))
            assert [e["kind"] for e in events(b) if e["id"] == tag] == ["reply"]
            actual = a.me
            a.me = b.me
            a("activity", status=409)
            a.me = actual
            b("react", id=root, emoji="🌮")
            assert all(e["emoji"] != "🌮" for e in events()+events(b))
            b("edit", id=reply, body="New plan")
            assert events()[0]["body"] == "New plan" and events()[0]["seq"] == stream[1]["seq"]
            b("delete", id=reply)
            assert all(e["id"] != reply for e in events())
            unrelated = c.send(2, "Unrelated")
            c("edit", id=unrelated, body=f"Hey @{handle}")
            assert events()[0]["kind"] == "mention" and events()[0]["id"] == unrelated
            c("edit", id=unrelated, body="Never mind")
            assert all(e["id"] != unrelated for e in events())
            private = b("channel", name="plans", topic="", private=True, members=[a.me])["room"]
            secret = b.send(private, f"@{handle} secret")
            a("react", id=secret, emoji="👍")
            assert [e["id"] for e in events()[:2]] == [secret, secret]
            b("membership", room=private, person=a.me, add=False)
            assert all(e["room"] != private for e in events())
            if grain:
                a.headers["X-Darude-Permissions"] = "view"
            saved = events()
        with serve(directory, grain, target) as restarted:
            a.target = restarted
            assert events() == saved
            if grain:
                a.headers["X-Darude-Permissions"] = "edit"
            for i in range(55):
                a.send(1, str(i))
            first = a("activity")
            assert first["more"] and len(first["events"]) == 50
            a.send(1, "New since first page")
            second = a("activity", before=first["events"][-1]["seq"])
            assert not second["more"] and second["events"][5:] == saved
            assert [e["body"] for e in second["events"][:5]] == ["4","3","2","1","0"]
    print("Activity, reaction removal, membership, restart and pagination passed", grain)


def activity_upgrade():
    with tempfile.TemporaryDirectory() as directory:
        with serve(directory, True) as target:
            a, b = Client(target, "Alex"), Client(target, "Bella")
            msg = b.send(1, "@Alex")
            a("react", id=msg, emoji="👍")
        # Recreate a pre-activity workspace. Reactions have no historic timestamp.
        with sqlite3.connect(Path(directory) / "relay.sqlite3") as db:
            db.executescript("DROP TRIGGER remove_reaction_activity; DROP TABLE activity; PRAGMA user_version=0;")
        for _ in range(2):
            with serve(directory, True) as target:
                a.target = target
                events = a("activity")["events"]
                assert [(e["id"],e["kind"]) for e in events] == [(msg,"mention")]
                assert a("state")["feed"][0]["reactions"][0]["emoji"] == "👍"
    print("Activity upgrade passed")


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
    activity(True)
    activity(False)
    activity_upgrade()
    channels(True)
    channels(False)
    custom_emoji(True)
    custom_emoji(False)
    check(True)
    check(False)
    private_conversations(True)
    private_conversations(False)
    upload_limit()
    with tempfile.TemporaryDirectory() as tmp, serve(tmp, False, invite="private") as target:
        member = Client(target, "Alice", invite="private")
        member.headers.pop("Cookie")
        member("join", invite="wrong", status=401)
        print("Invite check passed")
