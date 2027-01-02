"""Playwright setup and callback on a real grain origin. No Google traffic."""
import os
from pathlib import Path
import secrets
import shutil
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.parse import parse_qs, urlparse

from playwright.sync_api import expect, sync_playwright

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "relay/tests"))
import delegation  # noqa: E402


def check(request, launched):
    package = next(p["id"] for p in request("/api/apps") if p["app_id"] == "google-bridge")
    base = f"http://localhost:{delegation.PORT}"
    user = dict(handle="owner", password=secrets.token_urlsafe(24))
    request("/api/users", dict(user, displayName="Owner"))
    with sync_playwright() as pw:
        browser = pw.chromium.launch(executable_path=shutil.which("chromium"))
        page = browser.new_page(viewport={"width": 1080, "height": 900})
        page.set_default_timeout(7000)
        errors = []
        page.on("pageerror", lambda err: errors.append(str(err)))
        assert page.request.post(base + "/login", data=user).ok
        response = page.request.post(f"{base}/api/apps/{package}/launch", data=dict(name="Household"))
        assert response.ok, response.status
        grain = response.json()["instanceId"]
        launched.append(grain)
        for _ in range(100):
            rows = page.request.get(base + "/api/instances").json()
            row = next(g for g in rows if g["id"] == grain)
            if row["status"] == "ready":
                break
            time.sleep(.2)
        else:
            raise AssertionError("Bridge not ready")
        origin = f"http://{row['route_host']}.localhost:{delegation.PORT}"
        page.goto(origin + "/")
        expect(page.get_by_text("OAuth client", exact=True)).to_be_visible()

        def capture(name, width):
            page.set_viewport_size({"width": width, "height": 870})
            assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), name
            if path := os.environ.get("GOOGLE_SCREENSHOTS"):
                page.screenshot(path=Path(path) / f"google-{name}-{width}.png", full_page=True)

        capture("setup", 390)
        capture("setup", 1080)
        page.get_by_label("Client ID", exact=True).fill("demo.apps.googleusercontent.com")
        page.get_by_label("Client secret", exact=True).fill("fake")
        page.get_by_label("Drive permissions").select_option("write")
        expect(page.get_by_text("Drive uploads require", exact=False)).to_be_visible()
        page.get_by_text("Continue to Google").click()
        auth = page.get_by_role("link", name="Sign in with Google").get_attribute("href")
        assert urlparse(auth).hostname == "accounts.google.com"
        query = parse_qs(urlparse(auth).query)
        assert query["redirect_uri"] == [base + "/oauth/callback"]
        assert "secret" not in auth and "fake" not in auth
        callback = "/oauth/callback?error=access_denied&state=" + query["state"][0]
        # The authenticated bootstrap user did not initiate this login.
        try:
            request(callback, raw=True)
            raise AssertionError("A different Darude account accepted the callback")
        except HTTPError as error:
            assert error.code == 400
        res = page.request.get(base + callback)
        assert res.ok, res.status
        expect(page.get_by_text("Google sign-in was declined", exact=False)).to_be_visible(timeout=9000)
        # A recipient of a read grant can use its API but never the owner UI.
        share = page.request.post(f"{base}/api/instances/{grain}/share",
                                  data={"handle": "tester", "permissions": ["calendar-read"]})
        assert share.ok, share.status
        try:
            request(f"/app/{grain}/_oauth/config", {}, headers={"X-OAuth-Flow": "1"})
            raise AssertionError("A reader opened account settings")
        except HTTPError as error:
            assert error.code == 403
        # Dashboard fixtures only, with no account credentials.
        info = dict(account="alex@example.test", connected=True, modes=dict(
            calendar="write", drive="read", sheets="write"),
            calendar=dict(name="Family", id="family@example.test"),
            drive=dict(name="Household documents", id="Household12345"),
            sheets=dict(name="Household budget", id="Budget6789"))
        page.route("**/_oauth/config", lambda route: route.fulfill(json=info))
        page.reload()
        expect(page.get_by_text("Connected resources")).to_be_visible()
        for width in (320, 390, 1080):
            capture("connections", width)
        assert not errors, errors
        print("Real subdomain setup, OAuth denial, desktop and phone layouts passed")
        browser.close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="google-ui-") as temp:
        delegation.run(Path(temp), check)
