"""Browser checks using real, isolated Relay sessions. Requires Playwright and Chromium."""
import os
import re
import sqlite3
from pathlib import Path
import tempfile
from playwright.sync_api import sync_playwright, expect
from server import Client, serve

def snapshot(page, name):
    if dest := os.environ.get("RELAY_SHOTS"):
        page.screenshot(path=str(Path(dest) / f"relay-{name}.png"))

def send(page, text, area="#composer"):
    page.locator(area+" textarea").fill(text)
    page.locator(area+" .send").click()
    expect(page.locator(area+" textarea")).to_have_value("")

def activity(browser, port):
    page = browser.new_page(viewport={"width":1200,"height":815})
    errors = []
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.set_default_timeout(6000)
    page.goto(f"http://127.0.0.1:{port}/")
    page.wait_for_selector("#composer textarea")
    me = page.evaluate("me")
    sam, kai = Client(port, "Sam"), Client(port, "Kai")
    sam("profile", name="Sam Lee", avatar=3)
    kai("profile", name="Kai Graham", avatar=5)
    activity_link = page.locator("nav [data-act=activity]")
    activity_link.click()
    expect(page.locator("#detail .empty")).to_be_visible()
    send(page, "Shall we take the lakeside trail this weekend?")
    items = page.locator("#detail .event")
    expect(items).to_have_count(1)
    root = int(items.first.get_attribute("data-id"))
    reply = sam.send(1, "Let's start at the north entrance.", parent=root)
    trail = sam.send(1, "The new trail map is up!")
    message = page.locator(f"#feed [data-msg='{trail}']")
    message.hover()
    message.locator("[data-act=react-menu]").click()
    page.locator(".emojis button").first.click()
    expect(items.first).to_contain_text("You reacted")
    expect(items.first).to_contain_text("Sam Lee")
    send(page, "I can bring the bikes.")
    kai("react", id=root, emoji="🙌")
    dm = kai("direct", person=me)["room"]
    kai.send(dm, "I'll bring snacks. Any requests?")
    handle = page.evaluate("person(me).mentionHandle")
    sam.send(2, f"@{handle} what time should we meet?")
    expect(items).to_have_count(7)
    expect(items.first).to_contain_text("mentioned you")
    expect(page.locator(".event.reaction .event-mark")).to_have_text(["🙌", "👍"])
    expect(page.locator(".event.reply")).to_contain_text("north entrance")
    snapshot(page,"activity")
    page.locator(".event.reply").click()
    expect(page.locator(f"#detail [data-msg='{reply}']")).to_be_visible()
    expect(page.locator("#reply textarea")).to_be_visible()
    activity_link.click()
    page.locator(".event.dm").click()
    expect(page.locator("#bar .title")).to_contain_text("Kai Graham")
    expect(page.locator("#feed")).to_contain_text("snacks")
    activity_link.click()
    private = sam("channel", name="plans", topic="", private=True, members=[me])["room"]
    sam.send(private, f"@{handle} private note")
    expect(items.first).to_contain_text("private note")
    sam("membership",room=private,person=me,add=False)
    expect(page.locator("#detail")).not_to_contain_text("private note")
    page.locator("[data-act=close-panel]").click()
    page.set_viewport_size({"width":375,"height":760})
    page.locator(".mobile").click()
    activity_link.click()
    expect(page.locator("nav")).to_be_hidden()
    expect(items).to_have_count(7)
    assert page.locator("#detail").evaluate("el=>el.scrollWidth<=el.clientWidth")
    snapshot(page,"activity-mobile")
    page.locator(".event.mention").click()
    expect(page.locator("aside")).to_be_hidden()
    expect(page.locator("#bar .title")).to_have_text("ideas")
    expect(page.locator("#feed mark")).to_have_text("@"+handle)
    expect(page.locator("#feed [data-act=later]")).to_have_count(0)
    # Jump to a match on an older activity page, then again with the
    # destination already visible on an older page of channel history.
    for i in range(62):
        sam.send(2, f"@{handle} update {i}")
    expect(page.locator("#feed")).to_contain_text("update 61")
    for _ in range(2):
        page.locator(".mobile").click()
        activity_link.click()
        expect(items.first).to_contain_text("update 61")
        page.locator("[data-act=older-activity]").click()
        expect(items.first).to_contain_text("update 11")
        page.locator("[data-act=newer-activity]").click()
        expect(items.first).to_contain_text("update 61")
        page.locator("[data-act=older-activity]").click()
        items.filter(has_text="what time should we meet?").click()
        expect(page.locator("aside")).to_be_hidden()
        expect(page.locator("#feed")).to_contain_text("what time should we meet?")
        expect(page.locator("#feed [data-act=later]")).to_be_visible()
    assert not errors, errors
    page.close()
    print("Live activity, private membership and message, reply and DM jumps passed")


