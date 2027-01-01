"""Check launcher installation and Android sign-in against platformd, Jot and Relay.

Uses Playwright Chromium, the Jot and Relay images and the same local harness as Relay.
"""

import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
from pathlib import Path
import secrets
import shutil
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlsplit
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
        # The widget and the installed PWA open the grain at its own root.
        # Test a real worker install through Darude's anonymous worker route.
        expect(page.locator("#status")).to_have_text("Saved")
        page.locator("#more").click()
        page.get_by_text("Make available offline", exact=True).click()
        page.get_by_text("Save offline", exact=True).click()
        expect(page.locator("#toast")).to_have_text(
            "Available offline on this device", timeout=18000
        )
        page.wait_for_function("!!navigator.serviceWorker.controller")
        phone.set_offline(True)
        page.reload()
        expect(page.locator("#status")).to_have_text("Offline")
        expect(page.locator("#title")).to_be_visible()
        page.locator("#add").fill("Pears")
        page.locator("#add").press("Enter")
        expect(page.locator("#status")).to_have_text("Offline · 1 pending")
        phone.set_offline(False)
        expect(page.locator("#status")).to_have_text("Saved", timeout=15000)
        assert (
            page.evaluate("async () => (await (await fetch('/state')).json()).note.items[0].text")
            == "Pears"
        )
        print("Jot opened offline from the shelf and synced a new item")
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

        def sign_in(label):
            verifier = secrets.token_urlsafe(32)
            challenge = (
                base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
                .rstrip(b"=")
                .decode()
            )
            state = secrets.token_urlsafe(32)
            page.goto(home + "/android?challenge=" + challenge + "&state=" + state)
            if page.url.startswith(home + "/login"):
                page.locator("#handle").fill("mobile")
                page.locator("#password").fill(password)
                page.get_by_role("button", name="Sign in").click()
            expect(page.locator("#account")).to_contain_text("@mobile")
            # Desktop Chromium has no Android intent resolver. Inspect the
            # exact package and parameters that Chrome hands to the app.
            page.locator("#open").evaluate(
                "a => a.addEventListener('click', e => e.preventDefault())"
            )
            page.get_by_label("Device name").fill(label)
            page.get_by_role("button", name="Allow and open Darude").click()
            link = page.locator("#open")
            expect(link).to_be_visible()
            callback = urlsplit(link.get_attribute("href"))
            assert callback.scheme == "intent" and callback.netloc == "login"
            assert callback.fragment == "Intent;scheme=darudeshelves;package=io.darude.shelves;end"
            params = parse_qs(callback.query)
            assert params["state"] == [state] and verifier not in callback.query
            payload = {"code": params["code"][0], "verifier": verifier}
            exchange = sync.post("/api/launcher/token", data=payload)
            assert exchange.ok, exchange.text()
            assert sync.post("/api/launcher/token", data=payload).status == 401
            return {"Authorization": "Bearer " + exchange.json()["token"]}

        phone.clear_cookies()
        auth = sign_in("Pixel")
        second = sign_in("Tablet")
        # Even the admin's browser cannot manage another account's devices.
        assert request("/api/launcher/devices")["devices"] == []
        devices = api.get(home + "/api/launcher/devices").json()["devices"]
        assert len(devices) == 2
        try:
            request("/api/launcher/devices/" + devices[0]["id"], None, "DELETE")
            raise AssertionError("Another user disconnected our phone")
        except HTTPError as denied:
            assert denied.code == 404
        assert api.get(home + "/api/launcher").status == 401
        assert not sync.get("/api/shelves", headers=auth).ok
        assert not sync.get("/api/launcher/devices", headers=auth).ok
        assert not sync.post("/api/shelves", headers=auth, data={"name": "No"}).ok

        def feed():
            r = sync.get("/api/launcher", headers=auth)
            assert r.ok, r.text()
            data = r.json()
            assert set(data) == {"handle", "shelves", "icons"}
            assert data["handle"] == "mobile"
            for row in data["shelves"]:
                assert set(row) == {"id", "name", "owned", "items"}
                for item in row["items"]:
                    assert set(item) == {"label", "url", "id", "icon"}
                    assert base64.b64decode(data["icons"][item["icon"]]).startswith(b"\x89PNG")
            return {s["name"]: s for s in data["shelves"]}

        def household():
            return feed()["Household"]["items"]

        tag = sync.get("/api/launcher", headers=auth).headers["etag"]
        conditional = {**auth, "If-None-Match": tag}
        unchanged = sync.get("/api/launcher", headers=conditional)
        assert unchanged.status == 304 and not unchanged.body()
        personal_grains = feed()["My grains"]
        assert personal_grains["id"] == "home" and personal_grains["owned"]
        assert {i["url"] for i in personal_grains["items"]} == {i["url"] for i in household()}
        entry = home + "/api/shelf/g:" + personal_grains["items"][0]["id"]
        assert api.patch(entry, data={"hidden": True}).ok
        changed = sync.get("/api/launcher", headers=conditional)
        assert changed.status == 200 and changed.headers["etag"] != tag
        assert len(feed()["My grains"]["items"]) == 1 and len(household()) == 2
        assert api.patch(entry, data={"hidden": False, "label": "Errands"}).ok
        assert feed()["My grains"]["items"][0]["label"] == "Errands"
        assert not feed()["Household"]["owned"]
        assert [i["id"] for i in household()] == items
        assert household()[0]["url"] == grain and household()[1]["url"] != grain
        # Android probes each grain without credentials. Even a valid shelf
        # token does not allow its holder to change which builds are trusted.
        path = "/api/launcher/signers"
        certificate = Path(__file__).resolve().parents[1] / "android/build/certificate.txt"
        key = certificate.read_text().strip() if certificate.exists() else ":".join(["AB"] * 32)
        body = {"fingerprint": key}
        assert not sync.post(path, headers=auth, data=body).ok
        assert api.post(home + path, data=body).status == 403
        assert request(path, body)["signers"] == [key]

        def anonymous(url, route):
            # Node's HTTP client may not resolve *.localhost like Chromium does.
            return sync.get(route, headers={"Host": urlsplit(url).netloc}, max_redirects=0)

        for item in household():
            url = item["url"]
            links = anonymous(url, "/.well-known/assetlinks.json")
            assert links.status == 200
            assert links.json() == [
                {
                    "relation": ["delegate_permission/common.handle_all_urls"],
                    "target": {
                        "namespace": "android_app",
                        "package_name": "io.darude.shelves",
                        "sha256_cert_fingerprints": [key],
                    },
                }
            ]
            assert anonymous(url, "/").status in (302, 303, 307)
        assert request(path + "/" + key, None, "DELETE")["signers"] == []
        assert anonymous(grain, "/.well-known/assetlinks.json").json() == []
        print("Verified public Digital Asset Links, grain authentication and trust removal")

        request(shelf + "/items/" + items[0], {"label": "Market"}, "PATCH")
        request(shelf + "/reorder", {"itemIds": items[::-1]})
        assert [i["label"] for i in household()] == ["Weekend", "Market"]
        request(shelf + "/items/" + items[1], None, "DELETE")
        assert [i["id"] for i in household()] == items[:1]

        personal = api.post(home + "/api/shelves", data={"name": "Personal"})
        assert personal.ok, personal.text()
        assert feed()["Personal"]["owned"]
        request(shelf + "/shares/" + cap, None, "DELETE")
        assert set(feed()) == {"Personal", "My grains"}
        assert not feed()["My grains"]["items"]
        request(shelf + "/share", share)
        assert set(feed()) == {"Personal", "Household", "My grains"}
        calls(request, launched, home, page, api, sync, auth, second, devices, feed)
        assert sync.delete("/api/launcher", headers=second).ok
        assert sync.get("/api/launcher", headers=second).status == 401
        assert feed()["Personal"]["owned"]
        last = sync.get("/api/launcher", headers=auth).headers["etag"]
        page.goto(home + "/android")
        page.get_by_role("button", name="Disconnect", exact=True).click()
        assert sync.get("/api/launcher", headers={**auth, "If-None-Match": last}).status == 401
        expect(page.locator("#devices")).to_have_text("No connected devices.")
        assert sync.get("/api/launcher", headers=auth).status == 401
        print(
            "Browser sign-in, PKCE, multiple devices, live owned/shared shelves, sign-out and revocation passed"
        )
        phone.close()


