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
    solo = call(a, "sync", first, screen=True, screenAudio=True)
    assert solo["screen"] and not solo["peers"]
    assert b("state")["screenShares"] == {str(room): 1}
    assert b("state", room=room)["callParticipants"] == [a.me]
    assert not b("state", room=1)["callParticipants"]
    outsider("state", room=room, status=403)
    assert not outsider("state")["screenShares"]
    second = call(b, "join")["session"]
    presenter = call(b, "sync", second)["peers"][0]
    assert presenter["screen"] and presenter["screenAudio"]
    assert a("state")["calls"] == {str(room): 2}
    assert a("state", room=room)["callParticipants"] == sorted([a.me, b.me])
    assert not outsider("state")["calls"]
    call(outsider, "join", status=403)
    call(outsider, "sync", second, status=403)
    call(b, "sync", first, status=409)
    call(a, "sync", first, signals=[dict(to=second, kind="offer", data="sdp")])
    assert call(b, "sync", second)["signals"] == [{"from": first, "kind": "offer", "data": "sdp"}]
    assert not call(b, "sync", second)["signals"]
    call(a, "sync", first, screenAudio=True)
    assert not call(b, "sync", second)["peers"][0]["screenAudio"]
    assert call(a, "sync", first, screen=True, screenAudio=True)["screen"]
    both = call(b, "sync", second, screen=True)
    assert both["screen"] and both["peers"][0]["screen"] and both["peers"][0]["screenAudio"]
    assert a("state")["screenShares"] == {str(room): 2}
    stopped = call(a, "sync", first)
    assert not stopped["screen"] and stopped["peers"][0]["screen"]
    assert not stopped["peers"][0]["screenAudio"]
    peer = call(b, "sync", second, screen=True)["peers"][0]
    assert not peer["screen"] and not peer["screenAudio"]
    assert call(a, "sync", first, screen=True)["screen"]
    assert not a("state", room=room)["feed"]
    call(a, "sync", first, status=400, signals=[dict(to=second, kind="ice", data="x"*33000)])
    replacement = call(a, "join")["session"]
    moved = call(b, "sync", second, screen=True)
    assert moved["screen"] and not moved["peers"][0]["screen"]
    call(a, "leave", first, status=409)
    call(a, "leave", replacement)
    solo = call(b, "sync", second, screen=True)
    assert solo["screen"] and not solo["peers"]
    assert a("state")["screenShares"] == {str(room): 1}
    assert a("state", room=room)["callParticipants"] == [b.me]
    call(b, "sync", second)
    assert not a("state")["screenShares"]
    if grain:
        b.headers["X-Darude-Permissions"] = "view"
        call(b, "sync", second, status=403, screen=True)
        call(b, "join", status=403)
        state = b("state")
        assert not {"calls", "screenShares", "callParticipants", "callFull"} & state.keys()
    users = [Client(port, f"participant-{i}") for i in range(7)]
    for user in users[:6]:
        user("call", room=1, action="join")
    assert users[-1]("state")["callFull"]
    assert not users[0]("state")["callFull"]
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
        # Simulate picker output. WebRTC encodes and transports distinct
        # video colors and audio tones for each presenter.
        page.add_init_script("""navigator.mediaDevices.getDisplayMedia=async options=>{
            window.pickerOptions=options
            if (window.cancelPicker) throw new DOMException('cancelled','AbortError')
            const canvas=document.createElement('canvas')
            canvas.width=960;canvas.height=540
            const ctx=canvas.getContext('2d')
            const stream=canvas.captureStream(12)
            window.displayTrack=stream.getVideoTracks()[0]
            if (options.audio && !window.noSound) {
                const ac=new AudioContext(), tone=ac.createOscillator(), dest=ac.createMediaStreamDestination()
                tone.frequency.value=window.secondScreen?880:440
                tone.connect(dest)
                tone.start()
                window.displaySound=dest.stream.getAudioTracks()[0]
                stream.addTrack(displaySound)
                stream.oninactive=()=>ac.close()
            }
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

    def start(page, capture, *, watching=False):
        page.click("#call-banner button" if watching else ".call-launch")
        expect(page.locator("#call.preview")).to_be_visible()
        expect(page.locator("#call-banner")).to_be_hidden()
        expect(page.locator("[data-call=screen]")).to_be_hidden()
        assert page.eval_on_selector(".local video", "v=>!v.srcObject.getTracks().length")
        if watching:
            expect(page.locator("[data-call=join]")).to_have_text("Join to watch")
            expect(page.locator(".shared-screen")).to_have_count(0)
            expect(page.locator(".call-tile")).to_have_count(1)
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
            const screens=document.querySelectorAll('.shared-screen:not([hidden]) video')
            return Array.from(screens,v=>{
                if (v.videoWidth!==960 || v.videoHeight!==540) return '?'
                ctx.drawImage(v,0,0)
                const [r,g,b]=ctx.getImageData(8,8,1,1).data
                return r<60 && b>150 && g<120?'B':r>130 && g<90 && b<120?'R':'?'
            }).sort().join('')===expected
        }""", colors)
        assert page.eval_on_selector("#call", "el=>el.scrollWidth<=el.clientWidth")

    def audible(page, tones):
        # Measure frequencies from the received tracks. This catches swapped
        # microphone and display audio, duplicate feeds and silent streams.
        wait(page, """expected => {
            const playing=[...document.querySelectorAll('.screen-mix audio')]
                .filter(a=>a.srcObject && !a.muted && a.volume && !a.paused)
            if (playing.length!==expected.length) return false
            const ac=window.meter ||= new AudioContext()
            const heard=playing.map(a=>{
                if (a.measured!==a.srcObject) {
                    a.measured=a.srcObject
                    a.source=ac.createMediaStreamSource(a.srcObject)
                    a.analyser=ac.createAnalyser()
                    a.source.connect(a.analyser)
                }
                const bins=new Float32Array(a.analyser.frequencyBinCount)
                a.analyser.getFloatFrequencyData(bins)
                const peak=Math.max(...bins)
                return peak < -55 ? 0 : bins.indexOf(peak)*ac.sampleRate/a.analyser.fftSize
            }).sort((x,y)=>x-y)
            return heard.every((hz,i)=>Math.abs(hz-expected[i])<25)
        }""", tones)

    a, b, c = client(1140), client(390), client(820)
    b.evaluate("window.secondScreen=true")
    c.evaluate("navigator.mediaDevices.getDisplayMedia=undefined")
    start(a, True)
    expect(a.locator(".call-status")).to_have_text("1 in call")
    expect(a.locator("[data-call=screen]")).to_be_enabled()
    expect(b.locator(".call-launch.live")).to_have_text("1")
    expect(b.locator("#call-banner .call-info span")).to_have_text(a.locator("#account b").inner_text())
    expect(b.locator("#call-banner summary .face")).to_have_count(1)
    expect(a.locator("#call-banner")).to_be_hidden()
    a.evaluate("window.cancelPicker=true")
    a.click("[data-call=screen]")
    expect(a.locator("[data-call=screen]")).to_be_enabled()
    assert not a.evaluate("!!window.displayTrack")
    assert a.evaluate("pickerOptions.audio===false")
    a.evaluate("window.cancelPicker=false")
    # A solo presenter can stop capture before anyone joins.
    a.click("[data-call=screen]")
    screens_visible(a, "B")
    expect(b.locator(".call-launch")).to_have_attribute("title", "Join call · 1 in call · Screen available")
    expect(b.locator("#call-banner strong")).to_have_text("1 in call · Screen sharing")
    a.click("[data-call=screen]")
    assert a.evaluate("displayTrack.readyState==='ended'")
    expect(b.locator(".call-launch")).to_have_attribute("title", "Join call · 1 in call")
    expect(b.locator("#call-banner strong")).to_have_text("1 in call")
    a.click("[data-call=screenAudio]")
    expect(a.locator(".audio-hint")).to_be_visible()
    a.click("[data-call=screen]")
    screens_visible(a, "B")
    expect(a.locator(".call-head strong")).to_have_text("You’re sharing")
    audible(a, [])
    if dest := os.environ.get("RELAY_SHOTS"):
        a.screenshot(path=str(Path(dest) / "share-solo.png"))
    start(b, True, watching=True)
    wait(a, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
    screens_visible(b, "B")
    assert a.evaluate("""() => {
        const {audio,windowAudio}=pickerOptions
        return windowAudio==='window' && audio.noiseSuppression===false
            && audio.autoGainControl===false && audio.suppressLocalAudioPlayback===false
    }""")
    audible(a, [])
    audible(b, [440])
    a.click("[data-call=screenAudio]")
    expect(b.locator(".screen-mix")).to_be_hidden()
    assert a.evaluate("!displaySound.enabled && displayTrack.readyState==='live'")
    a.click("[data-call=screenAudio]")
    audible(b, [440])
    b.click("[data-call=screenAudio]")
    b.click("[data-call=screen]")
    for page in (a, b):
        screens_visible(page, "BR")
    audible(a, [880])
    audible(b, [440])
    assert b.evaluate("document.querySelector('.call-tile:not(.local) video').videoWidth>0")
    # Both screens should survive a topology change and reach a late joiner.
    expect(c.locator("#call-banner strong")).to_have_text("2 in call · 2 screens")
    expect(c.locator("#call-banner summary .face")).to_have_count(2)
    c.click("#call-banner summary")
    expect(c.locator("#call-banner li").first).to_be_visible()
    expect(c.locator("#call-banner li")).to_contain_text(
        [page.locator("#account b").text_content() for page in (a, b)])
    start(c, False, watching=True)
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
                return live.length===1 && live[0].getTransceivers().length===12
                    && live[0].remoteDescription.sdp.includes('a=ice-lite')
            }""")
    expect(c.locator("[data-call=screen]")).to_be_hidden()
    for page in (a, b, c):
        screens_visible(page, "BR")
    audible(c, [440, 880])
    audible(a, [880])
    audible(b, [440])
    a.click("[data-call=audio]")
    assert a.evaluate("displaySound.enabled && displaySound.readyState==='live'")
    audible(c, [440, 880])
    a.click("[data-call=audio]")
    # Local volume and mute only affect this screen on this viewer.
    volume = c.locator(".screen-mix input").first
    volume.fill("35")
    assert c.eval_on_selector(".screen-mix audio", "a=>a.volume===0.35")
    c.locator("[data-call=muteScreen]").first.click()
    assert c.eval_on_selector(".screen-mix audio", "a=>a.muted")
    assert c.evaluate("Array.from(document.querySelectorAll('.call-tile:not(.local) video')).every(v=>!v.muted && v.volume===1)")
    c.locator("[data-call=muteScreen]").first.click()
    audible(c, [440, 880])
    if dest := os.environ.get("RELAY_SHOTS"):
        for page, name in [(a, "desktop"), (b, "mobile")]:
            page.screenshot(path=str(Path(dest) / f"share-{name}.png"))
    # Navigation must not recreate capture or move media into the new room.
    for page, name in [(a, "desktop"), (b, "mobile")]:
        page.evaluate("""window.liveTracks=[displayTrack,displaySound,
            ...document.querySelector('.local video').srcObject.getTracks()]""")
        if page == b:
            page.click("[data-act=menu].mobile")
        page.click('nav .room[data-id="2"]')
        expect(page.locator("#bar .title")).to_have_text("ideas")
        expect(page.locator("#call-banner")).to_be_hidden()
        expect(page.locator("#call")).to_be_hidden()
        dock = page.locator("#call-dock")
        expect(dock).to_be_visible()
        expect(dock).to_contain_text("#general")
        expect(dock).to_contain_text("Sharing screen")
        assert dock.evaluate("el=>el.scrollWidth<=el.clientWidth")
        if dest:
            page.screenshot(path=str(Path(dest) / f"browsing-{name}.png"))
    expect(a.locator("nav #call-dock")).to_be_visible()
    expect(b.locator("main #call-dock")).to_be_visible()
    a.fill("#composer textarea", "Only in ideas")
    a.click("#composer [data-act=send]")
    expect(b.locator("#feed")).to_contain_text("Only in ideas")
    expect(c.locator("#feed")).not_to_contain_text("Only in ideas")
    b.click("#bar [data-act=members]")
    expect(b.locator("aside #call-dock")).to_be_visible()
    b.click("[data-act=close-panel]")
    expect(b.locator("main #call-dock")).to_be_visible()
    b.set_viewport_size({"width": 980, "height": 800})
    expect(b.locator("nav #call-dock")).to_be_visible()
    b.set_viewport_size({"width": 390, "height": 800})
    expect(b.locator("main #call-dock")).to_be_visible()
    a.click(".brand button")
    member = a.locator("dialog [data-act=direct]").first
    peer = member.inner_text().strip()
    member.click()
    expect(a.locator("#bar .title")).to_contain_text(peer)
    expect(a.locator("#call-dock")).to_contain_text("#general")
    a.click(".call-launch")
    expect(a.locator("#modal")).to_contain_text("Switch calls?")
    a.click("form [data-act=close]")
    b.click("#call-dock [data-call=audio]")
    expect(b.locator("#call-dock [data-call=audio]")).to_have_attribute("aria-pressed", "false")
    b.click("#call-dock [data-call=audio]")
    expect(b.locator("#call-dock [data-call=audio]")).to_have_attribute("aria-pressed", "true")
    audible(a, [880])
    audible(b, [440])
    audible(c, [440, 880])
    screens_visible(c, "BR")
    expect(c.locator(".call-tile")).to_have_count(3)
    assert a.evaluate("liveTracks.length===4 && liveTracks.every(t=>t.readyState==='live')")
    a.go_back()
    expect(a.locator("#bar .title")).to_have_text("ideas")
    for page in (a, b):
        page.click("#call-dock [data-act=room]")
        expect(page.locator("#bar .title")).to_have_text("general")
        expect(page.locator("#call-dock")).to_be_hidden()
        screens_visible(page, "BR")
        assert page.evaluate("displayTrack===liveTracks[0] && displaySound===liveTracks[1]")
    b.locator("[data-call=focus]").filter(has_text="Your screen").click()
    expect(b.locator("#call.expanded.focused")).to_be_visible()
    expect(b.locator(".call-grid")).to_be_hidden()
    screens_visible(b, "R")
    audible(b, [])
    audible(c, [440, 880])
    screens_visible(c, "BR")
    b.locator("[data-call=switch][aria-pressed=false]").click()
    screens_visible(b, "B")
    audible(b, [440])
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
    assert a.evaluate("displaySound.readyState==='ended'")
    audible(c, [880])
    a.keyboard.press("Escape")
    expect(a.locator("[data-call=video]")).to_have_attribute("aria-pressed", "true")
    assert b.evaluate("displayTrack.readyState==='live'")
    b.evaluate("displaySound.stop();displaySound.dispatchEvent(new Event('ended'))")
    expect(c.locator(".screen-mix")).to_be_hidden()
    screens_visible(c, "R")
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
    a.click("[data-call=screenAudio]")
    a.evaluate("""() => {
        const capture=navigator.mediaDevices.getDisplayMedia
        navigator.mediaDevices.getDisplayMedia=options=>new Promise(resolve=>{
            window.acceptPicker=()=>resolve(capture(options))
        })
    }""")
    a.click("[data-call=screen]")
    a.click("[data-call=leave]")
    a.evaluate("acceptPicker()")
    wait(a, "displayTrack.readyState==='ended' && displaySound.readyState==='ended'")
    assert a.evaluate("window.captured.every(track=>track.readyState==='ended')")
    expect(b.locator(".call-tile")).to_have_count(2)
    if media:
        wait(c, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
        wait(c, "activePCs.some(pc=>pc.connectionState==='connected' && pc.getTransceivers().length===4)")
        # Simulate a direct route failure at just one end. Both clients must
        # switch to the SFU and deliver real media over the new connection.
        c.evaluate("""() => {
            const pc=activePCs.find(pc=>pc.signalingState!=='closed')
            Object.defineProperty(pc,'connectionState',{value:'failed'})
            pc.dispatchEvent(new Event('connectionstatechange'))
        }""")
        for page in (b, c):
            wait(page, """activePCs.some(pc=>pc.connectionState==='connected'
                && pc.getTransceivers().length===8 && pc.remoteDescription.sdp.includes('a=ice-lite'))""")
        wait(c, "document.querySelector('.call-tile:not(.local) video')?.videoWidth>0")
    b.evaluate("window.noSound=true")
    b.click("[data-call=screenAudio]")
    b.click("[data-call=screen]")
    expect(b.locator("#toast")).to_contain_text("video only")
    screens_visible(c, "R")
    expect(c.locator(".screen-mix")).to_be_hidden()
    b.click("[data-call=screen]")
    b.evaluate("window.noSound=false")
    b.click("[data-call=screenAudio]")
    b.click("[data-call=screen]")
    audible(c, [880])
    # The same capture stays live through an empty audience and a rejoin.
    b.evaluate("window.presentation=[displayTrack, displaySound]")
    c.click("[data-call=leave]")
    expect(b.locator(".call-status")).to_have_text("1 in call")
    screens_visible(b, "R")
    expect(b.locator("[data-call=screen]")).to_have_attribute("aria-label", "Stop sharing")
    expect(b.locator("[data-call=screenAudio]")).to_have_attribute("aria-pressed", "true")
    start(c, False, watching=True)
    screens_visible(c, "R")
    audible(c, [880])
    assert b.evaluate("presentation[0]===displayTrack && presentation[1]===displaySound")
    b.evaluate("location.hash='#room/2'")
    expect(b.locator("#call-dock")).to_be_visible()
    audible(c, [880])
    b.click("#call-dock [data-call=screen]")
    assert b.evaluate("displayTrack.readyState==='ended' && displaySound.readyState==='ended'")
    expect(c.locator(".call-screens")).to_be_hidden()
    expect(c.locator(".call-tile")).to_have_count(2)
    b.click("#call-dock [data-call=leave]")
    expect(b.locator("#call-dock")).to_be_hidden()
    expect(b.locator("#bar .title")).to_have_text("ideas")
    expect(c.locator(".call-tile")).to_have_count(1)
    c.click("[data-call=leave]")
    expect(a.locator(".call-launch.live")).to_have_count(0)
    expect(a.locator("#call-banner")).to_be_hidden()
    # Leaving your own solo call releases the capture and its audio.
    start(b, False)
    b.click("[data-call=screenAudio]")
    b.click("[data-call=screen]")
    screens_visible(b, "R")
    expect(b.locator(".call-head strong")).to_have_text("You’re sharing")
    ideas_badge = a.locator('nav .room[data-id="2"] .call-dot')
    expect(ideas_badge).to_have_attribute("title", "Screen available")
    b.click("[data-call=leave]")
    assert b.evaluate("displayTrack.readyState==='ended' && displaySound.readyState==='ended'")
    expect(ideas_badge).to_have_count(0)
    # A private call stays in the DM while reading a public channel.
    a.locator("nav .room", has_text=peer).click()
    expect(a.locator("#bar .title")).to_contain_text(peer)
    start(a, True)
    a.click('nav .room[data-id="2"]')
    expect(a.locator("#call-dock b")).to_have_text(peer)
    expect(a.locator("#call-dock [data-call=screen]")).to_be_hidden()
    expect(b.locator(".call-launch.live")).to_have_count(0)
    expect(b.locator("#call-banner")).to_be_hidden()
    # Switching calls requires leaving first. The new room only gets a preview.
    a.click(".call-launch")
    a.click("#modal .primary")
    expect(a.locator("#call.preview")).to_be_visible()
    expect(a.locator("#call-dock")).to_be_hidden()
    expect(a.locator("[data-call=audio]")).to_have_attribute("aria-pressed", "false")
    expect(b.locator(".call-launch.live")).to_have_count(0)
    a.click("[data-call=video]")
    wait(a, "document.querySelector('.local video').videoWidth>0")
    a.evaluate("window.previewCamera=document.querySelector('.local video').srcObject.getVideoTracks()[0]")
    a.click('nav .room[data-id="1"]')
    expect(a.locator("#call")).to_be_hidden()
    assert a.evaluate("previewCamera.readyState==='ended'")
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
    print("WebRTC media, simultaneous sharing, channel and DM navigation, call controls and leave passed")