def sidebar(browser, port):
    context = browser.new_context(viewport={"width":390, "height":820}, is_mobile=True, has_touch=True)
    page = context.new_page()
    page.set_default_timeout(4500)
    errors = []
    page.on("pageerror", lambda err: errors.append(str(err)))
    page.goto(f"http://127.0.0.1:{port}/")
    page.wait_for_selector(".welcome")
    other = Client(port, "Other")
    nav = page.locator("nav")
    session = page.context.new_cdp_session(page)

    def drag(x, y, dx, dy, cancel=False):
        for i in range(9):
            session.send("Input.dispatchTouchEvent", dict(type="touchMove" if i else "touchStart",
                touchPoints=[dict(x=x+dx*i/8, y=y+dy*i/8)]))
        session.send("Input.dispatchTouchEvent", dict(type="touchCancel" if cancel else "touchEnd",
                                                        touchPoints=[]))

    for gesture in [(24, 330, 12, -170), (24, 300, 22, 3), (140, 300, 220, 0)]:
        drag(*gesture)
        expect(nav).to_be_hidden()
    drag(20, 340, 195, -12, cancel=True)
    expect(nav).to_be_hidden()
    drag(24, 340, 197, -11)
    expect(nav).to_be_visible()
    expect(page.locator("main")).to_have_js_property("inert", True)
    nav.locator("[data-act=organize]").tap()
    page.locator(".add-section").tap()
    page.fill(".bucket input", "Projects")
    buckets=page.locator(".bucket")
    grip=page.locator(".placement[data-room='2'] .grip").bounding_box()
    target=buckets.first.locator(".placements").bounding_box()
    x,y=grip["x"]+14,grip["y"]+15
    drag(x,y,0,target["y"]+16-y)
    expect(buckets.first.locator(".channel-name")).to_have_text("ideas")
    page.locator("[aria-label='Move #random up']").tap()
    expect(buckets.last.locator(".channel-name")).to_have_text(["random","general"])
    snapshot(page,"channel-organizer")
    page.locator("form .primary").tap()
    expect(nav.locator(".room span")).to_have_text(["ideas","random","general"])
    projects=nav.locator(".fold", has_text="Projects")
    projects.tap()
    expect(projects).to_have_attribute("aria-expanded","false")
    expect(nav.locator(".room span")).to_have_text(["random","general"])
    other.send(2, "Historical record")
    expect(projects.locator("em")).to_have_text("1")
    snapshot(page,"channel-drawer")
    drag(240, 330, -200, 0)
    expect(nav).to_be_hidden()
    expect(page.locator("main")).to_have_js_property("inert", False)
    page.reload()
    page.wait_for_selector("#bar .title")
    page.locator(".mobile").tap()
    expect(projects).to_have_attribute("aria-expanded","false")
    projects.tap()
    expect(nav.locator(".room span")).to_have_text(["ideas","random","general"])
    assert other("state")["sidebar"]["revision"] == 0
    nav.locator(".room",has_text="ideas").tap()
    expect(page.locator("#feed")).to_contain_text("Historical record")
    page.fill("#composer textarea","Keep this draft")
    page.locator("#bar .title").tap()
    page.locator(".archive-action").tap()
    page.locator("form .primary").tap()
    expect(page.locator("#composer .readonly")).to_contain_text("Archived")
    expect(page.locator("#bar [data-act=call],#composer textarea")).to_have_count(0)
    snapshot(page,"archived-channel")
    page.locator(".mobile").tap()
    nav.locator(".room",has_text="general").tap()
    expect(page.locator("#bar")).to_contain_text("general")
    page.locator(".mobile").tap()
    expect(nav.locator(".room",has_text="ideas")).to_have_count(0)
    nav.locator("[data-act=archives]").tap()
    nav.locator(".room",has_text="ideas").tap()
    page.locator("#composer [data-act=archive]").tap()
    page.locator("form .primary").tap()
    expect(page.locator("#composer textarea")).to_have_value("Keep this draft")
    page.set_viewport_size({"width":1120,"height":800})
    expect(nav.locator(".room span")).to_have_text(["ideas","random","general"])
    # The same account gets the layout in a second tab and in its offline copy.
    second = page.context.new_page()
    second.goto(page.url)
    expect(second.locator(".fold",has_text="Projects")).to_be_attached()
    second.close()
    page.click("#bar [data-act=settings]")
    page.click("[data-act=offline]")
    expect(page.locator("[data-act=offline]")).to_have_text("Remove offline copies")
    page.wait_for_function("navigator.serviceWorker.controller !== null")
    page.context.set_offline(True)
    page.reload(wait_until="domcontentloaded")
    expect(page.locator("#connection")).to_contain_text("Offline")
    expect(projects).to_be_visible()
    expect(nav.locator(".room span")).to_have_text(["ideas","random","general"])
    page.context.set_offline(False)
    expect(page.locator("#connection")).to_be_hidden()
    nav.locator("[data-act=organize]").click()
    page.locator(".add-section").click()
    page.locator(".bucket input").first.fill("Reading")
    page.locator("[data-move=later]").first.press("Enter")
    expect(page.locator(".bucket input").first).to_have_value("Projects")
    page.locator("[data-move=remove]").last.click()
    page.locator("[data-move=remove]").click()
    page.locator("form .primary").click()
    expect(nav.locator(".room span")).to_have_text(["random","general","ideas"])
    assert not errors, errors
    context.close()
    print("Swipe navigation, personal sections, drag, unread counts and archive/restore passed")