def calls(request, launched, home, page, api, sync, auth, second, devices, feed):
    pkg = next(p["id"] for p in request("/api/apps") if p["app_id"] == "relay")
    gid = request(f"/api/apps/{pkg}/launch", {"name": "Family chat"})["instanceId"]
    launched.append(gid)
    for _ in range(100):
        if any(i["id"] == gid and i["status"] == "ready" for i in request("/api/instances")):
            break
        time.sleep(0.2)

    def share(permissions):
        return request(
            f"/api/instances/{gid}/share", dict(handle="mobile", permissions=permissions)
        )["capabilityId"]

    grant = share(["view", "edit"])
    endpoint = f"/app/{gid}/api"
    caller = request(endpoint, dict(op="join"))["me"]
    other = api.post(home + endpoint, data=dict(op="join"))
    assert other.ok, other.text()
    mobile = other.json()["me"]
    room = request(endpoint, dict(op="direct", me=caller, person=mobile))["room"]

    def relay(action, **args):
        return request(endpoint, dict(op="call", me=caller, room=room, action=action, **args))

    def recipient(op, **args):
        return api.post(home + endpoint, data=dict(op=op, me=mobile, room=room, **args))

    path = "/api/launcher/calls"

    def current(key=auth):
        r = sync.get(path, headers=key)
        assert r.ok, r.text()
        return r.json()["call"]

    def await_call():
        for _ in range(40):
            call = current()
            if call:
                return call
            time.sleep(0.1)
        raise AssertionError("No incoming call")

    def ended():
        for _ in range(30):
            if current() is None:
                return
            time.sleep(0.1)
        raise AssertionError("Call still ringing")

    def respond(event, key=auth):
        return sync.post(path + "/" + event["id"], headers=key)

    settings = "/api/launcher/devices/" + devices[1]["id"]
    enable = dict(setting="calls", instance=gid, enabled=True)
    assert not sync.post(settings, headers=auth, data=enable).ok
    assert api.get(home + path).status == 401
    call = relay("join")
    time.sleep(0.25)
    assert current() is None
    relay("leave", session=call["session"])
    page.goto(home + "/android")
    checks = page.get_by_role("checkbox", name="Family chat")
    expect(checks).to_have_count(2)
    include_home = page.get_by_role("checkbox", name="Include My grains").last
    include_home.uncheck()
    expect(include_home).to_be_enabled()
    assert "My grains" not in feed()
    include_home.check()
    expect(include_home).to_be_enabled()
    checks.last.check()
    expect(checks.last).to_be_enabled()
    if os.getenv("ANDROID_SETTINGS_SCREENSHOT"):
        page.screenshot(path=os.environ["ANDROID_SETTINGS_SCREENSHOT"], full_page=True)

    def dial():
        time.sleep(0.3)
        return relay("join")

    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(dial)
        event = sync.get(path + "?after=none", headers=auth, timeout=6000).json()["call"]
        call = pending.result()
    assert event["grain"] == "Family chat" and event["caller"] == "Tester", event
    assert 0 < event["remainingMs"] <= 30000 and "url" not in event
    assert not current(second) and respond(event, second).status == 410
    assert not request(endpoint, dict(op="state", room=room, me=caller))["callIds"]
    relay("leave", session=call["session"])
    ended()
    assert respond(event).status == 410
    checks.first.check()
    expect(checks.first).to_be_enabled()
    call = relay("join")
    event = await_call()
    assert current(second)["id"] == event["id"]
    answer = respond(event)
    assert answer.ok, answer.text()
    url = answer.json()["url"]
    grain = next(i["url"] for i in feed()["My grains"]["items"] if i["id"] == gid)
    assert url.startswith(grain + "#call/") and not current(second)
    assert respond(event, second).status == 410
    page.goto(url)
    expect(page.locator('[data-call="join"]')).to_be_visible()
    assert page.url == grain + "#room/" + str(room), page.url
    relay("leave", session=call["session"])
    stale = recipient("call", action="join", expectedCall=url.split("/")[-1])
    assert stale.status == 409
    call = relay("join")
    await_call()
    joined = recipient("call", action="join").json()
    ended()
    assert recipient("call", action="leave", session=joined["session"]).ok
    relay("leave", session=call["session"])
    call = relay("join")
    await_call()
    assert recipient("alerts", level="off").ok
    ended()
    relay("leave", session=call["session"])
    call = relay("join")
    time.sleep(0.2)
    assert current() is None
    relay("leave", session=call["session"])
    assert recipient("alerts", level="mentions").ok
    call = relay("join")
    event = await_call()
    request(f"/api/capabilities/{grant}/sever", {})
    ended()
    assert respond(event).status == 410
    share(["view"])
    assert current() is None
    relay("leave", session=call["session"])
    # Explicitly opting in again doesn't bypass a grain's participation right.
    assert api.post(home + settings, data=enable).ok
    call = relay("join")
    time.sleep(0.2)
    assert current() is None
    relay("leave", session=call["session"])
    print(
        "Per-device consent, browser handoff, stale calls, hangup, multi-device dismissal, mutes and revocation passed"
    )


if __name__ == "__main__":
    os.environ.setdefault("RUST_LOG", "info")
    with tempfile.TemporaryDirectory(prefix="shelves-") as d:
        delegation.run(Path(d), check)
