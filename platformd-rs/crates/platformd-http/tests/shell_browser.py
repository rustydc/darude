"""Exercise the real shell modules in Chromium against a small, in-memory workspace.

Run with Python Playwright and Chromium (see src/shell/README.md). The browser
never contacts platformd or a live grain. Unexpected API calls fail the check.
"""

import shutil
from pathlib import Path
from urllib.parse import unquote, urlsplit

from playwright.sync_api import expect, sync_playwright

SHELL = Path(__file__).resolve().parents[1] / "src" / "shell"
ORIGIN = "https://darude.test"


def check_mobile_grain(browser, serve):
    # A separate grain origin can see zero insets even when the shell is edge-to-edge.
    page = browser.new_page(is_mobile=True, has_touch=True, service_workers="block",
                            viewport={"width": 410, "height": 914})
    page.route("**/*", serve)
    grain = "https://chat.grains.test/"
    page.route("**/api/grain-handoff?*", lambda route: route.fulfill(json={"url": grain}))
    page.route(grain, lambda route: route.fulfill(content_type="text/html", body="""
        <button style="position:fixed;bottom:0;right:0">Send</button>
    """))
    page.goto(ORIGIN + "/shell/grain/chat")
    send = page.frame_locator("#grain-frame").get_by_role("button", name="Send")
    expect(send).to_be_visible()
    assert "interactive-widget=resizes-content" in page.locator('meta[name="viewport"]').get_attribute("content")
    session = page.context.new_cdp_session(page)

    def check_edges(width, height, bottom=0, right=0):
        page.set_viewport_size({"width": width, "height": height})
        session.send("Emulation.setSafeAreaInsetsOverride", {
            "insets": {"top": 24, "bottom": bottom, "left": 0, "right": right},
        })
        rect = send.bounding_box()
        assert rect["y"] + rect["height"] == height - bottom, rect
        assert rect["x"] + rect["width"] == width - right, rect

    check_edges(410, 914, bottom=48)
    check_edges(410, 514)  # keyboard takes over the navigation area
    check_edges(410, 914, bottom=48)
    check_edges(740, 350, right=48)
    page.close()


def check_android_menu(browser, serve):
    page = browser.new_page(service_workers="block")
    page.set_default_timeout(7500)
    page.route("**/*", serve)
    page.route("**/android", lambda route: route.fulfill(path=SHELL / "android.html"))
    devices = [
        dict(id="test", label="My phone", pending=False, created=1234567890, includeHome=False, calls=[])
    ]

    account = dict(
        account="me", handle="alex", devices=devices,
        callSources=[dict(id="family", name="Family chat")],
    )
    saved = []

    def launcher(route):
        if route.request.method == "POST":
            assert route.request.url.endswith("/devices/test")
            saved.append(route.request.post_data_json)
            return route.fulfill(json={"ok": True})
        if route.request.method == "DELETE":
            assert route.request.url.endswith("/devices/test")
            devices.clear()
            return route.fulfill(json={"ok": True})
        assert route.request.method == "GET"
        return route.fulfill(json=account)

    page.route("**/api/launcher/devices**", launcher)
    page.goto(ORIGIN + "/shell/")
    page.get_by_role("button", name="Account menu").click()
    page.get_by_role("button", name="Android devices").click()
    expect(page.locator("#account")).to_contain_text("@alex")
    expect(page.locator("#devices")).to_contain_text("My phone")
    for name in ("Include My grains", "Family chat"):
        option = page.get_by_role("checkbox", name=name)
        expect(option).not_to_be_checked()
        option.check()
        expect(option).to_be_enabled()
    assert saved == [
        dict(setting="home", enabled=True),
        dict(setting="calls", instance="family", enabled=True),
    ]
    page.get_by_role("button", name="Disconnect", exact=True).click()
    expect(page.locator("#devices")).to_have_text("No connected devices.")
    assert not devices
    expect(page.locator("#trust")).to_be_hidden()

    fingerprint = ":".join(["AB"] * 32)
    account["signers"] = []

    def trust(route):
        if route.request.method == "POST":
            assert route.request.post_data_json == {"fingerprint": fingerprint}
            account["signers"].append(fingerprint)
        else:
            assert route.request.method == "DELETE"
            assert route.request.url.endswith("/signers/" + fingerprint.replace(":", "%3A"))
            account["signers"].remove(fingerprint)
        return route.fulfill(json={"signers": account["signers"]})

    page.set_viewport_size({"width": 360, "height": 760})
    page.route("**/api/launcher/signers**", trust)
    page.reload()
    page.get_by_text("Trusted Android builds", exact=True).click()
    page.get_by_label("Certificate fingerprint").fill(fingerprint)
    page.get_by_role("button", name="Trust signing certificate").click()
    expect(page.locator("#signers code")).to_have_text(fingerprint)
    assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
    remove = page.get_by_role("button", name="Remove", exact=True)
    assert remove.bounding_box()["height"] < 50  # Keep the label on one line.
    remove.click()
    expect(page.locator("#signers")).to_have_text("No trusted certificates.")
    page.close()


