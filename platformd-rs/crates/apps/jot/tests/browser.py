"""Exercise Jot over its grain socket with three independent browser sessions."""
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
        conn = Connection("localhost")
        name = self.headers.get("test-user", "Lee")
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
    assert viewer.evaluate("""async () => (await fetch('./edit',{
        method:'POST',headers:{'Content-Type':'application/json'},body:'{}'})).status""") == 403
    a.locator("#staples button", has_text="Milk").click()
    expect(box(b, "Milk")).to_be_visible()
    expect(box(viewer, "Milk")).to_be_disabled()
    a.locator("#body").fill("Saturday farmers’ market")
    a.locator("#add").focus()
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
    a.locator("#mode").click()
    a.get_by_text("Plain note").click()
    expect(b.locator("#list")).to_be_hidden()
    a.locator("#title").fill("Weekend plans")
    a.locator("#body").fill("Pick up Jamie at 9.\nBring the picnic blanket.")
    expect(b.locator("#title")).to_have_value("Weekend plans")
    expect(b.locator("#body")).to_have_value("Pick up Jamie at 9.\nBring the picnic blanket.")
    b.reload()
    expect(b.locator("#sheet")).to_have_attribute("data-color","sage")
    expect(b.locator("#list")).to_be_hidden()
    shot(b, "note")
    b.locator("#mode").tap()
    b.get_by_text("Checklist", exact=True).tap()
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
    assert not errors, errors


if __name__ == "__main__":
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
                with sync_playwright() as p:
                    browser = p.chromium.launch(executable_path=os.environ.get("CHROMIUM",shutil.which("chromium")))
                    check(browser, f"http://127.0.0.1:{proxy.server_port}/")
                    browser.close()
                print("Jot browser checks passed.")
            finally:
                grain.terminate()
                proxy.shutdown()
