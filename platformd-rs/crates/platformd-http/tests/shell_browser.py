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


def check(browser):
    page = browser.new_page(service_workers="block")
    page.set_default_timeout(6000)
    errors = []
    page.on("pageerror", lambda error: errors.append(str(error)))
    requests = [dict(id="request", instanceId="chat", instanceName="Assistant",
                     interface="recipes.v1", label="groceries")]
    domains = [dict(instanceId="chat", instanceName="Assistant", host="example.org")]
    grains = [
        dict(id="chat", name="Assistant", provides=["accept_cap.v1"], owner_id="me",
             app_id="chat", permissions=["owner", "read", "write"]),
        dict(id="book", name="Recipes", provides=["recipes.v1"], owner_id="sam",
             provides_rights={"recipes.v1": ["read", "write"]}),
    ]
    for grain in grains:
        grain.update(route_url=ORIGIN + "/app/" + grain["id"], status="ready")
    grains.append(dict(id="helper", name="Router", owner_id="me", status="ready"))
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
        "share-links": [],
        "capabilities": [],
        "service-accounts": [],
        "grain-handoff": dict(url=ORIGIN + "/app/chat"),
        "egress/pending": dict(pending=domains),
        "powerbox/requests": dict(requests=requests),
    }
    actions = []

    def serve(route):
        request = route.request
        path = unquote(urlsplit(request.url).path)
        if path.startswith("/shell/"):
            file = (SHELL / path.removeprefix("/shell/")).resolve()
            if file.is_relative_to(SHELL) and file.is_file():
                return route.fulfill(path=file)
            return route.fulfill(path=SHELL / "index.html")
        if not path.startswith("/api/") or path.endswith("/icon"):
            return route.fulfill(status=204)
        key = path[5:]
        if request.method == "GET":
            if key == "events":
                return route.fulfill(content_type="text/event-stream", body="retry: 60000\n\n")
            if key in api:
                return route.fulfill(json=api[key])
        else:
            actions.append((request.method, key, request.post_data_json))
            if key == "shelf/reorder":
                ids = request.post_data_json["entryIds"]
                shelf.sort(key=lambda entry: ids.index(entry["entryId"]))
            elif key == "shelf/g:book":
                item = next(entry for entry in shelf if entry["entryId"] == "g:book")
                item.update(request.post_data_json)
                if not item["label"]:
                    item["label"] = "Recipes"
            elif key == "powerbox/requests/request/approve":
                requests.clear()
            elif key == "instances/chat/share-link":
                return route.fulfill(json={"url": "/shared/example"})
            elif key == "egress/block":
                domains.clear()
            elif key not in ("powerbox/offer", "instances/chat/share"):
                errors.append("Unexpected mutation " + path)
            return route.fulfill(json={})
        errors.append("Unexpected request " + path)
        return route.abort()

    def button(name):
        return page.get_by_role("button", name=name, exact=True)

    def link(name):
        return page.get_by_role("link", name=name, exact=True)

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
    expect(page.locator(".consent-card")).to_have_count(2)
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
    button("Manage Assistant").click()
    button("Share & access").click()
    button("Create link").click()
    expect(page.get_by_label("Share link", exact=True)).to_have_count(0)
    page.keyboard.press("Escape")
    # A partial inbox failure should never look like a count of zero.
    page.route("**/api/egress/pending", lambda route: route.fulfill(status=503), times=1)
    page.reload()
    button("Access requests, count unavailable").click()
    expect(page.get_by_text("No pending requests")).to_have_count(0)
    button("Retry").click()
    expect(page.get_by_text("No pending requests")).to_be_visible()
    assert not errors, errors


if __name__ == "__main__":
    with sync_playwright() as playwright:
        chromium = playwright.chromium.launch(executable_path=shutil.which("chromium"))
        try:
            check(chromium)
        finally:
            chromium.close()
    print("Shell browser checks passed.")