def attachment_sources(browser, port):
    page = browser.new_page(viewport={"width":390, "height":800}, is_mobile=True, has_touch=True)
    page.set_default_timeout(4000)
    errors = []
    page.on("pageerror", lambda err: errors.append(str(err)))
    page.goto(f"http://127.0.0.1:{port}/")
    page.wait_for_selector(".welcome")

    def pick(label, accept=None, capture=None):
        with page.expect_file_chooser() as chooser:
            page.locator(".attachment-sources label", has_text=label).tap()
        control = chooser.value.element
        assert control.get_attribute("accept") == accept
        assert control.get_attribute("capture") == capture
        assert not chooser.value.is_multiple()
        return chooser.value

    page.locator("#composer textarea").fill("Photo draft")
    page.locator("#composer .attach").tap()
    snapshot(page, "attachment-sources")
    pick("Take photo", "image/*", "environment").set_files([])
    pick("Record video", "video/*", "environment").set_files([])
    icon = Path(__file__).resolve().parents[1] / "assets" / "icon-192.png"
    pick("Photos & videos", "image/*,video/*").set_files(str(icon))
    expect(page.locator("dialog")).not_to_be_visible()
    expect(page.locator("#composer .attachment")).to_contain_text(icon.name)
    expect(page.locator("#composer textarea")).to_have_value("Photo draft")
    page.locator("#composer .send").tap()
    expect(page.locator("#feed .preview img")).to_be_visible()
    page.locator("#feed .body").tap()
    page.locator("#feed [data-act=thread]").tap()
    page.locator("#reply .attach").tap()
    pick("Files").set_files(dict(name="notes.txt", mimeType="text/plain", buffer=b"notes"))
    expect(page.locator("#reply .attachment")).to_contain_text("notes.txt")
    expect(page.locator("#composer .attachment")).to_be_empty()
    page.locator("#reply .send").tap()
    expect(page.locator("#detail a.file")).to_contain_text("notes.txt")
    assert not errors, errors
    page.close()
    print("Touch attachment sources, photo uploads and file replies passed")

def link_players(browser, port):
    page = browser.new_page(viewport={"width": 1060, "height": 750})
    page.set_default_timeout(4000)
    requests, errors = [], []
    page.on("pageerror", lambda err: errors.append(str(err)))

    def external(route):
        requests.append(route.request.url)
        html = '<style>body{margin:0}video{width:100%;height:100%}</style><video controls></video>'
        if "platform.twitter.com" in route.request.url:
            html += """<script>parent.postMessage({"twttr.embed": {
                method:"twttr.private.resize", params:[{height:321}]
            }}, "*")</script>"""
        route.fulfill(content_type="text/html", body=html)

    # No requests to the real providers. Exercise CSP, frame navigation,
    # start times and provider restrictions using the real client.
    page.context.route(re.compile(r"^https://"), external)
    page.goto(f"http://127.0.0.1:{port}/")
    page.wait_for_selector(".welcome")
    for link in ("https://www.youtube.com.untrusted.example/watch?v=abcdefghijk",
                 "https://x.com/not_a_post", "https://youtu.be/too-short",
                 "`https://youtu.be/abcdefghijk`", "<https://youtu.be/abcdefghijk>"):
        send(page, link)
    expect(page.locator(".link-card, .link-player")).to_have_count(0)
    assert not requests, requests
    other = Client(port, "Other")
    videos = page.locator("#feed .media-embed.video")
    for i, (suffix, seconds) in enumerate([
        ("youtu.be/abcdefghijk?t=90", 90),
        ("www.youtube.com/watch?v=abcdefghijk&t=1m30s", 90),
        ("youtube.com/embed/abcdefghijk?start=90", 90),
        ("m.youtube.com/shorts/abcdefghijk#t=1:30", 90),
        ("youtube.com/live/abcdefghijk?si=drop&t=1h02m03s", 3723),
        ("youtu.be/abcdefghijk?t=-1", 0),
    ]):
        link = "https://" + suffix
        send(page, link)
        card = videos.nth(i)
        frame = card.locator("iframe")
        expect(frame).to_be_visible()
        expect(frame).to_have_attribute("loading", "lazy")
        expect(page.locator("dialog[open]")).to_have_count(0)
        if seconds:
            expect(card).to_contain_text("1:02:03" if seconds == 3723 else "1:30")
        expected = "https://www.youtube-nocookie.com/embed/abcdefghijk?playsinline=1"
        if seconds:
            expected += f"&start={seconds}"
        expect(frame).to_have_attribute("src", expected)
        expect(card.locator(".player-source")).to_have_attribute("href", link)
        video = card.frame_locator("iframe").locator("video")
        expect(video).to_be_visible()
        if i == 0:
            # Feed a local video stream to the framed player. Watch the
            # player itself through updates, beyond checking its URL.
            video.evaluate("""el => {
                const canvas = document.createElement('canvas')
                const ctx = canvas.getContext('2d')
                el.muted = true
                el.srcObject = canvas.captureStream(10)
                setInterval(() => ctx.fillRect(0, 0, 1, 1), 100)
                el.play()
            }""")
            expect(video).to_have_js_property("paused", False)
            other.send(1, "Keep playing")
            expect(page.locator("#feed")).to_contain_text("Keep playing")
            other("react", id=int(frame.get_attribute("data-id")), emoji="👍")
            expect(page.locator("#feed .react")).to_contain_text("👍")
            expect(video).to_have_js_property("paused", False)
        assert requests[i:] == [expected], requests
    expect(videos.first.frame_locator("iframe").locator("video")).to_have_js_property("paused", False)
    snapshot(page, "youtube-inline")
    page.set_viewport_size({"width":390, "height":760})
    for i, (domain, post_id) in enumerate((("twitter.com", "123"), ("x.com", "456"))):
        link = f"https://{domain}/team/status/{post_id}/video/1?s=20"
        send(page, link)
        card = page.locator("#feed .media-embed.post").nth(i)
        expect(card.frame_locator("iframe").locator("video")).to_be_visible()
        expect(card.locator("iframe")).to_have_css("height", "321px")
        expect(card.locator(".player-source")).to_have_attribute("href", link)
        assert requests[-1].startswith(f"https://platform.twitter.com/embed/Tweet.html?id={post_id}&dnt=true&")
        assert page.locator("#feed").evaluate("el => el.scrollWidth <= el.clientWidth")
        snapshot(page, "x-inline")
    assert len(requests) == 8, requests

    # Editing the URL changes the player. Deleting the post removes it.
    root = other.send(1, "https://youtu.be/abcdefghijk?t=75")
    post = page.locator(f"#feed article[data-msg='{root}']")
    expect(post.locator("iframe")).to_have_attribute("src", re.compile(r"start=75$"))
    other("edit", id=root, body="https://x.com/i/status/789")
    expect(post.locator("iframe")).to_have_attribute("src", re.compile("id=789&"))
    other("delete", id=root)
    expect(post).to_have_count(0)

    # Replies use the same inline renderer and survive a thread refresh.
    root = other.send(1, "Thread with a clip")
    post = page.locator(f"#feed article[data-msg='{root}']")
    post.hover()
    post.locator("[data-act=thread]").click()
    send(page, "https://youtu.be/abcdefghijk?t=2m", "#reply")
    clip = page.frame_locator("#detail iframe").locator("video")
    expect(clip).to_be_visible()
    clip.evaluate("el => el.dataset.session = 'thread'")
    other.send(1, "Another reply", parent=root)
    expect(page.locator("#detail")).to_contain_text("Another reply")
    expect(clip).to_have_attribute("data-session", "thread")
    page.click("[data-act=close-panel]")
    expect(page.locator("#detail iframe")).to_have_count(0)
    page.click(".mobile")
    page.locator("nav .room", has_text="ideas").click()
    expect(page.locator(".link-player")).to_have_count(0)
    assert not errors, errors
    page.close()
    print("Inline YouTube timestamps, X embeds and playback across updates passed")