def check_home_shelves(browser, serve):
    page = browser.new_page(service_workers="block")
    page.set_default_timeout(6000)
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))
    page.route("**/*", serve)
    kitchen = dict(id="kitchen", name="Kitchen", role="owner", shares=[], items=[
        dict(id="a", instanceId="book", label="Weeknight dinners"),
        dict(id="b", instanceId="helper", label="Kitchen tools"),
    ])
    team = dict(id="team-id", name="Team", role="view", ownerHandle="sam",
                items=[dict(id="c", instanceId="book", label="Potluck")])
    folders = [kitchen, team, dict(id="empty", name="Empty", role="owner", items=[])]
    page.route("**/api/shelves", lambda r: r.fulfill(json={"shelves": folders}))
    page.goto(ORIGIN + "/shell/")
    main = page.locator("#tabviews")
    names = main.locator(".grain-info strong")

    def button(name):
        return page.get_by_role("button", name=name, exact=True)

    def folder(name):
        return main.locator(".folder .grain-open", has_text=name)

    expect(names).to_have_text(["Kitchen", "Team", "Empty", "Assistant"])
    expect(folder("Team")).to_contain_text("Shared by @sam")
    expect(button("Arrange grains")).to_have_count(0)
    button("Shared").click()
    expect(names).to_have_text(["Family recipes"])
    button("Hidden").click()
    expect(names).to_have_text(["Private notes"])
    button("All").click()
    folder("Kitchen").click()
    expect(page).to_have_url(ORIGIN + "/shell/shelf/kitchen")
    expect(names).to_have_text(["Weeknight dinners", "Kitchen tools"])
    main.locator(".grain-open").first.click()
    expect(page).to_have_url(ORIGIN + "/shell/grain/book")
    button("Back to workspace").click()
    expect(page).to_have_title("Kitchen · Darude")
    page.reload()
    expect(names).to_have_text(["Weeknight dinners", "Kitchen tools"])
    button("list view").click()
    button("My grains").click()
    expect(main.locator(".grains.list .folder")).to_have_count(3)
    page.go_back()
    expect(page).to_have_title("Kitchen · Darude")
    page.go_forward()
    expect(button("list view")).to_have_attribute("aria-pressed", "true")

    page.keyboard.press("Control+k")
    search = page.get_by_role("combobox")
    search.fill("potluck")
    expect(page.get_by_role("option")).to_contain_text("Family recipes")
    expect(page.get_by_role("option")).to_contain_text("Potluck")
    search.fill("team")
    page.keyboard.press("Enter")
    expect(page).to_have_url(ORIGIN + "/shell/shelf/team-id")
    expect(names).to_have_text(["Potluck"])
    button("Manage shelf").click()
    expect(page.get_by_role("dialog")).to_contain_text("Shared by @sam")
    expect(button("remove")).to_have_count(0)
    page.keyboard.press("Escape")
    button("My grains").click()
    folder("Empty").click()
    expect(main.get_by_text("This shelf is empty")).to_be_visible()

    # Removing a shared shelf only restores grains with no other shelf.
    folders.remove(team)
    page.goto(ORIGIN + "/shell/shelf/team-id")
    expect(main.get_by_text("Shelf unavailable")).to_be_visible()
    button("My grains").click()
    expect(names).to_have_text(["Kitchen", "Empty", "Assistant"])
    def remove_item(route):
        assert route.request.method == "DELETE"
        item_id = route.request.url.split("/")[-1]
        kitchen["items"] = [it for it in kitchen["items"] if it["id"] != item_id]
        route.fulfill(json={})

    page.route("**/api/shelves/kitchen/items/*", remove_item)
    button("Manage shelf Kitchen").click()
    for label in ("Weeknight dinners", "Kitchen tools"):
        row = page.locator(".shelf-dlg-items li", has_text=label)
        page.once("dialog", lambda d: d.accept())
        row.get_by_role("button", name="remove").click()
        expect(row).to_have_count(0)
    page.keyboard.press("Escape")
    expect(names).to_have_text(["Kitchen", "Empty", "Family recipes", "Assistant", "Router"])
    expect(button("Arrange grains")).to_be_visible()
    page.set_viewport_size(dict(width=390, height=820))
    button("grid view").click()
    # Empty folders remain usable even before the user has their first grain.
    page.route("**/api/instances", lambda r: r.fulfill(json=[]))
    page.reload()
    expect(names).to_have_text(["Kitchen", "Empty"])
    folder("Kitchen").click()
    expect(main.get_by_text("This shelf is empty")).to_be_visible()
    assert main.evaluate("node => node.scrollWidth <= node.clientWidth")
    page.close()
    assert not errors, errors


