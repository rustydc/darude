"""Test multiple tabs in one grain, including races between three sessions."""
import json
import shutil
import tempfile
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path

from playwright.sync_api import sync_playwright, expect

import board_browser as t
from board_browser import click, drag, saved, shot, until


def tabs(browser, url):
    errors = []

    def page(name, *, viewer=False, phone=False):
        rights = "view" if viewer else "edit"
        p = browser.new_page(viewport={"width": 390 if phone else 1360, "height": 844},
                             is_mobile=phone, has_touch=phone, extra_http_headers={"test-rights": rights})
        p.context.add_cookies([{"name": "test-user", "value": name, "url": url},
                               {"name": "test-rights", "value": rights, "url": url}])
        p.set_default_timeout(4500)
        p.on("pageerror", lambda e: (errors.append(str(e)), print(e)))
        p.goto(url)
        until(p, "ready")
        assert not errors, errors
        return p

    def menu(p, name):
        click(p, "Tab menu")
        p.locator("#popup").get_by_role("button", name=name, exact=True).click()

    def active(p, name):
        until(p, f"!switching && doc.title==={json.dumps(name)}")
        expect(p.get_by_role("tab", name=name, exact=True)).to_have_attribute("aria-selected", "true")

    def view(tab):
        return json.loads(t.request("/api/board?tab=" + tab)[2])

    p = page("Alice")
    viewer = page("Reader", viewer=True)
    other = page("Mina", phone=True)
    expect(p.locator("#people")).to_be_visible()
    expect(viewer.locator("#newTab")).to_be_hidden()
    click(viewer, "Tab menu")
    expect(viewer.locator("#popup")).not_to_contain_text("Duplicate")
    viewer.keyboard.press("Escape")
    assert viewer.evaluate("postEdit({tab:'main',base:0,action:'delete'}).then(r=>r.status)") == 403
    click(p, "Zoom in")
    camera = p.evaluate("[z,ox,oy]")
    click(p, "New tab")
    active(p, "Tab 2")
    second = p.evaluate("activeTab")
    assert p.evaluate("doc.items.length===0 && !historyBack.length && z===1")
    until(other, "tabList.length===2 && activeTab==='main'")
    until(viewer, "tabList.length===2 && activeTab==='main'")
    expect(p.locator("#people")).to_be_hidden()
    expect(viewer.locator(".peer")).to_have_count(1)

    # Exercise the same advisory frames delivered by the cursor socket.
    viewer.emulate_media(reduced_motion="reduce")
    before = viewer.evaluate("JSON.stringify(doc)")
    viewer.evaluate("""() => {
        const pos = world(viewport());
        const item = {id: "draft", kind: "rect", ...pos, w: 90, h: 40, size: 3,
                      color: "#232634", text: "Draft", fill: "#ffea8e"};
        previewAgent({base: saved.rev, duration: 6000, created: false,
                      tab: activeTab, title: doc.title, items: [item]});
    }""")
    expect(viewer.locator("#agentPointer span")).to_be_visible()
    expect(viewer.locator(".peer")).to_have_count(1)
    expect(viewer.locator("#agentMini")).to_be_hidden()
    viewer.evaluate("""() => previewAgent({...drawingDraft, created: true, tab: "new"})""")
    expect(viewer.locator("#agentMini")).to_be_visible()
    expect(viewer.locator("#agentPointer span")).to_be_hidden()
    assert viewer.evaluate("JSON.stringify(doc)") == before
    viewer.evaluate("previewAgent(null)")
    expect(viewer.locator("#agentAction")).to_be_hidden()
    viewer.emulate_media(reduced_motion="no-preference")
    print("PASS agent preview, new-tab inset and cancellation leave the board untouched")

    menu(p, "Rename tab")
    p.get_by_label("Tab name").fill("Ideas")
    click(p, "Rename")
    p.keyboard.press("n")
    p.mouse.click(380, 325)
    p.locator("#writer").fill("Still typing when switching")
    # Clicking away commits the open editor before switching and flushes the pending save.
    p.get_by_role("tab", name="Weekend getaway").click()
    active(p, "Weekend getaway")
    assert p.evaluate("[z,ox,oy]") == camera
    assert not p.evaluate("historyBack.length")
    assert view(second)["items"][0]["text"] == "Still typing when switching"
    assert len(t.board()["items"]) > 1
    until(viewer, "tabList[1].title==='Ideas'")
    viewer.get_by_role("tab", name="Ideas").click()
    active(viewer, "Ideas")
    expect(viewer.locator(".peer")).to_have_count(0)
    p.keyboard.press("Shift+PageDown")
    active(p, "Ideas")
    expect(viewer.locator(".peer")).to_have_count(1)
    click(p, "Undo")
    saved(p)
    until(viewer, "!doc.items.length")
    click(p, "Redo")
    saved(p)
    until(viewer, "doc.items.length===1")
    p.keyboard.press("Control+a")
    p.keyboard.press("Control+c")
    p.keyboard.press("Shift+PageUp")
    active(p, "Weekend getaway")
    p.keyboard.press("Control+v")
    until(p, "doc.items.at(-1).text==='Still typing when switching'")
    assert p.evaluate("dist(screen(center(doc.items.at(-1))),viewport())<1")
    click(p, "Undo")
    p.keyboard.press("Shift+PageDown")
    active(p, "Ideas")
    print("PASS separate views, history, pending text save, read-only navigation and cursor isolation")

    other.locator("#tabMenu").tap()
    other.locator(".tab-entry").filter(has_text="Ideas").tap()
    active(other, "Ideas")
    cdp = other.context.new_cdp_session(other)
    pos = other.locator("#name").bounding_box()
    for event, dx in (("touchStart", 0), ("touchMove", 45), ("touchEnd", None)):
        points = [] if dx is None else [{"x": pos["x"] + 4 + dx, "y": pos["y"] + 5}]
        cdp.send("Input.dispatchTouchEvent", {"type": event, "touchPoints": points})
    active(other, "Weekend getaway")
    other.locator("#tabMenu").tap()
    other.locator(".tab-entry").filter(has_text="Ideas").tap()
    active(other, "Ideas")
    expect(p.locator("#people")).to_be_visible()
    menu(p, "Duplicate tab")
    active(p, "Ideas copy")
    copied = p.evaluate("activeTab")
    assert view(second)["items"] == view(copied)["items"]
    p.keyboard.press("Control+a")
    p.keyboard.press("Delete")
    saved(p)
    assert not view(copied)["items"] and len(view(second)["items"]) == 1
    menu(p, "Move left")
    until(p, "tabList[1].title==='Ideas copy' && !switching")
    until(other, "tabList[1].title==='Ideas copy' && doc.title==='Ideas'")
    click(other, "Tab menu")
    shot(other, "tabs-phone")
    other.keyboard.press("Escape")
    p.get_by_role("tab", name="Ideas copy").drag_to(p.get_by_role("tab", name="Weekend getaway"))
    until(p, "tabList[0].title==='Ideas copy' && !switching")
    p.reload()
    until(p, "ready")
    active(p, "Ideas copy")
    assert p.evaluate("activeTab") == copied
    print("PASS duplicate isolation, touch switcher, reorder by menu and drag, remembered tab")

    p.keyboard.press("p")
    drag(p, (440, 480), (583, 566))
    other.keyboard.press("p")
    drag(other, (104, 290), (260, 410))
    saved(p)
    saved(other)
    assert len(view(second)["items"]) == 2 and len(view(copied)["items"]) == 1
    until(p, "saved.rev===" + str(t.board()["rev"]))
    menu(p, "Delete tab")
    click(p, "Cancel")
    assert view(copied)["tab"] == copied
    menu(p, "Delete tab")
    p.locator("#actions .primary").click()
    active(p, "Weekend getaway")
    until(other, "tabList.length===2")
    assert view(copied)["tab"] == "main"
    assert other.evaluate("activeTab") == second
    print("PASS edits on separate tabs and confirmed deletion with safe fallback")

    # A collaborator deletes the tab while a draft is still open.
    p.get_by_role("tab", name="Ideas", exact=True).click()
    active(p, "Ideas")
    other.keyboard.press("n")
    other.mouse.click(165, 495)
    other.locator("#writer").fill("Local draft")
    menu(p, "Delete tab")
    p.locator("#actions .primary").click()
    active(p, "Weekend getaway")
    click(other, "Done")
    expect(other.locator("#heading")).to_have_text("Tab deleted")
    with other.expect_download() as out:
        click(other, "Download copy")
    assert json.loads(out.value.path().read_bytes())["items"][-1]["text"] == "Local draft"
    active(other, "Weekend getaway")
    active(viewer, "Weekend getaway")
    assert "Local draft" not in json.dumps(t.board())
    click(p, "Tab menu")
    expect(p.locator("#popup")).not_to_contain_text("Delete tab")
    assert not errors, errors
    print("PASS remote deletion keeps unsaved board available without spilling into another tab")

if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as state:
        t.sock = Path(state) / "board.sock"
        t.state = state
        with t.server(), ThreadingHTTPServer(("127.0.0.1", 0), t.Proxy) as httpd, sync_playwright() as pw:
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            browser = pw.chromium.launch(executable_path=shutil.which("chromium"))
            try:
                tabs(browser, f"http://127.0.0.1:{httpd.server_port}/")
            finally:
                browser.close()
                httpd.shutdown()