def link_preview_controls(browser, directory, port):
    page = browser.new_page(viewport={"width": 1050, "height": 740})
    page.set_default_timeout(3500)
    page.goto(f"http://127.0.0.1:{port}/")
    page.wait_for_selector(".welcome")
    page.click("[data-act=channel]")
    page.fill("input[name=name]", "preview-review")
    page.check("input[name=private]")
    page.click("form .primary")
    expect(page.locator("#bar")).to_contain_text("preview-review")
    url = "https://article.example/story?part=1&lang=en"
    send(page, url)
    article = page.locator("#feed article")
    expect(article).to_contain_text(url)
    expect(article.locator(".link-card")).to_have_count(0)
    article.hover()
    article.locator("[data-act=actions]").click()
    page.click("[data-act=preview]")
    expect(page.locator("dialog p")).to_contain_text("article.example")
    page.click("form .primary")
    expect(page.locator("#error")).to_contain_text("No preview available")
    page.click("dialog [data-act=close]")

    # The Rust HTTPS test covers ingestion. Seed the saved card directly
    # to exercise display and removal without trusting an external site.
    title = "News & ideas <img src=/untrusted>"
    with sqlite3.connect(Path(directory) / "relay.sqlite3") as db:
        db.execute("INSERT INTO link_previews(message,title,description,thumbnail) "
                   "SELECT id,?,?,? FROM messages WHERE body=?",
                   (title, "Latest updates from the team.",
                    (Path(__file__).resolve().parents[1] / "assets/icon-192.png").read_bytes(), url))
    page.reload()
    card = article.locator(".link-card")
    expect(card).to_have_attribute("href", url)
    expect(card.locator("b")).to_have_text(title)
    expect(card.locator("img")).to_have_count(1)
    expect(card.locator("img")).to_have_js_property("naturalWidth", 192)
    snapshot(page, "preview")
    article.hover()
    article.locator("[data-act=actions]").click()
    page.click("[data-act=removePreview]")
    expect(card).to_have_count(0)
    expect(article).to_contain_text(url)
    page.close()
    print("Private preview confirmation, denied fetch, local thumbnail and removal passed")

