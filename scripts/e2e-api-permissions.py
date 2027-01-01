"""Exercise distinct grants for the same user through packaged CapsScript.

Requires capscript, basic-chat and llm-fake. Pass --grist to include a packaged
Grist and verify a rejected mixed batch leaves the document unchanged.
"""

import argparse
import json
import os
from pathlib import Path
import sys
import tempfile
import time

sys.path.insert(
    0, str(Path(__file__).resolve().parents[1] / "platformd-rs/crates/apps/relay/tests")
)
import delegation  # noqa: E402


def check(request, launched, include_grist):
    packages = {p["app_id"]: p["id"] for p in request("/api/apps")}

    def launch(app):
        grain = request(f"/api/apps/{packages[app]}/launch", {"name": app})["instanceId"]
        launched.append(grain)
        for _ in range(600 if app == "grist" else 100):
            if any(i["id"] == grain and i["status"] == "ready" for i in request("/api/instances")):
                return grain
            time.sleep(0.5)
        raise AssertionError(app)

    script = launch("capscript")
    api = f"/app/{script}/api/"

    def offer(grain, interface, label, *rights):
        request(
            "/api/powerbox/offer",
            dict(
                source=grain,
                target=script,
                slot="tools",
                label=label,
                interface=interface,
                rights=list(rights),
            ),
        )

    def run(code, denied=None):
        request(api + "file?name=main.py", code.encode(), "PUT", raw=True)
        response = request(api + "run", {})
        if denied:
            assert not response["ok"] and f"{denied} permission" in response["error"], response
            return
        assert response["ok"], response
        return response["result"]

    chat = launch("basic-chat")
    request(
        "/api/powerbox/offer",
        dict(source=launch("llm-fake"), target=chat, slot="llm", interface="llm.chat.v1"),
    )
    offer(chat, "subagent.v1", "viewer", "view")
    offer(chat, "subagent.v1", "runner", "run")
    offer(chat, "subagent.v1", "participant", "view", "run")
    run('await viewer.run(task="denied")', denied="run")
    conversation = run('r = await runner.run(task="first")\nr["conversationId"]')
    assert conversation
    resume = f'run(task="continue", conversationId="{conversation}")'
    run(f"await runner.{resume}", denied="view")
    assert run(f'r = await participant.{resume}\nr["conversationId"]') == conversation
    run(
        'v = await participant.attenuate(rights=["view"])\nawait v.run(task="denied")', denied="run"
    )
    run('await viewer.run(task="still denied")', denied="run")
    print("Agent Chat enforces view and run independently for one principal")

    if not include_grist:
        return
    grist = launch("grist")
    offer(grist, "grist.v1", "reader", "read")
    offer(grist, "grist.v1", "writer", "write")
    offer(grist, "grist.v1", "designer", "schema")
    offer(grist, "grist.v1", "both", "schema", "write")
    table = run('r = await reader.listTables()\nr["tables"][0]')
    run("await writer.listTables()", denied="read")
    row = dict(name="AddRecord", argsJson=json.dumps([table, None, {"A": "groceries"}]))
    column = dict(name="AddColumn", argsJson=json.dumps([table, "Store", {"type": "Text"}]))
    batch = f"applyActions(actions={[row,column]!r})"
    count = f'r = await reader.listRecords(table="{table}")\nstr(len(r["records"]))'
    before = int(run(count))
    run(f"await reader.{batch}", denied="write")
    run(f"await writer.{batch}", denied="schema")
    run(f"await designer.{batch}", denied="write")
    run(f'w = await both.attenuate(rights=["write"])\nawait w.{batch}', denied="schema")
    assert int(run(count)) == before
    run(f"await both.{batch}")
    assert int(run(count)) == before + 1
    record = {"fields": [{"key": "A", "valueJson": json.dumps("apples")}]}
    insert = f'addRecords(table="{table}", records={[record]!r})'
    run(f"await reader.{insert}", denied="write")
    run(f"await writer.{insert}")
    assert int(run(count)) == before + 2
    run(f'await writer.removeColumn(table="{table}", column="Store")', denied="schema")
    run(f'await designer.removeColumn(table="{table}", column="Store")')
    print("Grist enforces read, write and schema and checks the entire batch before applying it")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--grist", action="store_true")
    args = parser.parse_args()
    os.environ.setdefault("RUST_LOG", "info")
    with tempfile.TemporaryDirectory(prefix="darude-grants-") as tmp:
        delegation.run(Path(tmp), lambda request, launched: check(request, launched, args.grist))
