"""Run with packaged calendar, basic-chat, llm-fake and a local platformd build."""

import base64
from datetime import datetime, timezone
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import secrets
import sys
import tempfile
import time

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
            time.sleep(0.2)
        raise AssertionError(app)

    source = launch("calendar")
    root = f"/app/{source}/"
    path = f"/api/instances/{source}"
    host = (
        next(i["route_host"] for i in request("/api/instances") if i["id"] == source)
        + f".localhost:{delegation.PORT}"
    )
    dev = request(path + "/devices", dict(label="Laptop"))
    assert request(path + "/devices") == [dict(id=dev["id"], label="Laptop")]
    prefix = "/_darude/client/"
    url = prefix + "home/calendar/client.ics"

    def dav(method, url, auth=dev, body=None, target=host, **headers):
        if auth:
            token = base64.b64encode((auth["username"] + ":" + auth["password"]).encode()).decode()
            headers["Authorization"] = "Basic " + token
        conn = HTTPConnection("127.0.0.1", delegation.PORT, timeout=10)
        conn.request(method, url, body, dict(headers, Host=target))
        response = conn.getresponse()
        result = response.read().decode()
        conn.close()
        return response.status, result, response.headers

    other = launch("calendar")
    other_host = next(i["route_host"] for i in request("/api/instances") if i["id"] == other)
    assert dav("PROPFIND", prefix, target=other_host + f".localhost:{delegation.PORT}")[0] == 401
    assert dav("PROPFIND", prefix, None)[0] == 401
    assert dav("PROPFIND", prefix, Origin="https://example.com")[0] == 403
    assert dav("PROPFIND", prefix)[0] == 207
    assert dav("OPTIONS", prefix)[2]["dav"] == "1, calendar-access"
    data = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:cal-sync\r\nDTSTAMP:20260101T000000Z\r\nDTSTART;VALUE=DATE:20260812\r\nDTEND;VALUE=DATE:20260814\r\nSUMMARY:Kayaking\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    status, response, _ = dav("PUT", url, body=data, **{"If-None-Match": "*"})
    assert status == 201, (status, response)
    result = dav("GET", url)
    assert "Kayaking" in result[1], result
    etag = result[2]["etag"]
    assert dav("PUT", url, body=data, **{"If-None-Match": "*"})[0] == 412
    assert dav("PUT", url, body=data.replace("Kayaking", "Camping"), **{"If-Match": etag})[0] == 204
    assert dav("DELETE", url, **{"If-Match": etag})[0] == 412
    if os.getenv("CALENDAR_CLIENT"):
        import caldav

        with caldav.DAVClient(
            url=delegation.BASE + prefix,
            username=dev["username"],
            password=dev["password"],
            headers={"Host": host},
            require_tls=False,
            timeout=10,
        ) as client:
            calendars = client.principal().calendars()
            assert len(calendars) == 1, calendars
            calendar = calendars[0]
            events = calendar.events()
            assert len(events) == 1 and "Camping" in events[0].data, events
            new = calendar.add_event(
                dtstart=datetime(2026, 8, 16, 12, tzinfo=timezone.utc),
                dtend=datetime(2026, 8, 16, 14, tzinfo=timezone.utc),
                summary="From a phone",
            )
            assert len(calendar.events()) == 2
            new.delete()
            assert len(calendar.events()) == 1
        print("Python CalDAV discovery, reading, creating and deleting passed")
    request(path + "/restart", {})
    assert dav("GET", url)[0] == 200
    assert dav("DELETE", url)[0] == 204
    request(path + "/devices/" + dev["id"], method="DELETE")
    assert dav("PROPFIND", prefix)[0] == 401
    print("Device auth, CalDAV conditional writes, restart and revocation passed")
    period = {"from": "2026-03-01", "to": "2026-04-01"}
    state = root + "state?from=2026-03-01&to=2026-04-01"
    me = request(state)["me"]
    request(
        root + "edit",
        dict(
            me=me,
            change=dict(
                op="save",
                id="private",
                version="",
                fields=dict(
                    title="Private appointment",
                    start="2026-03-07T09:00",
                    end="2026-03-07T10:00",
                    zone="America/New_York",
                    repeat="FREQ=DAILY;COUNT=3",
                ),
            ),
        ),
    )
    assert [e["start"][11:16] for e in request(state)["events"]] == ["14:00", "13:00", "13:00"]
    assert b"BEGIN:VTIMEZONE" in request(root + "calendar.ics", raw=True)
    chat = launch("basic-chat")
    model = launch("llm-fake")
    request(
        "/api/powerbox/offer", dict(target=chat, source=model, slot="llm", interface="llm.chat.v1")
    )
    agent = request("/api/service-accounts", dict(handle="tars", displayName="TARS"))[
        "serviceAccount"
    ]
    account = "/api/service-accounts/" + agent["id"]
    request(account + "/bind", dict(instanceId=chat))

    def tools():
        caps = request(f"/app/{chat}/api/tools")["caps"]
        return next((c for c in caps if c["interface"] in ("calendar.v1", "CalendarV1")), None)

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

    restricted = grant("busy")
    slots = call("busy", **period)
    assert "14:00" in slots and "Private" not in slots, slots
    assert "view" in call("events", **period).lower()
    revoke(restricted)
    view = grant("view")
    assert "Private appointment" in call("events", **period)
    assert "edit" in call("save", id="denied").lower()
    revoke(view)
    edit = grant("edit")
    result = call("save", id="holiday", title="Spring break", start="2026-03-11", end="2026-03-13")
    assert "holiday" in result, result
    assert "Spring break" in call("event", id="holiday")
    assert "changed" in call("remove", id="holiday", version="old").lower()
    assert "Spring break" in request(root + "calendar.ics", raw=True).decode()
    revoke(edit)
    print("Busy, view and edit API grants, stale edits and daily DST passed")

    def add(title, day, hour, color="iris", duration=1, repeat="", location=""):
        start = f"2026-08-{day:02d}"
        end = f"2026-08-{day+duration:02d}"
        if hour is not None:
            end = start + f"T{hour+duration:02d}:00"
            start += f"T{hour:02d}:00"
        event = dict(
            title=title,
            start=start,
            end=end,
            zone="UTC",
            color=color,
            repeat=repeat,
            location=location,
        )
        request(
            root + "edit",
            dict(me=me, change=dict(op="save", id=secrets.token_hex(8), version="", fields=event)),
        )

    add("Farmers market", 1, 9, "leaf", 2, "FREQ=WEEKLY;COUNT=5", "Riverfront")
    add("Studio sync", 3, 10, "iris", 1, "FREQ=WEEKLY;COUNT=5", "Video call")
    add("Trail run", 4, 7, "ocean", 1, "FREQ=WEEKLY;COUNT=4")
    add("Dentist", 6, 15, "rose")
    add("Book club", 6, 18, "plum", 2, "", "Atrium")
    add("Lake weekend", 7, None, "ocean", 3)
    add("Lunch with Liv", 11, 12, "sun", 1, "", "The Greenhouse")
    add("Garden design", 12, 11, "leaf", 2, "", "Community garden")
    add("Pick up bikes", 12, 16, "sun")
    add("Pottery class", 13, 17, "plum", 2, "FREQ=WEEKLY;COUNT=3", "Clay Studio")
    add("Movie night", 14, 19, "rose", 2)
    add("Brunch", 16, 11, "sun")
    add("School starts", 19, None, "leaf")
    add("Demo day", 21, 13, "iris", 2)
    add("Anniversary", 23, None, "rose")
    add("Train to Portland", 26, 11, "ocean", 2)
    add("Coast trip", 27, None, "leaf", 4)
    shots = os.getenv("CALENDAR_SHOTS")

    def shot(page, name):
        if shots:
            Path(shots).mkdir(exist_ok=True, parents=True)
            page.screenshot(path=Path(shots) / (name + ".png"))

    def button(page, label):
        return page.get_by_role("button", name=label, exact=True)

    with sync_playwright() as pw:
        browser = pw.chromium.launch(
            executable_path=os.getenv("CHROMIUM", "/usr/bin/chromium"), args=["--no-sandbox"]
        )
        errors = []

        def login(name, permission, width):
            creds = dict(handle=name.lower(), password=secrets.token_urlsafe(22))
            request("/api/users", dict(creds, displayName=name))
            page = browser.new_page(viewport=dict(width=width, height=840), timezone_id="UTC")
            page.on("pageerror", lambda e: errors.append(str(e)))
            page.set_default_timeout(6500)
            assert page.request.post(delegation.BASE + "/login", data=creds).ok
            share = request(path + "/share", dict(handle=creds["handle"], permissions=[permission]))
            page.clock.set_fixed_time(datetime(2026, 8, 12, 8, 25, tzinfo=timezone.utc))
            page.goto(delegation.BASE + root + "index.html")
            return page, share["capabilityId"]

        ada, _ = login("Ada", "edit", 1360)
        try:
            expect(ada.locator(".fc").get_by_text("Garden design")).to_be_visible()
            shot(ada, "month")
            button(ada, "Week").click()
            expect(ada.locator(".fc-timegrid-event").get_by_text("Garden design")).to_be_visible()
            shot(ada, "week")
            ada.locator(".fc-timegrid-event").get_by_text("Garden design").click()
            expect(ada.get_by_label("Start time")).to_have_value("11:00")
            shot(ada, "editor")
            button(ada, "Close").click()
            phone, _ = login("Sam", "edit", 390)
            expect(phone.locator(".fc-list").get_by_text("Farmers market").first).to_be_visible()
            expect(phone.locator(".fc-list-day[data-date='2026-08-12']")).to_be_in_viewport()
            shot(phone, "phone")
            assert phone.evaluate("document.documentElement.scrollWidth===innerWidth")
            button(phone, "New event").click()
            phone.get_by_label("Event title").fill("Birthday")
            phone.get_by_label("All day").check()
            phone.get_by_label("End date").fill("2026-08-13")
            shot(phone, "add")
            button(phone, "Save event").click()
            expect(ada.locator(".fc").get_by_text("Birthday").first).to_be_visible()
            ada.locator(".fc").get_by_text("Birthday").first.click()
            expect(ada.get_by_label("End date")).to_have_value("2026-08-13")
            ada.get_by_label("Event title").fill("Birthday party")
            button(ada, "Save changes").click()
            expect(phone.locator(".fc").get_by_text("Birthday party").first).to_be_visible()
            phone.locator(".fc").get_by_text("Birthday party").first.click()
            button(phone, "Delete event").click()
            button(phone, "Confirm delete").click()
            expect(ada.locator(".fc").get_by_text("Birthday party")).to_have_count(0)
            button(ada, "Sync & import").click()
            for expected in ("Imported 1 event.", "Imported 0 events."):
                ada.locator("input[type=file]").set_input_files(
                    dict(name="holiday.ics", mimeType="text/calendar", buffer=data.encode())
                )
                expect(ada.get_by_text(expected, exact=False)).to_be_visible()
            button(ada, "Close").click()
            print("Desktop, phone, live all-day editing and duplicate-safe ICS import passed")
            guest, cap = login("Cleo", "view", 880)
            expect(guest.get_by_text("View only")).to_be_visible()
            expect(button(guest, "New event")).to_have_count(0)
            viewer = guest.request.post(
                delegation.BASE + path + "/devices", data={"label": "Phone"}
            ).json()
            assert dav("GET", prefix + "home/calendar/holiday.ics", viewer)[0] == 200
            assert dav("PUT", url, viewer, body=data)[0] == 403
            assert dav("DELETE", prefix + "home/calendar/holiday.ics", viewer)[0] == 403
            request("/api/capabilities/" + cap + "/sever", {})
            assert dav("PROPFIND", prefix, viewer)[0] == 401
            shell = ada
            shell.set_default_timeout(5000)
            shell.goto(delegation.BASE + "/shell/")
            button(shell, "Manage calendar").first.click()
            button(shell, "Device passwords").click()
            shell.get_by_label("Device name").fill("Test device")
            button(shell, "Create password").click()
            expect(shell.get_by_label("Server URL")).to_have_value("http://" + host + prefix)
            expect(shell.get_by_label("Username", exact=True)).to_have_value("ada")
            button(shell, "Done").click()
            button(shell, "Revoke").click()
            expect(button(shell, "Revoke")).to_have_count(0)
            print("Shell device creation and revocation passed")
            assert not errors, errors
            print("Read-only device and live grant revocation passed")
        except Exception:
            print(ada.locator("body").inner_text()[:400], errors[:4])
            if "shell" not in locals():
                shot(ada, "failure")
            if "phone" in locals():
                shot(phone, "mobile-failure")
            raise
        finally:
            browser.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="darude-calendar-") as tmp:
        delegation.run(Path(tmp), check)