def checks(browser, port):
    url = f"http://127.0.0.1:{port}"
    errors = []
    def client(width, height):
        p = browser.new_page(viewport={"width":width,"height":height}, has_touch=width<500, is_mobile=width<500)
        p.on("pageerror", lambda error: errors.append(str(error)))
        p.on("console", lambda msg: print(msg.text[:240]) if msg.type=="error" else None)
        p.set_default_timeout(3500)
        p.goto(url)
        p.wait_for_selector(".welcome")
        return p

    a = client(1310,820)
    a.evaluate("document.fonts.ready")
    snapshot(a,"welcome")
    a.locator("#account button").click()
    expect(a.locator("dialog .avatars svg.portrait")).to_have_count(8)
    a.locator("dialog .avatars label").nth(3).click()
    a.fill("input[name=name]","Mira Chen")
    a.locator("form .primary").click()
    expect(a.locator("#account")).to_contain_text("Mira Chen")
    expect(a.locator("#account svg.portrait")).to_be_visible()
    b = client(390,844)
    snapshot(b,"phone")
    b.click(".mobile")
    b.locator("#account button").click()
    b.fill("input[name=name]","Sam Rivera")
    b.locator("form .primary").click()
    expect(b.locator("#account")).to_contain_text("Sam Rivera")
    b.click("#scrim",position={"x":350,"y":350})
    a.locator("#composer textarea").fill("Keep this draft")
    a.click("[data-act=channel]")
    a.fill("input[name=name]","Design")
    a.fill("input[name=topic]","Work in progress")
    a.click("form .primary")
    expect(a.locator("#bar")).to_contain_text("design")
    b.click(".mobile")
    b.locator("nav .room",has_text="design").click()
    send(a,"Good morning! I’ve got a first pass at the **mobile layout**. Can you take a look before the review?")
    expect(b.locator("#feed")).to_contain_text("mobile layout")
    b.locator("article").first.tap()
    b.click("[data-act=react-menu]")
    b.locator(".emojis button").first.click()
    expect(a.locator(".react")).to_contain_text("1")
    a.locator("article").first.hover()
    a.click("[data-act=thread]")
    send(a,"I’m especially interested in the navigation.", "#reply")
    b.click(".replies")
    expect(b.locator("aside")).to_contain_text("navigation")
    send(b,"The new tabs make a huge difference!", "#reply")
    expect(a.locator("aside")).to_contain_text("huge difference")
    b.click("[data-act=close-panel]")
    send(b,"The spacing feels much better ✨")
    send(b,"What does it look like in dark mode?")
    with a.expect_file_chooser() as chooser:
        a.locator("#composer .attach").click()
    assert chooser.value.element.get_attribute("accept") is None
    chooser.value.set_files(str(Path(__file__).resolve().parents[1]/"assets"/"icon-192.png"))
    send(a,"Here's the latest app icon")
    expect(b.locator(".preview img")).to_be_visible()
    a.mouse.move(750,720)
    snapshot(a,"thread")
    snapshot(b,"messages")
    a.click("[data-act=close-panel]")
    a.locator("article").first.hover()
    a.locator("[data-act=save]").first.click()
    a.click("[data-act=saved]")
    expect(a.locator("aside")).to_contain_text("review")
    a.click("[data-act=close-panel]")
    a.locator("nav .room",has_text="general").click()
    expect(a.locator("#composer textarea")).to_have_value("Keep this draft")
    a.keyboard.press("Control+k")
    a.fill("#query","new tabs")
    a.click(".result")
    expect(a.locator("aside")).to_contain_text("huge difference")
    a.click("[data-act=close-panel]")
    a.locator(".brand button").click()
    a.locator("dialog .member").first.click()
    expect(a.locator("#bar")).to_contain_text("Sam Rivera")
    send(a,"Hey Sam, are you free for a quick sync?")
    b.click(".mobile")
    b.locator("nav .room",has_text="Mira Chen").click()
    expect(b.locator("#feed")).to_contain_text("quick sync")
    b.reload()
    expect(b.locator("#feed")).to_contain_text("quick sync")
    b.tap("article")
    b.tap("[data-act=actions]")
    b.tap("[data-act=pin]")
    expect(a.locator(".pin")).to_be_visible()
    a.locator("article").first.focus()
    a.keyboard.press("Tab")
    assert a.evaluate("document.activeElement.dataset.act") == "react-menu"
    a.click("[data-act=actions]")
    a.click("[data-act=edit]")
    a.fill("dialog textarea", "New plan, meet tomorrow?")
    a.click("form .primary")
    expect(b.locator("#feed")).to_contain_text("meet tomorrow")
    a.locator("article").first.hover()
    a.click("[data-act=actions]")
    a.click("[data-act=delete]")
    a.click("form .primary")
    expect(b.locator(".welcome")).to_be_visible()
    a.click("#account button")
    a.click("[data-act=theme]")
    a.click("form .primary")
    expect(a.locator("body")).to_have_class("dark")
    a.locator("nav .room",has_text="design").click()
    expect(a.locator("#feed")).to_contain_text("mobile layout")
    snapshot(a,"dark")
    c = client(1080,780)
    c.click("#account button")
    c.fill("input[name=name]", "Ari West")
    c.click("form .primary")
    expect(c.locator("#account")).to_contain_text("Ari West")
    b.click(".mobile")
    b.click(".brand button")
    b.click("dialog [data-act=group]")
    b.fill(".member-picker input[type=search]", "ari")
    b.locator(".choices label",has_text="Ari West").click()
    b.fill(".member-picker input[type=search]", "")
    b.locator(".choices label",has_text="Mira").click()
    snapshot(b,"group-picker")
    b.click("form .primary")
    expect(b.locator("#bar .title")).to_contain_text("Ari West")
    send(b, "Just us three")
    a.locator("nav .room",has_text="Ari West").click()
    expect(a.locator("#feed")).to_contain_text("Just us three")
    a.click("#bar .title")
    expect(a.locator("#detail .member")).to_have_count(3)
    expect(a.locator("#detail [data-act=add-member]")).to_have_count(0)
    a.click("[data-act=close-panel]")
    a.click("nav [data-act=channel]")
    a.fill("input[name=name]", "launch")
    a.check("input[name=private]")
    a.locator(".choices label",has_text="Sam Rivera").click()
    snapshot(a,"private-picker")
    a.click("form .primary")
    expect(a.locator("#bar .title")).to_contain_text("launch")
    send(a,"Internal plan")
    expect(c.locator("nav")).not_to_contain_text("launch")
    a.click("#bar .roster")
    expect(a.locator("#detail .member")).to_have_count(2)
    a.click("[data-act=add-member]")
    expect(a.locator("dialog")).to_contain_text("earlier messages")
    a.locator(".choices label",has_text="Ari West").click()
    a.click("form .primary")
    c.locator("nav .room",has_text="launch").click()
    expect(c.locator("#feed")).to_contain_text("Internal plan")
    c.click("#bar .roster")
    expect(c.locator("#detail [data-act=add-member]")).to_have_count(0)
    expect(c.locator("#detail [data-act=remove-member]")).to_have_count(1)
    snapshot(a,"private-members")
    a.click('[aria-label="Remove Ari West"]')
    a.click("form .primary")
    expect(c.locator("#bar")).to_contain_text("general")
    expect(c.locator("nav")).not_to_contain_text("launch")
    expect(c.locator("#feed")).not_to_contain_text("Internal plan")
    assert not errors, errors
    print("Browser checks passed")

