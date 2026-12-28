"""Whiteboard diagram interactions in an isolated grain using the existing browser test proxy."""
from pathlib import Path
import shutil
import tempfile
import threading
from http.server import ThreadingHTTPServer

from playwright.sync_api import sync_playwright, expect

import board_browser as t
from board_browser import click, drag, saved, shot, until


def smart_guides(p):
    js = p.evaluate
    key = p.keyboard.press
    key("r")
    drag(p, (200, 200), (400, 340))
    key("r")
    p.mouse.move(540, 490)
    p.mouse.down()
    p.mouse.move(303, 273)
    assert js("gesture.guides.length===0"), "drawing a corner snapped to a center"
    p.mouse.move(620, 550)
    p.mouse.up()
    key("v")
    p.mouse.move(580, 520)
    p.mouse.down()
    for x, y in [(403, 343), (343, 303)]:
        p.mouse.move(x, y)
        assert js("gesture.guides.length===0"), "mixed edge and center guides"
        assert js("screen(center(gesture.draft[1]))") == {"x": x, "y": y}
    p.mouse.move(303, 273)
    assert js("screen(center(gesture.draft[1]))") == {"x": 300, "y": 270}
    p.mouse.move(443, 373)
    assert js("screen(gesture.draft[1])") == {"x": 400, "y": 340}
    p.mouse.move(448, 378)
    p.mouse.up()
    saved(p)
    assert js("screen(doc.items[1])") == {"x": 400, "y": 340}

    # Two nearby left edges compete. Jitter around the halfway point
    # should keep the current guide until the pointer clearly switches.
    key("r")
    drag(p, (208, 435), (408, 575))
    key("v")
    p.mouse.move(440, 370)
    p.mouse.down()

    def move(left):
        p.mouse.move(left + 40, 650)
        return js("screen(gesture.draft[1]).x")

    assert [move(x) for x in (201, 205, 203, 205, 207, 203, 205, 203, 201)] == [
        200, 200, 200, 200, 208, 208, 208, 208, 200
    ]
    p.keyboard.down("Control")
    assert move(205) == 205 and js("!gesture.guides.length")
    p.keyboard.up("Control")
    assert [move(x) for x in (206, 216, 218, 216)] == [208, 208, 218, 216]
    p.mouse.up()
    saved(p)

    # A repeated gap at 120 competes with an edge at 128. The gap marker
    # moves vertically with the drag, even while the horizontal snap holds.
    for zoom in (0.5, 2):
        assert p.evaluate("""scale => {
            zoomTo(scale);
            const box = (x, y) => ({x:x/z, y:y/z, w:40/z, h:40/z});
            const g = {neighbors:[box(0,0), box(60,0), box(128,150)]};
            return [121,125,127,123,121,112,110,112].map((x,y) => {
                const d = snapOffset(g, box(x,y), sel);
                return [x + d.x*z, g.guides.filter(l=>l.gap).length];
            });
        }""", zoom) == [
            [120, 2], [120, 2], [128, 0], [128, 0], [120, 2], [120, 2], [110, 0], [112, 0]
        ]
    print("PASS center and edge guides, stable switching, equal gaps, zoom, release and bypass")


