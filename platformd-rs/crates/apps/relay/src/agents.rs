//! A channel membership authorizes a mention. The Darude grant is checked
//! independently, on every invocation. No client can supply its own URL or cap.
use crate::{bad, denied, store, App, Mode, Result, User};
use darude_runtime::{
    sessions::{self, GrainProfile, SessionFactory, SessionProvides, SlotDecl},
    subagent_v1,
};
use darude_wire::{self_v1_capnp::self_, user_notify_v1_capnp::user_notify_v1};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{cell::RefCell, env, rc::Rc, time::Duration};

#[derive(Default)]
pub struct Wiring {
    discover: RefCell<Option<self_::Client>>,
    pub notify: RefCell<Option<user_notify_v1::Client>>,
}

pub fn register(app: Rc<App>) {
    let factory: SessionFactory = Rc::new(move |mut ctx| {
        let app = app.clone();
        Box::pin(async move {
            if ctx.is_platform {
                app.wiring.discover.replace(ctx.requires.take("self"));
                app.wiring.notify.replace(ctx.requires.take("notify"));
                app.update();
            }
            Ok(SessionProvides::new())
        })
    });
    let profile = GrainProfile {
        slots: vec![SlotDecl {
            name: "agents".into(),
            interface: "subagent.v1".into(),
            rights: vec!["edit".into()],
            many: true,
            doc: "Agent Chat teammates available for explicit channel mentions".into(),
        }],
        ..Default::default()
    };
    tokio::task::spawn_local(async move {
        if let Err(e) = sessions::serve_grain(factory, profile).await {
            eprintln!("Relay registration: {e}");
        }
    });
}

enum Provider {
    Scout,
    Model,
    Grain(subagent_v1::Client),
}
struct Agent {
    key: String,
    name: String,
    provider: Provider,
}

async fn available(app: &App) -> Vec<Agent> {
    let mut items =
        vec![Agent { key: "scout".into(), name: "Scout".into(), provider: Provider::Scout }];
    if matches!(app.mode, Mode::Standalone { .. }) {
        if env::var("RELAY_AGENT_URL").is_ok() && env::var("RELAY_AGENT_MODEL").is_ok() {
            items.push(Agent {
                key: "model".into(),
                name: env::var("RELAY_AGENT_NAME").unwrap_or_else(|_| "Assistant".into()),
                provider: Provider::Model,
            });
        }
    } else {
        let Some(client) = app.wiring.discover.borrow().clone() else { return items };
        let Ok(Ok(resp)) =
            tokio::time::timeout(Duration::from_secs(5), client.held_request().send().promise)
                .await
        else {
            return items;
        };
        let Ok(slots) = resp.get().and_then(|r| r.get_slots()) else { return items };
        for slot in slots {
            if slot.get_name().ok().and_then(|s| s.to_str().ok()) != Some("agents") {
                continue;
            }
            let Ok(bindings) = slot.get_bindings() else { continue };
            for entry in bindings {
                let Some(label) = entry.get_label().ok().and_then(|t| t.to_str().ok()) else {
                    continue;
                };
                if !entry.has_cap() || label.is_empty() {
                    continue;
                }
                if let Ok(client) = entry.get_cap().get_as_capability() {
                    items.push(Agent {
                        key: format!("grain:{label}"),
                        name: label.into(),
                        provider: Provider::Grain(client),
                    });
                }
            }
        }
    }
    items
}