def custom_emoji(browser, port):
    url = f"http://127.0.0.1:{port}/"
    errors = []
    desktop = browser.new_page(viewport={"width": 1150, "height": 780})
    phone = browser.new_page(viewport={"width": 390, "height": 844}, has_touch=True, is_mobile=True)
    for page in (desktop, phone):
        page.on("pageerror", lambda error: errors.append(str(error)))
        page.set_default_timeout(5000)
        page.goto(url)
        page.wait_for_selector("#composer textarea")
    icon = Path(__file__).resolve().parents[1] / "assets" / "icon-192.png"
    desktop.fill("#composer textarea", "Shipped! ")
    desktop.click("#composer [data-act=emoji]")
    desktop.click("[data-act=add-emoji]")
    desktop.set_input_files("dialog input[type=file]", str(icon))
    expect(desktop.locator("dialog [name=name]")).to_have_value("icon-192")
    desktop.fill("dialog [name=name]", "big_win")
    expect(desktop.locator(".emoji-sample img")).to_have_js_property("naturalWidth", 192)
    snapshot(desktop, "emoji-upload")
    desktop.click("dialog .primary")
    expect(desktop.locator("#composer textarea")).to_have_value("Shipped! :big_win: ")
    desktop.click("#composer .send")
    item = phone.locator("#feed article").last
    expect(item.locator("img.custom-emoji")).to_have_js_property("naturalWidth", 128)
    item.tap()
    item.locator(".actions [data-act=react-menu]").tap()
    snapshot(phone, "emoji-picker")
    phone.locator(".custom-grid button").first.tap()
    expect(desktop.locator(".react img.custom-emoji")).to_have_attribute("alt", ":big_win:")
    item.tap()
    item.locator(".actions [data-act=thread]").tap()
    phone.fill("#reply textarea", "Yes :big")
    phone.locator(".emoji-suggest button").tap()
    expect(phone.locator("#reply textarea")).to_have_value("Yes :big_win: ")
    phone.click("#reply .send")
    expect(phone.locator("#detail article")).to_have_count(2)
    expect(phone.locator("#detail article").last.locator(".body img.custom-emoji")).to_be_visible()
    desktop.fill("#composer textarea", "Another :win")
    desktop.press("#composer textarea", "Tab")
    expect(desktop.locator("#composer textarea")).to_have_value("Another :big_win: ")
    send(desktop, ":big_win: `:big_win:` https://example.org/:big_win: :unknown:")
    last = desktop.locator("#feed article").last
    expect(last.locator(".body img.custom-emoji")).to_have_count(1)
    expect(last.locator("code")).to_have_text(":big_win:")
    expect(last.locator("a")).to_have_attribute("href", "https://example.org/:big_win:")
    expect(last.locator(".body")).to_contain_text(":unknown:")
    desktop.click("#composer [data-act=emoji]")
    desktop.click(".custom-grid button")
    desktop.click("#composer .send")
    expect(desktop.locator("#feed .jumbo img")).to_have_css("width", "42px")
    desktop.click("#composer [data-act=emoji]")
    desktop.click("[data-act=manage-emoji]")
    desktop.click("[data-act=remove-emoji]")
    desktop.click("dialog .primary")
    expect(item.locator(".body")).to_contain_text(":big_win:")
    expect(phone.locator("#detail img.custom-emoji")).to_have_count(0)
    expect(desktop.locator(".react")).to_have_count(0)
    assert not errors, errors
    desktop.close()
    phone.close()
    print("Desktop and mobile custom emoji passed")


