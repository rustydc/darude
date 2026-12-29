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
    assert not a("state", room=room)["feed"]
    call(a, "sync", first, status=400, signals=[dict(to=second, kind="ice", data="x"*33000)])
    replacement = call(a, "join")["session"]
    call(a, "leave", first, status=409)
    call(a, "leave", replacement)
    assert not call(b, "sync", second)["peers"]
    if grain:
        b.headers["X-Darude-Permissions"] = "view"
        call(b, "sync", second, status=403)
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
    def wait(page, condition):
        for _ in range(100):
            if page.evaluate(condition):
                return
            page.wait_for_timeout(100)
        raise AssertionError((condition, errors, page.locator("#call").inner_text()))
    def client(width):
        page = browser.new_page(viewport={"width": width, "height": 800})
        page.set_default_timeout(12000)
        page.on("pageerror", lambda error: errors.append(str(error)))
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
        assert page.eval_on_selector(".local video", "v=>!v.srcObject.getTracks().length")
        if capture:
            page.click("[data-call=video]")
            page.click("[data-call=audio]")
            wait(page, "document.querySelector('.local video').videoWidth > 0")
        page.click("[data-call=join]")
        expect(page.locator("[data-call=leave]")).to_be_visible()

    a, b, c = client(1140), client(390), client(820)
    start(a, True)
    expect(b.locator(".call-launch.live")).to_have_text("1")
    start(b, True)
    if media:
        wait(a, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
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
                return live.length===1 && live[0].getTransceivers().length===6
                    && live[0].remoteDescription.sdp.includes('a=ice-lite')
            }""")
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
    a.click("[data-call=leave]")
    assert a.evaluate("window.captured.every(track=>track.readyState==='ended')")
    expect(b.locator(".call-tile")).to_have_count(2)
    if media:
        wait(c, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
        wait(c, "activePCs.some(pc=>pc.connectionState==='connected' && pc.getTransceivers().length===2)")
        # Simulate a direct route failure at just one end. Both clients must
        # switch to the SFU and deliver real media over the new connection.
        c.evaluate("""() => {
            const pc=activePCs.find(pc=>pc.signalingState!=='closed')
            Object.defineProperty(pc,'connectionState',{value:'failed'})
            pc.dispatchEvent(new Event('connectionstatechange'))
        }""")
        for page in (b, c):
            wait(page, """activePCs.some(pc=>pc.connectionState==='connected'
                && pc.getTransceivers().length===4 && pc.remoteDescription.sdp.includes('a=ice-lite'))""")
        wait(c, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
    b.evaluate("location.hash='#room/2'")
    expect(b.locator("#call")).to_be_hidden()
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
    print("Three-way WebRTC media, toggles, mobile controls and leave passed")
