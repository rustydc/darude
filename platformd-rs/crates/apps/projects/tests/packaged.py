"""Run with packaged projects, basic-chat, llm-fake and a local platformd build."""
from datetime import date, timedelta
import json
import os
from pathlib import Path
import secrets
import sys
import tempfile
import time
import uuid

from playwright.sync_api import expect, sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "relay/tests"))
import delegation


def check(request, launched):
    packages = {p["app_id"]: p["id"] for p in request("/api/apps")}

    def launch(app):
        grain = request(f"/api/apps/{packages[app]}/launch", {"name": app})["instanceId"]
        launched.append(grain)
        for _ in range(100):
            if any(i["id"] == grain and i["status"] == "ready" for i in request("/api/instances")):
                return grain
            time.sleep(.2)
        raise AssertionError(app)

    source = launch("projects")
    project = "/app/" + source + "/"
    me = request(project + "state")["me"]

    def change(op, **kwargs):
        return request(project + "edit", dict(me=me, nonce=str(uuid.uuid4()), change=dict(op=op, **kwargs)))

    change("rename", list=0, current="My project", title="Home improvements")
    chat = launch("basic-chat")
    model = launch("llm-fake")
    request("/api/powerbox/offer", dict(target=chat, source=model, slot="llm", interface="llm.chat.v1"))
    agent = request("/api/service-accounts", dict(handle="tars", displayName="TARS"))["serviceAccount"]
    account = "/api/service-accounts/" + agent["id"]
    request(account + "/bind", dict(instanceId=chat))

    def tools():
        caps = request(f"/app/{chat}/api/tools")["caps"]
        return next((c for c in caps if c["interface"] in ("projects.v1", "ProjectsV1")), None)

    def grant(right):
        share = request(f"/api/instances/{source}/share", dict(handle="tars", permissions=[right]))
        assert share["delivered"] == 1 and not share["deliveryErrors"], share
        return share["capabilityId"]

    def revoke(cap):
        request(f"{account}/grants/{cap}", method="DELETE")
        assert tools() is None

    def call(method, **args):
        task = f"!tool {tools()['handle']}_{method} {json.dumps(args)}"
        run = dict(interface="subagent.v1", method="run", params=dict(task=task))
        return request(f"/api/grain/{chat}/invoke", run)["result"]["result"]

    view = grant("view")
    assert "Home improvements" in call("board")
    assert "edit" in call("addCard", title="Blocked", nonce="blocked").lower()
    assert not request(project+"state")["board"]["cards"]
    revoke(view)
    print("View-only tool access and revocation passed")

    edit = grant("edit")
    assert len(tools()["tools"]) == 14
    for _ in range(2):
        response = call("addCard", title="Refinish the front door", labels="Weekend, Outdoor", nonce="door")
    state = request(project+"state")
    assert len(state["board"]["cards"]) == 1, response
    card = state["board"]["cards"][0]
    tars = card["creator"]
    assert tars != me and state["editors"][tars] == "TARS"
    cid = card["id"]
    call("addStep", id=cid, text="Choose a stain", nonce="stain")
    call("comment", id=cid, text="I found the color samples.", nonce="color")
    detail = call("card", id=cid)
    assert "Choose a stain" in detail and "color samples" in detail, detail
    call("moveCard", id=cid, version=card["version"], listId=2)
    assert "Refinish" in call("cards", listId=2, label="Weekend")
    assert "changed" in call("editCard", id=cid, version=card["version"], field="title", value="Stale")
    assert "commented" in call("activity", after=0)
    print("Agent identity, retry, read, move, comment, step and version conflict passed")

    conversation = f"/app/{chat}/api/conversations/c1"
    args = dict(assignmentsOnly=True, notifyMe="cap://trigger_v1")
    task = ('Watch assignments\n!tool self_notify_notifyMe {"memo":"Projects wake","wake":"immediate"}\n'
            f'!tool {tools()["handle"]}_watch {json.dumps(args)}')
    reply = request(conversation + "/send", dict(content=task))["reply"]
    assert "cap://watch" in reply, reply

    def wakes():
        return [m["content"] for m in request(conversation)["messages"]
                if m["role"] == "user" and "[notification] Projects wake" in m["content"]]

    change("comment", id=cid, text="Unrelated update")
    time.sleep(1.5)
    assert not wakes()
    change("add", list=1, fields=dict(title="Compare tile quotes", assignee=tars, labels="Kitchen"))
    for _ in range(60):
        if wakes():
            break
        time.sleep(.2)
    events = wakes()
    assert len(events) == 1 and "projects.activity" in events[0] and "tile quotes" not in events[0], events
    revoke(edit)
    change("add", list=1, fields=dict(title="Review lighting options", assignee=tars, labels="Research"))
    time.sleep(2)
    assert wakes() == events
    print("Assignment-only wake and revoked subscription passed")
    saved = request(project + "state")["board"]
    for action, status in [("stop","stopped"), ("wake","ready")]:
        request(f"/api/instances/{source}/{action}", {})
        for _ in range(100):
            if any(i["id"] == source and i["status"] == status for i in request("/api/instances")):
                break
            time.sleep(.2)
        else:
            raise AssertionError(status)
    assert request(project + "state")["board"] == saved
    print("Board, assignments, activity and discussion persisted across restart")

    shots = os.getenv("PROJECTS_SHOTS")

    def shot(page, name):
        if shots:
            Path(shots).mkdir(exist_ok=True, parents=True)
            page.screenshot(path=Path(shots) / (name + ".png"))

    def button(page, name):
        return page.get_by_role("button", name=name, exact=True)

    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.getenv("CHROMIUM", "/usr/bin/chromium"),
                                     args=["--no-sandbox"])
        errors = []

        def login(name, permission):
            credentials = dict(handle=name.lower(), password=secrets.token_urlsafe(22))
            request("/api/users", dict(credentials, displayName=name))
            page = browser.new_page(viewport=dict(width=1230, height=832))
            page.on("pageerror", lambda e: errors.append(str(e)))
            page.set_default_timeout(7500)
            assert page.request.post(delegation.BASE + "/login", data=credentials).ok
            request("/api/instances/" + source + "/share",
                    dict(handle=credentials["handle"], permissions=[permission]))
            page.goto(delegation.BASE + project + "index.html")
            expect(page.get_by_role("heading", name="Home improvements")).to_be_visible()
            return page

        ada = login("Ada", "edit")
        sam = login("Sam", "edit")
        guest = login("Cleo", "view")
        api = delegation.BASE + project
        guest_id = guest.request.get(api+"state").json()["me"]
        assert guest.request.post(api+"edit", data=dict(me=guest_id,nonce=str(uuid.uuid4()),
            change=dict(op="addList", title="Blocked"))).status == 403
        expect(button(guest,"New card")).to_have_count(0)
        aid = ada.request.get(api+"state").json()["me"]
        sid = sam.request.get(api+"state").json()["me"]

        def add(title, group, tags, who, days=None):
            due = (date.today()+timedelta(days=days)).isoformat() if days is not None else ""
            return change("add",list=group,fields=dict(title=title,labels=tags,assignee=who,due=due))["result"]

        add("Schedule the electrician",1,"Kitchen, Call",aid,5)
        add("Hang the hallway prints",3,"Weekend",sid)
        add("Pick up paint swatches",3,"Supplies",aid)
        add("Replace garden hose",3,"Outdoor",sid)
        add("Patch and sand the pantry wall",2,"Kitchen",sid,2)
        try:
            title = "Build raised garden beds"
            button(ada,"New card").click()
            ada.get_by_role("textbox",name="Title",exact=True).fill(title)
            ada.get_by_label("Labels",exact=True).fill("Outdoor, Weekend")
            ada.get_by_label("Due date").fill((date.today()+timedelta(days=1)).isoformat())
            ada.get_by_label("Assigned to").select_option(aid)
            ada.get_by_role("textbox", name="Notes", exact=True).fill("Two cedar beds by the back fence. Leave room for a wheelbarrow.")
            button(ada,"Create card").click()
            expect(button(sam,title)).to_be_visible()
            expect(button(guest,title)).to_be_visible()
            button(sam,title).click()
            for step in ("Measure the space","Pick up cedar boards","Assemble the frames"):
                sam.get_by_placeholder("Add a step").fill(step)
                button(sam,"Add step").click()
                expect(sam.get_by_placeholder("Add a step")).to_have_value("")
            sam.get_by_role("checkbox", name="Measure the space").click()
            button(ada,title).click()
            expect(ada.get_by_role("checkbox", name="Measure the space")).to_be_checked()
            button(ada,"Edit").click()
            ada.get_by_role("textbox", name="Notes", exact=True).fill("Use cedar. Leave a path between the beds.")
            sam.get_by_placeholder("Write a comment").fill("I can pick up the boards on Saturday.")
            button(sam,"Post comment").click()
            expect(sam.get_by_text("I can pick up the boards on Saturday.")).to_be_visible()
            button(ada,"Save changes").click()
            expect(ada.get_by_text("I can pick up the boards on Saturday.")).to_be_visible()
            expect(sam.get_by_text("Use cedar. Leave a path between the beds.")).to_be_visible()
            shot(ada,"card")
            button(sam,"Edit").click()
            sam.get_by_role("textbox",name="Title",exact=True).fill("Other draft")
            ada.get_by_label("Move to list").select_option("2")
            expect(sam.get_by_text("Someone changed this card.")).to_be_visible()
            expect(button(sam,"Save changes")).to_be_disabled()
            button(sam,"View latest").click()
            button(sam,"Close").click()
            button(ada,"Close").click()
            expect(ada.locator(".column").nth(1).get_by_text(title)).to_be_visible()
            shot(ada,"board")
            print("Live updates, view-only access, concurrent comments and conflict handling passed")
            button(ada,title).drag_to(ada.locator(".column").first.locator(".card").first)
            expect(sam.locator(".column").first.get_by_text(title)).to_be_visible()
            button(sam,"Complete "+title).click()
            expect(button(ada,"Reopen "+title)).to_be_visible()
            button(ada,"Reopen "+title).click()
            button(ada,"Agenda").click()
            expect(button(ada,title)).to_be_visible()
            shot(ada,"agenda")
            button(ada,"Filter").click()
            ada.get_by_label("Assigned to").select_option(aid)
            button(ada,"Done").click()
            expect(button(ada,"Compare tile quotes")).to_have_count(0)
            button(ada,title).click()
            button(sam,title).click()
            button(sam,"Edit").click()
            draft = sam.get_by_role("textbox",name="Title",exact=True)
            draft.fill("My unsaved title")
            button(ada.get_by_role("dialog"),"Archive").click()
            expect(sam.get_by_text("This card was archived.",exact=False)).to_be_visible()
            expect(draft).to_have_value("My unsaved title")
            expect(button(sam,"Save changes")).to_be_disabled()
            button(ada.locator("nav"),"Archive").click()
            button(ada,title).click()
            button(ada,"Restore").click()
            expect(button(sam,"Keep my edited fields")).to_be_visible()
            button(sam,"Keep my edited fields").click()
            expect(draft).to_have_value("My unsaved title")
            expect(button(sam,"Save changes")).to_be_enabled()
            button(sam,"Close").click()
            button(ada,"Activity").click()
            expect(ada.locator(".event").first).to_contain_text("restored")
            expect(ada.locator(".event").last).to_contain_text("renamed")
            print("Drag, completion, filtering, archive, restore and activity passed")
            sam.set_viewport_size(dict(width=390,height=810))
            button(sam,"Board").click()
            sam.locator(".board").evaluate("el=>el.scrollLeft=0")
            expect(button(sam,title)).to_be_visible()
            assert sam.locator(".bar").evaluate("el=>el.scrollWidth<=el.clientWidth")
            shot(sam,"mobile")
            button(sam,title).click()
            sam.get_by_label("Move to list").select_option("2")
            expect(sam.get_by_label("Move to list")).to_have_value("2")
            shot(sam,"mobile-card")
            button(sam,"Close").click()
            button(sam,"Add list").click()
            sam.get_by_label("Name",exact=True).fill("Waiting for parts")
            button(sam.get_by_role("dialog"),"Add list").click()
            expect(sam.get_by_role("heading",name="Waiting for parts")).to_be_visible()
            assert not errors, errors
            print("Phone layout, mobile moves and custom lists passed")
        except Exception:
            print(ada.locator("body").inner_text()[:600],errors[:3])
            shot(ada,"failure")
            shot(sam,"second")
            raise
        finally:
            browser.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="darude-projects-") as tmp:
        delegation.run(Path(tmp), check)
