"""Check launcher installation and Android pairing against platformd and two Jot grains.

Uses Playwright Chromium, the Jot image and the same local harness as Relay.
"""

import base64
import os
from pathlib import Path
import secrets
import shutil
import sys
import tempfile
import time
from playwright.sync_api import sync_playwright, expect

sys.path.insert(
    0, str(Path(__file__).resolve().parents[1] / "platformd-rs/crates/apps/relay/tests")
)
import delegation  # noqa: E402


def check(request, launched):
    pkg = next(p["id"] for p in request("/api/apps") if p["app_id"] == "jot")
    shelf = "/api/shelves/" + request("/api/shelves", {"name": "Household"})["id"]
    items = []
    for title in ("Groceries & more", "Weekend"):
        gid = request(f"/api/apps/{pkg}/launch", {"name": title})["instanceId"]
        launched.append(gid)
        for _ in range(100):
            if any(i["id"] == gid and i["status"] == "ready" for i in request("/api/instances")):
                break
            time.sleep(0.2)
        items.append(request(shelf + "/items", {"instanceId": gid, "label": title})["id"])
    password = secrets.token_urlsafe(24)
    request("/api/users", dict(handle="mobile", displayName="Mobile", password=password))
    share = {"handle": "mobile", "rights": ["view"]}
    cap = request(shelf + "/share", share)["capabilityId"]
    home = f"http://localhost:{delegation.PORT}"
    with tempfile.TemporaryDirectory() as profile, sync_playwright() as pw:
        phone = pw.chromium.launch_persistent_context(
            profile,
            executable_path=shutil.which("chromium"),
            viewport={"width": 390, "height": 820},
            is_mobile=True,
            has_touch=True,
        )
        page = phone.new_page()
        page.set_default_timeout(20000)
        page.on("pageerror", lambda error: print("browser error", error))
        grain = request("/api/shelves")["shelves"][0]["items"][0]["routeUrl"]
        # Direct launch without existing cookies should come back here after login.
        page.goto(grain + "_darude/install")
        page.locator("#handle").fill("mobile")
        page.locator("#password").fill(password)
        page.get_by_role("button", name="Sign in").click()
        expect(page.locator("h1")).to_have_text("Groceries & more", timeout=18000)
        assert page.url == grain + "_darude/install", page.url
        manifest = page.evaluate(
            "async () => (await fetch(document.querySelector('link[rel=manifest]').href)).json()"
        )
        assert (
            manifest["name"] == "Groceries & more"
            and manifest["start_url"] == "/"
            and manifest["display"] == "standalone"
        )
        assert manifest["scope"] == manifest["id"] == "/"
        for icon in manifest["icons"]:
            size = int(icon["sizes"].split("x")[0])
            assert page.evaluate(
                "async src => {const i = new Image(); i.src=src; await i.decode(); return [i.width,i.height]}",
                icon["src"],
            ) == [size, size]
        report = phone.new_cdp_session(page).send("Page.getInstallabilityErrors")
        assert not report["installabilityErrors"], report
        page.get_by_text("Open now").click()
        page.wait_for_url(grain)
        page.goto(home + "/shell/grain/" + launched[0])
        page.get_by_role("button", name="Grain actions").click()
        with page.expect_popup() as tab:
            page.get_by_role("button", name="Install on device").click()
        expect(tab.value.locator("h1")).to_have_text("Groceries & more")
        tab.value.close()
        print(
            "Grain install menu, session renewal, manifest, icons and standalone start URL passed"
        )

        api = phone.request
        sync = pw.request.new_context(base_url=home)

        def device():
            result = api.post(home + shelf + "/widgets", data={"label": "Pixel"})
            assert result.status == 201, result.text()
            code = result.json()["code"]
            headers = {"Authorization": "Bearer " + code}
            assert sync.get("/api/widget", headers=headers).status == 401
            pair = sync.post("/api/widget/pair", headers=headers)
            assert pair.ok, pair.text()
            assert sync.post("/api/widget/pair", headers=headers).status == 401
            return {"Authorization": "Bearer " + pair.json()["token"]}, result.json()["id"]

        auth, key = device()
        assert api.get(home + "/api/widget").status == 401
        assert not sync.get("/api/shelves", headers=auth).ok

        def feed():
            r = sync.get("/api/widget", headers=auth)
            assert r.ok, r.text()
            data = r.json()
            assert set(data) == {"name", "id", "items", "icons"}
            assert all(set(i) == {"label", "url", "id", "icon"} for i in data["items"])
            assert all(
                base64.b64decode(data["icons"][i["icon"]]).startswith(b"\x89PNG")
                for i in data["items"]
            )
            return data["items"]

        assert [i["id"] for i in feed()] == items
        assert feed()[0]["url"] == grain and feed()[1]["url"] != grain
        request(shelf + "/items/" + items[0], {"label": "Market"}, "PATCH")
        request(shelf + "/reorder", {"itemIds": items[::-1]})
        assert [i["label"] for i in feed()] == ["Weekend", "Market"]
        request(shelf + "/items/" + items[1], None, "DELETE")
        assert [i["id"] for i in feed()] == items[:1]
        assert api.delete(home + shelf + "/widgets/" + key).ok
        assert sync.get("/api/widget", headers=auth).status == 401
        auth, _ = device()
        request(shelf + "/shares/" + cap, None, "DELETE")
        assert sync.get("/api/widget", headers=auth).status == 401
        request(shelf + "/share", share)
        assert sync.get("/api/widget", headers=auth).status == 401
        print(
            "One-time exchange, shelf-only feed, labels, order, removal, disconnect and re-share passed"
        )
        phone.close()


if __name__ == "__main__":
    os.environ.setdefault("RUST_LOG", "info")
    with tempfile.TemporaryDirectory(prefix="shelves-") as d:
        delegation.run(Path(d), check)