def diagrams(browser, url):
    errors = []

    def page(touch=False):
        p = browser.new_page(viewport={"width": 1440, "height": 900}, has_touch=touch)
        p.context.add_cookies([{"name": "test-rights", "value": "edit", "url": url},
                               {"name": "test-user", "value": "Alex" if touch else "Jamie", "url": url}])
        p.set_default_timeout(4000)
        p.on("pageerror", lambda e: (errors.append(str(e)), print(e)))
        p.goto(url)
        until(p, "ready")
        assert not errors, errors
        p.evaluate("fontsReady")
        return p

    p = page()
    js = p.evaluate
    key = p.keyboard.press

    def clear():
        key("Control+a")
        key("Delete")
        saved(p)
        click(p, "Zoom to fit")
        assert js("doc.items.length===0 && z===1")

    clear()
    smart_guides(p)
    clear()
    other = page(True)
    key("r")
    click(p, "Lock tool")
    click(p, "Style")
    click(p, "Sketch")
    click(p, "Hatch")
    shot(p, "styling")
    key("Escape")
    drag(p, (190, 270), (350, 384))
    drag(p, (490, 270), (650, 384))
    assert js("tool==='rect' && doc.items.length===2 && doc.items.every(s=>s.hatch&&s.rough)")
    key("Escape")
    assert js("tool==='select' && !lockedTool")
    p.keyboard.down("Alt")
    p.mouse.move(555, 320)
    p.mouse.down()
    p.mouse.move(858, 324, steps=10)
    assert js("gesture.guides.filter(l=>l.gap).length===2")
    shot(p, "guides")
    p.mouse.up()
    p.keyboard.up("Alt")
    assert js("doc.items.length===3 && screen(doc.items[2]).x===790 && screen(doc.items[2]).y===270")
    click(p, "Undo")
    assert js("doc.items.length===2")
    print("PASS locked drawing, sketch and hatch, Alt-drag, alignment and equal gaps")

    key("a")
    drag(p, (230, 330), (550, 330))
    assert js("""doc.items[2].from.id===doc.items[0].id && doc.items[2].to.id===doc.items[1].id &&
                 screen(worldEnds(doc.items[2])[0]).x>350 && screen(worldEnds(doc.items[2])[1]).x<490""")
    click(p, "Selection style")
    click(p, "Curved")
    key("Escape")
    assert js("""() => {
        const s=doc.items[2], q=wire(s)[16];
        return wire(s).length===33 && hit(s,q,0) && contains(bounds([s]),q)
            && !hit(s,center(s),1);
    }""")
    saved(p)
    until(other, "doc.items[2]?.route==='curve' && doc.items[0].hatch")
    # Same item and zoom must produce the exact same strokes in each session.
    paint = """() => {
        const c=document.createElement("canvas");
        c.width=600;c.height=300;
        const out=c.getContext("2d");
        out.translate(570,290);
        for(const s of doc.items) paint(out,s);
        return c.toDataURL();
    }"""
    assert js(paint) == other.evaluate(paint)
    drag(p, (565, 323), (845, 490))
    end = js("screen(worldEnds(doc.items[2])[1])")
    assert end["x"] > 728 and end["y"] > 395, end
    saved(p)
    until(other, "doc.items[1].x>0")
    assert js("worldEnds(doc.items[2])") == other.evaluate("worldEnds(doc.items[2])")
    mid = js("screen(wire(doc.items[2])[16])")
    p.mouse.click(mid["x"], mid["y"])
    click(p, "Selection style")
    click(p, "Elbow")
    key("Escape")
    assert js("wire(doc.items[2]).length===4 && doc.items[2].route==='elbow'")
    end = js("screen(worldEnds(doc.items[2])[1])")
    p.mouse.move(end["x"], end["y"])
    p.mouse.down()
    p.mouse.move(815, 465, steps=7)
    until(p, "!!gesture.targetAim?.precise")
    shot(p, "precise")
    p.mouse.up()
    saved(p)
    assert js("doc.items[2].to.point.length===2 && !doc.items[2].from.point")
    assert js("dist(screen(worldEnds(doc.items[2])[1]), {x:815,y:465})<.1")
    assert t.board()["items"][2]["route"] == "elbow"
    drag(p, (815, 465), (1080, 564))
    assert js("!doc.items[2].to && doc.items[2].from")
    click(p, "Undo")
    assert js("!!doc.items[2].to")
    key("Control+a")
    key("Control+d")
    assert js("""doc.items.length===6 && doc.items[5].from.id===doc.items[3].id
        && doc.items[5].to.id===doc.items[4].id""")
    click(p, "Undo")
    p.mouse.click(225, 310)
    key("Delete")
    assert js("doc.items.length===2 && !doc.items[1].from && doc.items[1].to")
    click(p, "Undo")
    assert js("doc.items[2].from.id===doc.items[0].id")
    print("PASS magnetic endpoints, curve picking, precise dwell, elbow, remapping and two-client rendering")

    p.mouse.click(240, 330)
    assert js("!editor && sel.size===1")
    drag(p, (374, 327), (560, 630))
    assert js("""doc.items.length===5 && doc.items[3].from.id===doc.items[0].id &&
        doc.items[3].to.id===doc.items[4].id && doc.items[4].rough && doc.items[4].hatch""")
    key("Control+a")
    click(p, "Arrange")
    click(p, "Align top")
    assert js("doc.items.filter(canBind).every(s=>s.y===doc.items[0].y)")
    click(p, "Arrange")
    click(p, "Distribute horizontally")
    assert js("Math.abs(doc.items[4].x-(doc.items[0].x+doc.items[1].x)/2)<.01")
    click(p, "Arrange")
    click(p, "Tidy up")
    assert js("new Set(doc.items.filter(canBind).map(s=>s.y)).size===2")
    assert js("doc.items.every(validItem) && reconnect(doc.items).every((s,i)=>s===doc.items[i])")
    saved(p)
    # A short horizontal gap can be smaller than the vertical offset after
    # clipping. In that case the last leg must still enter the left edge.
    assert js("""() => {
        const [s,t] = doc.items;
        const a={...s,x:0,y:0,w:166,h:140}, b={...t,x:251,y:111,w:166,h:140};
        const arrow=resolveArrow({...doc.items[2],from:{id:s.id},to:{id:t.id},route:'elbow'},a,b);
        const pts=wire(arrow);
        const rot={...b,w:259,h:200,r:.71};
        const pinned=resolveArrow(doc.items[2],a,rot);
        return pts.length===4 && pts[2].y===pts[3].y && pts[3].x<b.x &&
            dist(worldEnds(pinned)[1],anchorPoint(rot,pinned.to))<.01;
    }""")
    print("PASS connected sibling, align, distribute and tidy")
    until(other, "doc.items.length===5")
    other.set_viewport_size({"width": 390, "height": 844})
    other.evaluate("fit([doc.items[0]])")
    other.touchscreen.tap(195, 397)
    pt = other.evaluate("screen(siblingPorts(selected()[0])[0])")
    other.touchscreen.tap(pt["x"], pt["y"])
    saved(other)
    until(p, "doc.items.length===7")
    assert js("doc.items.at(-2).to.id===doc.items.at(-1).id")
    print("PASS tap to create connected sibling on a phone")
    other.close()

    clear()
    key("n")
    p.mouse.click(380, 380)
    p.locator("#writer").fill("One")
    key("Alt+Enter")
    expect(p.locator("#writer")).to_have_value("")
    p.locator("#writer").fill("Two")
    click(p, "Done")
    assert js("doc.items.length===2 && doc.items[1].x-doc.items[0].x===doc.items[0].w+24")
    p.mouse.move(385, 355)
    p.mouse.down()
    before = js("ox")
    p.mouse.move(1438, 360, steps=10)
    until(p, f"ox<{before-20}")
    p.mouse.up()
    saved(p)
    after = js("ox")
    p.wait_for_timeout(120)
    assert js("ox") == after
    assert not errors, errors
    print("PASS next sticky and continuous edge pan")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as state:
        t.sock = Path(state) / "board.sock"
        t.state = state
        with t.server(), ThreadingHTTPServer(("127.0.0.1", 0), t.Proxy) as httpd, sync_playwright() as pw:
            threading.Thread(target=httpd.serve_forever, daemon=True).start()
            browser = pw.chromium.launch(executable_path=shutil.which("chromium"))
            try:
                diagrams(browser, f"http://127.0.0.1:{httpd.server_port}/")
            finally:
                browser.close()
                httpd.shutdown()
