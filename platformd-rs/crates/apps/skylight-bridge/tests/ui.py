"""Exercise setup, preview, review and pause with isolated browser fixtures."""
from pathlib import Path
import os
import shutil
from urllib.parse import urlparse

from playwright.sync_api import sync_playwright


ROOT = Path(__file__).resolve().parents[1]


def check(browser, width):
    page = browser.new_page(viewport={"width": width, "height": 900})
    page.set_default_timeout(4000)
    errors = []
    page.on("pageerror", lambda err: errors.append(str(err)))
    state = {"owner": True, "connected": False}
    frame = dict(id="123456", name="Kitchen")
    shopping = dict(id="657890", name="Groceries")
    jot = dict(id="test123", name="Shopping list")

    def handle(route):
        url = urlparse(route.request.url)
        assert url.netloc == "bridge.test"
        path = url.path[1:] or "index.html"
        if path in ("index.html", "app.js", "app.css", "icon.svg"):
            base = ROOT if path == "icon.svg" else ROOT / "assets"
            return route.fulfill(path=base / path)
        if path == "status":
            return route.fulfill(json=state)
        assert path == "action"
        data = route.request.post_data_json
        action = data["action"]
        if action == "begin":
            return route.fulfill(json={"url": "https://example.invalid"})
        if action == "finish":
            state["connected"] = True
        elif action in ("frames", "lists", "targets"):
            return route.fulfill(json={"choices": [{"frames": frame, "lists": shopping, "targets": jot}[action]]})
        elif action == "selectFrame":
            state["frame"] = frame
        elif action == "selectList":
            state["list"] = shopping
        elif action == "preview":
            return route.fulfill(json=dict(name=jot["name"], code="test", intoJot=3,
                                           intoSky=5, matches=7, issues=1))
        elif action == "connect":
            assert data["id"] == jot["id"] and data["code"] == "test"
            issue = dict(message="Different edits", key="milk", choices=["Use Jot", "Use Skylight"],
                         jot=dict(text="Oat milk", checked=False), sky=dict(text="Whole milk", checked=True))
            state["link"] = dict(name=jot["name"], linked=15, issues=[issue], enabled=True, last=1798919100)
        elif action == "automatic":
            state["link"]["enabled"] = data["enabled"]
        elif action == "resolve":
            assert data["decision"] == dict(key="milk", choice="Use Jot")
            state["link"]["issues"] = []
        else:
            raise AssertionError(data)
        route.fulfill(json=state)

    def capture(name):
        assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), (name, width)
        if directory := os.environ.get("SKYLIGHT_SCREENSHOTS"):
            page.screenshot(path=Path(directory) / f"skylight-{name}-{width}.png", full_page=True)

    def click(label):
        page.get_by_role("button", name=label, exact=True).click()

    page.route("**/*", handle)
    page.goto("https://bridge.test/")
    page.get_by_text("Bring your lists together").wait_for()
    capture("setup")
    click("Connect Skylight")
    page.get_by_label("Welcome page address").fill("fixture")
    click("Finish sign-in")
    click("Use this frame")
    click("Use this list")
    click("Preview sync")
    page.get_by_text("Sync preview").wait_for()
    capture("preview")
    click("Start two-way sync")
    page.get_by_text("Oat milk", exact=False).wait_for()
    capture("review")
    click("Use Jot")
    page.get_by_text("Different edits").wait_for(state="hidden")
    click("Pause")
    page.get_by_text("Sync paused").wait_for()
    click("Resume")
    page.get_by_text("Two-way sync", exact=True).wait_for()
    assert not errors, errors
    page.close()
    print(f"Setup, sync preview, conflict review and pause passed at {width}px")


if __name__ == "__main__":
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=shutil.which("chromium"))
        for width in (320, 390, 1120):
            check(browser, width)
        browser.close()
