"""Real service worker, offline restarts and user changes. Simulated push service."""
import os
import base64
from pathlib import Path
import tempfile
from playwright.sync_api import sync_playwright, expect
from server import serve, Client
from browser import send, snapshot
from agents import model_server


def exercise(browser, port):
    url = f"http://127.0.0.1:{port}"
    context = browser.new_context(viewport={"width":1150,"height":795},permissions=["notifications"])
    p = context.new_page()
    p.set_default_timeout(6000)

    def wait_for(expression):
        for _ in range(120):
            if p.evaluate(expression):
                return
            p.wait_for_timeout(50)
        raise AssertionError(expression)

    errors = []
    p.on("pageerror", lambda e: errors.append(str(e)))
    # Use the public browser subscription format with synthetic keys. No real
    # endpoint is contacted. The service worker itself runs unmodified.
    p.add_init_script("""
    const subscription={endpoint:"https://fcm.googleapis.com/fcm/send/relay-test",
        keys:{auth:'BTBZMqHH6r4Tts7J_aSIgg', p256dh:'BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4'},
        unsubscribe: async()=>{window.testSub=null; return true}}
    PushManager.prototype.getSubscription=async()=>window.testSub||null
    PushManager.prototype.subscribe=async options=>{
      if(!options.applicationServerKey||!options.userVisibleOnly)throw Error("Missing push options")
      window.testSub=subscription
      return subscription
    }
    """)
    p.goto(url)
    p.wait_for_selector(".welcome")
    icon = Path(__file__).resolve().parents[1] / "assets" / "icon-192.png"
    p.evaluate("data=>api('addEmoji',{name:'meet',data})", base64.b64encode(icon.read_bytes()).decode())
    send(p, "Where should we meet? :meet:")
    expect(p.locator("#feed .custom-emoji")).to_have_js_property("naturalWidth", 128)
    p.click("#bar [data-act=agents]")
    expect(p.locator("[data-act=add-agent]")).to_have_count(1)
    p.click("[data-act=add-agent]")
    p.click("form .primary")
    wait_for("state.agents.length===1")
    p.click("#bar [data-act=agents]")
    snapshot(p,"agents")
    p.click("[data-act=ask]")
    expect(p.locator("#composer textarea")).to_have_value("@assistant ")
    send(p, "@assistant Confirm the meeting")
    p.click(".replies")
    expect(p.locator("#detail")).to_contain_text("@helper Done")
    expect(p.locator("#detail .agent-badge")).to_be_visible()
    snapshot(p,"agent-thread")
    p.click("[data-act=close-panel]")
    p.click("#bar [data-act=settings]")
    p.click("[data-level=all]")
    expect(p.locator("[data-level=all]")).to_have_class("selected")
    p.click("[data-act=push]")
    expect(p.locator("[data-act=push]")).to_have_text("Disable on this device",timeout=12000)
    sw = context.service_workers[0]
    sw.evaluate("""async()=>{
        const data={title:"Relay test",body:"Message",room:2,tag:"test"}
        await new Promise((resolve,reject)=>{
          const ev=new Event('push')
          ev.data={json:()=>data}
          ev.waitUntil=p=>p.then(resolve,reject)
          self.dispatchEvent(ev)
        })
    }""")
    assert sw.evaluate("""async()=>{
        const all=await self.registration.getNotifications()
        const note=all.find(n=>n.tag==='test')
        note?.close()
        return note?.data.hash
    }""") == "#room/2"
    p.click("[data-act=push]")
    expect(p.locator("[data-act=push]")).to_have_text("Enable on this device")
    p.click("[data-act=offline]")
    expect(p.locator("[data-act=offline]")).to_have_text("Remove offline copies")
    snapshot(p,"settings")
    p.click("dialog [data-act=close]")
    p.click(".replies")
    expect(p.locator("#detail")).to_contain_text("@helper Done")
    wait_for("navigator.serviceWorker.controller!==null")
    wait_for("async()=>!!(await record(t=>t.get('room:1:2')))")
    context.set_offline(True)
    expect(p.locator("#connection")).to_contain_text("Offline")
    p.reload(wait_until="domcontentloaded")
    expect(p.locator("#detail")).to_contain_text("@helper Done")
    expect(p.locator("#feed")).to_contain_text(":meet:")
    expect(p.locator("#feed img.custom-emoji")).to_have_count(0)
    send(p,"Queued thread reply","#reply")
    p.click("[data-act=close-panel]")
    p.fill("#composer textarea","Queued top-level post :mee")
    p.press("#composer textarea","Enter")
    expect(p.locator("#composer textarea")).to_have_value("Queued top-level post :meet: ")
    p.click("#composer .send")
    expect(p.locator("#connection")).to_contain_text("2 in outbox")
    p.reload(wait_until="domcontentloaded")
    expect(p.locator("#connection")).to_contain_text("2 in outbox")
    p.click("#connection")
    expect(p.locator(".queued")).to_have_count(2)
    snapshot(p,"outbox")
    p.click("dialog [data-act=close]")
    context.set_offline(False)
    expect(p.locator("#feed")).to_contain_text("Queued top-level post")
    expect(p.locator("#feed article:not(.pending) img.custom-emoji")).to_have_count(2)
    p.click(".replies")
    expect(p.locator("#detail")).to_contain_text("Queued thread reply")
    p.click("[data-act=close-panel]")
    expect(p.locator("#connection")).not_to_be_visible()

    # The server commits the first send but its response never reaches the page.
    p.evaluate("""()=>{
      const real=window.api || api
      let dropped=false
      api=async (...args)=>{
        const r=await real(...args)
        if(args[0]==='send'&&!dropped) {
          dropped=true
          throw new TypeError('lost response')
        }
        return r
      }
    }""")
    send(p,"Exactly once")
    expect(p.locator("#feed")).to_contain_text("Exactly once")
    p.reload()
    wait_for("connected && deviceOptIn && !outbox.length && !draining")
    expect(p.locator("#connection")).not_to_be_visible()
    expect(p.get_by_text("Exactly once",exact=True)).to_have_count(1)
    other=Client(port, "other")
    assert len(other("find",kind="search",query="Exactly once"))==1

    # Files are binary blobs in IndexedDB. Queue one above the old limit
    # and reload offline before sending it to a private channel.
    member = p.evaluate("me")
    private = other("channel", name="studio", topic="", private=True, members=[member])["room"]
    other.send(private,"Confidential")
    p.locator("nav .room", has_text="studio").click()
    expect(p.locator("#feed")).to_contain_text("Confidential")
    wait_for(f"async()=>!!(await record(t=>t.get('room:{private}:0')))")
    context.set_offline(True)
    expect(p.locator("#connection")).to_contain_text("Offline")
    p.evaluate("""()=>attach(document.querySelector('#composer .compose'),
        new File([new Uint8Array(6*1024*1024)],'mix.bin'))""")
    send(p,"Rough mix")
    p.reload(wait_until="domcontentloaded")
    expect(p.locator("#connection")).to_contain_text("1 in outbox")
    context.set_offline(False)
    expect(p.locator("#feed a.file")).to_contain_text("mix.bin")
    uploaded = other("state", room=private)["feed"][-1]
    assert other("file",id=uploaded["id"]) == bytes(6*1024*1024)
    other("membership", room=private, person=member, add=False)
    expect(p.locator("#bar")).to_contain_text("general")
    wait_for(f"async()=>!(await record(t=>t.get('room:{private}:0')))")
    assert not p.evaluate(f"cached({private},null)")

    # A different account cannot replay or read a prior account's stored outbox.
    context.set_offline(True)
    expect(p.locator("#connection")).to_contain_text("Offline")
    send(p,"Do not send as another user")
    expect(p.locator("#connection")).to_contain_text("1 in outbox")
    context.clear_cookies()
    context.set_offline(False)
    p.reload()
    wait_for("typeof me==='number' && me>1 && connected")
    assert p.evaluate("storedAccount()") is None
    assert not other("find",kind="search",query="Do not send")
    assert not errors, errors
    print("Agent, Web Push, offline reload, reconnect, replay and identity checks passed")


if __name__=="__main__":
    with model_server() as env, tempfile.TemporaryDirectory() as folder, \
            serve(folder, False, agent_env=env) as port, sync_playwright() as pw:
        browser=pw.chromium.launch(executable_path=os.environ.get("CHROMIUM","/usr/bin/chromium"),args=["--no-sandbox"])
        exercise(browser,port)
        browser.close()
