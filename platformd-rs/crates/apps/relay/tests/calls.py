"""Real WebRTC mesh or SFU with synthetic devices and separate Chromium sessions."""
import os
import tempfile
from pathlib import Path
from playwright.sync_api import expect, sync_playwright
from server import Client, serve


def signaling(port, grain):
    a, b, outsider = (Client(port, n) for n in ["A", "B", "C"])
    room = a("direct", person=b.me)["room"]
    def call(user, action, session="", status=200, **args):
        return user("call", action=action, session=session, room=room, status=status, **args)
    first = call(a, "join")["session"]
    second = call(b, "join")["session"]
    assert a("state")["calls"] == {str(room): 2}
    assert not outsider("state")["calls"]
    call(outsider, "join", status=403)
    call(outsider, "sync", second, status=403)
    call(b, "sync", first, status=409)
    call(a, "sync", first, signals=[dict(to=second, kind="offer", data="sdp")])
    assert call(b, "sync", second)["signals"] == [{"from": first, "kind": "offer", "data": "sdp"}]
    assert not call(b, "sync", second)["signals"]
    assert call(a, "sync", first, screen=True)["screen"]
    both = call(b, "sync", second, screen=True)
    assert both["screen"] and both["peers"][0]["screen"]
    stopped = call(a, "sync", first)
    assert not stopped["screen"] and stopped["peers"][0]["screen"]
    assert not call(b, "sync", second, screen=True)["peers"][0]["screen"]
    assert call(a, "sync", first, screen=True)["screen"]
    assert not a("state", room=room)["feed"]
    call(a, "sync", first, status=400, signals=[dict(to=second, kind="ice", data="x"*33000)])
    replacement = call(a, "join")["session"]
    moved = call(b, "sync", second, screen=True)
    assert moved["screen"] and not moved["peers"][0]["screen"]
    call(a, "leave", first, status=409)
    call(a, "leave", replacement)
    assert not call(b, "sync", second)["peers"]
    assert not call(b, "sync", second, screen=True)["screen"]
    if grain:
        b.headers["X-Darude-Permissions"] = "view"
        call(b, "sync", second, status=403, screen=True)
        call(b, "join", status=403)
        assert "calls" not in b("state")
    users = [Client(port, f"participant-{i}") for i in range(7)]
    for user in users[:6]:
        user("call", room=1, action="join")
    users[-1]("call", room=1, action="join", status=409)