def mentions(browser, port):
    mira, sam, sana = [Client(port, name) for name in ("Mira", "Sam", "Sana")]
    for client, name in [(mira, "Mira Chen"), (sam, "Sam Rivera"), (sana, "Sana Lee")]:
        client("profile", name=name, avatar=client.me)
    root = mira.send(1, "Who can review the new layout?")
    mira("agents", add="model", handle="helper")
    url = f"http://127.0.0.1:{port}/"
    errors = []
    page = browser.new_page(viewport={"width":1150, "height":740})
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.goto(url)
    box = page.locator("#composer textarea")
    options = page.get_by_role("option")
    box.fill("@")
    expect(options).to_have_count(3)  # exclude me and the owner-only channel model
    box.press_sequentially("SA")
    expect(options).to_have_count(2)
    expect(options.first).to_have_attribute("aria-selected", "true")
    box.press("ArrowDown")
    expect(options.last).to_have_attribute("aria-selected", "true")
    expect(box).to_have_attribute("aria-activedescendant", options.last.get_attribute("id"))
    snapshot(page, "mentions")
    box.press("Enter")
    expect(box).to_have_value("@Sana_Lee ")
    expect(box).to_be_focused()
    expect(page.locator("#feed article")).to_have_count(1)
    box.press_sequentially("and @riv")
    box.press("Tab")
    expect(box).to_have_value("@Sana_Lee and @Sam_Rivera ")
    box.press("Enter")
    expect(page.locator("#feed mark")).to_have_text(["@Sana_Lee", "@Sam_Rivera"])
    for value in ("sam@example.org", "https://example.org/@sa", "Example `@sa", "@absent"):
        box.fill(value)
        expect(page.locator("#popup")).to_be_hidden()
    box.fill("Ask , please")
    box.evaluate("el=>el.setSelectionRange(4,4)")
    box.press_sequentially("@che")
    options.first.click()
    expect(box).to_have_value("Ask @Mira_Chen, please")
    box.fill("Hi @sa")
    box.press("Escape")
    expect(page.locator("#popup")).to_be_hidden()
    expect(box).to_have_value("Hi @sa")
    box.press("Shift+Enter")
    expect(box).to_have_value("Hi @sa\n")
    who = page.evaluate("me")
    private = mira("channel", name="plans", topic="", private=True, members=[sam.me, who])["room"]
    page.locator("nav .room", has_text="plans").click()
    page.get_by_placeholder("Message #plans").fill("@")
    expect(options).to_have_count(2)
    expect(options.last).to_contain_text("Sam Rivera")
    mira("membership", room=private, person=sam.me, add=False)
    expect(options).to_have_count(1)
    expect(options.first).to_contain_text("Mira Chen")
    dm = sana("direct", person=who)["room"]
    page.goto(url+f"#room/{dm}")
    page.get_by_placeholder("Message Sana Lee").fill("@")
    expect(options).to_have_count(1)
    expect(options.first).to_contain_text("Sana Lee")
    group = sam("group", members=[who, sana.me])["room"]
    page.goto(url+f"#room/{group}")
    page.get_by_placeholder("Message Sam Rivera, Sana Lee").fill("@")
    expect(options).to_have_count(2)
    expect(options.first).to_contain_text("Sam Rivera")
    expect(options.last).to_contain_text("Sana Lee")
    page.close()

    mira("agents", remove=mira("state")["agents"][0]["bot"])
    mira("agents", add="model", handle="helper", shared=True)
    phone = browser.new_page(viewport={"width":390, "height":670}, has_touch=True, is_mobile=True)
    phone.on("pageerror", lambda e: errors.append(str(e)))
    phone.goto(url+f"#room/1/{root}")
    reply = phone.locator("#reply textarea")
    reply.fill("@hel")
    expect(phone.get_by_role("option")).to_contain_text("Agent")
    reply.fill("Thanks @hel")
    expect(phone.locator("#popup")).to_be_hidden()
    reply.fill("Thanks @sa")
    snapshot(phone, "mentions-phone")
    phone.get_by_role("option", name=re.compile("Sam Rivera")).tap()
    expect(reply).to_be_focused()
    expect(reply).to_have_value("Thanks @Sam_Rivera ")
    expect(phone.locator("#composer textarea")).to_have_value("")
    phone.locator("#reply .send").tap()
    expect(phone.locator("#detail mark")).to_have_text("@Sam_Rivera")
    phone.close()
    assert not errors, errors
    print("Mention suggestions, room membership and touch replies passed")


