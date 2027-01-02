"""Check the packaged bridge, Jot and CapsScript on a temporary local platformd."""
import os
from pathlib import Path
import sys
import tempfile
import time
import urllib.error

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "relay/tests"))
import delegation  # noqa: E402


def check(request, launched):
    if archive := os.environ.get("SKYLIGHT_PACKAGE"):
        request("/api/apps/upload", Path(archive).read_bytes())
    packages = {p["app_id"]: p["id"] for p in request("/api/apps")}

    def wait_for(grain, status):
        for _ in range(100):
            if any(i["id"] == grain and i["status"] == status for i in request("/api/instances")):
                return grain
            time.sleep(0.2)
        raise AssertionError(status)

    def launch(app):
        grain = request(f"/api/apps/{packages[app]}/launch", {"name": app})["instanceId"]
        launched.append(grain)
        return wait_for(grain, "ready")

    bridge = launch("skylight-bridge")
    path = f"/app/{bridge}/"
    status = request(path + "status")
    assert status["owner"] and not status["connected"], status
    assert b"Skylight" in request(path + "index.html", raw=True)
    assert "oauth/authorize" in request(path + "action", {"action": "begin"})["url"]
    assert request(path + "action", {"action": "targets"})["choices"] == []
    jot = launch("jot")
    request("/api/powerbox/offer", dict(source=jot, target=bridge, slot="jot",
            label="groceries", interface="jot.v1", rights=["edit"]))
    targets = request(path + "action", {"action": "targets"})["choices"]
    assert len(targets) == 1 and targets[0]["id"], targets
    try:
        request(path + "action", {"action": "preview", "id": targets[0]["id"]})
    except urllib.error.HTTPError as exc:
        assert exc.code == 400 and b"Choose a list first" in exc.read()
    else:
        raise AssertionError("Preview requires a list")
    print("Owner setup, Jot edit grant and snapshot passed")
    request(path + "action", {"action": "disconnect"})
    request(f"/api/instances/{bridge}/stop", {})
    wait_for(bridge, "stopped")
    request(f"/api/instances/{bridge}/wake", {})
    wait_for(bridge, "ready")
    assert request(path + "action", {"action": "targets"})["choices"] == targets
    grant = next(c["id"] for c in request("/api/capabilities")
                 if c["object_id"] == jot and c["subject_id"] == bridge and not c["severed"])
    request(f"/api/capabilities/{grant}/sever", {})
    assert request(path + "action", {"action": "targets"})["choices"] == []
    print("Jot grant survived restart and disappeared on revocation")
    script = launch("capscript")
    request("/api/powerbox/offer", dict(source=bridge, target=script, slot="tools",
            label="sky", interface="skylight.v1", rights=["lists"]))
    api = f"/app/{script}/api/"
    for code, expected in [
        ('await sky.addItem(text="Bread")', "edit-lists"),
        ('await sky.listItems()', "Choose a list first"),
        ('await sky.recipes()', "Requires meals"),
    ]:
        request(api + "file?name=main.py", code.encode(), "PUT", raw=True)
        result = request(api + "run", {})
        assert not result["ok"] and expected in result["error"], result
    print("CapsScript list access, write denial and meal isolation passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sky-") as temp:
        try:
            delegation.run(Path(temp), check)
        except urllib.error.HTTPError as e:
            print(e.read()[:320])
            raise