def browser_calls(browser, port, *, grain=None, accounts=None):
    errors = []
    media = bool(grain or os.environ.get("RELAY_TEST_UDP_SOCKET"))
    base = f"http://127.0.0.1:{port}"
    def wait(page, condition, arg=None):
        for _ in range(100):
            if page.evaluate(condition, arg):
                return
            page.wait_for_timeout(100)
        raise AssertionError((condition, errors, page.locator("#call").inner_text()))
    def client(width):
        page = browser.new_page(viewport={"width": width, "height": 800})
        page.set_default_timeout(12000)
        page.on("pageerror", lambda error: errors.append(str(error)))
        # Give the display a distinctive frame size and color. Only the
        # picker is simulated. WebRTC still encodes and sends the frames.
        page.add_init_script("""navigator.mediaDevices.getDisplayMedia=async options=>{
            if (options.audio!==false) throw Error('unexpected display audio')
            if (window.cancelPicker) throw new DOMException('cancelled','AbortError')
            const canvas=document.createElement('canvas')
            canvas.width=960;canvas.height=540
            const ctx=canvas.getContext('2d')
            const stream=canvas.captureStream(12)
            window.displayTrack=stream.getVideoTracks()[0]
            const timer=setInterval(()=>{
                if (!stream.active) return clearInterval(timer)
                ctx.fillStyle=window.secondScreen?'#a52b54':'#1848bb';ctx.fillRect(0,0,960,540)
                ctx.fillStyle='white';ctx.font='bold 44px sans-serif'
                ctx.fillText(window.secondScreen?'Design notes':'Project plan',60,100)
                ctx.fillRect(60,140,performance.now()/10%820,8)
            },90)
            return stream
        }""")
        if media:
            page.add_init_script("""window.activePCs = []
                const PC=window.RTCPeerConnection
                window.RTCPeerConnection=class extends PC {
                  constructor(config) { super(config);window.activePCs.push(this) }
                }""")
        if grain:
            assert page.request.post(base + "/login", data=next(accounts)).ok
            result = page.request.post(base + "/api/admin/udp",
                                       data=dict(instanceId=grain, slot="media", grant=False))
            assert result.status == 403
        assert page.goto(base + (f"/app/{grain}/index.html" if grain else "/")).ok
        page.wait_for_selector("[data-act=call]")
        return page

    def start(page, capture):
        page.click("[data-act=call]")
        expect(page.locator("#call.preview")).to_be_visible()
        expect(page.locator("[data-call=screen]")).to_be_hidden()
        assert page.eval_on_selector(".local video", "v=>!v.srcObject.getTracks().length")
        if capture:
            page.click("[data-call=video]")
            page.click("[data-call=audio]")
            wait(page, "document.querySelector('.local video').videoWidth > 0")
        page.click("[data-call=join]")
        expect(page.locator("[data-call=leave]")).to_be_visible()

    def screens_visible(page, colors):
        expect(page.locator("#call.presenting")).to_be_visible()
        expect(page.locator("[data-call=focus]:visible")).to_have_count(len(colors))
        # Check the decoded frames, including in the non-presenting client.
        wait(page, """expected => {
            const ctx=document.createElement('canvas').getContext('2d')
            const screens=document.querySelectorAll('[data-call=focus]:not([hidden]) video')
            return Array.from(screens,v=>{
                if (v.videoWidth!==960 || v.videoHeight!==540) return '?'
                ctx.drawImage(v,0,0)
                const [r,g,b]=ctx.getImageData(8,8,1,1).data
                return r<60 && b>150 && g<120?'B':r>130 && g<90 && b<120?'R':'?'
            }).sort().join('')===expected
        }""", colors)
        assert page.eval_on_selector("#call", "el=>el.scrollWidth<=el.clientWidth")

    a, b, c = client(1140), client(390), client(820)
    b.evaluate("window.secondScreen=true")
    c.evaluate("navigator.mediaDevices.getDisplayMedia=undefined")
    start(a, True)
    expect(a.locator("[data-call=screen]")).to_be_disabled()
    expect(b.locator(".call-launch.live")).to_have_text("1")
    start(b, True)
    wait(a, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
    a.evaluate("window.cancelPicker=true")
    a.click("[data-call=screen]")
    expect(a.locator("[data-call=screen]")).to_be_enabled()
    assert not a.evaluate("!!window.displayTrack")
    a.evaluate("window.cancelPicker=false")
    a.click("[data-call=screen]")
    screens_visible(b, "B")
    b.click("[data-call=screen]")
    for page in (a, b):
        screens_visible(page, "BR")
    assert b.evaluate("document.querySelector('.call-tile:not(.local) video').videoWidth>0")
    # Both screens should survive a topology change and reach a late joiner.
    start(c, False)
    for page in (a, b, c):
        expect(page.locator(".call-tile")).to_have_count(3)
        wait(page, """Array.from(document.querySelectorAll('.call-tile:not(.local) .call-link'))
            .every(el=>el.textContent==='')""")
        assert page.eval_on_selector("#call", "el=>el.scrollWidth<=el.clientWidth")
    wait(c, """Array.from(document.querySelectorAll('.call-tile:not(.local) video'))
        .every(v=>v.videoWidth>0 && v.srcObject.getAudioTracks().some(t=>!t.muted))""")
    if media:
        for page in (a, b, c):
            assert page.evaluate("""() => {
                const live=activePCs.filter(pc=>pc.signalingState!=='closed')
                return live.length===1 && live[0].getTransceivers().length===9
                    && live[0].remoteDescription.sdp.includes('a=ice-lite')
            }""")
    expect(c.locator("[data-call=screen]")).to_be_hidden()
    for page in (a, b, c):
        screens_visible(page, "BR")
    if dest := os.environ.get("RELAY_SHOTS"):
        for page, name in [(a, "desktop"), (b, "mobile")]:
            page.screenshot(path=str(Path(dest) / f"share-{name}.png"))
    b.locator("[data-call=focus]").filter(has_text="Your screen").click()
    expect(b.locator("#call.expanded.focused")).to_be_visible()
    expect(b.locator(".call-grid")).to_be_hidden()
    screens_visible(b, "R")
    screens_visible(c, "BR")
    b.locator("[data-call=switch][aria-pressed=false]").click()
    screens_visible(b, "B")
    b.click("[data-call=overview]")
    screens_visible(b, "BR")
    b.keyboard.press("Escape")
    expect(b.locator(".call-grid")).to_be_visible()
    # If the focused presenter stops, return to the remaining live screen.
    a.locator("[data-call=focus]").filter(has_text="Your screen").click()
    a.evaluate("displayTrack.stop();displayTrack.dispatchEvent(new Event('ended'))")
    for page in (a, b, c):
        screens_visible(page, "R")
    expect(a.locator("#call.focused")).to_have_count(0)
    a.keyboard.press("Escape")
    expect(a.locator("[data-call=video]")).to_have_attribute("aria-pressed", "true")
    assert b.evaluate("displayTrack.readyState==='live'")
    b.click("[data-call=screen]")
    assert b.evaluate("displayTrack.readyState==='ended'")
    expect(c.locator("[data-call=focus]")).to_be_hidden()
    if dest := os.environ.get("RELAY_SHOTS"):
        for page, name in [(a, "desktop"), (b, "mobile")]:
            page.screenshot(path=str(Path(dest) / f"call-{name}.png"))
    c.click("[data-call=video]")
    expect(a.locator(".show-video")).to_have_count(3)
    wait(a, """Array.from(document.querySelectorAll('.call-tile video')).every(v=>v.videoWidth>0)""")
    c.click("[data-call=video]")
    expect(a.locator(".show-video")).to_have_count(2)
    b.click("[data-call=size]")
    expect(b.locator("#call.expanded")).to_be_visible()
    b.keyboard.press("Escape")
    expect(b.locator("#call.expanded")).to_have_count(0)
    a.evaluate("window.captured = document.querySelector('.local video').srcObject.getTracks()")
    a.click("[data-call=audio]")
    # A picker can resolve after the presenter has already left.
    a.evaluate("""() => {
        const capture=navigator.mediaDevices.getDisplayMedia
        navigator.mediaDevices.getDisplayMedia=options=>new Promise(resolve=>{
            window.acceptPicker=()=>resolve(capture(options))
        })
    }""")
    a.click("[data-call=screen]")
    a.click("[data-call=leave]")
    a.evaluate("acceptPicker()")
    wait(a, "displayTrack.readyState==='ended'")
    assert a.evaluate("window.captured.every(track=>track.readyState==='ended')")
    expect(b.locator(".call-tile")).to_have_count(2)
    if media:
        wait(c, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
        wait(c, "activePCs.some(pc=>pc.connectionState==='connected' && pc.getTransceivers().length===3)")
        # Simulate a direct route failure at just one end. Both clients must
        # switch to the SFU and deliver real media over the new connection.
        c.evaluate("""() => {
            const pc=activePCs.find(pc=>pc.signalingState!=='closed')
            Object.defineProperty(pc,'connectionState',{value:'failed'})
            pc.dispatchEvent(new Event('connectionstatechange'))
        }""")
        for page in (b, c):
            wait(page, """activePCs.some(pc=>pc.connectionState==='connected'
                && pc.getTransceivers().length===6 && pc.remoteDescription.sdp.includes('a=ice-lite'))""")
        wait(c, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
    b.click("[data-call=screen]")
    screens_visible(c, "R")
    c.click("[data-call=leave]")
    wait(b, "displayTrack.readyState==='ended'")
    expect(b.locator("[data-call=screen]")).to_be_disabled()
    start(c, False)
    b.click("[data-call=screen]")
    screens_visible(c, "R")
    b.evaluate("location.hash='#room/2'")
    expect(b.locator("#call")).to_be_hidden()
    assert b.evaluate("displayTrack.readyState==='ended'")
    expect(c.locator(".call-tile")).to_have_count(1)
    c.click("[data-call=leave]")
    expect(a.locator(".call-launch.live")).to_have_count(0)
    assert not errors, errors


if __name__ == "__main__":
    for grain in [True, False]:
        with tempfile.TemporaryDirectory() as directory, serve(directory, grain) as target:
            signaling(target, grain)
    print("Grain and standalone call authorization passed")
    ice = {"RELAY_ICE_SERVERS": os.environ.get("RELAY_TEST_ICE_SERVERS", "[]")}
    if udp := os.environ.get("RELAY_TEST_UDP_SOCKET"):
        ice.update(DARUDE_UDP_MEDIA_SOCKET=udp, DARUDE_UDP_MEDIA_ADDRESS="127.0.0.1",
                   DARUDE_UDP_MEDIA_PORT=os.environ["RELAY_TEST_UDP_PORT"])
    with tempfile.TemporaryDirectory() as directory, serve(directory, False, agent_env=ice) as port, sync_playwright() as p:
        browser = p.chromium.launch(executable_path=os.environ.get("CHROMIUM", "/usr/bin/chromium"),
                                    args=["--no-sandbox", "--use-fake-ui-for-media-stream",
                                          "--use-fake-device-for-media-stream"])
        browser_calls(browser, port)
        browser.close()
    print("Three-way WebRTC media, concurrent screen sharing, mobile controls and leave passed")
