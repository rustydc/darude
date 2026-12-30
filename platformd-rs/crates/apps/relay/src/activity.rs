//! Personal activity points back to live messages. Reads always recheck room
//! membership, including for events written before a member lost access.
use crate::{alerts, now, store, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

const PAGE: usize = 50;

// Existing messages have reliable timestamps. Old reactions have no timestamp
// and stay on their messages until someone removes or adds them again.
pub fn backfill(db: &mut Connection) -> Result<()> {
    if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? >= 1 {
        return Ok(());
    }
    let tx = db.transaction()?;
    let mut handles = None;
    {
        let mut history =
            tx.prepare("SELECT id,created FROM messages WHERE NOT deleted ORDER BY id")?;
        let mut rows = history.query([])?;
        while let Some(row) = rows.next()? {
            index_message(&tx, row.get(0)?, row.get(1)?, false, &mut handles)?;
        }
    }
    tx.execute_batch("PRAGMA user_version=1")?;
    tx.commit()?;
    Ok(())
}

pub fn message(db: &Connection, id: i64, at: i64, edited: bool) -> Result<()> {
    index_message(db, id, at, edited, &mut None)
}

fn index_message(
    db: &Connection,
    id: i64,
    at: i64,
    edited: bool,
    handles: &mut Option<HashMap<i64, String>>,
) -> Result<()> {
    let (room, actor, parent, text, dm, private): (i64, i64, Option<i64>, String, bool, bool) = db
        .prepare_cached(
            "SELECT m.room,m.author,m.parent,m.body,r.name IS NULL,r.creator IS NOT NULL
             FROM messages m JOIN conversations r ON r.id=m.room WHERE m.id=?",
        )?
        .query_row([id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })?;

    let mut audience = BTreeMap::new();
    if dm {
        let mut members = db.prepare_cached(
            "SELECT a FROM rooms WHERE id=?1 AND a IS NOT NULL
            UNION ALL SELECT b FROM rooms WHERE id=?1 AND b IS NOT NULL
            UNION ALL SELECT person FROM room_members WHERE room=?1",
        )?;
        for person in members.query_map([room], |r| r.get::<_, i64>(0))? {
            audience.insert(person?, "dm");
        }
    } else if let Some(root) = parent {
        // A reply belongs to people who had already participated at that point.
        let mut participants = db.prepare_cached(
            "SELECT DISTINCT author FROM messages
             WHERE (id=?1 OR parent=?1) AND id<?2 AND NOT deleted",
        )?;
        for person in participants.query_map([root, id], |r| r.get::<_, i64>(0))? {
            audience.insert(person?, "reply");
        }
    }
    let mentions = alerts::mentions(&text);
    if !mentions.is_empty() {
        if handles.is_none() {
            *handles = Some(alerts::handles(db)?);
        }
        for (&person, handle) in handles.as_ref().unwrap() {
            if !mentions.contains(&handle.to_lowercase()) || (dm && !audience.contains_key(&person))
            {
                continue;
            }
            if private
                && !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM room_members WHERE room=? AND person=?)",
                    [room, person],
                    |r| r.get::<_, bool>(0),
                )?
            {
                continue;
            }
            audience.insert(person, "mention");
        }
    }
    audience.insert(actor, "sent");
    if edited {
        let mut old =
            db.prepare_cached("SELECT person FROM activity WHERE message=? AND emoji=''")?;
        let previous =
            old.query_map([id], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        for person in previous {
            if !audience.contains_key(&person) {
                db.execute(
                    "DELETE FROM activity WHERE message=? AND person=? AND emoji=''",
                    [id, person],
                )?;
            }
        }
    }
    // Keep the original time and position on edits. A newly added mention
    // receives a fresh position at the time of the edit.
    let mut insert = db.prepare_cached(
        "INSERT INTO activity(person,message,actor,kind,created) VALUES(?,?,?,?,?)
         ON CONFLICT(message,actor,emoji,person) DO UPDATE SET kind=excluded.kind",
    )?;
    for (person, kind) in audience {
        insert.execute(params![person, id, actor, kind, at])?;
    }
    Ok(())
}

pub fn reaction(db: &Connection, id: i64, actor: i64, emoji: &str) -> Result<()> {
    db.execute(
        "INSERT INTO activity(person,message,actor,kind,emoji,created)
         SELECT person,?1,?2,'reaction',?3,?4 FROM
            (SELECT ?2 AS person UNION SELECT author FROM messages WHERE id=?1)",
        params![id, actor, emoji, now()],
    )?;
    Ok(())
}

pub fn page(db: &Connection, me: i64, before: Option<i64>) -> Result<Value> {
    let mut rows = store::list(
        db,
        &format!(
            "SELECT a.seq,a.kind,a.actor,a.emoji,a.created,m.id,m.room,m.parent,m.author,
            substr(m.body,1,300) AS body,f.name AS filename
         FROM activity a JOIN messages m ON m.id=a.message
         JOIN conversations r ON r.id=m.room LEFT JOIN files f ON f.message=m.id
         WHERE a.person=?1 AND a.seq<?2 AND NOT m.deleted AND {}
         ORDER BY a.seq DESC LIMIT ?3",
            store::VISIBLE
        ),
        [me, before.unwrap_or(i64::MAX), PAGE as i64 + 1],
    )?;
    let more = rows.len() > PAGE;
    rows.truncate(PAGE);
    Ok(json!({"events":rows,"more":more}))
}
