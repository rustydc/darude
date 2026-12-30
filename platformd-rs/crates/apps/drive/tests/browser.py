"""Exercise the packaged Shared Drive against a temporary, real platformd."""
import os
from pathlib import Path
import secrets
import sys
import tempfile
import time
from urllib.parse import urlencode
import uuid

from playwright.sync_api import expect, sync_playwright

# Reuse the platform process, setup token and per-test data directory harness.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "relay/tests"))
import delegation


def check(request, launched):
    package = next(p for p in request("/api/apps") if p["app_id"] == "drive")
    grain = request("/api/apps/" + package["id"] + "/launch", {"name": "Design team"})["instanceId"]
    launched.append(grain)
    for _ in range(100):
        if any(i["id"] == grain and i["status"] == "ready" for i in request("/api/instances")):
            break
        time.sleep(.2)
    else:
        raise AssertionError("Drive did not start")
    base = delegation.BASE + "/app/" + grain + "/"
    api = base + "api/"

    def share(name, write=False):
        endpoint = "/api/volumes/" + request("/api/volumes", dict(name=name))["id"]
        rights = ["read", "write"] if write else ["read"]
        grant = request(endpoint + "/share", dict(instanceId=grain, rights=rights))

        def put(path, body):
            request(endpoint + "/fs/file?" + urlencode(dict(path=path)), body, method="PUT")

        def revoke():
            request(endpoint + "/shares/" + grant["capabilityId"], method="DELETE")

        return put, revoke

    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=os.getenv("CHROMIUM", "/usr/bin/chromium"),
                                     args=["--no-sandbox"])
        errors = []

        def login(name, permission):
            credentials = dict(handle=name.lower(), password=secrets.token_urlsafe(22))
            request("/api/users", dict(credentials, displayName=name))
            page = browser.new_page(viewport=dict(width=1220, height=790))
            page.on("pageerror", lambda e: errors.append(str(e)))
            page.set_default_timeout(7000)
            assert page.request.post(delegation.BASE + "/login", data=credentials).ok
            request("/api/instances/" + grain + "/share",
                    dict(handle=credentials["handle"], permissions=[permission]))
            return page

        editor, viewer = login("Alice", "edit"), login("Sam", "view")

        def volumes(page):
            response = page.request.get(api + "volumes")
            assert response.ok, (response.status, response.text()[:200])
            return response.json()["volumes"]

        assert not volumes(editor)
        put, detach = share("Studio", True)
        archive, _ = share("Archive")
        archive("Print catalog.txt", b"Archived copy")
        put("Design brief.md", b"# Design brief\n\nA shared home for our new collection.")
        put("Launch plan.txt", b"June 24")
        put("Estimates.csv", b"Name,Cost")
        put("palette.html", b"<script>throw Error('unsafe')</script>")
        read, write = volumes(editor)
        assert write["write"] and not read["write"]
        assert not any(v["write"] for v in volumes(viewer))
        print("Live read and write grants found")

        def post(op, path, data=b"", page=editor, volume=write, **kwargs):
            return page.request.post(api + op, params=dict(id=volume["id"], path=path, **kwargs),
                                     data=data, headers={"Content-Type": "application/octet-stream"})

        def get(path, volume=write, headers=None):
            return viewer.request.get(api + "file", params=dict(id=volume["id"], path=path, inline=1),
                                      headers=headers)

        for op in ("mkdir", "rename", "remove", "upload"):
            assert post(op, "Launch plan.txt", page=viewer).status == 403
            assert post(op, "Print catalog.txt", volume=read).status == 403
        assert post("remove", "", recursive=1).status == 400
        assert post("mkdir", "../escape").status == 400
        assert get("palette.html").headers["content-disposition"].startswith("attachment")
        assert post("rename", "Launch plan.txt", to="Estimates.csv").status == 409
        assert get("Estimates.csv").body() == b"Name,Cost"
        for folder in ("Brand assets", "Photography", "Presentations"):
            assert post("mkdir", folder).ok
        print("Viewer and read-only writes denied. Rename collision protected.")
        path = "Brand assets/a #1 + é.bin"
        transfer = str(uuid.uuid4())
        chunk = b"abcd" * (1024 * 1024)
        assert post("upload", path, chunk, transfer=transfer, offset=0).ok
        assert post("upload", path, b"bad", transfer=transfer, offset=42).status >= 400
        assert post("upload", path, b"end", transfer=transfer, offset=len(chunk), last=1).ok
        assert get(path).body() == chunk + b"end"
        partial = get(path, headers={"Range": "bytes=-4"})
        assert partial.status == 206 and partial.body() == b"dend"
        assert get(path, headers={"Range": "bytes=7000000-"}).status == 416
        assert post("upload", path, b"oops", transfer=str(uuid.uuid4()), offset=0, last=1).status == 409
        assert get(path).body() == chunk + b"end"
        print("Multi-chunk upload, ranged download and collision checks passed")
        doc = browser.new_page()
        doc.set_content("""
            <style>
            body{margin:0;font:21px/1.5 sans-serif;color:#133b40}
            article{height:960px;padding:75px;break-before:page}
            header{color:#116e65;font-size:15px;font-weight:bold;letter-spacing:2px}
            h1{font-size:58px;letter-spacing:-2.5px;margin:32px 0 12px}
            h2{font-size:24px;margin-top:44px}
            p{color:#466067}
            section{display:flex;gap:14px}
            div{width:155px;height:110px;border-radius:12px}
            </style>
            <article><header>FIELDWORK &nbsp; / &nbsp; STUDIO NOTES &nbsp; 01</header>
            <h1>Coastal collection</h1><p>A guide to color and materials for the summer launch.</p>
            <h2>01 &nbsp; Color palette</h2>
            <section><div style="background:#176964"></div><div style="background:#8bbeb5"></div>
            <div style="background:#f6ce88"></div><div style="background:#df8866"></div></section>
            <p>Use deep teal for headlines, sea glass for surfaces and warm apricot for the finishing details.</p>
            <h2>02 &nbsp; Photography</h2><p>Frame natural textures in soft, indirect morning light.</p>
            </article><article><header>FIELDWORK &nbsp; / &nbsp; STUDIO NOTES &nbsp; 02</header>
            <h1>Materials</h1><p>Pair driftwood with unbleached linen.</p></article>""")
        put("Coastal collection.pdf", doc.pdf(print_background=True, format="A4"))
        doc.close()
        shots = os.getenv("DRIVE_SHOTS")

        def shot(page, name):
            if shots:
                Path(shots).mkdir(exist_ok=True, parents=True)
                page.screenshot(path=Path(shots) / (name + ".png"))

        def button(name, page=editor):
            return page.get_by_role("button", name=name, exact=True)

        editor.on("console",lambda m: print(m.type,m.text[:160]) if m.type in ("error","warning") else None)
        editor.on("pageerror",lambda m: print(str(m)[:200]))
        editor.goto(base+"index.html")
        try:
            expect(editor.locator(".volumeCard")).to_have_count(2)
            editor.wait_for_function("document.fonts.status === 'loaded'")
            shot(editor, "home")
            editor.locator(".volumeCard").filter(has_text="Studio").click()
            expect(editor.locator(".explorer").get_by_text("Design brief.md",exact=True)).to_be_visible()
            shot(editor, "desktop")
            pdf = editor.locator(".explorer").get_by_text("Coastal collection.pdf",exact=True)
            pdf.dblclick()
            expect(editor.locator(".page[data-page-number='1'] .textLayer")).to_contain_text("Coastal collection")
            shot(editor, "reader")
            button("Next page").click()
            expect(editor.get_by_label("Page",exact=True)).to_have_value("2")
            button("Zoom in").click()
            button("Fit width").click()
            button("Find in PDF").click()
            editor.get_by_label("Find text").fill("driftwood")
            expect(editor.locator(".findBar")).to_contain_text("1 of 1")
            expect(editor.locator(".textLayer .highlight").first).to_be_visible()
            button("Find in PDF").click()
            button("Fit page").click()
            button("Rotate clockwise").click()
            expect(editor.locator(".page").first).to_have_attribute("data-page-number","1")
            button("Close preview").click()
            print("PDF.js rendered a searchable multipage document")
            button("New folder").click()
            editor.get_by_label("Name", exact=True).fill("Reviews")
            button("Create").click()
            folder = editor.get_by_role("grid").get_by_text("Reviews", exact=True)
            expect(folder).to_be_visible()
            folder.dblclick()
            expect(editor.get_by_text("This folder is empty")).to_be_visible()
            editor.get_by_label("Choose files",exact=True).set_input_files(
                dict(name="Final notes.txt", mimeType="text/plain", buffer=b"Looks good!"))
            note = editor.locator(".explorer").get_by_text("Final notes.txt", exact=True)
            note.click()
            button("Star").click()
            button("Rename").click()
            editor.get_by_label("Name",exact=True).fill("Feedback.txt")
            editor.get_by_role("dialog").get_by_text("Rename", exact=True).last.click()
            editor.locator(".explorer").get_by_text("Feedback.txt",exact=True).click()
            button("Open").click()
            expect(editor.locator("pre")).to_have_text("Looks good!")
            button("Close preview").click()
            button("Starred").click()
            expect(editor.locator(".shortcut")).to_contain_text("Feedback.txt")
            button("Archive").click()
            editor.locator(".explorer").get_by_text("Print catalog.txt", exact=True).click()
            expect(button("Delete")).to_have_count(0)
            button("Copy").click()
            button("Copy here").click()
            expect(editor.get_by_text("Copied", exact=True)).to_be_visible()
            assert get("Print catalog.txt").body() == b"Archived copy"
            search = editor.get_by_label("Search all volumes")
            search.fill("catalog")
            search.press("Enter")
            expect(editor.locator(".shortcut")).to_have_count(2)
            print("Editor upload, rename, star, copy and search passed")
            viewer.set_viewport_size(dict(width=390, height=810))
            viewer.goto(base+"index.html")
            viewer.locator(".volumeCard").filter(has_text="Studio").click()
            expect(button("Upload",viewer)).to_have_count(0)
            expect(viewer.locator(".wx-cards .wx-item").first).to_be_visible()
            shot(viewer,"phone")
            viewer.locator(".wx-cards .wx-item").filter(has_text="Coastal collection.pdf").first.click()
            button("Open",viewer).click()
            expect(viewer.locator(".page[data-page-number='1'] .textLayer")).to_contain_text("Coastal collection")
            assert viewer.locator(".pdfControls").evaluate("(el)=>el.scrollWidth<=el.clientWidth")
            shot(viewer,"mobile-reader")
            print("Phone viewer controls and PDF passed")
        except Exception:
            print(editor.locator("body").inner_text()[:520], errors[:3])
            shot(editor,"failure")
            raise
        assert not errors, errors
        _, _ = share("Studio", True)
        assert len({v["id"] for v in volumes(editor)}) == 3
        detach()
        assert len(volumes(editor)) == 2
        assert get(path).status == 404 and post("mkdir", "stale").status == 404
        assert get("Print catalog.txt", read).body() == b"Archived copy"
        print("Revocation cannot redirect stale requests to a namesake")
        browser.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="darude-drive-") as tmp:
        delegation.run(Path(tmp), check)
