#!/usr/bin/env python3
"""Who can see and do what inside a Grist grain, against a real server.

Runs the real start.sh over a built grist-core with throwaway state, then
speaks to it as platformd's proxy does: X-Darude-Username names the
caller, X-Darude-Permissions carries the rights of their grant.

    apps/grist/fetch.sh                      # builds dist/grist-core
    python3 apps/grist/test-access.py [path/to/grist-core]
"""
import json
import os
import pathlib
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
OWNER = "read,write,schema,owner"


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect)


class Grist:
    """One launch of start.sh over `state`, with its fixed paths moved."""

    def __init__(self, tree, root):
        self.root = pathlib.Path(root)
        (self.root / "app/dist").mkdir(parents=True, exist_ok=True)
        (self.root / "state").mkdir(exist_ok=True)
        link = self.root / "app/dist/grist-core"
        if not link.exists():
            link.symlink_to(tree)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        script = (HERE / "start.sh").read_text()
        for old, new in [("/tmp/grist-", f"{self.root}/grist-"),
                         ("APP=/app\n", f"APP={self.root}/app\n"),
                         ("PORT=8484\n", f"PORT={self.port}\n"),
                         ("/darude/state", f"{self.root}/state")]:
            assert old in script, f"start.sh no longer contains {old!r}"
            script = script.replace(old, new)
        (self.root / "start.sh").write_text(script)
        self.log = open(self.root / "log", "a+")
        self.proc = subprocess.Popen(
            ["bash", str(self.root / "start.sh")], stdout=self.log, stderr=self.log,
            env={"PATH": os.environ["PATH"], "HOME": str(self.root),
                 "DARUDE_HTTP_SOCKET": str(self.root / "http.sock")})
        seen = self.log.tell()
        deadline = time.time() + 180
        while "up and serving" not in self.text()[seen:]:
            assert self.proc.poll() is None and time.time() < deadline, self.text()[-4000:]
            time.sleep(0.2)

    def text(self):
        return (self.root / "log").read_text(errors="replace")

    def stop(self):
        self.proc.send_signal(signal.SIGTERM)
        assert self.proc.wait(30) == 0, "start.sh did not stop cleanly"

    def call(self, user, rights, path, method="GET", body=None, **headers):
        h = {"X-Darude-Username": user, "Content-Type": "application/json", **headers}
        if rights is not None:
            h["X-Darude-Permissions"] = rights
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}", method=method, headers=h,
            data=None if body is None else json.dumps(body).encode())
        try:
            r = opener.open(req, timeout=30)
        except urllib.error.HTTPError as e:
            r = e
        raw = r.read().decode(errors="replace")
        try:
            data = json.loads(raw)
        except ValueError:
            data = raw
        return r.status, data, r.headers.get("Location")

    def role(self, user, rights):
        status, org, _ = self.call(user, rights, "/api/orgs/current")
        return org["access"] if status == 200 else status

    def docs(self, user, rights):
        status, spaces, _ = self.call(user, rights, "/api/orgs/current/workspaces")
        assert status == 200, (status, spaces)
        return {d["name"]: d for w in spaces for d in w["docs"]}


def check(name, got, want):
    assert got == want, f"{name}: got {got!r}, want {want!r}"
    print(f"ok: {name}")


def main():
    tree = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else HERE / "dist/grist-core").resolve()
    with tempfile.TemporaryDirectory(prefix="grist-access-") as root:
        g = Grist(tree, root)
        try:
            run(g)
            g.stop()
            g = Grist(tree, root)
            check("the owner's role survives a restart", g.role("ann", OWNER), "owners")
            check("so does everyone else's", g.role("bob", "read,write"), "editors")
        except BaseException:
            print(g.text()[-4000:], file=sys.stderr)
            raise
        finally:
            if g.proc.poll() is None:
                g.stop()


def run(g):
    # A visitor from before this existed: known to Grist, no role in the org.
    check("without the header nothing is granted", g.role("ann", None), 403)

    check("the darude owner owns the org", g.role("ann", OWNER), "owners")
    docs = g.docs("ann", OWNER)
    check("the document list shows the first document", list(docs), ["Default"])
    check("and the owner owns it", docs["Default"]["access"], "owners")
    status, _, _ = g.call("ann", OWNER, "/api/docs/default/access")
    check("the owner can manage its access", status, 200)

    status, spaces, _ = g.call("ann", OWNER, "/api/orgs/current/workspaces")
    status, second, _ = g.call("ann", OWNER, f"/api/workspaces/{spaces[0]['id']}/docs", "POST",
                               {"name": "Second"})
    check("the owner can add a document", status, 200)

    check("a writer is an editor", g.role("bob", "read,write"), "editors")
    check("a writer sees every document", sorted(g.docs("bob", "read,write")), ["Default", "Second"])
    check("a writer does not own them",
          {d["access"] for d in g.docs("bob", "read,write").values()}, {"editors"})
    status, _, _ = g.call("bob", "read,write", f"/api/docs/{second}", "DELETE")
    check("a writer can't delete one", status, 403)
    check("a reader is a viewer of the org", g.role("cat", "read"), "viewers")

    delta = {"delta": {"users": {"bob": "viewers"}}}
    status, _, _ = g.call("ann", OWNER, "/api/orgs/current/access", "PATCH", delta)
    check("the owner can change a role in Grist", status, 200)
    check("and the change sticks", g.role("bob", "read,write"), "viewers")

    check("a new owner takes over", g.role("bob", OWNER), "owners")
    check("the old owner steps down", g.role("ann", "read,write"), "editors")
    check("and can take it back", g.role("ann", OWNER), "owners")
    check("which the other loses", g.role("bob", "read,write"), "editors")

    status, _, where = g.call("ann", OWNER, "/")
    check("opening the grain lands on its document", (status, where), (302, "/doc/default"))
    status, _, _ = g.call("ann", OWNER, "/", **{"Sec-Fetch-Site": "same-origin"})
    check("Grist's own home link opens the list", status, 200)
    status, _, _ = g.call("ann", OWNER, "/api/docs/default/remove", "POST")
    check("the owner can remove the first document", status, 200)
    status, _, _ = g.call("ann", OWNER, "/")
    check("after which the grain opens on the list", status, 200)


if __name__ == "__main__":
    main()
