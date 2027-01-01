"""Packaged object capabilities. Build platformd, the four providers, CapsScript, Basic Chat and llm-fake."""

from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import sys
import tempfile
import time

sys.path.insert(
    0, str(Path(__file__).resolve().parents[1] / "platformd-rs/crates/apps/relay/tests")
)
import delegation  # noqa: E402


def check(request, launched):
    packages = {p["app_id"]: p["id"] for p in request("/api/apps")}

    def launch(app):
        grain = request(f"/api/apps/{packages[app]}/launch", {"name": app})["instanceId"]
        launched.append(grain)
        for _ in range(100):
            if any(i["id"] == grain and i["status"] == "ready" for i in request("/api/instances")):
                return grain
            time.sleep(0.2)
        raise AssertionError(app)

    script = launch("capscript")
    api = f"/app/{script}/api/"
    providers = {}

    def offer(name, label, right, interface=None):
        if name not in providers:
            providers[name] = launch(name)
        request(
            "/api/powerbox/offer",
            dict(
                source=providers[name],
                target=script,
                slot="tools",
                label=label,
                interface=interface or name + ".v1",
                rights=[right],
            ),
        )

    for name in ("jot", "calendar", "projects", "relay"):
        offer(name, name, "edit")
    offer("calendar", "free", "busy")
    offer("jot", "view", "view")
    offer("llm-fake", "llm", "complete", "llm.chat.v1")

    def run(code, expected=None, error=None):
        request(api + "file?name=main.py", code.encode(), "PUT", raw=True)
        r = request(api + "run", {})
        if error:
            assert not r["ok"] and error.lower() in r["error"].lower(), r
        else:
            assert r["ok"], r
            if expected is not None:
                assert r["result"] == expected, r
        return r["result"]

    section = run('s = await jot.addSection(text="Market")\ns["id"]')
    item = run(f"""s = await jot.openSection(sectionId="{section}", writable=True)
a = await s.appender()
await a.append(text="Beans")
r = await s.read()
r["items"][0]["id"]""")
    run(
        f"""i = await jot.openItem(id="{item}", writable=True)
await i.setChecked(checked=True)
a = await jot.appender(sectionId="{section}")
await a.append(text="Beans")
x = await i.read()
str(x["checked"])""",
        "True",
    )
    run(f's = await view.openSection(sectionId="{section}",writable=True)', error="insufficient")
    run(
        f's = await jot.openSection(sectionId="{section}")\na = await s.appender()',
        error="insufficient",
    )
    run(
        f"""s = await jot.openSection(sectionId="{section}",writable=True)
i = await s.openItem(id="{item}", writable=True)
await jot.moveItem(id="{item}", sectionId="")
x = await i.read()""",
        error="unavailable",
    )
    run(f'i = await jot.openItem(id="{item}")\nx = await i.read()\nx["text"]', "Beans")
    print(
        "Jot section containment, add-only duplicates, read-only rights and direct item access passed"
    )

    # Exercise the actual LLM tool loop. A single scripted turn opens
    # a scoped item, then calls a method learned from the returned schema.
    chat = launch("basic-chat")
    request(
        "/api/powerbox/offer",
        dict(target=chat, source=providers["llm-fake"], slot="llm", interface="llm.chat.v1"),
    )
    request(
        "/api/powerbox/offer",
        dict(
            target=chat,
            source=providers["jot"],
            slot="tools",
            interface="jot.v1",
            label="shopping",
            rights=["view"],
        ),
    )
    task = f'!tool shopping_openItem {{"id":"{item}"}}\n!tool itemcap_read {{}}'
    call = dict(interface="subagent.v1", method="run", params=dict(task=task))
    result = request(f"/api/grain/{chat}/invoke", call)["result"]
    assert "cap://" in result["result"] and "Beans" in result["result"], result
    print("Agent Chat called the item tool returned by Jot")

    run(
        """a = await calendar.creator()
e = await a.create(title="Private",start="2026-08-01",end="2026-08-02")
b = await free.availability()
s = await b.busy(**{"from":"2026-08-01","to":"2026-08-03"})
str(len(s["spans"])) + "/" + str("Private" in str(s))""",
        "1/False",
    )
    run("c = await free.creator()", error="edit")
    run('e = await free.openEvent(id="missing")', error="access")
    run(
        """r = await calendar.save(id="test",title="First",start="2026-08-02",end="2026-08-03")
e = await calendar.openEvent(id="test",writable=True)
x = await e.read()
await e.remove(version=x["version"])
await calendar.save(id="test",title="Second",start="2026-08-02",end="2026-08-03")
x = await e.read()""",
        error="unavailable",
    )
    run(
        """e = await calendar.openEvent(id="test")
v = await e.read()
await e.remove(version=v["version"])""",
        error="read-only",
    )
    run(
        """e = await calendar.openEvent(id="test",writable=True)
v = await e.read()
await e.update(version=v["version"],title="Second",start="2026-08-02",end="2026-08-04")
now = await e.read()
now["end"]""",
        "2026-08-04",
    )
    print("Calendar redaction, creation and deleted event handle invalidation passed")

    card = run("""l = await projects.openList(listId=1,writable=True)
a = await l.cardCreator()
x = await a.create(title="Fix tap",nonce="one")
c = await l.openCard(id=x["id"],writable=True)
k = await c.checklist(writable=True)
step = await k.add(text="Buy washer",nonce="two")
await k.set(stepId=step["stepId"],checked=True)
str(x["id"])""")
    run(
        f"""l = await projects.openList(listId=1,writable=True)
c = await l.openCard(id={card},writable=True)
k = await c.checklist(writable=True)
d = await c.read()
await projects.moveCard(id={card},version=d["card"]["version"],listId=2)
await k.read()""",
        error="unavailable",
    )
    run(
        f"""c = await projects.openCard(id={card})
k = await c.checklist()
d = await k.read()
str(d["steps"][0]["checked"])""",
        "True",
    )
    run(
        f"c = await projects.openCard(id={card})\nk = await c.checklist(writable=True)",
        error="edit",
    )
    print("Projects nested checklists, active list boundaries and attenuation passed")

    top = run("""p = await relay.poster(roomId=1)
r = await p.post(text="Start",nonce="root")
str(r["messageId"])""")
    run(
        f"""room = await relay.openRoom(roomId=1,writable=True)
t = await room.openThread(threadId={top},writable=True)
p = await t.poster()
r = await p.post(text="Reply",nonce="reply")
m = await t.openMessage(messageId=r["messageId"])
d = await m.read()
h = await t.history()
d["text"] + "/" + str(len(h["messages"]))""",
        "Reply/2",
    )
    run("r = await relay.openRoom(roomId=1)\np = await r.poster()", error="read-only")
    print("Relay fixed destinations, threads and message reads passed")

    # Use the local fake model as a pause, so the script can use the very
    # same four handles again after all four provider processes are gone.
    code = f"""i = await jot.openItem(id="{item}",writable=True)
c = await projects.openCard(id={card})
e = await calendar.openEvent(id="test")
r = await relay.openRoom(roomId=1)
m = await r.openMessage(messageId={top})
d = await m.describe()
_ = await llm.chat(messages=[{{"role":"user","parts":[{{"text":"delay:7000 pause"}}]}}])
await i.rename(currentText="Beans",text="Peas")
x = await i.read()
y = await c.read()
z = await e.read()
w = await m.read()
x["text"]+"/"+y["card"]["title"]+"/"+z["title"]+"/"+w["text"]+"/"+str(d["desc"]["interface"]!="relay.v1")"""

    def issued(name):
        return {
            c["id"]: c
            for c in request("/api/capabilities")
            if c["object_id"] == providers[name] and c["subject_id"] == script and not c["severed"]
        }

    def wait_for_handles(done, name, before, count):
        for _ in range(100):
            if done.done():
                done.result()
                raise AssertionError("script returned before the provider was stopped")
            created = issued(name).keys() - before.keys()
            if len(created) >= count:
                # The membrane asks for a recreation key asynchronously.
                time.sleep(0.4)
                return
            time.sleep(0.05)
        raise AssertionError(f"{name} did not issue {count} handles")

    with ThreadPoolExecutor() as pool:
        before = issued("relay")
        done = pool.submit(run, code, "Peas/Fix tap/Second/Start/True")
        wait_for_handles(done, "relay", before, 2)
        for name in ("relay", "calendar", "projects", "jot"):
            request(f"/api/instances/{providers[name]}/stop", {})
        for _ in range(60):
            stopped = {i["id"] for i in request("/api/instances") if i["status"] == "stopped"}
            if all(providers[n] in stopped for n in ("relay", "calendar", "projects", "jot")):
                break
            time.sleep(0.05)
        else:
            raise AssertionError("providers did not stop")
        done.result()
    print("All four handles survived provider restarts and retained their object interfaces")

    before = issued("projects")
    root = next(c["id"] for c in before.values() if c["parent_id"] not in before)
    code = f"""c = await projects.openCard(id={card})
k = await c.checklist()
_ = await llm.chat(messages=[{{"role":"user","parts":[{{"text":"delay:3000 pause"}}]}}])
await k.read()"""
    with ThreadPoolExecutor() as pool:
        done = pool.submit(run, code, error="revoked")
        wait_for_handles(done, "projects", before, 2)
        request(f"/api/capabilities/{root}/sever", {})
        done.result()
    print("Severing the root stopped a live grandchild")

    # The second script has no Jot grant. Only the deployed function can
    # reach the chosen item. Stop the function host as well as Jot so
    # materializing the closure must exercise save + Self.restore.
    source = f'''async def make_reader() -> callable:
    item = await jot.openItem(id="{item}")
    async def read() -> str:
        """Read just the selected shopping item."""
        d = await item.read()
        return d["text"]
    return capability(read)
'''
    request(api + "file?name=main.py", source.encode(), "PUT", raw=True)
    interface = request(api + "deploy", {})["ifaceName"]
    providers["library"] = script
    script = launch("capscript")
    api = f"/app/{script}/api/"
    offer("library", "library", "call", interface)
    offer("llm-fake", "llm", "complete", "llm.chat.v1")
    assert not issued("jot")
    before = issued("library")
    with ThreadPoolExecutor() as pool:
        done = pool.submit(
            run,
            """reader = await library.make_reader()
a = await reader.read()
_ = await llm.chat(messages=[{"role":"user","parts":[{"text":"delay:5000 pause"}]}])
b = await reader.read()
a["result"]+"/"+b["result"]""",
            "Peas/Peas",
        )
        wait_for_handles(done, "library", before, 1)
        for name in ("library", "jot"):
            request(f"/api/instances/{providers[name]}/stop", {})
        done.result()
    print("A separate script restored a closure over a saved item without receiving the Jot root")


if __name__ == "__main__":
    os.environ.setdefault("RUST_LOG", "info")
    with tempfile.TemporaryDirectory(prefix="darude-objects-") as temp:
        delegation.run(Path(temp), check)
