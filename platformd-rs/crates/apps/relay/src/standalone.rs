//! Optional model endpoint configured by a standalone server's operator.
use crate::{bad, denied, store, App, Mode, Result, User};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{env, rc::Rc, time::Duration};

fn model_name(app: &App) -> Option<String> {
    if !matches!(app.mode, Mode::Standalone { .. }) {
        return None;
    }
    env::var("RELAY_AGENT_URL").ok()?;
    env::var("RELAY_AGENT_MODEL").ok()?;
    Some(env::var("RELAY_AGENT_NAME").unwrap_or_else(|_| "Assistant".into()))
}

pub fn manage(app: &App, room: i64, owner: bool, body: &Value) -> Result<Value> {
    if !owner {
        return Err(denied());
    }
    if !app.db.borrow().query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=? AND public)",
        [room],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(denied());
    }
    crate::channels::active(&app.db.borrow(), room)?;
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
    let name = model_name(app);
    let Some(key) = body["add"].as_str() else {
        return Ok(json!(name
            .map(|name| json!({"key":"model","name":name}))
            .into_iter()
            .collect::<Vec<_>>()));
    };
    let name = name.filter(|_| key == "model").ok_or_else(|| bad("No model configured"))?;
    let handle = body["handle"].as_str().unwrap_or("").trim().to_ascii_lowercase();
    if handle.is_empty()
        || handle.len() > 32
        || !handle.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(bad("Choose a short handle with letters, numbers, hyphens or underscores"));
    }
    let mut db = app.db.borrow_mut();
    let tx = db.transaction()?;
    let bot = store::person(&tx, "bot:model", Some(&name))?.ok_or_else(denied)?;
    let shared = body["shared"] == true;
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
    prompt: String,
}

fn prepare(db: &Connection, id: i64, owner: bool, target: Option<i64>) -> Result<Option<Job>> {
    let (room, root, body): (i64, i64, String) =
        db.query_row("SELECT room,coalesce(parent,id),body FROM messages WHERE id=?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let Some(mention) = body.strip_prefix('@') else { return Ok(None) };
    let (name, prompt) = mention.split_once(char::is_whitespace).unwrap_or((mention, ""));
    let Some((bot, shared)) = db
        .query_row(
            "SELECT a.bot,a.shared FROM channel_agents a JOIN people p ON p.id=a.bot
         JOIN conversations r ON r.id=a.room WHERE a.room=? AND r.public AND a.handle=? AND p.identity='bot:model'",
            params![room, name.trim_end_matches([',', ':'])],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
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
    Ok((status == "working").then(|| Job { id, root, room, bot, prompt: prompt.trim().into() }))
}

async fn answer(app: &App, job: &Job) -> anyhow::Result<String> {
    anyhow::ensure!(model_name(app).is_some(), "No model configured");
    anyhow::ensure!(pending(&app.db.borrow(), job).unwrap_or(false), "cancelled");
    let url = url::Url::parse(&env::var("RELAY_AGENT_URL")?)?;
    anyhow::ensure!(
        url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
        "HTTPS required"
    );
    let mut req = app.client.post(url).json(&json!({"model":env::var("RELAY_AGENT_MODEL")?,
              "messages":[{"role":"user","content":job.prompt}]}));
    if let Ok(key) = env::var("RELAY_AGENT_KEY") {
        req = req.bearer_auth(key);
    }
    let response = req.send().await?.error_for_status()?.json::<Value>().await?;
    Ok(response["choices"][0]["message"]["content"].as_str().unwrap_or_default().into())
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
    let id = reply["id"].as_i64().unwrap();
    crate::links::posted(app, id);
    crate::alerts::dispatch(app, id);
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
