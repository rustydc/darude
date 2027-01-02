"""Run with Python Playwright and Chromium. No network or provider required.

The browser uses the packaged JS, styles and Markdown libraries. The local
fixture controls stream timing, including a reply that ends after switching.
"""
import json
import shutil
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from playwright.sync_api import expect, sync_playwright

ASSETS = Path(__file__).resolve().parents[1] / "assets"
BASE = "https://chat.test"
NOW = 1780838400000


def message(role, text, offset=0):
    row = dict(role=role, content=text, createdAt=NOW + offset * 60000)
    if role == "user":
        row.update(author="Alex Morgan", authorId="alex")
    else:
        row.update(model="Sonnet", durationMs=3512)
    return row


def check(browser, capture=lambda page, name: None):
    page = browser.new_page(viewport={"width": 1160, "height": 850}, timezone_id="UTC")
    page.set_default_timeout(4500)
    failures, actions = [], []
    tasks = []

    def snapshot(name):
        overflow = page.evaluate("""() => [...document.querySelectorAll(
          'body, header, footer, #log, #messages, .mbody, .tools, .toolcall, .toolcall summary, dialog[open], .scroll'
        )].filter(el => el.scrollWidth > el.clientWidth + 1).map(el => el.id || el.className)""")
        assert not overflow, (name, overflow)
        capture(page, name)

    page.on("pageerror", lambda error: failures.append(str(error)))
    me = dict(displayName="Alex Morgan", username="alex", userId="alex", permissions=["edit", "view", "run"],
              actsAs="tars", actsAsName="TARS")
    models = dict(models=[dict(id="a", displayName="Sonnet", provider="Anthropic"),
                          dict(id="b", displayName="GPT-4.1", provider="OpenAI")],
                  selected="a", recents=["a"], connected=True)
    settings = dict(personality="Keep answers concise and ask before changing shared plans.", maxSteps=0, reviewTools=False)
    tools = [dict(label="Family recipes", interface="mealie.v1", tools=[
        dict(name="search_recipes", description="Find recipes by ingredient, tag or name."),
        dict(name="get_recipe", description="Look up ingredients and instructions for a recipe.")]),
        dict(label="Family board", interface="memos.v1", tools=[
            dict(name="list_notes", description="Read notes on the family board."),
            dict(name="create_note", description="Add a new note to the board.")])]
    answer = ("I found three dinners that take **30 minutes or less**. They share ingredients, "
              "so you can use up the cilantro and limes.\n\n"
              "| Day | Dinner | Prep + cook |\n| --- | --- | --- |\n"
              "| Monday | Black bean tacos | 20 min |\n| Tuesday | Lime chicken bowls | 30 min |\n"
              "| Wednesday | Corn & avocado salad | 15 min |\n\n"
              "Want me to put the shopping list on the family board?")
    first = dict(id="c3", title="Weeknight dinner plan", messages=[
        message("user", "Check our family recipes for three quick dinners this week."),
        message("assistant", answer, 1)],
        steps=[dict(messageIdx=1, kind="toolResult", toolName="family_recipes_searchRecipes",
                    toolLabel="Family recipes", durationMs=612, toolArgs='{"maxMinutes":30}', content='{"matches":3}'),
               dict(messageIdx=1, kind="modelTurn", content=answer)])
    long = dict(id="c2", title="Garden projects", messages=[
        message("user", f"Garden note {i} · Update on the vegetable beds", i)
        for i in range(75)])
    chats = [first, long, dict(id="c1", title="Travel ideas", messages=[])]
    for i, chat in enumerate(chats):
        chat.update(createdAt=NOW - i * 86400000, updatedAt=NOW - i * 86400000)
    # A controllable EventSource and send stream. A "done" can arrive
    # without EOF when the upstream model keeps its stream sink open.
    page.add_init_script("""
      Object.defineProperty(navigator, 'clipboard', {value: {
        writeText: async text => {window.copied = text},
        write: async items => {window.copied = await (await items[0].getType('text/plain')).text()},
      }});
      window.EventSource = class extends EventTarget {
        constructor(url) { super(); this.url = url; window.source = this; }
        close() { this.closed = true; }
      };
      window.emit = (type, data) => source.dispatchEvent(new MessageEvent(type, {data:JSON.stringify(data)}));
      const request = window.fetch;
      window.fetch = async (...args) => {
        const response = await request(...args);
        if (!response.headers.get('x-test-stream')) return response;
        return new Response(new ReadableStream({
          start(controller) {
            window.chunk = s => controller.enqueue(new TextEncoder().encode(s));
          },
        }), {headers: {'content-type': 'text/event-stream'}});
      };
    """)

    def serve(route):
        req = route.request
        url = urlsplit(req.url)
        path = url.path
        if path == "/":
            return route.fulfill(path=ASSETS / "index.html")
        if path.startswith("/assets/"):
            return route.fulfill(path=ASSETS / Path(path).name)
        if path.startswith("/_darude/avatar/"):
            return route.fulfill(content_type="image/svg+xml", body=(
                '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 40 40">'
                '<circle cx="20" cy="20" r="20" fill="#30ada5"/>'
                '<text x="20" y="26" font-size="18" text-anchor="middle" font-family="system-ui" '
                'font-weight="600" fill="white">T</text></svg>'))
        key = path.removeprefix("/api/")
        parts = key.split("/")
        if req.method != "GET":
            actions.append((req.method, key, req.post_data_json))
            payload = req.post_data_json
            if key.startswith("tasks/"):
                row = next(t for t in tasks if t["id"] == parts[1])
                action = payload["action"]
                if action in ("approve", "skip"):
                    assert row.pop("review")["id"] == payload["review"]
                    row.update(status="running")
                elif action == "steer":
                    row.update(queued=True, directed=True)
                elif action == "stop":
                    row.update(status="stopped", control=False, canSteer=False)
                return route.fulfill(json={"ok": True})
            if key == "conversations/new":
                chat = dict(id="c4", title="new chat", createdAt=NOW + 1000, updatedAt=NOW + 1000, messages=[])
                chats.insert(0, chat)
                return route.fulfill(json={"id": chat["id"]})
            if key.endswith("/title"):
                next(c for c in chats if c["id"] == parts[1]).update(payload)
                return route.fulfill(json=payload)
            if key == "models/select":
                models.update(selected=payload["model"])
                return route.fulfill(json=models)
            if key == "settings":
                settings.update(payload)
                return route.fulfill(json=payload)
            if key.endswith("/send"):
                assert payload["interactive"]
                if "retry" in payload:
                    return route.fulfill(json={"reply": "Retry completed."})
                if payload["content"] == "Rejected":
                    return route.fulfill(status=400, json={"error": "File rejected"})
                chat = next(c for c in chats if c["id"] == parts[1])
                chat["messages"].append(message("user", payload["content"]))
                return route.fulfill(headers={"x-test-stream": "true"}, body="stream")
            if key == "visibility":
                return route.fulfill(json={})
        elif key == "tasks":
            return route.fulfill(json=tasks)
        elif key == "conversations":
            return route.fulfill(json=[
                {**{k: c[k] for k in ("id", "title", "createdAt", "updatedAt")},
                 "messageCount": len(c["messages"])} for c in chats])
        elif parts[0] == "conversations":
            c = next(c for c in chats if c["id"] == parts[1])
            query = parse_qs(url.query)
            end = int(query.get("before", [len(c["messages"])])[0])
            start = max(0, end - int(query.get("limit", [end])[0]))
            return route.fulfill(json={**c, "start": start, "total": len(c["messages"]),
                                       "messages": c["messages"][start:end]})
        elif key in ("whoami", "tools", "settings", "models"):
            return route.fulfill(json=dict(whoami=me, tools={"caps": tools},
                                           models=models, settings=settings)[key])
        failures.append(f"Unexpected {req.method} {path}")
        return route.abort()

    def button(label):
        return page.get_by_role("button", name=label, exact=True)

    def open_chat(name):
        button("Conversations").click()
        page.get_by_label("Search conversations").fill(name)
        page.locator(".thread button:first-child").click()
        expect(page.locator("#title")).to_have_text(name)

    page.route("**/*", serve)
    page.goto(BASE)
    field = page.get_by_role("textbox", name="Message")
    expect(field).to_be_enabled()
    expect(page.locator(".md table")).to_have_count(1)
    expect(page.locator(".toolcall summary")).to_contain_text(["Search recipesFamily recipes3 matches612 ms"])
    snapshot("conversation")
    page.set_viewport_size({"width": 390, "height": 844})
    snapshot("mobile")
    page.locator(".toolcall summary").click()
    expect(page.locator(".tbody")).to_contain_text("matches")
    snapshot("call")
    page.locator(".toolcall summary").click()
    page.set_viewport_size({"width": 1160, "height": 850})
    page.emulate_media(color_scheme="dark")
    snapshot("dark")
    page.emulate_media(color_scheme="light")
    page.locator(".assistant").hover()
    page.locator(".assistant .copybtn").click()
    page.wait_for_function("text => window.copied === text", arg=answer)
    page.mouse.move(0, 0)
    button("Diagnostics").click()
    expect(page.locator("#diag .debug")).to_have_count(1)
    snapshot("diagnostics")
    page.keyboard.press("Escape")
    button("Available tools").click()
    expect(page.locator(".tool")).to_have_count(4)
    snapshot("tools")
    page.get_by_label("Find a tool or service").fill("ingredients")
    page.locator(".tool").click()
    expect(field).to_have_value("Use get_recipe to ")
    assert not actions
    button("Conversations").click()
    expect(page.locator(".thread")).to_have_count(3)
    snapshot("history")
    page.keyboard.press("Escape")
    button("New chat").click()
    expect(page.locator("#welcome")).to_be_visible()
    snapshot("welcome")
    button("Make a plan").click()
    expect(field).to_have_value("Help me make a plan for ")
    button("Conversations").click()
    button("Rename New conversation").click()
    page.locator("#newTitle").fill("Party plans")
    button("Save title").click()
    expect(page.locator("#rename")).not_to_be_visible()
    page.keyboard.press("Escape")
    expect(page.locator("#title")).to_have_text("Party plans")
    assert actions[-1] == ("PUT", "conversations/c4/title", {"title": "Party plans"})
    page.locator("#fileInput").set_input_files(
        dict(name="party.txt", mimeType="text/plain", buffer=b"Friday"))
    expect(button("Remove party.txt")).to_be_enabled()
    open_chat(first["title"])
    expect(field).to_have_value("Use get_recipe to ")
    expect(page.locator(".pchip")).to_have_count(0)
    open_chat("Party plans")
    expect(button("Remove party.txt")).to_be_enabled()
    field.fill("Rejected")
    field.press("Enter")
    expect(page.locator("#err")).to_contain_text("File rejected")
    expect(button("Remove party.txt")).to_be_enabled()
    expect(field).to_have_value("Rejected")
    assert actions[-1][2]["attachments"][0]["data"] == "RnJpZGF5"
    button("Remove party.txt").click()
    field.fill("Organize dinner")
    field.press("Shift+Enter")
    field.press("Enter")
    expect(field).to_have_value("")
    field.fill("Next question")
    field.press("Enter")
    expect(button("Send message")).to_be_disabled()
    assert len([k for _, k, _ in actions if k.endswith("/send")]) == 2
    page.evaluate("""() => {
        chunk('data: Let me check.\\n\\n');
        chunk('event: tool\\ndata: {"phase":"started","toolName":"list_notes","callId":"a"}\\n\\n');
    }""")
    expect(page.locator(".toolcall.running")).to_be_visible()
    snapshot("streaming")
    page.evaluate("""() => chunk('event: tool\\ndata: {"phase":"finished","callId":"a","result":"OK"}\\n\\n')""")
    expect(page.locator(".toolcall.ok")).to_be_visible()
    open_chat("Travel ideas")
    field.fill("A different draft")
    chats[0]["messages"].append(message("assistant", "The list is ready."))
    page.evaluate("""() => chunk('data: The list is ready.\\n\\nevent: done\\ndata: {"messageIdx":1}\\n\\n')""")
    expect(field).to_have_value("A different draft")
    expect(page.locator(".msg")).to_have_count(0)
    expect(page.locator("#historyBtn[data-unread]")).to_have_count(1)
    open_chat("Party plans")
    expect(page.locator("#historyBtn[data-unread]")).to_have_count(0)
    expect(field).to_have_value("Next question")
    expect(page.locator(".assistant .segment")).to_have_text("The list is ready.")
    expect(button("Send message")).to_be_enabled()
    field.fill("One more")
    field.press("Enter")
    expect(field).to_have_value("")
    chats[0]["messages"].append(message("assistant", "Done."))
    page.evaluate("""() => {
        emit("message", {idx:3, role:"assistant", content:"Done."});
        chunk('data: Done.\\n\\nevent: done\\ndata: {"messageIdx":3}\\n\\n');
    }""")
    expect(page.locator(".msg[data-idx]")).to_have_count(4)
    expect(page.locator(".assistant")).to_have_count(2)
    expect(page.locator(".msg[data-inflight]")).to_have_count(0)

    open_chat(long["title"])
    expect(page.locator(".msg")).to_have_count(50)
    page.locator("#log").evaluate("el => el.scrollTop = 0")
    expect(page.locator(".msg")).to_have_count(75)
    expect(button("Jump to latest")).to_be_visible()
    anchor = page.locator("#log").evaluate("el => el.scrollTop")
    assert anchor > 0
    page.evaluate("""() => {
        emit("turn_start", {});
        emit("progress", {t:"chunk", d:"Reading notes..."});
    }""")
    expect(page.locator(".assistant")).to_contain_text("Reading notes...")
    assert page.locator("#log").evaluate("el => el.scrollTop") == anchor
    button("Jump to latest").click()
    expect(button("Jump to latest")).not_to_be_visible()
    long["messages"].append(message("assistant", "All caught up."))
    page.evaluate('emit("message", {role:"assistant",idx:75})')
    expect(page.locator(".msg[data-idx]")).to_have_count(76)
    expect(page.locator(".assistant")).to_contain_text("All caught up.")
    expect(page.locator(".msg[data-inflight]")).to_have_count(0)
    button("Chat settings").click()
    review_tools = page.get_by_role("switch", name="Review tool actions")
    expect(review_tools).to_be_enabled()
    expect(review_tools).not_to_be_checked()
    snapshot("automatic")
    review_tools.click()
    expect(review_tools).to_be_checked()
    page.keyboard.press("Escape")
    button("Chat settings").click()
    expect(review_tools).to_be_enabled()
    expect(review_tools).not_to_be_checked()
    # Another tab enables review while this one is editing the step limit.
    settings["reviewTools"] = True
    page.get_by_label("Tool step limit").fill("6")
    button("Save changes").click()
    expect(page.locator("#settings")).not_to_be_visible()
    assert "reviewTools" not in actions[-1][2]
    assert settings["reviewTools"] is True
    settings["reviewTools"] = False
    button("Chat settings").click()
    expect(review_tools).to_be_enabled()
    review_tools.click()
    expect(page.locator("#reviewHint")).to_contain_text("Ask before")
    snapshot("review")
    page.get_by_label("Personal instructions").fill("Explain changes.")
    page.get_by_label("Tool step limit").fill("8")
    button("Save changes").click()
    expect(page.locator("#settings")).not_to_be_visible()
    assert settings == {"personality": "Explain changes.", "maxSteps": 8, "reviewTools": True}
    page.get_by_label("Model", exact=True).select_option("b")
    expect(page.locator("#modelSelect")).to_be_enabled()
    assert actions[-1] == ("PUT", "models/select", {"model": "b"})
    # Verify this tab remembers the conversation, but never stores
    # the text of an unsent draft or an attached file in web storage.
    field.fill("Unsent text")
    page.reload()
    expect(page.locator("#title")).to_have_text(long["title"])
    expect(field).to_have_value("")
    code = "print('hello')"
    long["messages"].append(message("assistant", f"```python\n{code}\n```\n\n"
                                     '<button id="send">Fake</button><style>body{display:none}</style>'))
    page.evaluate('emit("message", {role:"assistant",idx:76})')
    button("Copy code").click()
    page.wait_for_function("text => window.copied.trim() === text", arg=code)
    expect(page.locator(".md style, .md #send")).to_have_count(0)
    page.set_viewport_size({"width": 320, "height": 640})
    page.evaluate('emit("title", {title:"Long conversation title ".repeat(4)})')
    snapshot("compact")

    # A collaborator opened the chat after several calls started. The
    # snapshot and live events must agree, including after a reconnect.
    page.set_viewport_size({"width": 1160, "height": 850})
    shared = next(c for c in chats if c["id"] == "c1")
    shared["title"] = "Dinner with friends"
    shared["messages"] = [message("user", "Find a night we’re free and three quick dinner ideas for our guests.")]
    narration = "I’ll check the family calendar, our recipes, and the notes about food allergies."
    calls = [
        dict(callId="a", toolIndex=1, toolName="home_listEvents", toolLabel="Family calendar",
             args='{"days":7}'),
        dict(callId="b", toolIndex=2, toolName="recipes_searchRecipes", toolLabel="Family recipes",
             args='{"maxMinutes":30}'),
        dict(callId="c", toolIndex=3, toolName="board_searchNotes", toolLabel="Family board",
             args='{"query":"food allergies"}'),
    ]

    def progress(index, result=None, duration=0, failed=False):
        call = calls[index]
        ev = dict(call, phase="started", at=NOW - 4200)
        if result is not None:
            ev.update(phase="finished", args="", result=result, durationMs=duration, isError=failed)
        return {"t": "tool", "d": ev}

    found = progress(1, '{"matches":3}', 638)
    shared.update(serverTime=NOW, inFlight=[
        {"t": "chunk", "d": narration}, progress(1), progress(0), progress(2), found])
    open_chat(shared["title"])
    expect(page.locator(".toolcall")).to_have_count(3)
    expect(page.locator(".toolcall.running")).to_have_count(2)
    expect(page.locator(".toolcall .tool-name").first).to_contain_text("List events")
    expect(page.locator(".toolcall.ok")).to_contain_text("3 matches")
    assert int(page.locator(".running .duration").first.inner_text().rstrip("s")) >= 4
    expect(page.locator(".counts")).to_have_text("2 running")
    snapshot("working")
    page.set_viewport_size({"width": 390, "height": 844})
    snapshot("working-mobile")
    page.set_viewport_size({"width": 320, "height": 640})
    snapshot("working-compact")
    page.set_viewport_size({"width": 1160, "height": 850})
    page.emulate_media(color_scheme="dark", reduced_motion="reduce")
    snapshot("working-dark")
    page.emulate_media(color_scheme="light")
    # Duplicate delivery must not duplicate outputs. Finish out of order.
    page.evaluate("ev => emit('progress', ev)", found)
    expect(page.locator(".toolcall.ok pre")).to_have_count(2)
    failed = progress(2, '{"error":"Access to the board expired."}', 4890, True)
    page.evaluate("ev => emit('progress', ev)", failed)
    expect(page.locator(".counts")).to_have_text("1 running · 1 failed")
    page.locator(".toolcall.err summary").click()
    expect(page.locator(".err .tbody")).to_contain_text("Access to the board expired.")
    last = progress(0, '{"entries":[{"day":"Friday"},{"day":"Sunday"}]}', 5610)
    shared["inFlight"].extend([failed, last])
    page.evaluate("ev => emit('progress', ev)", last)
    expect(page.locator(".thinking")).to_contain_text("Waiting for next step")
    # Force a new snapshot with a different duration so we know it applied.
    shared["inFlight"][-1]["d"]["durationMs"] = 5900
    page.evaluate("() => {emit('open', {}); emit('open', {})}")
    expect(page.locator(".ok .duration").first).to_have_text("5.9s")
    expect(page.locator(".err summary")).to_be_focused()
    expect(page.locator(".err .tbody")).to_be_visible()
    reply = ("Friday is open. I found three options, but I couldn’t check the allergy notes. "
             "Could you confirm any restrictions before I narrow them down?")
    shared.pop("inFlight")
    shared["messages"].append(message("assistant", reply, 1))
    shared["messages"][-1]["durationMs"] = 9480
    shared["steps"] = [dict(messageIdx=1, kind="modelTurn", content=narration)]
    for call, finish in zip(calls, [last, found, failed]):
        shared["steps"].append(dict(messageIdx=1, kind="toolResult", toolName=call["toolName"],
                                    toolLabel=call["toolLabel"], toolArgs=call["args"],
                                    durationMs=finish["d"]["durationMs"], content=finish["d"]["result"]))
    shared["steps"].append(dict(messageIdx=1, kind="modelTurn", content=reply))
    for i, step in enumerate(shared["steps"]):
        step["stepIdx"] = i
    shared["steps"][3]["canRetry"] = True
    page.evaluate('emit("message", {role:"assistant",idx:1})')
    expect(page.locator(".assistant")).to_contain_text(reply)
    expect(page.locator(".err summary")).to_be_focused()
    expect(page.locator(".err .tbody")).to_be_visible()
    expect(page.locator(".thinking, .running")).to_have_count(0)
    page.mouse.move(0, 0)
    snapshot("failed")
    page.locator(".err summary").click()
    page.reload()
    expect(page.locator(".err summary")).to_be_visible()
    expect(page.locator(".counts")).to_have_text("1 failed")
    snapshot("recovered")
    # Only a stored failed call can be requested again. Drafts and
    # sibling calls must stay out of the retry request.
    task = dict(id="dinner", conversation="c1", title=shared["title"], mine=True,
                summary=shared["messages"][0]["content"], author="Alex Morgan",
                reply=1, status="issues", updatedAt=NOW + 60000)
    tasks.append(task)
    page.evaluate('emit("tasks", {})')
    page.locator(".err summary").click()
    expect(button("Retry this call")).to_be_visible()
    field.fill("Hold my draft")
    button("Jump to latest").click()
    snapshot("retry")
    button("Retry this call").click()
    expect(field).to_be_editable()
    expect(field).to_have_value("Hold my draft")
    assert actions[-1][2]["retry"] == {"message": 1, "step": 3}
    assert "content" not in actions[-1][2]
    page.locator(".err summary").click()

    # Pick up a different task after navigating away, including a
    # pending decision, and check the mobile review surface.
    summary = "Add the shopping list to the family board for Friday."
    pending = dict(id="groceries", conversation="c3", title=first["title"], author="Alex Morgan",
                   summary=summary, control=True, canSteer=True, status="waiting", mine=True,
                   updatedAt=NOW + 300000, review=dict(id="one", name="board_createNote",
                   label="Family board", count=1, args=json.dumps(dict(
                       title="Friday groceries", text="Black beans, tortillas, cilantro and limes."), indent=2)))
    tasks[:0] = [pending,
                 dict(task, id="garden", conversation="c2", title=long["title"], reply=None,
                      author="Sam", mine=False, summary="Check the forecast before I plant the tomatoes.",
                      status="running"),
                 dict(task, id="done", conversation="c3", title=first["title"], status="completed",
                      summary=first["messages"][0]["content"])]
    first["messages"].append(message("user", summary, 5))
    first.update(inFlight=[dict(t="chunk", d="I’ve put together the list for Friday’s tacos.")])
    page.evaluate('emit("tasks", {})')
    expect(page.locator("#tasksBtn.attention")).to_be_visible()
    button("Tasks").click()
    expect(page.locator(".task-row")).to_have_count(4)
    snapshot("list")
    page.locator(".task-row.waiting").click()
    expect(page.locator("#title")).to_have_text(first["title"])
    page.reload()
    expect(page.locator(".thinking")).to_contain_text("Waiting for approval")
    expect(button("Review")).to_be_visible()
    snapshot("waiting")
    button("Review").click()
    expect(page.locator("#approvalBody")).to_contain_text("Friday groceries")
    snapshot("review")
    page.set_viewport_size({"width": 390, "height": 844})
    snapshot("mobile-review")
    page.keyboard.press("Escape")
    snapshot("mobile-waiting")
    page.set_viewport_size({"width": 320, "height": 640})
    snapshot("compact-waiting")
    button("Review").click()
    button("Approve once").click()
    expect(button("Review")).not_to_be_visible()
    assert actions[-1][2] == {"action": "approve", "review": "one"}
    page.set_viewport_size({"width": 1160, "height": 850})
    pending.update(status="waiting", review=dict(id="two", name="subagent_spawn",
                   label="Subagent", count=1, followUp=True,
                   args='{"id":18446744073709551615,"title":"<button>another</button>"}'))
    page.evaluate('emit("tasks", {})')
    button("Review").click()
    expect(page.locator("#approvalBody button")).to_have_count(0)
    expect(page.locator("#approvalBody")).to_contain_text("18446744073709551615")
    expect(page.locator("#approvalBody")).to_contain_text("without further approval")
    button("Skip").click()
    expect(button("Review")).not_to_be_visible()
    assert actions[-1][2] == {"action": "skip", "review": "two"}
    field.fill("Another idea")
    button("Steer").click()
    page.locator("#directionText").fill("Keep the rest of the meal plan private.")
    snapshot("steer")
    button("Send direction").click()
    expect(page.locator("#taskBar")).to_contain_text("Direction queued")
    assert actions[-1][2]["action"] == "steer"
    expect(button("Send message")).to_be_disabled()
    button("Stop").click()
    expect(page.locator("#taskBar")).not_to_be_visible()
    assert actions[-1][2] == {"action": "stop"}
    expect(field).to_have_value("Another idea")
    first.pop("inFlight")
    first["messages"].pop()
    tasks.clear()
    open_chat(shared["title"])
    # Completed groups fold on replay. A step-limit notice must survive
    # even if the model narrated a call before it ran out of steps.
    shared["steps"] = shared["steps"][:3]
    shared["messages"][-1]["content"] = narration + "\n\n[hit the step limit (1) before finishing — reply to continue]"
    page.reload()
    expect(page.locator(".paused")).to_be_visible()
    expect(page.locator(".tools[open]")).to_have_count(0)
    page.locator(".group-title").click()
    expect(page.locator(".toolcall.ok summary")).to_have_count(2)
    expect(page.locator(".toolcall.ok summary").last).to_be_visible()
    shared["steps"].append(dict(messageIdx=1, kind="toolResult", toolName="board_createNote",
                                toolLabel="Family board", toolArgs='{"text":"Bring dinner"}',
                                content='{"error":"Connection lost","outcomeUnknown":true}'))
    shared["messages"][-1]["content"] = "[error] Connection lost"
    page.set_viewport_size({"width": 320, "height": 640})
    page.reload()
    expect(page.locator(".unknown .outcome")).to_have_text("Unconfirmed")
    expect(page.locator(".paused")).to_contain_text("before trying again")
    expect(page.locator(".failed")).to_contain_text("Connection lost")
    snapshot("unconfirmed")
    open_chat(long["title"])
    me["permissions"] = ["run"]
    page.reload()
    expect(page.locator("#banner")).to_contain_text("view permission")
    expect(field).not_to_be_visible()
    me["permissions"] = ["view", "run"]
    page.reload()
    expect(field).to_be_editable()
    expect(button("New chat")).to_be_enabled()
    button("Chat settings").click()
    expect(review_tools).to_be_enabled()
    expect(review_tools).to_be_checked()
    expect(page.get_by_label("Personal instructions")).to_be_disabled()
    expect(page.get_by_label("Tool step limit")).to_be_disabled()
    snapshot("participant-review")
    review_tools.click()
    button("Save changes").click()
    expect(page.locator("#settings")).not_to_be_visible()
    assert actions[-1] == ("PUT", "settings", {"reviewTools": False})
    assert settings == {"personality": "Explain changes.", "maxSteps": 8, "reviewTools": False}
    me["permissions"] = ["edit"]
    page.reload()
    expect(page.locator("#readonly")).to_contain_text("run permission")
    expect(button("New chat")).to_be_enabled()
    expect(field).not_to_be_visible()
    button("Chat settings").click()
    expect(page.get_by_label("Personal instructions")).to_be_editable()
    expect(review_tools).not_to_be_visible()
    me["permissions"] = ["view"]
    page.reload()
    expect(page.locator("#readonly")).to_be_visible()
    expect(button("New chat")).to_be_disabled()
    expect(field).not_to_be_visible()
    button("Conversations").click()
    expect(page.locator(".thread")).to_have_count(4)
    expect(page.get_by_role("button", name="Rename Party plans")).to_have_count(0)
    page.keyboard.press("Escape")
    button("Available tools").click()
    expect(page.locator("button.tool")).to_have_count(0)
    page.keyboard.press("Escape")
    button("Chat settings").click()
    expect(page.get_by_label("Personal instructions")).to_be_disabled()
    expect(review_tools).not_to_be_visible()
    expect(button("Save changes")).not_to_be_visible()
    assert not failures, failures
    page.close()


if __name__ == "__main__":
    with sync_playwright() as pw:
        chrome = pw.chromium.launch(executable_path=shutil.which("chromium"))
        try:
            check(chrome)
        finally:
            chrome.close()
    print("Agent Chat browser checks passed.")
