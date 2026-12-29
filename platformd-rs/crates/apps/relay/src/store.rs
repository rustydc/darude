use crate::{bad, denied, now, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection, OptionalExtension, Params};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone, Copy)]
pub struct User {
    pub id: i64,
    pub edit: bool,
    pub local: bool,
}

#[derive(Deserialize)]
pub struct Upload {
    name: String,
    data: String,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Action {
    Profile { name: String, avatar: u8 },
    Channel { name: String, topic: String },
    Topic { room: i64, topic: String },
    Direct { person: i64 },
    Send { room: i64, body: String, parent: Option<i64>, file: Option<Upload>, nonce: String },
    Edit { id: i64, body: String },
    Delete { id: i64 },
    React { id: i64, emoji: String },
    Pin { id: i64 },
    Save { id: i64 },
    Read { room: i64, through: i64 },
}

// Use the same visibility predicate for room lists, deep links and cross-room queries.
pub(crate) const VISIBLE: &str = "(r.a IS NULL OR r.a=?1 OR r.b=?1)";
pub(crate) const PAGE: usize = 60;

pub fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch(include_str!("schema.sql"))?;
    Ok(db)
}

pub fn person(db: &Connection, key: &str, name: Option<&str>) -> Result<Option<i64>> {
    if let Some(name) = name {
        db.execute("INSERT INTO people(identity,name,avatar) VALUES (?1,?2,(SELECT coalesce(max(id),0)%8 FROM people))
                    ON CONFLICT(identity) DO UPDATE SET name=excluded.name WHERE name!=excluded.name",
            (key,name))?;
    }
    Ok(db.query_row("SELECT id FROM people WHERE identity=?", [key], |r| r.get(0)).optional()?)
}

pub fn room_access(db: &Connection, me: i64, room: i64) -> Result<()> {
    let visible: bool = db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM rooms r WHERE r.id=?2 AND {VISIBLE})"),
        [me, room],
        |r| r.get(0),
    )?;
    if !visible {
        return Err(denied());
    }
    Ok(())
}

fn message_room(db: &Connection, me: i64, id: i64) -> Result<i64> {
    let room = db
        .query_row("SELECT room FROM messages WHERE id=?", [id], |r| r.get(0))
        .optional()?
        .ok_or_else(denied)?;
    room_access(db, me, room)?;
    Ok(room)
}

pub fn file(db: &Connection, me: i64, id: i64) -> Result<(String, String, Vec<u8>)> {
    message_room(db, me, id)?;
    db.query_row("SELECT mime,name,data FROM files WHERE message=?", [id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })
    .optional()?
    .ok_or_else(denied)
}

