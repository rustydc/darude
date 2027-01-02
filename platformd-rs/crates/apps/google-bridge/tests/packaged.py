"""Local platformd, packaged apps, fake LLM. Does not contact Google."""
from pathlib import Path
import sys
import tempfile
import time
import urllib.error
import urllib.parse

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "relay/tests"))
import delegation  # noqa: E402


def check(request, launched):
    packages = {p["app_id"]: p["id"] for p in request("/api/apps")}

    def launch(app):
        grain = request(f"/api/apps/{packages[app]}/launch", {"name": app})["instanceId"]
        launched.append(grain)
        for _ in range(100):
            if any(i["id"] == grain and i["status"] == "ready" for i in request("/api/instances")):
                return grain
            time.sleep(.2)
        raise AssertionError(app)

    bridge = launch("google-bridge")
    path = f"/app/{bridge}/"
    assert b"Google Bridge" in request(path+"index.html", raw=True)

    def flow(action, data=None, **headers):
        return request(path + "_oauth/" + action, data or {}, headers={"X-OAuth-Flow": "1", **headers})

    redirect = flow("config")["redirect"]
    assert redirect.endswith("/oauth/callback")
    result = flow("begin", dict(client_id="test.apps.googleusercontent.com", secret="dummy",
                                modes=dict(calendar="read", drive="off", sheets="off")))
    query = urllib.parse.parse_qs(urllib.parse.urlparse(result["url"]).query)
    assert query["redirect_uri"] == [redirect] and query["code_challenge_method"] == ["S256"]
    assert flow("poll", **{"X-Darude-OAuth-Code": "spoofed"}) == {"waiting": True}
    callback = "/oauth/callback?error=access_denied&state=" + query["state"][0]
    assert b"received" in request(callback, raw=True)
    try:
        flow("poll")
        raise AssertionError("denial ignored")
    except urllib.error.HTTPError as exc:
        assert exc.code == 400 and b"declined" in exc.read()
    try:
        request(callback)
        raise AssertionError("callback replayed")
    except urllib.error.HTTPError as exc:
        assert exc.code == 400
    print("OAuth client, trusted redirect, forged header removal, denial and replay passed")

    def offer(target, service, label, right):
        request("/api/powerbox/offer", dict(source=bridge, target=target, slot="tools",
                interface=f"google.{service}.v1", label=label, rights=[right]))

    script = launch("capscript")
    api = f"/app/{script}/api/"
    for service, label in [("calendar", "cal"), ("sheets", "budget"), ("drive", "folder")]:
        offer(script, service, label, service+"-read")
    for code, error in [
        ('await cal.getEvent(eventId="x")', "does not allow calendar-read"),
        ('await cal.deleteEvent(eventId="x", etag="v1")', "Requires calendar-edit"),
        ('await folder.listFiles()', "does not allow drive-read"),
        ('await folder.createFile(name="abc",mimeType="text/plain",data=b"foo")', "Requires drive-create"),
        ('await budget.readRange(range="A1")', "does not allow sheets-read"),
        ('await budget.appendRows(range="A1",rows=[{"cells":["a"]}])', "Requires sheets-edit"),
    ]:
        request(api + "file?name=main.py", code.encode(), "PUT", raw=True)
        result = request(api+"run", {})
        assert not result["ok"] and error in result["error"], (code, result)
    print("Three independent CapsScript grants, nested arguments and write denials passed")
    chat = launch("basic-chat")
    llm = launch("llm-fake")
    request("/api/powerbox/offer", dict(target=chat, source=llm, slot="llm", interface="llm.chat.v1"))
    offer(chat, "calendar", "family", "calendar-read")
    task = '!tool family_getEvent {"eventId":"test"}'
    run = dict(interface="subagent.v1", method="run", params=dict(task=task))
    reply = request(f"/api/grain/{chat}/invoke", run)["result"]["result"]
    assert "does not allow calendar-read" in reply, reply
    print("Agent discovered and used the Calendar interface")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="google-") as temp:
        delegation.run(Path(temp), check)
