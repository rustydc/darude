"""Exercise Jot's device copy and outbox across a full Chromium restart."""

import os
import shutil
import tempfile

from playwright.sync_api import expect, sync_playwright

from browser import serve, shot


def check(pw, profile, url):
    chromium = os.environ.get("CHROMIUM", shutil.which("chromium"))
    errors = []

    def launch(offline=False, user="Alex", rights="edit"):
        context = pw.chromium.launch_persistent_context(
            profile,
            executable_path=chromium,
            viewport={"width": 390, "height": 844},
            is_mobile=True,
            has_touch=True,
            offline=offline,
            extra_http_headers={"test-user": user, "test-rights": rights},
        )
        context.set_default_timeout(9000)
        context.on("weberror", lambda e: errors.append(str(e.error)))
        page = context.pages[0]
        page.on("pageerror", lambda e: print("page error", e))
        page.goto(url)
        expect(page.locator("#sheet")).to_be_visible()
        return page

    def box(page, name):
        return page.get_by_role("checkbox", name=name, exact=True)

    def row(page, name):
        return page.locator(".row").filter(has=box(page, name))

    def add(page, name, group=None):
        field = (
            page.get_by_label("Add an item to " + group, exact=True)
            if group
            else page.locator("#add")
        )
        field.fill(name)
        field.press("Enter")
        expect(box(page, name)).to_be_visible()

    def more(page, label):
        page.locator("#more").click()
        page.get_by_text(label, exact=True).click()

    def enable(page):
        more(page, "Make available offline")
        page.get_by_text("Save offline", exact=True).click()
        expect(page.locator("#toast")).to_have_text("Available offline on this device")
        page.wait_for_function("!!navigator.serviceWorker.controller")

    def copy(page):
        return page.evaluate("async () => (await import('./offline.js')).read()")

    def saved(page):
        expect(page.locator("#status")).to_have_text("Saved", timeout=15000)

    def pending(page, count):
        expect(page.locator("#status")).to_have_text(f"Offline · {count} pending")
        assert len(copy(page)["queue"]) == count

    page = launch()
    expect(page.locator("#status")).to_have_text("Saved")
    assert not copy(page)
    page.locator("#title").fill("Saturday groceries")
    page.locator("#title").blur()
    add(page, "Coffee beans")
    add(page, "Sourdough")
    add(page, "Olive oil")
    saved(page)
    enable(page)
    cached = page.evaluate(
        "async () => (await (await caches.open((await caches.keys())[0])).keys()).map(r=>new URL(r.url).pathname)"
    )
    assert "/" in cached and "/state" not in cached and "/edit" not in cached
    page.context.set_offline(True)
    page.reload()
    expect(page.locator("#status")).to_have_text("Offline")
    box(page, "Sourdough").tap()
    add(page, "Milk")
    row(page, "Milk").locator("textarea").fill("Oat milk")
    row(page, "Milk").locator("textarea").blur()
    page.locator("#new-section").tap()
    page.get_by_label("New section name").fill("Farmers’ market")
    page.get_by_label("Create section").tap()
    add(page, "Blueberries", "Farmers’ market")
    add(page, "Basil", "Farmers’ market")
    # Both IDs here are temporary. Both references need durable aliases.
    row(page, "Basil").locator(".options").tap()
    page.get_by_text("Indent", exact=True).tap()
    expect(row(page, "Basil")).to_have_attribute("aria-level", "2")
    row(page, "Oat milk").locator(".options").tap()
    page.get_by_text("Move to section", exact=True).tap()
    page.locator("dialog .destination", has_text="Farmers’ market").tap()
    box(page, "Oat milk").tap()
    pending(page, 9)
    page.context.close()

    peer_browser = pw.chromium.launch(executable_path=chromium)
    peer = peer_browser.new_page(extra_http_headers={"test-user": "Sam"})
    peer.goto(url)
    box(peer, "Coffee beans").click()
    add(peer, "Milk")  # A concurrent addition must resolve to the existing row.
    saved(peer)

    page = launch(offline=True)
    pending(page, 9)
    expect(box(page, "Oat milk")).to_be_checked()
    expect(row(page, "Basil")).to_have_attribute("aria-level", "2")
    expect(box(page, "Sourdough")).to_be_checked()
    expect(box(page, "Coffee beans")).not_to_be_checked()
    expect(page.locator("#done .heading:visible")).to_have_text("Farmers’ market")
    assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
    shot(page, "offline")
    print("Cold launch with unsent list edits passed")
    page.context.set_offline(False)
    saved(page)
    expect(box(peer, "Oat milk")).to_be_checked()
    expect(box(peer, "Milk")).to_have_count(0)
    expect(box(page, "Coffee beans")).to_be_checked()
    expect(row(peer, "Oat milk").locator(".author")).to_have_attribute("title", "Added by Sam")
    expect(row(peer, "Basil").locator(".author")).to_have_attribute("title", "Added by Alex")
    expect(row(peer, "Basil")).to_have_attribute("aria-level", "2")
    assert not copy(page)["queue"]
    shot(page, "synced")
    print("Reconciled new rows, attribution, moves, checks and another editor's changes")

    page.context.set_offline(True)
    page.locator("#title").fill("Weekend groceries")
    page.locator("#title").blur()
    pending(page, 1)
    peer.locator("#title").fill("Grocery list")
    peer.locator("#title").blur()
    saved(peer)
    page.context.set_offline(False)
    expect(page.locator("dialog")).to_be_visible(timeout=15000)
    expect(page.locator("#details")).to_contain_text("Grocery list")
    page.reload()
    expect(page.locator("#details")).to_contain_text("Weekend groceries")
    page.get_by_text("Use mine", exact=True).tap()
    saved(page)
    expect(peer.locator("#title")).to_have_value("Weekend groceries")
    expect(page.locator("dialog")).not_to_be_visible()
    print("Conflicting text survived reload and explicit resolution")

    page.context.set_offline(True)
    add(page, "Lemons")
    pending(page, 1)
    more(page, "Remove offline copy")
    expect(page.locator("#toast")).to_contain_text("Sync pending")
    page.context.close()
    # A new account must never see or transmit the previous account's edits.
    page = launch(user="Jo", rights="view")
    expect(page.locator("#status")).to_have_text("View only")
    assert not copy(page)
    expect(box(page, "Lemons")).to_have_count(0)
    expect(box(peer, "Lemons")).to_have_count(0)
    enable(page)
    page.context.set_offline(True)
    page.reload()
    expect(box(page, "Coffee beans")).to_be_disabled()
    expect(page.locator("#add")).to_be_hidden()
    page.context.set_offline(False)
    expect(page.locator("#status")).to_have_text("View only", timeout=15000)
    more(page, "Remove offline copy")
    page.get_by_text("Remove copy", exact=True).click()
    expect(page.locator("#toast")).to_have_text("Offline copy removed")
    assert not copy(page)
    assert not page.evaluate("caches.keys()")
    page.context.close()
    print("Account isolation, view-only offline access and removal passed")

    page = launch()
    enable(page)
    page.context.set_offline(True)
    add(page, "Cherries")
    pending(page, 1)
    other = page.context.new_page()
    other.goto(url)
    pending(other, 1)
    box(other, "Cherries").tap()
    pending(other, 2)
    expect(box(page, "Cherries")).to_be_checked()
    other.close()
    page.bring_to_front()
    page.context.set_extra_http_headers({"test-user": "Alex", "test-expired": "1"})
    page.context.set_offline(False)
    expect(page.locator("#problem")).to_contain_text("verify your account", timeout=15000)
    page.wait_for_function("async () => (await (await import('./offline.js')).read())?.needsLogin")
    assert len(copy(page)["queue"]) == 2
    page.context.set_extra_http_headers({"test-user": "Alex"})
    page.reload()
    saved(page)
    expect(box(peer, "Cherries")).to_be_checked()
    print("Two offline tabs and reauthentication preserved dependent edits")

    page.context.set_offline(True)
    add(page, "Lychees")
    pending(page, 1)
    page.context.set_extra_http_headers({"test-user": "Alex", "test-rights": "view"})
    page.context.set_offline(False)
    expect(page.locator("#problem")).to_contain_text("access changed", timeout=15000)
    page.wait_for_function("async () => !(await (await import('./offline.js')).read())")
    expect(box(peer, "Lychees")).to_have_count(0)
    page.context.close()
    peer_browser.close()
    assert not errors, errors
    print("A lost edit grant blocked replay and removed the offline copy")


if __name__ == "__main__":
    with serve() as url, tempfile.TemporaryDirectory() as profile, sync_playwright() as pw:
        check(pw, profile, url)
