"""Exercise Jot over its grain socket with three independent browser sessions."""
from contextlib import contextmanager
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import threading
import time

from playwright.sync_api import expect, sync_playwright

ROOT = Path(__file__).resolve().parents[1]
BINARY = os.environ.get("JOT_BIN", ROOT.parents[2] / "target/debug/jot")


class Connection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(30)
        self.sock.connect(str(sock))


class Proxy(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.headers.get("test-expired") and self.path.startswith(("/state", "/edit", "/wait")):
            self.send_response(302)
            self.send_header("location", "/login")
            self.end_headers()
            return
        conn = Connection("localhost")
        name = self.headers.get("test-user", "Lee")
        if self.path == "/worker.js":
            name = ""  # Darude fetches the declared script without a session.
        headers = {"x-darude-user-id": name, "x-darude-display-name": name,
                   "x-darude-permissions": self.headers.get("test-rights", "edit"),
                   "content-type": self.headers.get("content-type", "")}
        data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        try:
            conn.request(self.command, self.path, data, headers)
            r = conn.getresponse()
            self.send_response(r.status)
            for key in ("content-type", "content-security-policy", "cache-control"):
                if r.getheader(key):
                    self.send_header(key, r.getheader(key))
            self.end_headers()
            self.wfile.write(r.read())
        except (BrokenPipeError, ConnectionResetError, http.client.RemoteDisconnected):
            pass
        finally:
            conn.close()

    do_POST = do_GET


def shot(page, name):
    if directory := os.environ.get("JOT_SHOTS"):
        page.evaluate("document.fonts.ready")
        page.mouse.move(1, 1)
        page.screenshot(path=Path(directory) / f"{name}.png", full_page=True, animations="disabled")


def check(browser, url):
    errors = []

    def session(user, rights="edit", mobile=False):
        page = browser.new_page(extra_http_headers={"test-user":user, "test-rights":rights},
                                viewport={"width":390, "height":844} if mobile else {"width":1280, "height":900},
                                is_mobile=mobile, has_touch=mobile)
        page.set_default_timeout(4500)
        page.on("pageerror", lambda e: errors.append(str(e)))
        # Darude serves the avatar route outside of the grain. Leave the
        # second editor without a photo to exercise the fallback.
        page.route("**/_darude/avatar/Jordan.webp", lambda route: route.fulfill(
            content_type="image/svg+xml",
            body='<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">'
                 '<rect width="24" height="24" fill="#49765f"/>'
                 '<path d="M15 6v9a3 3 0 0 1-6 0" stroke="white" stroke-width="2" fill="none"/></svg>'))
        page.goto(url)
        expect(page.locator("#sheet")).to_be_visible()
        return page

    def box(page, name):
        return page.get_by_role("checkbox", name=name, exact=True)

    a = session("Jordan")
    shot(a, "start")
    b = session("Sam", mobile=True)
    shot(b, "start-phone")
    viewer = session("Lee", "view")
    expect(viewer.locator("#add")).to_be_hidden()
    for page in (a,b,viewer):
        expect(page.locator("#body")).to_be_hidden()
        expect(page.locator("#mode")).to_have_count(0)
        expect(page.locator("#list")).to_be_visible()
    viewer.locator("#more").click()
    expect(viewer.get_by_text("Add note",exact=True)).to_have_count(0)
    viewer.keyboard.press("Escape")
    a.locator("#title").press("Enter")
    expect(a.locator("#add")).to_be_focused()
    b.locator("#more").tap()
    b.get_by_text("Add note",exact=True).tap()
    expect(b.locator("#body")).to_be_focused()
    assert viewer.evaluate("""async () => (await fetch('./edit',{
        method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).status""") == 403
    a.locator("#staples button", has_text="Milk").click()
    expect(box(b, "Milk")).to_be_visible()
    expect(box(viewer, "Milk")).to_be_disabled()
    expect(b.locator("#body")).to_be_focused()
    b.locator("#body").blur()
    expect(b.locator("#body")).to_be_hidden()
    a.locator("#more").click()
    a.get_by_text("Add note",exact=True).click()
    expect(a.locator("#body")).to_be_focused()
    a.locator("#body").fill("Saturday farmers’ market")
    a.locator("#add").focus()
    expect(viewer.locator("#body")).to_be_visible()
    expect(viewer.locator("#body")).not_to_be_editable()
    b.locator("#add").fill("Sourdough")
    b.locator("#add").press("Enter")
    expect(box(a, "Sourdough")).to_be_visible()
    a.evaluate(r"""() => {
       const data = new DataTransfer()
       data.setData('text/plain', '• Avocados\n- Cherry tomatoes\n[ ] Coffee beans\nEggs\nBasil')
       document.querySelector('#add').dispatchEvent(new ClipboardEvent('paste',{clipboardData:data,cancelable:true}))
    }""")
    expect(box(b, "Basil")).to_be_visible()
    box(b, "Milk").tap()
    box(a, "Eggs").click()
    expect(a.locator("#done .row")).to_have_count(2)
    expect(b.locator("#active .row")).to_have_count(5)
    expect(b.locator("#body")).to_have_value("Saturday farmers’ market")
    a.locator("#add").blur()
    shot(a, "shopping")
    shot(b, "phone")
    b.locator("#collapse").tap()
    expect(b.locator("#done")).to_be_hidden()
    b.reload()
    expect(b.locator("#collapse")).to_have_attribute("aria-expanded","false")
    b.locator("#add").fill("mil")
    b.locator("#matches button").tap()
    expect(box(a, "Milk")).not_to_be_checked()
    expect(a.locator(".row")).to_have_count(7)
    a.locator("#active textarea").first.fill("Oat milk")
    a.locator("#active textarea").first.press("Enter")
    expect(box(b, "Oat milk")).to_be_visible()
    a.get_by_label("Move Oat milk").press("Alt+ArrowDown")
    expect(b.locator("#active textarea").first).to_have_value("Sourdough")
    a.get_by_label("Options for Basil").click()
    a.get_by_role("button", name="Delete item", exact=True).click()
    expect(box(b, "Basil")).to_have_count(0)
    a.get_by_text("Undo", exact=True).click()
    expect(box(b, "Basil")).to_be_visible()
    a.locator("#search").click()
    a.locator("#query").fill("EGG")
    expect(a.locator(".row")).to_have_count(1)
    a.locator("#close-search").click()
    a.locator("#bulk").click()
    a.get_by_text("Uncheck all").click()
    expect(b.locator("#checked")).to_have_text("Checked (0)")
    expect(b.locator("#completed")).to_be_hidden()
    box(a, "Eggs").click()
    expect(b.locator("#checked")).to_have_text("Checked (1)")
    b.locator("#collapse").tap()
    expect(box(b, "Eggs")).to_be_checked()
    a.locator("#bulk").click()
    a.get_by_text("Delete checked items").click()
    a.locator("dialog .danger").click()
    expect(box(b, "Eggs")).to_have_count(0)
    b.locator("#palette").tap()
    b.get_by_role("button", name="Sage").tap()
    a.locator("#body").fill("")
    expect(a.locator("#body")).to_be_focused()
    expect(b.locator("#body")).to_be_hidden()
    expect(a.locator("#body")).to_be_visible()
    a.locator("#body").blur()
    expect(a.locator("#body")).to_be_hidden()
    expect(viewer.locator("#body")).to_be_hidden()
    b.reload()
    expect(b.locator("#sheet")).to_be_visible()
    expect(b.locator("#body")).to_be_hidden()
    expect(box(b, "Oat milk")).to_be_visible()
    a.locator("#title").fill("Weekend plans")
    a.locator("#more").click()
    a.get_by_text("Add note",exact=True).click()
    a.locator("#body").fill("Pick up Jamie at 9.\nBring the picnic blanket.")
    expect(b.locator("#title")).to_have_value("Weekend plans")
    expect(b.locator("#body")).to_have_value("Pick up Jamie at 9.\nBring the picnic blanket.")
    b.reload()
    expect(b.locator("#sheet")).to_have_attribute("data-color","sage")
    expect(b.locator("#body")).to_be_visible()
    expect(b.locator("#list")).to_be_visible()
    shot(b, "note")
    expect(box(viewer,"Oat milk")).to_be_visible()
    # Simulate edits made on a failing network while a peer uses the list.
    b.context.set_offline(True)
    b.locator("#body").fill("Meet at the bakery")
    b.locator("#add").fill("Strawberries")
    b.locator("#add").press("Enter")
    expect(b.locator("#pending")).to_contain_text("Strawberries")
    a.locator("#body").fill("Meet at the market")
    a.locator("#title").focus()
    expect(viewer.locator("#body")).to_have_value("Meet at the market")
    b.context.set_offline(False)
    expect(b.locator("dialog")).to_be_visible(timeout=9000)
    expect(b.locator("#details")).to_contain_text("Meet at the bakery")
    expect(b.locator("#details")).to_contain_text("Meet at the market")
    b.get_by_text("Use mine",exact=True).tap()
    expect(viewer.locator("#body")).to_have_value("Meet at the bakery")
    expect(box(a,"Strawberries")).to_be_visible()
    expect(a.locator("#active .row")).to_have_count(7)

    # Drag a row, then check that the order reached another session.
    a.locator("#active .grip").first.scroll_into_view_if_needed()
    src = a.locator("#active .grip").first.bounding_box()
    dst = a.locator("#active .grip").nth(2).bounding_box()
    a.mouse.move(src["x"]+9, src["y"]+15)
    a.mouse.down()
    a.mouse.move(src["x"]+9, dst["y"]+30,steps=7)
    a.wait_for_timeout(60)
    a.mouse.up()
    expect(b.locator("#active textarea").nth(2)).to_have_value("Sourdough")
    a.locator("#title").fill("Shopping list")
    a.locator("#body").fill("Get enough for Friday and Saturday")
    a.locator("#body").blur()
    expect(b.locator("#body")).to_have_value("Get enough for Friday and Saturday")
    for width in (320, 360, 390, 480, 640, 675, 900):
        b.set_viewport_size({"width":width,"height":770})
        assert b.evaluate("document.documentElement.scrollWidth <= innerWidth"),width
    b.set_viewport_size({"width":390, "height":844})

    def row(page, name):
        return page.locator(".row").filter(has=box(page,name))

    def entry(page, section):
        return page.get_by_label("Add an item to "+section, exact=True)

    # Checking, renaming and restoring an item keep its original author.
    expect(row(b, "Oat milk").locator(".author img")).to_have_attribute("src", "./_darude/avatar/Jordan.webp")
    expect(row(viewer, "Basil").locator(".author")).to_have_attribute("title", "Added by Jordan")
    row(b,"Sourdough").locator(".author").tap()
    expect(b.locator("#toast")).to_have_text("Added by Sam")
    expect(viewer.locator("#new-section")).to_be_hidden()
    a.locator("#new-section").click()
    a.locator("#include").check()
    a.locator("#create input").first.fill("Produce")
    a.locator("#create input").first.press("Enter")
    expect(entry(a,"Produce")).to_be_focused()
    expect(b.get_by_role("list",name="Produce",exact=True).locator(".row")).to_have_count(7)
    b.locator("#new-section").tap()
    b.get_by_label("New section name").fill("Store")
    b.get_by_label("Create section").tap()
    expect(entry(a,"Store")).to_be_visible()
    heading = b.locator(".heading textarea").last
    heading.fill("Grocery store")
    heading.press("Enter")
    expect(entry(a,"Grocery store")).to_be_visible()
    expect(viewer.locator(".heading textarea").last).not_to_be_editable()
    expect(entry(viewer,"Grocery store")).to_be_hidden()
    entry(b,"Grocery store").fill("Oranges")
    entry(a,"Produce").fill("Oranges")
    entry(a,"Produce").press("Enter")
    expect(box(b,"Oranges")).to_be_visible()
    expect(entry(b,"Grocery store")).to_have_value("Oranges")
    entry(b,"Grocery store").press("Enter")
    expect(box(a,"Oranges")).to_have_count(2)
    expect(entry(b,"Grocery store")).to_be_focused()
    box(a,"Oranges").last.click()
    expect(b.locator("#done .heading:visible")).to_have_text("Grocery store")
    entry(b,"Grocery store").fill("ora")
    b.locator(".matches button").tap()
    expect(a.locator("#done .row")).to_have_count(0)
    # Move across sections with both touch menus and the drag handle.
    for name in ("Oat milk", "Coffee beans"):
        row(b,name).locator(".options").tap()
        b.get_by_text("Move to section", exact=True).tap()
        b.locator("dialog .destination",has_text="Grocery store").tap()
    destination = a.get_by_role("list",name="Grocery store",exact=True)
    expect(destination.locator(".row")).to_have_count(3)
    a.evaluate("window.scrollTo(0, document.body.scrollHeight)")
    src = row(a,"Sourdough").locator(".grip").bounding_box()
    dst = entry(a,"Grocery store").bounding_box()
    a.mouse.move(src["x"]+9,src["y"]+15)
    a.mouse.down()
    a.mouse.move(dst["x"],dst["y"]+10,steps=8)
    a.wait_for_timeout(70)
    a.mouse.up()
    expect(b.get_by_role("list",name="Grocery store",exact=True).locator(".row")).to_have_count(4)
    box(a,"Basil").click()
    expect(b.locator("#done .heading:visible")).to_have_text("Produce")
    a.locator("#title").focus()
    a.locator("#title").blur()
    b.locator("#title").focus()
    b.locator("#title").blur()
    expect(b.locator("#toast")).to_be_hidden()
    shot(a,"sections")
    shot(b,"sections-phone")
    for width in (320,360,430):
        b.set_viewport_size({"width":width,"height":770})
        assert b.evaluate("document.documentElement.scrollWidth <= innerWidth"),width
    a.locator("#search").click()
    a.locator("#query").fill("grocery")
    expect(a.locator("#active .row")).to_have_count(4)
    a.locator("#close-search").click()
    a.get_by_label("Section options for Grocery store").click()
    a.get_by_text("Move section up").click()
    expect(b.locator("#active .heading textarea").first).to_have_value("Grocery store")
    entry(b,"Produce").fill("Lemons")
    a.get_by_label("Section options for Produce").click()
    a.get_by_text("Remove heading",exact=True).click()
    a.locator("dialog .danger").click()
    expect(b.locator("#active .heading textarea")).to_have_count(1)
    expect(b.locator("#add")).to_have_value("Lemons")
    expect(b.locator("#add")).to_be_focused()
    expect(box(viewer,"Basil")).to_be_checked()
    expect(viewer.locator(".row")).to_have_count(9)
    b.reload()
    expect(b.locator(".heading textarea")).to_have_value("Grocery store")
    expect(row(b,"Sourdough").locator(".author")).to_have_attribute("title", "Added by Sam")
    entry(b,"Grocery store").evaluate(r"""el => {
        const data = new DataTransfer()
        data.setData('text/plain', '• Walnuts\n- Flour')
        el.dispatchEvent(new ClipboardEvent('paste',{clipboardData:data,cancelable:true}))
    }""")
    expect(destination.get_by_role("checkbox",name="Walnuts")).to_be_visible()
    expect(row(a,"Flour").locator(".author")).to_have_attribute("title","Added by Sam")
    # Concurrent renames use the same conflict UI as item edits.
    b.context.set_offline(True)
    heading.fill("Supermarket")
    heading.blur()
    a.locator(".heading textarea").fill("Corner store")
    a.locator(".heading textarea").blur()
    expect(entry(viewer,"Corner store")).to_have_count(1)
    b.context.set_offline(False)
    expect(b.locator("dialog")).to_be_visible(timeout=9000)
    expect(b.locator("#details")).to_contain_text("Corner store")
    b.get_by_text("Use mine",exact=True).tap()
    expect(entry(a,"Supermarket")).to_be_visible()
    assert not errors, errors


def subitems(browser, url):
    phone = browser.new_page(viewport={"width":390, "height":844}, is_mobile=True, has_touch=True,
                             extra_http_headers={"test-user":"Sasha"})
    desktop = browser.new_page(viewport={"width":1200, "height":890}, extra_http_headers={"test-user":"Taylor"})
    errors = []
    for page in (phone, desktop):
        page.set_default_timeout(4500)
        page.on("pageerror",lambda e: errors.append(str(e)))
        page.goto(url)
        expect(page.locator("#sheet")).to_be_visible()

    def box(page, name):
        return page.get_by_role("checkbox", name=name, exact=True)

    def row(page, name):
        return page.locator(".row").filter(has=box(page, name))

    def level(page, name, depth):
        expect(row(page, name)).to_have_attribute("aria-level", str(depth))

    # Send real browser touch events so native vertical scrolling, pointer
    # cancellation and synthesized taps take part in the test.
    session = phone.context.new_cdp_session(phone)
    def slide(name, distance, source="textarea"):
        el = row(phone, name).locator(source)
        el.scroll_into_view_if_needed()
        rect = el.bounding_box()
        x, y = rect["x"]+rect["width"]/2, rect["y"]+rect["height"]/2
        for i in range(7):
            session.send("Input.dispatchTouchEvent",{
                "type":"touchStart" if i==0 else "touchMove",
                "touchPoints":[{"x":x+distance*i/6, "y":y+2*i/6}]})
        session.send("Input.dispatchTouchEvent", {"type":"touchEnd","touchPoints":[]})

    for name in ("Taco night","Corn tortillas","Black beans","Avocados","Coffee beans","Oat milk"):
        field = desktop.locator("#add")
        field.fill(name)
        field.press("Enter")
        expect(box(phone, name)).to_be_visible()
    desktop.locator("#add").blur()
    slide("Taco night",65)
    level(phone,"Taco night",1)
    slide("Corn tortillas",15)
    level(phone,"Corn tortillas",1)
    slide("Corn tortillas",65)
    level(desktop,"Corn tortillas",2)
    slide("Black beans",70,".tick")
    level(desktop,"Black beans",2)
    expect(box(phone,"Black beans")).not_to_be_checked()
    slide("Black beans",-65)
    level(desktop,"Black beans",1)
    row(desktop,"Black beans").locator("textarea").press("Alt+ArrowRight")
    level(phone,"Black beans",2)
    grip = row(desktop,"Avocados").locator(".grip").bounding_box()
    desktop.mouse.move(grip["x"]+10,grip["y"]+18)
    desktop.mouse.down()
    desktop.mouse.move(grip["x"]+74,grip["y"]+20,steps=6)
    desktop.mouse.up()
    level(phone,"Avocados",2)
    row(phone,"Coffee beans").locator(".options").tap()
    phone.get_by_text("Add sub-item", exact=True).tap()
    phone.get_by_label("Sub-item",exact=True).fill("Decaf")
    phone.get_by_label("Sub-item",exact=True).press("Enter")
    level(desktop,"Decaf",2)
    desktop.locator("#add").focus()
    desktop.locator("#add").blur()
    phone.evaluate("scrollTo(0,0)")
    shot(phone,"subitems-phone")
    shot(desktop,"subitems-desktop")
    row(desktop,"Black beans").locator("textarea").press("Alt+ArrowUp")
    expect(phone.locator("#active .row textarea").nth(1)).to_have_value("Black beans")
    row(desktop,"Taco night").locator(".grip").press("Alt+ArrowDown")
    expect(phone.locator("#active .row textarea").nth(2)).to_have_value("Taco night")
    level(phone,"Black beans",2)
    box(desktop,"Taco night").click()
    expect(phone.locator("#done .row")).to_have_count(4)
    expect(box(phone,"Avocados")).to_be_checked()
    box(desktop,"Black beans").click()
    expect(box(phone,"Taco night")).not_to_be_checked()
    expect(row(phone,"Avocados").locator(".parent-name")).to_have_text("Taco night")
    row(desktop,"Taco night").locator(".options").click()
    desktop.get_by_text("Delete item",exact=True).click()
    level(phone,"Black beans",1)
    desktop.get_by_text("Undo",exact=True).click()
    level(phone,"Black beans",2)
    row(desktop,"Black beans").locator("textarea").press("Alt+ArrowLeft")
    level(phone,"Black beans",1)
    phone.set_viewport_size({"width":320,"height":640})
    assert phone.evaluate("document.documentElement.scrollWidth <= innerWidth")
    assert not errors, errors
    desktop.close()
    phone.close()
    print("Sub-item touch, keyboard, menu and collaboration checks passed.")


@contextmanager
def serve():
    global sock
    with tempfile.TemporaryDirectory() as d, ThreadingHTTPServer(("127.0.0.1",0), Proxy) as proxy:
        sock = Path(d) / "http.sock"
        env = dict(os.environ, DARUDE_STATE_DIR=d, DARUDE_HTTP_SOCKET=str(sock))
        env.pop("DARUDE_PLATFORM_SOCKET",None)
        with subprocess.Popen([BINARY],env=env) as grain:
            try:
                for _ in range(100):
                    if sock.exists():
                        break
                    time.sleep(.05)
                threading.Thread(target=proxy.serve_forever, daemon=True).start()
                yield f"http://127.0.0.1:{proxy.server_port}/"
            finally:
                grain.terminate()
                proxy.shutdown()


if __name__ == "__main__":
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=os.environ.get("CHROMIUM",shutil.which("chromium")))
        with serve() as url:
            subitems(browser, url)
        with serve() as url:
            check(browser, url)
        browser.close()
    print("Jot browser checks passed.")