pub async fn manage(app: &App, room: i64, owner: bool, body: &Value) -> Result<Value> {
    if !owner {
        return Err(denied());
    }
    if !app.db.borrow().query_row(
        "SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND a IS NULL)",
        [room],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(denied());
    }
    if let Some(bot) = body["remove"].as_i64() {
        let db = app.db.borrow();
        db.execute("DELETE FROM channel_agents WHERE room=? AND bot=?", [room, bot])?;
        db.execute(
            "UPDATE agent_requests SET status='cancelled' WHERE bot=? AND status='working'
            AND message IN (SELECT id FROM messages WHERE room=?)",
            [bot, room],
        )?;
        app.update();
        return Ok(json!({}));
    }
    let items = available(app).await;
    let Some(key) = body["add"].as_str() else {
        return Ok(Value::Array(
            items.iter().map(|i| json!({"key":i.key,"name":i.name})).collect(),
        ));
    };
    let item =
        items.iter().find(|i| i.key == key).ok_or_else(|| bad("Agent is no longer connected"))?;
    let handle = body["handle"].as_str().unwrap_or("").trim().to_ascii_lowercase();
    if handle.is_empty()
        || handle.len() > 32
        || !handle.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(bad("Choose a short handle with letters, numbers, hyphens or underscores"));
    }
    let mut db = app.db.borrow_mut();
    let tx = db.transaction()?;
    let bot = store::person(&tx, &format!("bot:{key}"), Some(&item.name))?.ok_or_else(denied)?;
    let shared = key == "scout" || body["shared"] == true;
    if tx.execute(
        "INSERT OR IGNORE INTO channel_agents(room,bot,handle,shared) VALUES(?,?,?,?)",
        params![room, bot, handle, shared],
    )? == 0
    {
        return Err(bad("That agent or handle is already in this channel"));
    }
    tx.commit()?;
    app.update();
    Ok(json!({"bot":bot}))
}

struct Job {
    id: i64,
    root: i64,
    room: i64,
    bot: i64,
    key: String,
    prompt: String,
}

