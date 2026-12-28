"""Exercise the compiled whiteboard, with a loopback proxy standing in for Darude."""
import http.client
import json
import os
from contextlib import contextmanager
from http.cookies import SimpleCookie
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import shutil
import select
import socket
import subprocess
import tempfile
import threading
import time

from playwright.sync_api import sync_playwright, expect

ROOT = Path(__file__).resolve().parents[1]
BINARY = Path(os.getenv("WHITEBOARD_BIN", ROOT.parents[2] / "target/debug/whiteboard"))
SHOTS = os.getenv("WHITEBOARD_SCREENSHOTS")


class UnixConnection(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(24)
        self.sock.connect(str(sock))


def request(path, method="GET", data=None, rights="edit", mime="application/json"):
    conn = UnixConnection("localhost")
    headers = {"x-darude-permissions": rights, "content-type": mime}
    conn.request(method, path, data, headers)
    r = conn.getresponse()
    body = r.read()
    conn.close()
    return r.status, r.headers, body


class Proxy(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def websocket(self):
        # The real proxy supplies identity and rights on the upgrade too.
        cookie = SimpleCookie(self.headers.get("Cookie", ""))
        who = cookie["test-user"].value
        rights = cookie["test-rights"].value
        headers = [f"GET {self.path} HTTP/1.1", f"X-Darude-Display-Name: {who}",
                   f"X-Darude-Permissions: {rights}"]
        for key in ("Host", "Origin", "Connection", "Upgrade", "Sec-WebSocket-Version", "Sec-WebSocket-Key"):
            headers.append(f"{key}: {self.headers[key]}")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as app:
            app.connect(str(sock))
            app.sendall(("\r\n".join(headers) + "\r\n\r\n").encode())
            while True:
                reads, _, _ = select.select([app, self.connection], [], [], 25)
                if not reads:
                    return
                for src in reads:
                    data = src.recv(65536)
                    if not data:
                        return
                    dst = self.connection if src is app else app
                    dst.sendall(data)

    def do_GET(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        try:
            if self.headers.get("Upgrade", "").lower() == "websocket":
                return self.websocket()
            status, headers, data = request(
                self.path, self.command, body,
                self.headers.get("test-rights", "edit"), self.headers.get("Content-Type", "")
            )
            self.send_response(status)
            for key in ("content-type", "x-edit", "content-security-policy", "cache-control"):
                if key in headers:
                    self.send_header(key, headers[key])
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, http.client.RemoteDisconnected):
            pass  # Browser closed during long poll.

    do_POST = do_GET


@contextmanager
def server():
    sock.unlink(missing_ok=True)
    env = dict(os.environ, DARUDE_HTTP_SOCKET=str(sock), DARUDE_STATE_DIR=state)
    env.pop("DARUDE_PLATFORM_SOCKET", None)
    proc = subprocess.Popen([BINARY], env=env)
    try:
        for _ in range(150):
            assert proc.poll() is None, "whiteboard stopped"
            if sock.exists():
                break
            time.sleep(.02)
        assert sock.exists()
        yield
    finally:
        proc.terminate()
        proc.wait(5)


def board():
    return json.loads(request("/api/board")[2])


def shot(page, name):
    if SHOTS:
        page.wait_for_timeout(140)
        page.screenshot(path=Path(SHOTS) / f"board-{name}.png")


def click(page, label):
    page.get_by_role("button", name=label, exact=True).click()


def drag(page, a, b):
    page.mouse.move(*a)
    page.mouse.down()
    page.mouse.move(*b, steps=12)
    page.mouse.up()


def until(page, condition):
    for _ in range(100):
        if page.evaluate(condition):
            return
        page.wait_for_timeout(60)
    raise AssertionError((condition, page.locator("#sync").get_attribute("title")))


def saved(page):
    until(page, "ready && doc===saved && !saving")


def devices(p):
    cdp = p.context.new_cdp_session(p)

    def touch(kind, *coords):
        points = [dict(x=x, y=y, id=i+1) for i, (x, y) in enumerate(coords)]
        cdp.send("Input.dispatchTouchEvent", dict(type="touch"+kind, touchPoints=points))

    click(p, "Draw")
    zoom = p.evaluate("z")
    touch("Start", (100, 370))
    touch("Move", (100, 400))
    touch("Start", (100, 400), (210, 400))
    touch("Move", (60, 380), (300, 380))
    touch("End")
    assert p.evaluate("z") > zoom * 1.5
    assert p.evaluate("doc.items.length===0 && !gesture")
    touch("Start", (100, 300))
    touch("Move", (240, 360))
    touch("End")
    assert p.evaluate("doc.items.length===1")
    click(p, "Board menu")
    click(p, "Pen only")
    old = p.evaluate("ox")
    touch("Start", (130, 360))
    touch("Move", (280, 350))
    touch("End")
    assert p.evaluate("ox") != old and p.evaluate("doc.items.length===1")
    for action, x, force in [
        ("mousePressed", 90, .15), ("mouseMoved", 135, .4),
        ("mouseMoved", 150, .95), ("mouseReleased", 170, 0)
    ]:
        cdp.send("Input.dispatchMouseEvent", dict(
            type=action, x=x, y=250, pointerType="pen", force=force, button="left",
            buttons=0 if action == "mouseReleased" else 1
        ))
    saved(p)
    samples = [a[2] for a in board()["items"][-1]["p"]]
    assert min(samples) < .3 and max(samples) > .8, samples
    click(p, "More tools")
    click(p, "Calligraphy")
    click(p, "Style")
    shot(p, "mobile-nib")
    click(p, "Size 28")
    for action, x, force in [
        ("mousePressed", 70, .1), ("mouseMoved", 140, .4),
        ("mouseMoved", 215, .9), ("mouseReleased", 280, 0)
    ]:
        cdp.send("Input.dispatchMouseEvent", dict(
            type=action, x=x, y=205, pointerType="pen", force=force, button="left",
            buttons=0 if action == "mouseReleased" else 1
        ))
    saved(p)
    stroke = board()["items"][-1]
    assert stroke["kind"] == "calligraphy" and stroke["angle"] == 35 and stroke["size"] == 28
    assert min(pt[2] for pt in stroke["p"]) < .2 and max(pt[2] for pt in stroke["p"]) > .8
    click(p, "Undo")
    saved(p)
    click(p, "Board menu")
    click(p, "Pen only")
    click(p, "Sticky note")
    p.touchscreen.tap(130, 440)
    p.locator("#writer").fill("Test note")
    click(p, "Cancel")
    assert p.evaluate("doc.items.length===2")
    click(p, "Text")
    p.touchscreen.tap(130, 440)
    p.locator("#writer").fill("Test text")
    click(p, "Done")
    assert p.evaluate("doc.items.at(-1).text==='Test text'")
    click(p, "Undo")
    saved(p)
    print("PASS pinch cancels ink, touch draws, pen-only pans, pressure survives ink and nib saves")
    click(p, "Shapes")
    click(p, "Rectangle")
    p.touchscreen.tap(163, 446)
    click(p, "Add text")
    expect(p.locator("#writer")).to_have_value("")
    expect(p.get_by_role("button", name="Patrick Hand")).to_have_attribute("aria-pressed", "true")
    p.locator("#writer").fill("Lunch")
    click(p, "Align right")
    click(p, "Align bottom")
    shot(p, "mobile-label")
    click(p, "Done")
    saved(p)
    item = board()["items"][-1]
    assert item["font"] == "print"
    assert (item["text"], item["textAlign"], item["verticalAlign"]) == ("Lunch", "right", "bottom")
    p.touchscreen.tap(150, 445)
    p.touchscreen.tap(150, 445)
    expect(p.locator("#writer")).to_have_value("Lunch")
    p.get_by_role("button", name="Caveat").tap()
    assert p.evaluate("editor.draft.font==='hand' && writer.style.fontFamily.includes('Caveat')")
    click(p, "Align left")
    click(p, "Cancel")
    assert p.evaluate("doc.items.at(-1).textAlign==='right' && doc.items.at(-1).font==='print'")
    click(p, "Undo")
    assert p.evaluate("!doc.items.at(-1).text")
    click(p, "Undo")
    saved(p)
    print("PASS touch label editor and atomic undo")


def fonts(p, viewer):
    # Ensure the picker uses the bundled faces, not a browser fallback.
    assert p.evaluate("""async () => {
        await fontsReady;
        return Object.values(lettering).every(face=>[...document.fonts].some(f=>
            f.family.replaceAll('"','')===face.name && f.status==='loaded'));
    }""")
    p.keyboard.press("r")
    drag(p, (310, 283), (680, 484))
    click(p, "Add text")
    p.locator("#writer").fill("A windy morning")
    renders = set()
    for name in ["Patrick Hand", "Caveat", "Inter"]:
        click(p, name)
        assert p.evaluate("""name=>writer.style.fontFamily.includes(name)
            && shapeLabel(editor.draft).font.includes(name) && !doc.items[0].text""", name)
        renders.add(p.evaluate("""async () => {
            await new Promise(requestAnimationFrame);
            const copy = document.createElement("canvas");
            copy.width = 330;
            copy.height = 120;
            copy.getContext("2d").drawImage(canvas,330,320,330,120,0,0,330,120);
            return copy.toDataURL();
        }"""))
    assert len(renders) == 3
    click(p, "Done")
    saved(p)
    until(viewer, "doc.items[0]?.font==='sans'")
    click(p, "Edit text")
    click(p, "Caveat")
    click(p, "Done")
    assert p.evaluate("doc.items[0].font==='hand' && doc.items[0].text==='A windy morning'")
    click(p, "Undo")
    assert p.evaluate("doc.items[0].font==='sans'")
    assert p.evaluate("""() => {
        const old={...doc.items[0],font:''};
        return editingFont(old)==='sans' && shapeLabel(old).font.includes("Inter")
            && fontId({...old,kind:"note"})==='hand';
    }""")
    click(p, "Text")
    p.mouse.click(750, 290)
    p.locator("#writer").fill("Lettering")
    click(p, "Patrick Hand")
    click(p, "Done")
    assert p.evaluate("doc.items[1].font==='print'")
    old_width = p.evaluate("doc.items[1].w")
    click(p, "Selection style")
    click(p, "Inter")
    p.keyboard.press("Escape")
    assert p.evaluate("doc.items[1].w") != old_width
    click(p, "Sticky note")
    p.mouse.click(785, 530)
    p.locator("#writer").fill("Pack a picnic")
    click(p, "Caveat")
    click(p, "Done")
    assert p.evaluate("doc.items[2].font==='hand'")
    p.keyboard.press("Control+a")
    click(p, "Selection style")
    expect(p.locator("#popup .font-group [aria-pressed=true]")).to_have_count(0)
    click(p, "Patrick Hand")
    p.keyboard.press("Escape")
    saved(p)
    until(viewer, """doc.items.length===3 && doc.items.every(s=>s.font==='print')""")
    assert all(s["font"] == "print" for s in board()["items"])
    p.keyboard.press("Delete")
    saved(p)
    print("PASS live font previews, legacy labels, mixed selection, undo and sync")


def labels(p, viewer):
    # Exercise all nine positions at actual canvas pixels. Exclude the border.
    p.keyboard.press("r")
    drag(p, (410, 270), (740, 474))
    p.mouse.dblclick(540, 320)
    expect(p.locator("#writer")).to_have_value("")
    click(p, "Align top")
    p.locator("#writer").fill("Test")
    p.keyboard.press("Shift+Enter")
    p.keyboard.insert_text("preview")
    assert p.evaluate("""editor.draft.verticalAlign==='top' && !doc.items[0].text &&
        shapeLabel(editor.draft).lines.join('|')==='Test|preview'""")
    p.keyboard.press("Escape")
    assert p.evaluate("!doc.items[0].text && !doc.items[0].verticalAlign")
    click(p, "Text")
    p.mouse.click(530, 310)
    assert p.evaluate("editor.draft.id === doc.items[0].id")
    click(p, "Cancel")
    p.keyboard.press("Enter")
    p.locator("#writer").fill("Test")
    p.keyboard.press("Enter")
    click(p, "Text alignment")
    expect(p.get_by_role("button", name="Align center", exact=True)).to_have_attribute("aria-pressed", "true")
    expect(p.get_by_role("button", name="Align middle", exact=True)).to_have_attribute("aria-pressed", "true")
    for j, vertical in enumerate(["top", "middle", "bottom"]):
        click(p, "Align " + vertical)
        for i, horizontal in enumerate(["left", "center", "right"]):
            click(p, "Align " + horizontal)
            assert p.evaluate("""async ([i,j])=>{
                await new Promise(requestAnimationFrame);
                const pixels=ctx.getImageData(420,280,310,184).data;
                let n=0;
                for(let k=0;k<pixels.length;k+=4){
                    if(pixels[k+3]<160 || pixels[k]>80)continue;
                    const x=(k/4)%310, y=Math.floor((k/4)/310);
                    if(Math.floor(x*3/310)!==i||Math.floor(y*3/184)!==j)return false;
                    n++;
                }
                return n>50;
            }""", [i, j]), (horizontal, vertical)
    p.keyboard.press("Escape")
    saved(p)
    until(viewer, """doc.items[0]?.text==='Test' && doc.items[0].verticalAlign==='bottom'
        && doc.items[0].textAlign==='right'""")
    click(p, "Edit text")
    p.locator("#writer").fill("")
    click(p, "Done")
    assert p.evaluate("doc.items.length===1 && doc.items[0].text===''")
    click(p, "Undo")
    assert p.evaluate("doc.items[0].text==='Test' && doc.items[0].textAlign==='right'")
    for i, key in enumerate(["o", "d", "l", "a"]):
        p.keyboard.press(key)
        x = 110 + i*310
        drag(p, (x, 530), (x+251, 688 if i < 2 else 530))
        click(p, "Add text")
        p.locator("#writer").fill("First line\nSecond line")
        click(p, "Align top")
        click(p, "Done")
    saved(p)
    assert len(board()["items"]) == 5
    assert p.evaluate("""doc.items.every(s=>validItem(s) && hit(s,center(shapeLabel(s)),0)
        && shapeLabel(s).lines.length === (s.kind==="rect"?1:2))""")
    assert p.evaluate("""() => {
        const s = {...doc.items[0],w:132,h:72,text:"Start the next chapter"};
        const box=shapeLabel(s);
        const a = {...doc.items.at(-1),p:[[1,0,1],[0,1,1]],h:86,r:0.52};
        const point = rotate(center(shapeLabel(a)), center(a), a.r);
        return box.lines.length>1 && box.scale<1 && corners(box).every(p=>contains(s,p)) &&
            labelColor("#121212")==="#ffffff" && labelColor("#ffffff")!=="#ffffff" &&
            hit(a,point,0) && contains(bounds([a]),point);
    }""")
    assert p.evaluate("""!validItem({...doc.items[0],textAlign:'top'}) &&
        !validItem({...doc.items[0],verticalAlign:'right'})""")
    p.keyboard.press("Control+a")
    click(p, "Text alignment")
    click(p, "Caveat")
    click(p, "Align left")
    assert p.evaluate("doc.items.every(s=>s.textAlign==='left' && s.font==='hand')")
    p.keyboard.press("Escape")
    p.keyboard.press("Delete")
    saved(p)
    print("PASS all nine alignments, label removal, all shapes, connector hits and multi-selection")


def ink_engine(p):
    # Compare the same hand motion at different zooms and event batch sizes.
    p.evaluate("""() => {
        const check = (ok, message) => { if (!ok) throw Error(message); };
        function trace(zoom, batch, amount, kind = "ink") {
            const input = new InkStroke(kind, 4, zoom, amount, true);
            for (let i = 0; i <= 240; i++) {
                const y = Math.sin(i * 1.69) + Math.sin(i * .93) + .7 * Math.sin(i * .43);
                input.add(i / zoom, y / zoom, .6 + .1 * y, i * 4);
                if (i % batch === 0) input.flush();
            }
            return input.flush().map(([x, y, f]) => [x * zoom, y * zoom, f]);
        }
        const raw = trace(1, 1, 0), pen = trace(1, 4, smoothing.ink);
        check(JSON.stringify(pen) === JSON.stringify(trace(2, 500, smoothing.ink)), "batch or zoom drift");
        check(pen[0][0] === 0 && pen.at(-1)[0] === 240 && pen.at(-1)[1] === raw.at(-1)[1], "endpoints");
        const rms = (pts, f) => Math.sqrt(pts.reduce((sum, q) => sum + f(q)**2, 0) / pts.length);
        check(rms(raw, q => q[1]) > 1, "zero smoothing changed the trace");
        for (const kind of ["ink", "calligraphy", "marker"]) {
            const pts = trace(1, 7, smoothing[kind], kind).slice(30, -30);
            check(rms(pts, q => q[1]) < .1, kind + " position jitter");
            check(rms(pts, q => q[2] - (kind === "marker" ? 1 : .6)) < .01, kind + " pressure jitter");
            const dot = new InkStroke(kind, 8, 1, smoothing[kind], false);
            dot.add(12, 12, 0, 0);
            dot.add(12, 12, 0, 8, true);
            const c = document.createElement("canvas").getContext("2d");
            const style = {kind, size: 8, angle: 35, color: "#232634"};
            paintInk(c, style, inkPath(style, dot.flush()));
            check(dot.points.length === 1 && c.getImageData(12, 12, 1, 1).data[3], kind + " dot");
            const item = {...style, x: 12, y: 12, w: .1, h: .1, p: [[0, 0, 1]]};
            check(hit(item, {x: 12, y: 12}, 2), kind + " dot hit");
        }
        const elbow = new InkStroke("ink", 4, 1, smoothing.ink, true);
        const loop = new InkStroke("ink", 4, 1, smoothing.ink, true);
        for (let i = 0; i <= 100; i++) {
            elbow.add(Math.min(50, i), Math.max(0, i - 50), .8, i);
            loop.add(8 * Math.cos(i / 8), 8 * Math.sin(i / 8), .8, i);
        }
        elbow.add(50, 54, 0, 104, true);
        check(elbow.flush()[50][1] < 2 && elbow.points.at(-1)[2] > .79, "corner or lift");
        check(loop.flush().every(([x,y]) => Math.hypot(x,y) > 6), "lost handwriting loop");
        // A tall loop should keep turning in one direction through its shoulders.
        const oval = new InkStroke("ink", 3, 1, smoothing.ink, true);
        for (let i = 0; i <= 120; i++) {
            const t = i * .08;
            oval.add(6 * Math.cos(t), 22 * Math.sin(t), .5 + .4 * Math.cos(t), i * 10);
            if (i % 5 === 0) oval.flush();
        }
        const curve = oval.flush();
        for (let i = 1; i < curve.length - 1; i++) {
            const [ax, ay] = curve[i-1], [x, y] = curve[i], [bx, by] = curve[i+1];
            check((x-ax)*(by-y) - (y-ay)*(bx-x) >= -1e-6, "inflection on a smooth loop");
        }
        // Both pen renderers should follow the quadratic through the same
        // midpoint, including when the curve straddles a live preview batch.
        const style = {kind: "ink", size: 4, color: "#232634"};
        const c = document.createElement("canvas").getContext("2d");
        for (const force of [.8, .3]) {
            const p = [[20,80,.8], [60,0,force], [100,80,.8]];
            for (const split of [false, true]) {
                c.clearRect(0, 0, 120, 90);
                if (split) paintInk(c, style, inkPath(style, p.slice(0, 2), 0, true));
                paintInk(c, style, inkPath(style, p, split ? 1 : 0));
                const inkAt = (x,y) => c.getImageData(x,y,1,1).data[3] > 0;
                check(inkAt(40,40) && inkAt(60,20) && !inkAt(60,0), "broken pen curve");
            }
        }
        function mouse(dt) {
            const input = new InkStroke("ink", 4, 1, smoothing.ink, false);
            for (let i = 0; i <= 100; i++) input.add(i * 2, 0, 0, i * dt);
            return input.flush();
        }
        const slow = mouse(30);
        check(slow[50][2] - mouse(1)[50][2] > .2, "mouse speed");
        check(slow[0][2] < slow[50][2] && slow.at(-1)[2] < slow[50][2], "taper");
    }""")

    slider = p.get_by_role("slider", name="Smoothing")
    defaults = {}
    for key, value in [("p", "0"), ("m", "75"), ("b", "93")]:
        p.keyboard.press(key)
        click(p, "Style")
        defaults[key] = slider.input_value()
        sample = p.locator(".brush-sample")
        before = sample.evaluate("s => s.toDataURL()")
        slider.fill(value)
        assert sample.evaluate("s => s.toDataURL()") != before
        p.keyboard.press("Escape")
    p.reload()
    until(p, "ready")
    assert p.evaluate("smoothing") == {"ink": 0, "marker": 75, "calligraphy": 93}
    for key, value in defaults.items():
        p.keyboard.press(key)
        click(p, "Style")
        slider.fill(value)
        p.keyboard.press("Escape")

    p.keyboard.press("p")
    p.mouse.move(280, 240)
    p.mouse.down()
    p.mouse.move(470, 340, steps=20)
    until(p, "gesture.drawn > 0 && !tip.hidden && !liveFrame")
    preview = p.evaluate("stroke(gesture).p")
    p.mouse.up()
    saved(p)
    until(p, "!hasInk && tip.hidden")
    assert p.evaluate("doc.items[0].p") == preview
    click(p, "Undo")
    saved(p)
    print("PASS smooth ink, pressure, corners, zoom, per-brush settings and live-to-saved geometry")


def calligraphy(p, viewer):
    p.keyboard.press("b")
    click(p, "Style")
    angle = p.get_by_label("Nib angle", exact=True)
    angle.fill("0")
    assert angle.input_value() == "0"
    click(p, "Size 28")
    # A horizontal nib leaves a hairline going across, a wide band going down.
    drag(p, (240, 240), (480, 240))
    p.mouse.move(600, 240)
    p.mouse.down()
    p.mouse.move(600, 520, steps=16)
    until(p, "ink.getImageData(611,370,1,1).data[3]>0")
    p.mouse.up()
    saved(p)
    until(viewer, 'doc.items.length===2 && doc.items.every(s=>s.kind==="calligraphy")')
    assert p.evaluate("""() => {
        const alpha=(x,y)=>ctx.getImageData(x,y,1,1).data[3];
        return alpha(350,240)>150 && alpha(350,250)<50 && alpha(611,370)>150;
    }""")
    assert all(s["angle"] == 0 for s in board()["items"])
    p.keyboard.press("v")
    p.mouse.click(611, 370)
    click(p, "Selection style")
    p.get_by_label("Nib angle", exact=True).press("ArrowRight")
    saved(p)
    assert board()["items"][-1]["angle"] == 1
    p.keyboard.press("Escape")
    click(p, "Undo")
    saved(p)
    assert board()["items"][-1]["angle"] == 0
    click(p, "Eraser")
    drag(p, (340, 195), (340, 270))
    assert p.evaluate("doc.items.length===1")
    p.keyboard.press("Control+a")
    p.keyboard.press("Delete")
    saved(p)
    print("PASS angled nib geometry, live preview, selection, angle editing, undo and erasure")


def preview(browser, url):
    # Links can open in a small preview that grows to full screen without a
    # window resize event. The board must follow, not stretch its old bitmap.
    who = [{"name": name, "value": value, "url": url}
           for name, value in (("test-user", "Sam"), ("test-rights", "edit"))]
    ctx = browser.new_context(viewport={"width": 300, "height": 190}, device_scale_factor=3,
                              is_mobile=True, has_touch=True)
    ctx.add_cookies(who)
    p = ctx.new_page()
    p.add_init_script("""
        addEventListener('resize', e => e.stopImmediatePropagation(), true);
        window.stalled = false;
        const frame = window.requestAnimationFrame.bind(window);
        window.requestAnimationFrame = f => stalled ? 987654 : frame(f);
    """)
    p.goto(url)
    until(p, "ready")
    small = p.evaluate("z")
    p.set_viewport_size({"width": 402, "height": 874})
    until(p, """W===402 && H===874 && canvas.width===1206 && canvas.height===2622
        && live.width===1206 && live.height===2622""")
    assert p.evaluate("z") > small
    # A frame requested while hidden may never run. Coming back must repaint.
    until(p, "!frame")
    p.evaluate("stalled = true; zoomTo(2)")
    p.wait_for_timeout(100)
    expect(p.locator("#percent")).not_to_have_text("200%")
    p.evaluate("stalled = false; dispatchEvent(new Event('pageshow'))")
    expect(p.locator("#percent")).to_have_text("200%")
    ctx.close()

    # Missing fonts delay the board, but don't stop it.
    ctx = browser.new_context()
    ctx.add_cookies(who)
    p = ctx.new_page()
    held = []
    p.route("**/*.woff2", lambda route: held.append(route))
    p.goto(url, wait_until="domcontentloaded")
    until(p, "ready")
    assert p.evaluate("Object.values(lettering).every(face=>!face.family.includes('cursive'))")
    assert held
    for route in held:
        route.abort()
    ctx.close()
    print("PASS grows from a small preview, repaints on return and opens without fonts")


def browser_test(browser, url):
    errors = []

    def new_page(w, h, rights="edit", touch=False, name="Alex"):
        p = browser.new_page(viewport={"width": w, "height": h}, has_touch=touch,
                             is_mobile=touch, extra_http_headers={"test-rights": rights})
        p.set_default_timeout(5500)
        p.context.add_cookies([{"name": "test-user", "value": name, "url": url},
                               {"name": "test-rights", "value": rights, "url": url}])
        p.on("pageerror", lambda e: errors.append(str(e)))
        p.goto(url)
        until(p, "ready")
        expect(p.locator("#modal")).to_be_hidden()
        assert not errors, errors
        p.evaluate("document.fonts.ready")
        return p

    p = new_page(1440, 900)
    phone = new_page(390, 844, touch=True, name="Mina")
    shot(p, "desktop")
    shot(phone, "mobile")
    phone.set_viewport_size({"width": 820, "height": 1180})
    shot(phone, "tablet")
    phone.set_viewport_size({"width": 390, "height": 844})
    assert p.evaluate("doc.items.every(validItem)") and phone.evaluate("doc.items.every(validItem)")
    viewer = new_page(800, 700, "view", name="Reader")
    expect(viewer.locator("#readonly")).to_be_visible()
    expect(viewer.locator("#dock")).to_be_hidden()
    viewer.keyboard.press("p")
    drag(viewer, (300, 300), (420, 350))
    assert viewer.evaluate('tool==="hand" && !edit && doc.rev===0')
    assert request("/api/board", "POST", None, "view")[0] == 403
    assert request("/api/board", rights="")[0] == 403
    assert request("/api/board", "POST", None, "owner", "text/plain")[0] == 415
    print("PASS initial desktop, tablet, phone, view-only UI and HTTP permissions")
    expect(p.locator("#people")).to_be_visible()
    expect(p.locator("#peers .peer")).to_have_count(1)
    expect(viewer.locator("#peers .peer")).to_have_count(2)
    # Bypass the UI as a viewer. Publishing coordinates must close this socket.
    denied = viewer.evaluate("""() => new Promise(resolve => {
        const socket = new WebSocket('ws://'+location.host+'/api/cursors');
        const timeout = setTimeout(()=>{socket.close();resolve(false)},2000);
        socket.onopen=()=>socket.send(JSON.stringify({x:12,y:34}));
        socket.onclose=()=>{clearTimeout(timeout);resolve(true)};
    })""")
    assert denied
    # The same note appears in different places on the untouched portrait sample.
    note = phone.evaluate("screen(center(doc.items[5]))")
    phone.mouse.move(note["x"], note["y"])
    peer = p.locator("#peers .peer").filter(has_text="Mina")
    expect(peer.locator("span")).to_be_visible()
    until(p, """() => {
        const b=document.querySelector('.peer').getBoundingClientRect();
        return dist({x:b.x,y:b.y},screen(center(doc.items[5]))) < 5;
    }""")
    assert board()["rev"] == 0
    click(p, "Board menu")
    click(p, "Live cursors")
    expect(phone.locator("#people")).to_be_hidden()
    expect(p.locator("#peers .peer")).to_have_count(0)
    click(p, "Board menu")
    click(p, "Live cursors")
    expect(phone.locator("#people")).to_be_visible()
    print("PASS cursor identity, viewer privacy, portrait mapping, disconnect and reconnect")

    click(phone, "Board menu")
    click(phone, "Rename board")
    phone.get_by_label("Board name").fill("Overnight")
    click(phone, "Rename")
    saved(phone)
    until(viewer, 'doc.title==="Overnight"')
    until(p, 'doc.title==="Overnight"')
    assert p.evaluate("doc.items[0].x") == phone.evaluate("doc.items[0].x")
    click(p, "Board menu")
    click(p, "Start blank")
    p.locator("#actions .primary").click()
    saved(p)
    until(phone, "doc.items.length===0")
    click(p, "Zoom to fit")
    click(phone, "Zoom to fit")
    devices(phone)
    until(p, "doc.items.length===2")
    phone.close()

    p.keyboard.press("Control+a")
    p.keyboard.press("Delete")
    saved(p)
    assert not board()["items"]
    ink_engine(p)
    calligraphy(p, viewer)
    fonts(p, viewer)
    labels(p, viewer)
    click(p, "Draw")
    click(p, "Style")
    shot(p, "tools")
    click(p, "Choose #6354e9")
    drag(p, (260, 260), (480, 300))
    saved(p)
    assert board()["items"][0]["color"] == "#6354e9"
    click(p, "Eraser")
    drag(p, (351, 246), (351, 340))
    assert p.evaluate("!doc.items.length")
    click(p, "Undo")
    assert p.evaluate("doc.items.length===1")
    click(p, "Redo")
    assert p.evaluate("!doc.items.length")
    click(p, "Shapes")
    click(p, "Rectangle")
    drag(p, (240, 260), (460, 390))
    click(p, "Add text")
    p.locator("#writer").fill("Base camp")
    click(p, "Patrick Hand")
    click(p, "Align right")
    click(p, "Align bottom")
    click(p, "Done")
    drag(p, (465, 395), (565, 475))
    assert p.evaluate("doc.items[0].w>310")
    drag(p, (400, 227), (520, 266))
    assert p.evaluate("doc.items[0].r>.4")
    click(p, "Duplicate")
    click(p, "Send to back")
    click(p, "Delete")
    click(p, "Sticky note")
    p.mouse.click(750, 435)
    p.locator("#writer").fill("Field notes\nDay one")
    p.keyboard.press("Control+Enter")
    p.mouse.dblclick(750, 435)
    expect(p.locator("#writer")).to_be_visible()
    p.locator("#writer").fill("Field notes\nDay two")
    p.keyboard.press("Control+Enter")
    click(p, "Text")
    p.mouse.click(660, 570)
    p.locator("#writer").fill("Fresh air")
    p.keyboard.press("Enter")
    saved(p)
    assert board()["items"][-2]["text"] == "Field notes\nDay two"
    print("PASS ink, erase, history, resize, rotate, layers, notes, text")


    # A second editor starts typing before the first saves, forcing a stale
    # revision on submit. The rebase must preserve both people's objects.
    other = new_page(1100, 740, name="Sam")
    other.mouse.move(510, 342)
    expect(p.locator(".peer span")).to_be_visible()
    focus = other.evaluate("world({x:510,y:342})")
    click(p, "Zoom in")
    p.locator("#people").click()
    click(p, "Sam")
    assert p.evaluate("q=>dist(screen(q),viewport())<1",focus)
    click(p, "Zoom to fit")
    click(other, "Text")
    # Place a standalone text item away from the rotated rectangle.
    other.mouse.click(840, 180)
    assert other.evaluate("editor.fresh && editor.s.kind==='text'")
    other.locator("#writer").fill("Second editor")
    stale = board()["rev"]
    click(p, "Highlighter")
    drag(p, (600, 570), (860, 570))
    saved(p)
    assert request("/api/board", "POST", json.dumps({"base": stale}))[0] == 409
    other.keyboard.press("Enter")
    saved(other)
    until(viewer, "doc.items.length===5")
    until(p, "doc.items.length===5")
    assert {s["kind"] for s in board()["items"]} >= {"marker", "rect", "text", "note"}
    assert any(s["text"] == "Second editor" for s in board()["items"])
    click(p, "Undo")
    saved(p)
    assert any(s["text"] == "Second editor" for s in board()["items"])
    other.close()
    expect(p.locator("#peers .peer")).to_have_count(0)
    p.keyboard.press("b")
    drag(p, (780, 270), (875, 340))
    saved(p)
    assert board()["items"][-1]["kind"] == "calligraphy"
    print("PASS concurrent edits, local undo and live viewer refresh")

    with p.expect_download() as out:
        click(p, "Export")
        click(p, "Board as PNG")
    png = out.value.path().read_bytes()
    assert png.startswith(b"\x89PNG") and len(png) > 2000
    p.locator("#photo").set_input_files(dict(name="snapshot.png", mimeType="image/png", buffer=png))
    until(p, "doc.items.at(-1).kind==='image'")
    saved(p)
    with p.expect_download() as out:
        click(p, "Export")
        click(p, "Editable board")
    data = out.value.path().read_bytes()
    assert json.loads(data)["items"][-1]["kind"] == "image"
    assert json.loads(data)["items"][-2]["kind"] == "calligraphy"
    exported = json.loads(data)
    assert set(exported) == {"items", "title", "rev"}
    for item in exported["items"]:
        item.pop("src", None)  # embedded PNG bytes can contain arbitrary substrings
        assert not any(name in json.dumps(item) for name in ("Sam", "Alex"))
    p.keyboard.press("Delete")
    saved(p)
    p.locator("#upload").set_input_files(dict(name="sample.json", mimeType="application/json", buffer=data))
    click(p, "Open")
    saved(p)
    assert board()["items"][-1]["kind"] == "image"
    assert board()["items"][-2]["kind"] == "calligraphy"
    rectangle = next(s for s in board()["items"] if s["kind"] == "rect")
    assert rectangle["text"] == "Base camp" and rectangle["r"] > .4
    assert rectangle["font"] == "print"
    assert rectangle["textAlign"] == "right" and rectangle["verticalAlign"] == "bottom"
    assert not errors, errors
    print("PASS PNG, image insert and editable JSON round trip")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as state:
        sock = Path(state) / "board.sock"
        with server(), ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as httpd, sync_playwright() as pw:
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            browser = pw.chromium.launch(executable_path=shutil.which("chromium"))
            try:
                preview(browser, f"http://127.0.0.1:{httpd.server_port}/")
                browser_test(browser, f"http://127.0.0.1:{httpd.server_port}/")
                before = board()
            finally:
                browser.close()
                httpd.shutdown()
        with server():
            assert before == board()
            print("PASS full process restart")