pub(crate) fn list(db: &Connection, sql: &str, args: impl Params) -> Result<Vec<Value>> {
    let mut stmt = db.prepare_cached(sql)?;
    let keys: Vec<_> = stmt.column_names().map(str::to_owned).collect();
    let rows = stmt.query_map(args, |r| {
        let mut obj = serde_json::Map::new();
        for (i, key) in keys.iter().enumerate() {
            use rusqlite::types::ValueRef::*;
            let value = match r.get_ref(i)? {
                Null => Value::Null,
                Integer(n) => n.into(),
                Text(_) => Value::String(r.get(i)?),
                _ => unreachable!("chat projections use text and integers"),
            };
            obj.insert(key.clone(), value);
        }
        Ok(Value::Object(obj))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn messages(db: &Connection, filter: &str, args: impl Params) -> Result<Vec<Value>> {
    let mut rows = list(db,&format!(
        "SELECT m.id,m.room,m.author,p.name AS authorName,m.parent,m.body,m.created,m.edited,m.deleted,m.pinned,
          CASE WHEN p.identity GLOB 'api:*' THEN substr(p.identity,5) END AS apiHandle,
          (SELECT status FROM agent_requests WHERE message=m.id) AS agentStatus,
          EXISTS(SELECT 1 FROM agent_requests j JOIN messages x ON x.id=j.message
            WHERE coalesce(x.parent,x.id)=m.id AND j.status='working') AS working,
          f.name AS filename,f.mime,length(f.data) AS size,
          EXISTS(SELECT 1 FROM saved WHERE person=?1 AND message=m.id) AS saved,
          (SELECT count(*) FROM messages WHERE parent=m.id AND NOT deleted) AS replies,
          (SELECT max(created) FROM messages WHERE parent=m.id AND NOT deleted) AS latest,
          (SELECT group_concat(DISTINCT author) FROM messages WHERE parent=m.id AND NOT deleted) AS faces
         FROM messages m JOIN people p ON p.id=m.author JOIN rooms r ON r.id=m.room LEFT JOIN files f ON f.message=m.id
         WHERE {VISIBLE} AND (NOT m.deleted OR EXISTS(
           SELECT 1 FROM messages WHERE parent=m.id AND NOT deleted)) AND {filter}"),args)?;
    for row in &mut rows {
        row["reactions"] = Value::Array(list(
            db,
            "SELECT emoji,group_concat(person) AS people FROM reactions WHERE message=?
           GROUP BY emoji ORDER BY min(rowid)",
            [row["id"].as_i64().unwrap()],
        )?);
    }
    Ok(rows)
}

pub fn rooms(db: &Connection, me: i64) -> Result<Vec<Value>> {
    list(
        db,
        &format!(
            "SELECT r.id,r.name,r.topic,
        coalesce((SELECT level FROM alerts WHERE person=?1 AND room=r.id),'mentions') AS alerts,
        CASE WHEN r.a=?1 THEN r.b ELSE r.a END AS peer,
        coalesce((SELECT max(id) FROM messages WHERE room=r.id),0) AS last,
        coalesce(c.through,0) AS seen,
        (SELECT count(*) FROM messages WHERE room=r.id AND id>coalesce(c.through,0)
             AND author!=?1 AND NOT deleted) AS unread
        FROM rooms r LEFT JOIN cursors c ON c.room=r.id AND c.person=?1
        WHERE {VISIBLE} ORDER BY r.a IS NOT NULL, CASE WHEN r.a IS NULL THEN r.id END, last DESC"
        ),
        [me],
    )
}

pub fn people(db: &Connection, local: bool) -> Result<Vec<Value>> {
    // Return only platform IDs and session handles. A local identity contains
    // a bearer token and a historic bot label does not identify an account.
    list(
        db,
        "SELECT id,name,avatar,identity LIKE 'bot:%' AS bot,
            CASE WHEN NOT ?1 AND identity GLOB 'darude:*'
                 THEN substr(identity,length('darude:')+1) END AS darudeId,
            CASE WHEN NOT ?1 AND identity GLOB 'api:*'
                 THEN substr(identity,length('api:')+1) END AS apiHandle
         FROM people ORDER BY name COLLATE NOCASE",
        [local],
    )
}

pub fn state(
    db: &Connection,
    user: User,
    room: i64,
    parent: Option<i64>,
    before: Option<i64>,
) -> Result<Value> {
    let me = user.id;
    room_access(db, me, room)?;
    let rooms = rooms(db, me)?;
    let people = people(db, user.local)?;
    let mut feed = messages(
        db,
        "m.room=?2 AND m.parent IS NULL AND (?3 IS NULL OR m.id<?3)
         ORDER BY m.id DESC LIMIT ?4",
        params![me, room, before, (PAGE + 1) as i64],
    )?;
    let more = feed.len() > PAGE;
    feed.truncate(PAGE);
    feed.reverse();
    let thread = if let Some(root) = parent {
        messages(db, "m.room=?2 AND (m.id=?3 OR m.parent=?3) ORDER BY m.id", [me, room, root])?
    } else {
        vec![]
    };
    let agents = if user.local {
        list(db,"SELECT a.bot, a.handle, a.shared, p.name FROM channel_agents a JOIN people p ON p.id=a.bot WHERE room=? AND p.identity='bot:model' ORDER BY a.handle",[room])?
    } else {
        vec![]
    };
    Ok(
        json!({"agents":agents,"me":me,"edit":user.edit,"local":user.local,"rooms":rooms,"people":people,
        "feed":feed,"more":more,"thread":thread}),
    )
}

pub fn find(db: &Connection, me: i64, kind: &str, room: i64, query: &str) -> Result<Vec<Value>> {
    match kind {
        "pins" => messages(db, "m.pinned AND m.room=?2 ORDER BY m.id DESC", [me, room]),
        "saved" => messages(
            db,
            "EXISTS(SELECT 1 FROM saved WHERE person=?1 AND message=m.id)
            ORDER BY m.id DESC",
            [me],
        ),
        "threads" => messages(
            db,
            "m.parent IS NULL AND EXISTS(SELECT 1 FROM messages i
            WHERE i.parent=m.id AND NOT i.deleted AND (i.author=?1 OR m.author=?1))
            ORDER BY latest DESC LIMIT 100",
            [me],
        ),
        "search" if !query.trim().is_empty() => messages(
            db,
            "(instr(lower(m.body),lower(?2)) OR instr(lower(f.name),lower(?2)))
             AND NOT m.deleted ORDER BY m.id DESC LIMIT 100",
            params![me, query.trim()],
        ),
        "search" => Ok(vec![]),
        _ => Err(bad("Unknown view")),
    }
}

fn check_text(s: &str, max: usize) -> Result<&str> {
    let s = s.trim();
    if s.chars().count() > max || s.contains('\0') {
        return Err(bad("Text is too long or invalid"));
    }
    Ok(s)
}

fn attach(db: &Connection, id: i64, file: Upload) -> Result<()> {
    let name = check_text(&file.name, 180)?;
    let data = STANDARD.decode(file.data).map_err(|_| bad("Invalid attachment"))?;
    if name.is_empty()
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
        || data.is_empty()
        || data.len() > 5 * 1024 * 1024
    {
        return Err(bad("Choose a nonempty file up to 5 MB with a short filename"));
    }
    // Only known raster image signatures may be opened inline on the app origin.
    let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(&[255, 216, 255]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF89a") || data.starts_with(b"GIF87a") {
        "image/gif"
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "application/octet-stream"
    };
    db.execute("INSERT INTO files VALUES(?,?,?,?)", params![id, name, mime, data])?;
    Ok(())
}

pub fn change(db: &mut Connection, user: User, action: Action) -> Result<Value> {
    use Action::*;
    if !user.edit && !matches!(action, Save { .. } | Read { .. }) {
        return Err(denied());
    }
    let me = user.id;
    let tx = db.transaction()?;
    let mut result = json!({});
    match action {
        Profile { name, avatar } => {
            if !user.local {
                return Err(denied());
            }
            let name = check_text(&name, 40)?;
            if name.is_empty() || name.chars().any(char::is_control) || avatar >= 8 {
                return Err(bad("Choose a display name and avatar"));
            }
            tx.execute("UPDATE people SET name=?,avatar=? WHERE id=?", params![name, avatar, me])?;
        }
        Channel { name, topic } => {
            let name = name.trim().to_ascii_lowercase().replace(' ', "-");
            if name.is_empty()
                || name.len() > 48
                || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            {
                return Err(bad("Use letters, numbers, hyphens or underscores for the channel"));
            }
            if tx.execute(
                "INSERT OR IGNORE INTO rooms(name,topic) VALUES(?,?)",
                params![name, check_text(&topic, 140)?],
            )? == 0
            {
                return Err(bad("That channel already exists"));
            }
            result["room"] = tx.last_insert_rowid().into();
        }
        Topic { room, topic } => {
            if tx.execute(
                "UPDATE rooms SET topic=? WHERE id=? AND a IS NULL",
                params![check_text(&topic, 140)?, room],
            )? == 0
            {
                return Err(denied());
            }
        }
        Direct { person } => {
            if person == me
                || !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM people WHERE id=? AND identity NOT LIKE 'bot:%')",
                    [person],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Err(bad("Choose another member"));
            }
            let pair = [person.min(me), person.max(me)];
            tx.execute("INSERT OR IGNORE INTO rooms(a,b) VALUES(?,?)", pair)?;
            result["room"] = tx
                .query_row("SELECT id FROM rooms WHERE a=? AND b=?", pair, |r| r.get::<_, i64>(0))?
                .into();
        }
        Send { room, body, parent, file, nonce } => {
            room_access(&tx, me, room)?;
            if nonce.is_empty() || nonce.len() > 80 {
                return Err(bad("Invalid send identifier"));
            }
            if let Some(id) = tx
                .query_row(
                    "SELECT id FROM messages WHERE author=? AND nonce=?",
                    (me, &nonce),
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            {
                return Ok(json!({"id":id}));
            }
            if let Some(root) = parent {
                if !tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE id=? AND room=? AND parent IS NULL
                    AND (NOT deleted OR EXISTS(SELECT 1 FROM messages WHERE parent=? AND NOT deleted)))",
                    [root,room,root],|r|r.get::<_,bool>(0))? { return Err(bad("Thread unavailable")); }
            }
            let body = check_text(&body, 8000)?;
            if body.is_empty() && file.is_none() {
                return Err(bad("Add a message or file"));
            }
            tx.execute(
                "INSERT INTO messages(room,author,parent,body,created,nonce) VALUES(?,?,?,?,?,?)",
                params![room, me, parent, body, now(), nonce],
            )?;
            let id = tx.last_insert_rowid();
            if let Some(file) = file {
                attach(&tx, id, file)?;
            }
            result["id"] = id.into();
        }
        Edit { id, ref body } => {
            message_room(&tx, me, id)?;
            let body = check_text(body, 8000)?;
            if body.is_empty() {
                return Err(bad("Message is empty"));
            }
            if tx.execute(
                "UPDATE messages SET body=?,edited=? WHERE id=? AND author=? AND NOT deleted",
                params![body, now(), id, me],
            )? == 0
            {
                return Err(denied());
            }
        }
        Delete { id } => {
            message_room(&tx, me, id)?;
            if tx.execute("UPDATE messages SET deleted=1,body='',pinned=0 WHERE id=? AND author=? AND NOT deleted",[id,me])?==0 {
                return Err(denied());
            }
            tx.execute("DELETE FROM agent_requests WHERE message=?", [id])?;
            tx.execute("DELETE FROM files WHERE message=?", [id])?;
            tx.execute("DELETE FROM saved WHERE message=?", [id])?;
            tx.execute("DELETE FROM reactions WHERE message=?", [id])?;
        }
        React { id, .. } | Save { id } | Pin { id } => {
            message_room(&tx, me, id)?;
            if tx.query_row("SELECT deleted FROM messages WHERE id=?", [id], |r| {
                r.get::<_, bool>(0)
            })? {
                return Err(bad("This message has been removed"));
            }
            match action {
                React { emoji, .. } => {
                    if emoji.is_empty()
                        || emoji.len() > 32
                        || emoji.chars().any(char::is_whitespace)
                    {
                        return Err(bad("Invalid reaction"));
                    }
                    let args = params![id, me, emoji];
                    if tx.execute(
                        "DELETE FROM reactions WHERE message=? AND person=? AND emoji=?",
                        args,
                    )? == 0
                    {
                        tx.execute("INSERT INTO reactions VALUES(?,?,?)", args)?;
                    }
                }
                Save { .. } => {
                    if tx.execute("DELETE FROM saved WHERE person=? AND message=?", [me, id])? == 0
                    {
                        tx.execute("INSERT INTO saved VALUES(?,?)", [me, id])?;
                    }
                }
                _ => {
                    tx.execute("UPDATE messages SET pinned=NOT pinned WHERE id=?", [id])?;
                }
            }
        }
        Read { room, through } => {
            room_access(&tx, me, room)?;
            tx.execute("INSERT INTO cursors(person,room,through)
                SELECT ?1,?2,?3 WHERE EXISTS(SELECT 1 FROM messages WHERE room=?2 AND id=?3)
                ON CONFLICT(person,room) DO UPDATE SET through=excluded.through WHERE through<excluded.through",
                [me,room,through])?;
        }
    }
    tx.commit()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{Action::*, *};
    use hyper::StatusCode;

    fn user(db: &Connection, name: &str) -> User {
        let id = person(db, name, Some(name)).unwrap().unwrap();
        User { id, edit: true, local: false }
    }

    fn send(room: i64, nonce: i64) -> Action {
        Send {
            room,
            body: format!("Note {nonce}"),
            nonce: nonce.to_string(),
            file: None,
            parent: None,
        }
    }

    #[test]
    fn historic_bot_messages_remain_without_grain_bindings() -> Result<()> {
        let db = open(Path::new(":memory:"))?;
        let reader = user(&db, "Alice");
        db.execute_batch(
            "INSERT INTO people VALUES (2,'bot:scout','Scout',0),(3,'bot:grain:scout','Scout',1);
             INSERT INTO channel_agents VALUES (1,2,'recaps',1),(2,2,'updates',1),(1,3,'scout',0);
             INSERT INTO messages(id,room,author,parent,body,created,nonce) VALUES
               (1,1,1,NULL,'@recaps pins',1,'a'),(2,1,2,1,'Pinned messages',2,'b');",
        )?;
        db.execute_batch(include_str!("schema.sql"))?;
        let channel = state(&db, reader, 1, Some(1), None)?;
        assert_eq!(channel["agents"], json!([]));
        assert_eq!(state(&db, reader, 2, None, None)?["agents"], json!([]));
        assert_eq!(channel["thread"][1]["body"], "Pinned messages");
        assert_eq!(channel["thread"][1]["author"], 2);
        Ok(())
    }

    #[test]
    fn direct_messages_are_visible_only_to_the_pair() -> Result<()> {
        let mut db = open(Path::new(":memory:"))?;
        let a = user(&db, "Alice");
        let b = user(&db, "Bob");
        let c = user(&db, "Cleo");
        let direct = change(&mut db, a, Direct { person: b.id })?;
        assert_eq!(change(&mut db, b, Direct { person: a.id })?, direct);
        let room = direct["room"].as_i64().unwrap();
        let mut upload = send(room, 1);
        if let Send { file, .. } = &mut upload {
            *file = Some(Upload { name: "hello.txt".into(), data: STANDARD.encode("Hello") });
        }
        let id = change(&mut db, a, upload)?["id"].as_i64().unwrap();
        assert_eq!(file(&db, b.id, id)?.2, b"Hello");
        assert!(file(&db, c.id, id).is_err());
        assert_eq!(state(&db, c, room, None, None).unwrap_err().0, StatusCode::FORBIDDEN);
        assert!(change(&mut db, c, Save { id }).is_err());
        assert!(change(&mut db, c, send(room, 1)).is_err());
        assert!(find(&db, c.id, "search", 1, "note")?.is_empty());
        assert_eq!(find(&db, b.id, "search", 1, "note")?.len(), 1);
        assert!(change(&mut db, b, Delete { id }).is_err());
        Ok(())
    }

    #[test]
    fn reader_can_save_and_track_unread_without_editing() -> Result<()> {
        let mut db = open(Path::new(":memory:"))?;
        let a = user(&db, "Author");
        let b = User { edit: false, ..user(&db, "Reader") };
        let id = change(&mut db, a, send(1, 1))?["id"].as_i64().unwrap();
        assert_eq!(state(&db, b, 1, None, None)?["rooms"][0]["unread"], 1);
        for action in [
            send(1, 2),
            Pin { id },
            React { id, emoji: "🎉".into() },
            Topic { room: 1, topic: "changed".into() },
        ] {
            assert_eq!(change(&mut db, b, action).unwrap_err().0, StatusCode::FORBIDDEN);
        }
        change(&mut db, b, Read { room: 1, through: id })?;
        assert_eq!(state(&db, b, 1, None, None)?["rooms"][0]["unread"], 0);
        change(&mut db, b, Save { id })?;
        assert_eq!(find(&db, b.id, "saved", 1, "")?.len(), 1);
        assert!(find(&db, a.id, "saved", 1, "")?.is_empty());
        Ok(())
    }

    #[test]
    fn retried_sends_and_pagination_do_not_duplicate_messages() -> Result<()> {
        let mut db = open(Path::new(":memory:"))?;
        let a = user(&db, "Author");
        for i in 0..=PAGE as i64 {
            let original = change(&mut db, a, send(1, i))?;
            assert_eq!(change(&mut db, a, send(1, i))?, original);
        }
        let current = state(&db, a, 1, None, None)?;
        assert_eq!(current["more"], true);
        assert_eq!(current["feed"].as_array().unwrap().len(), PAGE);
        let prev = state(&db, a, 1, None, current["feed"][0]["id"].as_i64())?;
        assert_eq!(prev["more"], false);
        assert_eq!(prev["feed"].as_array().unwrap().len(), 1);
        assert_eq!(prev["feed"][0]["body"], "Note 0");
        Ok(())
    }
}