fn prepare(db: &Connection, id: i64, owner: bool, target: Option<i64>) -> Result<Option<Job>> {
    let (room, root, body): (i64, i64, String) =
        db.query_row("SELECT room,coalesce(parent,id),body FROM messages WHERE id=?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let Some(mention) = body.strip_prefix('@') else { return Ok(None) };
    let (name, prompt) = mention.split_once(char::is_whitespace).unwrap_or((mention, ""));
    let Some((bot, identity, shared)) = db
        .query_row(
            "SELECT a.bot,p.identity,a.shared FROM channel_agents a JOIN people p ON p.id=a.bot
         JOIN rooms r ON r.id=a.room WHERE a.room=? AND r.a IS NULL AND a.handle=?",
            params![room, name.trim_end_matches([',', ':'])],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    // A queued message must not be routed to an agent that took over
    // the same handle while the sender was disconnected.
    if target.is_some_and(|id| id != bot) || (!owner && !shared) {
        return Ok(None);
    }
    let status =
        if db.query_row("SELECT count(*) FROM agent_requests WHERE status='working'", [], |r| {
            r.get::<_, i64>(0)
        })? >= 6
        {
            "busy"
        } else {
            "working"
        };
    db.execute(
        "INSERT INTO agent_requests(message,bot,status) VALUES(?,?,?)",
        params![id, bot, status],
    )?;
    Ok((status == "working").then(|| Job {
        id,
        root,
        room,
        bot,
        key: identity[4..].into(),
        prompt: prompt.trim().into(),
    }))
}

fn scout(db: &Connection, job: &Job) -> Result<String> {
    let (title, filter) = match job.prompt.to_lowercase().split_whitespace().next() {
        Some("pins" | "pinned") => ("Pinned messages", "m.pinned"),
        Some("questions" | "questions?") => ("Recent questions", "instr(m.body,'?')>0"),
        Some("links") => ("Recent links", "instr(m.body,'http')>0"),
        _ => ("Recent channel activity", "1"),
    };
    let entries = store::list(
        db,
        &format!(
      "SELECT p.name,substr(m.body,1,220) AS text FROM messages m JOIN people p ON p.id=m.author
       WHERE m.room=? AND m.id<? AND m.body!='' AND NOT m.deleted AND p.identity NOT LIKE 'bot:%'
       AND {filter} ORDER BY m.id DESC LIMIT 6"),
        [job.room, job.id],
    )?;
    let mut lines = vec![format!("**{title}**")];
    if entries.is_empty() {
        lines.push("Nothing to show here yet.".into());
    }
    for entry in entries.iter().rev() {
        lines.push(format!(
            "• {} — {}",
            entry["name"].as_str().unwrap_or(""),
            entry["text"].as_str().unwrap_or("")
        ));
    }
    lines.push("\nAsk me for pins, questions, links or a recap.".into());
    Ok(lines.join("\n"))
}

async fn answer(app: &App, job: &Job) -> anyhow::Result<String> {
    let agent = available(app)
        .await
        .into_iter()
        .find(|i| i.key == job.key)
        .ok_or_else(|| anyhow::anyhow!("agent disconnected"))?;
    if !pending(&app.db.borrow(), job).unwrap_or(false) {
        anyhow::bail!("cancelled")
    }
    match agent.provider {
        Provider::Scout => {
            scout(&app.db.borrow(), job).map_err(|_| anyhow::anyhow!("channel unavailable"))
        }
        Provider::Grain(client) => {
            let mut req = client.run_request();
            req.get().set_task(&job.prompt);
            let resp = req.send().promise.await?;
            let out = resp.get()?;
            anyhow::ensure!(out.get_error()?.is_empty(), "agent error");
            Ok(out.get_result()?.to_str()?.into())
        }
        Provider::Model => {
            let url = url::Url::parse(&env::var("RELAY_AGENT_URL")?)?;
            anyhow::ensure!(
                url.scheme() == "https"
                    || (url.scheme() == "http"
                        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
                "HTTPS required"
            );
            let mut req =
                app.client.post(url).json(&json!({"model":env::var("RELAY_AGENT_MODEL")?,
              "messages":[{"role":"user","content":job.prompt}]}));
            if let Ok(key) = env::var("RELAY_AGENT_KEY") {
                req = req.bearer_auth(key);
            }
            let response = req.send().await?.error_for_status()?.json::<Value>().await?;
            Ok(response["choices"][0]["message"]["content"].as_str().unwrap_or_default().into())
        }
    }
}

fn pending(db: &Connection, job: &Job) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_requests WHERE message=? AND status='working')",
        [job.id],
        |r| r.get(0),
    )?)
}

fn finish(app: &Rc<App>, job: &Job, text: Option<String>) -> Result<()> {
    let mut db = app.db.borrow_mut();
    if !pending(&db, job)? {
        return Ok(());
    }
    let user = User { id: job.bot, edit: true, local: false };
    let action = store::Action::Send {
        room: job.room,
        parent: Some(job.root),
        body: text
            .as_deref()
            .unwrap_or("I couldn’t complete this request. Check my connection before asking again.")
            .chars()
            .take(8000)
            .collect(),
        nonce: format!("agent:{}", job.id),
        file: None,
    };
    let reply = store::change(&mut db, user, action)?;
    db.execute(
        "UPDATE agent_requests SET status=? WHERE message=?",
        params![if text.is_some() { "done" } else { "failed" }, job.id],
    )?;
    drop(db);
    app.update();
    crate::alerts::dispatch(app, reply["id"].as_i64().unwrap());
    Ok(())
}

pub fn trigger(app: &Rc<App>, id: i64, owner: bool, target: Option<i64>) {
    let Ok(Some(job)) = prepare(&app.db.borrow(), id, owner, target) else { return };
    let app = app.clone();
    tokio::task::spawn_local(async move {
        let result = tokio::time::timeout(Duration::from_secs(120), answer(&app, &job)).await;
        let text = result.ok().and_then(|r| r.ok()).filter(|s| !s.trim().is_empty());
        if let Err(err) = finish(&app, &job, text) {
            eprintln!("Relay agent reply failed: {err:?}");
        }
    });
}