def grain_avatars(browser, port):
    # Simulate Darude's state fields and its same-origin avatar endpoint.
    peer = Client(port, "Peer")
    message = peer.send(1, "Hello from another account")
    service = Client(port, "Service")
    reply = service.send(1, "Here are the results")
    page = browser.new_page()

    def grain(route):
        if route.request.post_data_json["op"] != "state":
            return route.continue_()
        response = route.fetch()
        data = response.json()
        data["local"] = False
        people = {p["id"]: p for p in data["people"]}
        people[data["me"]].update(name="Ada Lovelace", darudeId="user-42")
        people[peer.me].update(name="Grace Hopper", darudeId="user-75")
        people[service.me].update(name="Team Assistant", apiHandle="tars")
        route.fulfill(response=response, json=data)

    page.route("**/api", grain)
    endpoint = "/_darude/avatar/user-42.webp"
    image = Path(__file__).resolve().parents[1] / "assets" / "icon-192.png"
    page.route("**/_darude/avatar/*", lambda route: route.fulfill(path=image))
    page.route("**/_darude/avatar/by-handle/tars.webp", lambda route: route.fulfill(path=image))
    page.goto(f"http://127.0.0.1:{port}/")
    expect(page.locator("#account img.portrait")).to_have_js_property("naturalWidth", 192)
    partner = page.locator(f"#feed [data-msg='{message}'] img.portrait")
    expect(partner).to_have_attribute("src", "./_darude/avatar/user-75.webp")
    expect(page.locator("#bar [data-act=agents]")).to_have_count(0)
    response = page.locator(f"#feed [data-msg='{reply}']")
    expect(response.locator("img.portrait")).to_have_attribute("src", "./_darude/avatar/by-handle/tars.webp")
    expect(response.locator(".agent-badge")).to_have_text("Agent")
    page.fill("#composer textarea", "Ask @ass")
    page.press("#composer textarea", "Tab")
    expect(page.locator("#composer textarea")).to_have_value("Ask @tars ")
    page.fill("#composer textarea", "")
    page.click("#composer [data-act=mention]")
    page.click(f"#popup [data-act=insert][data-id='{service.me}']")
    expect(page.locator("#composer textarea")).to_have_value("@tars ")
    page.fill("#composer textarea", "")
    page.click("#account button")
    expect(page.locator("dialog img.portrait")).to_have_attribute("src", "." + endpoint)
    expect(page.locator("dialog .avatars")).to_have_count(0)
    page.keyboard.press("Escape")
    send(page, "Checking my profile photo")
    post = page.locator("#feed article", has_text="Checking my profile photo")
    expect(post.locator("img.portrait")).to_have_attribute("src", "." + endpoint)
    page.route("**" + endpoint, lambda route: route.abort())
    page.reload()
    expect(page.locator("#account .initials")).to_have_text("AL")
    expect(post.locator(".initials")).to_have_text("AL")
    expect(partner).to_have_js_property("naturalWidth", 192)
    page.click("#bar [data-act=settings]")
    page.click("[data-act=offline]")
    expect(page.locator("[data-act=offline]")).to_have_text("Remove offline copies")
    page.context.set_offline(True)
    page.reload(wait_until="domcontentloaded")
    expect(page.locator("#connection")).to_contain_text("Offline")
    expect(page.locator(f"#feed [data-msg='{message}'] .initials")).to_have_text("GH")
    expect(page.locator("img.portrait")).to_have_count(0)
    page.close()
    print("Darude avatars and initials passed")

if __name__=="__main__":
    with tempfile.TemporaryDirectory() as directory, serve(directory,False) as port, sync_playwright() as p:
        browser=p.chromium.launch(executable_path=os.environ.get("CHROMIUM","/usr/bin/chromium"),args=["--no-sandbox"])
        with tempfile.TemporaryDirectory() as tmp, serve(tmp, False) as fresh:
            activity(browser, fresh)
        checks(browser,port)
        grain_avatars(browser,port)
        with tempfile.TemporaryDirectory() as tmp, serve(tmp, False, agent_env={
                "RELAY_AGENT_URL": "http://127.0.0.1:0", "RELAY_AGENT_MODEL": "test"}) as fresh:
            mentions(browser, fresh)
        with tempfile.TemporaryDirectory() as tmp, serve(tmp, False) as fresh:
            custom_emoji(browser, fresh)
        with tempfile.TemporaryDirectory() as tmp, serve(tmp, False) as fresh:
            link_players(browser, fresh)
        with tempfile.TemporaryDirectory() as tmp, serve(tmp, False) as fresh:
            attachment_sources(browser, fresh)
        with tempfile.TemporaryDirectory() as tmp, serve(tmp, False) as fresh:
            sidebar(browser, fresh)
        with tempfile.TemporaryDirectory() as tmp, serve(tmp, False, agent_env={
                "RELAY_PREVIEW_PROXY": "http://127.0.0.1:0"}) as fresh:
            link_preview_controls(browser, tmp, fresh)
        browser.close()