def check(browser):
    page = browser.new_page(service_workers="block")
    page.set_default_timeout(6000)
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))
    requests = [dict(id="request", instanceId="chat", instanceName="Assistant",
                     interface="recipes.v1", label="groceries")]
    domains = [dict(instanceId="chat", instanceName="Assistant", host="example.org")]
    grains = [
        dict(id="chat", name="Assistant", provides=["subagent.v1"], owner_id="me",
             accepts_tools=True, embodied=True, primary_interface="subagent.v1",
             app_id="chat", permissions=["owner", "read", "write"]),
        dict(id="book", name="Recipes", provides=["recipes.v1"], owner_id="sam", can_notify=True, permissions=["write", "read"],
             provides_rights={"recipes.v1": ["read", "write"]}),
    ]
    for grain in grains:
        grain.update(route_url=ORIGIN + "/app/" + grain["id"], status="ready")
    grains.append(dict(id="helper", name="Router", owner_id="me", status="ready",
                       provides=["router.v1"], primary_interface="router.v1",
                       permissions=["read", "write"]))
    grains.append(dict(id="hidden", name="Private notes", owner_id="me", status="ready",
                       route_url=ORIGIN + "/app/hidden"))
    shelf = [
        dict(entryId="g:book", kind="grain", refId="book", label="Family recipes"),
        dict(entryId="f:notes", kind="factory", refId="notes", label="Notes"),
        dict(entryId="g:helper", kind="grain", refId="helper", label="Router"),
        dict(entryId="g:hidden", kind="grain", refId="hidden", label="Private notes", hidden=True),
        dict(entryId="g:chat", kind="grain", refId="chat", label="Assistant"),
    ]
    api = {
        "me": dict(id="me", handle="alex", display_name="Alex", is_admin=False),
        "instances": grains,
        "apps": [dict(id="notes", name="Notes"), dict(id="other", name="Restricted"),
                 dict(id="chat", app_id="chat", name="Chat room")],
        "shelf": dict(entries=shelf),
        "shelves": dict(shelves=[]),
        "volumes": dict(volumes=[]),
        "share-links": [dict(instance_id="chat", token="full", capability_id="link", rights_json='["read"]',
                             status="exhausted", uses=1, max_uses=1, allow_anonymous=True)],
        "capabilities": [],
        "instances/chat/pending-shares": [],
        "instances/book/pending-shares": [],
        "instances/book/sharing": dict(links=[], permissions=["read"], settings=dict(
            canManage=False, guestGrantIds=[], canInviteGuests=True, canOfferSignup=False,
            rules=dict(guests="allowed", signup="owner"))),
        "service-accounts": [],
        "instances/chat/profile": dict(persona="", notes="A pinned note."),
        "instances/chat/release": dict(
            packageId="chat", updatesItself=False, rollback=None,
            current=dict(releaseId="r1", version="1.0", digest="sha256:aaaaaaaaaa"),
            available=dict(releaseId="r2", version="1.1", digest="sha256:bbbbbbbbbb", automatic=False,
                           addedAccess=["Internet access to any site"], losesHostKernel=False,
                           lastError=None)),
        "audit": [
            dict(id=1, caretaker_id="copy", subject_id="chat", operation="listModels",
                 interface="router.v1", status="ok", ts=1700000000000),
            dict(id=2, caretaker_id="unrelated", subject_id="chat", operation="unrelated",
                 interface="router.v1", status="ok", ts=1700000000100),
        ],
        "grain-handoff": dict(url=ORIGIN + "/app/chat"),
        "egress/pending": dict(pending=domains),
        "powerbox/requests": dict(requests=requests),
        "publish/requests": dict(requests=[dict(
            id="sub1", instanceId="helper", instanceName="Workspace", packageId="chat",
            appId="chat", appName="Chat room", currentName="Chat room", currentVersion="1.1",
            version="1.2", digest="sha256:cc", note="Fixes <b>login</b>.", createdAt=1700000000000,
            grains=2, access=["Internet access to example.com"])]),
    }
    rules = dict(guests="owner", signup="owner")
    actions = []
    alerts = dict(available=True, registered=False, grains=[
        dict(id="chat", name="Assistant", enabled=False),
        dict(id="book", name="Recipes", enabled=False),
    ])

    secret = "a" * 43
    invitation = "/invite/riley#" + secret

    def serve(route):
        request = route.request
        path = unquote(urlsplit(request.url).path)
        if path.startswith("/shell/"):
            file = (SHELL / path.removeprefix("/shell/")).resolve()
            if file.is_relative_to(SHELL) and file.is_file():
                return route.fulfill(path=file)
            return route.fulfill(path=SHELL / "index.html")
        if path == "/invite/riley" and request.method == "GET":
            return route.fulfill(path=SHELL / "account-invite.html")
        if path == "/invite/riley/check":
            assert request.post_data_json == {"token": secret}
            return route.fulfill(json={"handle": "riley", "signedInAs": None})
        if path == "/invite/riley":
            actions.append((request.method, path, request.post_data_json))
            api["invites"].clear()
            api["me"] = dict(id="riley", handle="riley", display_name="Riley Hart", is_admin=False)
            return route.fulfill(json={"ok": True})
        if not path.startswith("/api/") or path.endswith("/icon"):
            return route.fulfill(status=204)
        key = path[5:]
        if request.method == "GET":
            if key == "instances/chat/sharing":
                guest_ids = [c["id"] for c in api["capabilities"] if c.get("subject_is_anonymous") and not c.get("severed")]
                settings = dict(rules=rules, canManage=True, guestGrantIds=guest_ids,
                                canInviteGuests=rules["guests"] != "disabled",
                                canOfferSignup=rules["signup"] != "disabled")
                return route.fulfill(json=dict(settings=settings, links=api["share-links"]))
            if key == "events":
                return route.fulfill(content_type="text/event-stream", body="retry: 60000\n\n")
            if key in api:
                return route.fulfill(json=api[key])
        else:
            actions.append((request.method, key, request.post_data_json))
            if key == "invites":
                invite = dict(handle="riley", id="inv2")
                api["invites"].append(invite)
                return route.fulfill(json={"invite": invite, "path": invitation})
            elif key == "invites/inv1":
                api["invites"].clear()
            elif key == "push/preferences":
                return route.fulfill(json=alerts)
            elif key == "push/grains/book":
                alerts["grains"][1]["enabled"] = request.post_data_json["enabled"]
            elif key == "push/subscribe":
                alerts["registered"] = True
            elif key == "push/unsubscribe":
                alerts["registered"] = False
            elif key == "push/test":
                return route.fulfill(json=dict(delivered=1))
            elif key == "shelf/reorder":
                ids = request.post_data_json["entryIds"]
                shelf.sort(key=lambda entry: ids.index(entry["entryId"]))
            elif key == "shelf/g:book":
                item = next(entry for entry in shelf if entry["entryId"] == "g:book")
                item.update(request.post_data_json)
                if not item["label"]:
                    item["label"] = "Recipes"
            elif key == "powerbox/requests/request/approve":
                requests.clear()
            elif key == "publish/requests/sub1/approve":
                api["publish/requests"]["requests"].clear()
            elif key == "instances/chat/share" and request.post_data_json["handle"] == "riley":
                api["instances/chat/pending-shares"] = [
                    dict(id="ps1", handle="riley", offerer="alex", permissions=["read"], tag="Trial")]
                return route.fulfill(json={"ok": True, "pending": True, "pendingShareId": "ps1"})
            elif key == "instances/chat/pending-shares/ps1":
                api["instances/chat/pending-shares"].clear()
            elif key == "instances/chat/sharing":
                rules.update(request.post_data_json["rules"])
                if rules["guests"] == "disabled":
                    for c in api["capabilities"]:
                        if c.get("subject_is_anonymous"):
                            c.update(severed=True)
                    api["share-links"][0]["allow_anonymous"] = False
            elif key == "instances/chat/sharing/foreign":
                api["share-links"][-1]["status"] = "revoked"
            elif key == "instances/chat/share-link":
                return route.fulfill(json={"url": "/shared/example"})
            elif key == "share-links/full":
                api["share-links"][0]["status"] = "revoked"
                api["capabilities"][0].update(severed=True)
            elif key == "instances/chat/update":
                release = api["instances/chat/release"]
                release.update(current=release["available"], available=None,
                               rollback=dict(version="1.0", updatedAt=1700000000000))
            elif key == "egress/block":
                domains.clear()
            elif key == "service-accounts":
                data = request.post_data_json
                agent = dict(id="bot", handle=data["handle"], display_name=data.get("displayName"),
                             owner_id="me", bound=[], grain_grants=[])
                api[key].append(agent)
                return route.fulfill(json={"serviceAccount": agent})
            elif key == "service-accounts/bot/bind":
                api["service-accounts"][0]["bound"].append(dict(instance_id="chat", cap_id="binding"))
            elif key == "instances/chat/profile":
                api[key].update(request.post_data_json)
            elif key == "instances/helper/share":
                api["service-accounts"][0]["grain_grants"].append("share")
                api["capabilities"].extend([
                    dict(id="share", subject_id="bot", object_id="helper", rights_json='["read"]'),
                    dict(id="copy", subject_id="chat", object_id="helper", parent_id="share",
                         rights_json='["read"]'),
                ])
                return route.fulfill(json={"deliveryErrors": ["Secondary delivery failed"]})
            elif key == "service-accounts/bot/grants/share":
                api["service-accounts"][0]["grain_grants"].clear()
                for cap in api["capabilities"]:
                    if cap["id"] == "share" or cap.get("parent_id") == "share":
                        cap.update(severed=True)
            elif key == "service-accounts/bot/unbind":
                api["service-accounts"][0]["bound"].clear()
            elif key == "service-accounts/bot/suspend":
                api["service-accounts"][0].update(suspended=True)
            elif key not in ("powerbox/offer", "instances/chat/share"):
                errors.append("Unexpected mutation " + path)
            return route.fulfill(json={})
        errors.append("Unexpected request " + path)
        return route.abort()

    def button(name):
        return page.get_by_role("button", name=name, exact=True)

    def link(name):
        return page.get_by_role("link", name=name, exact=True)

    check_home_shelves(browser, serve)
    check_mobile_grain(browser, serve)
    check_android_menu(browser, serve)
    page.route("**/*", serve)
    page.goto(ORIGIN + "/shell/admin")
    expect(page).to_have_url(ORIGIN + "/shell/")
    expect(link("Administration")).to_have_count(0)
    cards = page.locator(".grains.grid .grain-info strong")
    expect(cards).to_have_text(["Family recipes", "Assistant"])
    button("Arrange grains").click()
    expect(button("Save order")).to_be_disabled()
    button("Move Assistant up").click()
    button("Cancel").click()
    assert not actions
    button("Arrange grains").click()
    page.locator(".grip").first.drag_to(page.locator(".grip").last)
    expect(page.locator(".arrange-dialog .grain-name")).to_have_text(["Assistant", "Family recipes"])
    button("Save order").click()
    expect(cards).to_have_text(["Assistant", "Family recipes"])
    assert actions[-1] == ("POST", "shelf/reorder", {
        "entryIds": ["g:chat", "f:notes", "g:helper", "g:hidden", "g:book"],
    })
    button("Manage Family recipes").click()
    expect(page.get_by_role("dialog")).to_be_visible()
    expect(button("Delete grain")).to_have_count(0)
    expect(button("Rename")).to_have_count(0)
    # Device registration belongs to the current login. It is independent
    # of grain consent, which is also available to a non-owner.
    page.evaluate("""() => {
      const sub = {endpoint: 'https://push.example/device', unsubscribe: async () => true,
        toJSON: () => ({endpoint: sub.endpoint, keys: {}})};
      const reg = {pushManager: {getSubscription: async () => sub}};
      Object.defineProperty(navigator.serviceWorker, 'getRegistration', {value: async () => reg});
      Object.defineProperty(window, 'Notification', {value: {
        permission: 'granted', requestPermission: async () => 'granted'
      }});
    }""")
    button("Notifications").click()
    grain_alerts = page.get_by_role("switch", name="Family recipes")
    expect(grain_alerts).to_have_attribute("aria-checked", "false")
    button("Enable on this device").click()
    expect(button("Test all devices")).to_be_visible()
    expect(grain_alerts).to_have_attribute("aria-checked", "false")
    button("Test all devices").click()
    expect(page.get_by_text("Test sent to 1 device.")).to_be_visible()
    grain_alerts.click()
    expect(grain_alerts).to_have_attribute("aria-checked", "true")
    expect(page.get_by_role("switch", name="Assistant")).to_have_attribute("aria-checked", "false")
    button("Disable on this device").click()
    expect(button("Enable on this device")).to_be_visible()
    button("Close").click()
    button("Account menu").click()
    button("Notifications").click()
    expect(grain_alerts).to_have_attribute("aria-checked", "true")
    page.route("**/api/push/grains/book", lambda r: r.fulfill(status=403, json={"error": "Access ended"}), times=1)
    grain_alerts.click()
    expect(page.get_by_role("alert")).to_contain_text("Access ended")
    expect(grain_alerts).to_have_attribute("aria-checked", "true")
    grain_alerts.click()
    expect(grain_alerts).to_have_attribute("aria-checked", "false")
    button("Close").click()
    button("Manage Family recipes").click()
    button("Share & access").click()
    expect(page.get_by_role("checkbox", name="read", exact=True)).to_be_checked()
    expect(page.get_by_role("checkbox", name="write", exact=True)).to_have_count(0)
    button("Create link").click()
    expect(page.get_by_role("radio", name="Allow guests")).to_be_enabled()
    expect(page.get_by_label("Let visitors create")).to_be_disabled()
    page.locator(".share-dialog .tab-btn", has_text="Access (").click()
    expect(page.get_by_role("group", name="Share link settings")).to_have_count(0)
    expect(page.get_by_role("heading", name="Who can invite people by link?")).to_have_count(0)
    page.locator(".share-dialog").get_by_role("button", name="Close").click()
    button("Manage Family recipes").click()
    button("Edit personal label").click()
    page.get_by_label("Personal label", exact=True).fill("Cookbook")
    button("Save").click()
    expect(page.get_by_role("heading", name="Cookbook")).to_be_visible()
    assert actions[-1] == ("PATCH", "shelf/g:book", {"label": "Cookbook"})
    page.keyboard.press("Escape")
    expect(cards).to_have_text(["Assistant", "Cookbook"])
    button("Mine").click()
    page.locator(".grains.grid .grain-open").click()
    button("Back to workspace").click()
    expect(button("Mine")).to_have_attribute("aria-pressed", "true")
    expect(cards).to_have_text(["Assistant"])
    button("All").click()
    page.keyboard.press("Control+k")
    search = page.get_by_role("combobox")
    search.fill("recipes cook")
    expect(page.get_by_role("option")).to_contain_text("Cookbook")
    search.fill("room assis")
    expect(page.get_by_role("option")).to_contain_text("Assistant")
    search.fill("Private notes")
    expect(page.get_by_role("option")).to_have_count(0)
    page.keyboard.press("Escape")
    button("Manage Cookbook").click()
    button("Hide from home").click()
    expect(cards).to_have_text(["Assistant"])
    button("Undo").click()
    expect(cards).to_have_text(["Assistant", "Cookbook"])
    button("Manage Cookbook").click()
    button("Edit personal label").click()
    button("Use original name").click()
    expect(page.get_by_role("heading", name="Recipes")).to_be_visible()
    assert actions[-1] == ("PATCH", "shelf/g:book", {"label": ""})
    button("Hide from home").click()
    button("Hidden").click()
    button("Manage Recipes").click()
    button("Show on home").click()
    button("New grain").click()
    expect(page.locator(".package-title strong")).to_have_text(["Notes"])
    expect(button("Upload app")).to_have_count(0)

    page.keyboard.press("Control+k")
    page.get_by_role("combobox").fill("Requests")
    page.keyboard.press("Enter")
    expect(page.locator(".consent-card")).to_have_count(3)
    submitted = page.locator(".consent-card").first
    for text in ("Version 1.1 → 1.2", "“Fixes <b>login</b>.”", "Internet access to example.com",
                 "2 grains use this app"):
        expect(submitted).to_contain_text(text)
    submitted.get_by_role("button", name="Publish").click()
    expect(page.locator(".consent-card")).to_have_count(2)
    assert actions[-1] == ("POST", "publish/requests/sub1/approve", {})
    before = len(actions)
    page.get_by_label("Source for groceries").select_option("book|recipes.v1")
    page.get_by_role("checkbox", name="write").uncheck()
    assert len(actions) == before  # selecting a source does not grant access
    button("Approve").click()
    expect(page.locator(".consent-card")).to_have_count(1)
    assert actions[-1] == ("POST", "powerbox/requests/request/approve", {"source": "book", "rights": ["read"]})
    expect(page.get_by_role("status")).to_contain_text("Approved")
    button("Block").click()
    expect(page.get_by_text("No pending requests")).to_be_visible()
    expect(page.get_by_role("status")).to_contain_text("Blocked example.org for Assistant.")
    assert actions[-1] == ("POST", "egress/block", {"instanceId": "chat", "host": "example.org"})

    link("Connect grains").click()
    page.get_by_label("Receiving grain").select_option("chat")
    page.get_by_label("Service to grant").select_option("book|recipes.v1")
    page.get_by_role("checkbox", name="write").uncheck()
    button("Connect grains").click()
    expect(page.get_by_text("Connected Recipes to Assistant.")).to_be_visible()
    assert actions[-1] == ("POST", "powerbox/offer", dict(
        target="chat", source="book", interface="recipes.v1", rights=["read"], slot="",
    ))

    page.set_viewport_size({"width": 375, "height": 760})
    button("Toggle navigation").click()
    link("My grains").click()
    expect(cards).to_have_count(2)
    assert page.locator("#tabviews").evaluate("node => node.scrollWidth <= node.clientWidth")
    page.go_back()
    expect(page.get_by_label("Receiving grain")).to_be_visible()
    page.go_forward()
    button("Manage Assistant").click()
    # An update names the access it adds, and sends back exactly what was shown.
    expect(page.get_by_text("Internet access to any site")).to_be_visible()
    expect(button("Upload new version")).to_have_count(0)
    button("Allow and update").click()
    expect(button("Undo last update")).to_be_visible()
    assert actions[-1] == ("POST", "instances/chat/update",
                           dict(releaseId="r2", acceptAccess=["Internet access to any site"]))
    button("Share & access").click()
    expect(button("Share")).to_be_disabled()
    page.get_by_label("Person or agent handle").fill("@sam")
    button("Share").click()
    expect(page.get_by_text("Shared with @sam.")).to_be_visible()
    assert actions[-1] == ("POST", "instances/chat/share", {"handle": "sam", "permissions": ["read"]})
    button("Create link").click()
    page.get_by_label("Maximum uses").fill("2")
    page.get_by_label("Expires after").fill("4")
    page.locator(".share-dialog form").get_by_role("button", name="Create link").click()
    expect(page.get_by_label("Share link", exact=True)).to_have_value(ORIGIN + "/shared/example")
    assert actions[-1] == ("POST", "instances/chat/share-link", dict(
        permissions=["read"], maxUses=2, expiresInMs=14400000, allowAnonymous=False, allowSignup=False,
    ))
    # Exercise both clipboard paths without changing the system clipboard.
    page.evaluate("""Object.defineProperty(navigator, 'clipboard', {
        configurable: true, value: {writeText: async text => {window.copied = text}}
    })""")
    button("Copy link").click()
    expect(button("Copied")).to_be_visible()
    assert page.evaluate("window.copied") == ORIGIN + "/shared/example"
    page.evaluate("Object.defineProperty(navigator, 'clipboard', {value: undefined})")
    expect(button("Copy link")).to_be_visible()
    button("Copy link").click()
    expect(page.get_by_text("Link selected.", exact=False)).to_be_visible()
    assert page.locator(".share-dialog").evaluate("node => node.scrollWidth <= node.clientWidth")
    button("Done").click()
    api["capabilities"].append(dict(id="guest", parent_id="link", subject_id="visitor",
                                    subject_handle="anon-abc", subject_is_anonymous=True,
                                    object_id="chat", rights_json='["read"]'))
    button("Manage Assistant").click()
    button("Share & access").click()
    button("Create link").click()
    expect(page.get_by_label("Share link", exact=True)).to_have_count(0)
    page.get_by_role("radio", name="Allow guests").check()
    page.get_by_label("Let visitors create").check()
    page.locator(".share-dialog form").get_by_role("button", name="Create link").click()
    expect(page.get_by_text("Guests and new accounts welcome", exact=False)).to_be_visible()
    assert actions[-1] == ("POST", "instances/chat/share-link", dict(
        permissions=["read"], allowAnonymous=True, allowSignup=True,
    ))
    button("Manage access").click()
    expect(page.get_by_text("Limit reached", exact=True)).to_be_visible()
    expect(page.locator(".recipient")).to_contain_text("Guest @anon-abc")
    expect(page.locator(".recipient")).to_contain_text("Via link")
    expect(button("Copy link")).to_have_count(0)
    expect(button("Remove guest")).to_be_visible()
    guest_access = page.get_by_role("combobox", name="Guest access", exact=True)
    expect(guest_access).to_have_value("owner")
    guest_access.select_option("disabled")
    page.get_by_role("combobox", name="Account creation", exact=True).select_option("allowed")
    previous = len(actions)
    def decline(d):
        assert "@anon-abc" in d.message
        d.dismiss()
    page.once("dialog", decline)
    button("Save settings").click()
    assert len(actions) == previous
    page.once("dialog", lambda d: d.accept())
    button("Save settings").click()
    expect(page.get_by_text("Sharing settings saved.")).to_be_visible()
    assert actions[-1] == ("POST", "instances/chat/sharing", dict(
        rules=dict(guests="disabled", signup="allowed"),
        previous=dict(guests="owner", signup="owner"), guestGrantIds=["guest"]))
    expect(page.locator(".recipient .pill")).to_have_text("Revoked")
    button("Create link").click()
    expect(page.get_by_role("radio", name="Allow guests")).to_be_disabled()
    expect(page.get_by_label("Let visitors create")).to_be_enabled()
    page.locator(".share-dialog .tab-btn", has_text="Access (").click()
    button("Revoke").click()
    page.locator(".share-link").get_by_text("Cancel").click()
    button("Revoke").click()
    button("Revoke link").click()
    expect(page.locator(".share-link .pill")).to_have_text("Revoked")
    expect(page.locator(".recipient .pill")).to_have_text("Revoked")
    assert page.locator(".share-dialog").evaluate("node => node.scrollWidth <= node.clientWidth")
    api["capabilities"].clear()
    assert actions[-1][:2] == ("DELETE", "share-links/full")
    api["share-links"].append(dict(instance_id="chat", capability_id="foreign", created_by="sam",
                                    rights_json='["read"]', status="ok", uses=0, created_at=1700000000000))
    page.locator(".share-dialog .tab-btn", has_text="Access (").click()
    expect(page.locator(".share-link").last).to_contain_text("Created by")
    expect(button("Copy link")).to_have_count(0)
    button("Revoke").click()
    button("Revoke link").click()
    expect(page.locator(".share-link .pill").last).to_have_text("Revoked")
    assert actions[-1][:2] == ("DELETE", "instances/chat/sharing/foreign")
    api["share-links"].pop()
    page.keyboard.press("Escape")
    # A partial inbox failure should never look like a count of zero.
    page.route("**/api/egress/pending", lambda route: route.fulfill(status=503), times=1)
    page.reload()
    button("Access requests, count unavailable").click()
    expect(page.get_by_text("No pending requests")).to_have_count(0)
    button("Retry").click()
    expect(page.get_by_text("No pending requests")).to_be_visible()

    # Ordinary agent owner, at phone width. A self.v1 receiver is eligible
    # even though it does not advertise the old accept_cap interface.
    button("Toggle navigation").click()
    link("Agents").click()
    button("New agent").click()
    page.get_by_label("Handle", exact=True).fill("@Tars")
    page.get_by_label("Bind a grain (optional)").select_option("chat")
    button("Create and bind").click()
    expect(page.locator(".agent-state")).to_have_text("Bound")
    assert actions[-2:] == [
        ("POST", "service-accounts", {"handle": "tars"}),
        ("POST", "service-accounts/bot/bind", {"instanceId": "chat"}),
    ]
    assert page.locator(".agents-page").evaluate("node => node.scrollWidth <= node.clientWidth")
    expect(button("Bind grain")).to_have_count(0)
    button("Instructions & notes").click()
    expect(page.locator(".profile-notes")).to_have_text("A pinned note.")
    instructions = page.get_by_label("Instructions", exact=True)
    instructions.fill("é" * 2049)
    expect(button("Save instructions")).to_be_disabled()
    instructions.fill("Ask before making edits.")
    page.keyboard.press("Escape")
    button("Keep editing").click()
    button("Save instructions").click()
    expect(page.locator(".agent-profile")).to_have_count(0)
    assert actions[-1] == ("PUT", "instances/chat/profile", {"persona": "Ask before making edits."})

    dialog = page.get_by_role("dialog")
    button("Grant access").click()
    page.get_by_label("Grain to share").select_option("helper")
    grant = dialog.get_by_role("button", name="Grant access")
    expect(grant).to_be_disabled()
    page.get_by_role("checkbox", name="read").check()
    grant.click()
    expect(page.get_by_role("alert")).to_contain_text("Secondary delivery failed")
    assert actions[-1] == ("POST", "instances/helper/share", {"handle": "tars", "permissions": ["read"]})
    page.get_by_role("alert").get_by_role("button", name="Dismiss").click()
    expect(page.get_by_text("Delivered to Assistant", exact=True)).to_be_visible()
    # A revoked delivery plus an independent grant to the same grain
    # must not show up as a successful agent delivery on the next visit.
    api["capabilities"][1].update(severed=True)
    api["capabilities"].append(dict(id="unrelated", subject_id="chat", object_id="helper",
                                    rights_json='["read"]'))
    button("Toggle navigation").click()
    link("Access").click()
    link("Permissions").click()
    grant_row = page.locator(".grants").filter(has_text="@tars").locator(".grant")
    grant_row.locator("summary").click()
    expect(button("Revoke access")).to_have_count(0)
    button("Manage agent").click()
    expect(page.get_by_text("No delivery visible for Assistant.")).to_be_visible()
    button("Revoke").click()
    button("Cancel").click()
    expect(button("Revoke")).to_be_visible()
    button("Revoke").click()
    button("Revoke access").click()
    expect(button("Revoke")).to_have_count(0)
    assert actions[-1][:2] == ("DELETE", "service-accounts/bot/grants/share")
    button("Unbind").click()
    button("Unbind grain").click()
    expect(page.locator(".agent-state")).to_have_text("Unbound")
    assert actions[-1] == ("POST", "service-accounts/bot/unbind", {"instanceId": "chat"})
    # Only the call through the agent's grant belongs in its history,
    # even after the grant is revoked and the chat is unbound.
    button("Activity").click()
    expect(page.locator(".agent-history details")).to_have_count(1)
    expect(page.locator(".agent-history details")).to_contain_text("listModels")
    button("Settings").click()
    button("Suspend agent").click()
    dialog.get_by_role("button", name="Suspend agent").click()
    expect(page.locator(".agent-state")).to_have_text("Suspended")
    button("Access").click()
    expect(button("Bind grain")).to_have_count(0)
    expect(button("Grant access")).to_have_count(0)
    # The admin supplies only the handle. A recipient can choose their
    # profile and password without being able to change that handle.
    api["me"]["is_admin"] = True
    api["users"] = [dict(api["me"], created_at=1700000000000)]
    api["invites"] = [dict(handle="pat", id="inv1")]
    page.goto(ORIGIN + "/shell/admin")
    page.once("dialog", lambda d: d.accept())
    button("Revoke invitation for @pat").click()
    expect(page.locator(".pending-invites")).to_have_count(0)
    assert actions[-1][:2] == ("DELETE", "invites/inv1")
    button("Invite user").click()
    page.get_by_label("Username", exact=True).fill("riley")
    button("Create invite link").click()
    expect(page.get_by_label("Invitation link")).to_have_value(ORIGIN + invitation)
    assert actions[-1] == ("POST", "invites", {"handle": "riley"})
    button("Done").click()
    expect(page.locator(".pending-invites")).to_contain_text("Valid until accepted or revoked")
    page.set_viewport_size({"width": 375, "height": 760})
    page.goto(ORIGIN + "/shell/")
    button("Manage Assistant").click()
    button("Share & access").click()
    button("@riley").click()
    expect(page.get_by_text("@riley will get access when they accept the invitation.")).to_be_visible()
    page.get_by_label("Activity label").fill("Trial")
    button("Share").click()
    expect(page.get_by_text("Pending share saved.", exact=False)).to_be_visible()
    assert actions[-1] == ("POST", "instances/chat/share", dict(
        handle="riley", permissions=["read"], inviteId="inv2", tag="Trial"))
    page.locator(".share-dialog .tab-btn", has_text="Access (").click()
    pending = page.locator(".recipient", has_text="@riley")
    expect(pending).to_contain_text("Invited")
    expect(pending).to_contain_text("read · Trial")
    assert page.locator(".share-dialog").evaluate("node => node.scrollWidth <= node.clientWidth")
    page.once("dialog", lambda d: d.accept())
    button("Cancel share with @riley").click()
    expect(pending).to_have_count(0)
    assert actions[-1][:2] == ("DELETE", "instances/chat/pending-shares/ps1")
    assert api["invites"][0]["handle"] == "riley"
    recipient = browser.new_page(viewport={"width": 390, "height": 800})
    recipient.route("**/*", serve)
    recipient.on("pageerror", lambda error: errors.append(str(error)))
    recipient.goto(ORIGIN + invitation)
    username = recipient.get_by_label("Username")
    expect(username).to_have_value("riley")
    expect(username).not_to_be_editable()
    recipient.get_by_label("Display name").fill("Riley Hart")
    recipient.get_by_label("Password").fill("invited password")
    recipient.get_by_role("button", name="Create account").click()
    expect(recipient).to_have_url(ORIGIN + "/shell/")
    assert actions[-1] == ("POST", "/invite/riley", dict(
        token=secret, displayName="Riley Hart", password="invited password"))
    recipient.close()
    assert not errors, errors


if __name__ == "__main__":
    with sync_playwright() as playwright:
        chromium = playwright.chromium.launch(executable_path=shutil.which("chromium"))
        try:
            check(chromium)
        finally:
            chromium.close()
    print("Shell browser checks passed.")
