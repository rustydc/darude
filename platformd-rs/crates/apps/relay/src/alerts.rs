//! Relay computes the audience from a committed message and personal settings.
//! In grain mode Darude applies its independent subscription and access checks.
//! Standalone servers hold browser endpoints and send encrypted Web Push directly.
use crate::{bad, store, App, Mode, Result};
use futures::{stream, StreamExt};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

pub fn settings(app: &App, me: i64, room: i64, body: &Value) -> Result<Value> {
    let db = app.db.borrow();
    store::room_access(&db, me, room)?;
    if let Some(level) = body["level"].as_str() {
        if !matches!(level, "all" | "off" | "mentions") {
            return Err(bad("Choose an alert level"));
        }
        db.execute(
            "INSERT INTO alerts(person,room,level) VALUES(?,?,?)
            ON CONFLICT(person,room) DO UPDATE SET level=excluded.level",
            params![me, room, level],
        )?;
        if level == "off" {
            app.calls.borrow_mut().silence(room, me);
        }
        app.update();
    }
    let Some(vapid) = &app.vapid else { return Ok(json!({})) };
    let sub = &body["subscription"];
    let endpoint = sub["endpoint"].as_str().unwrap_or_default();
    if body["enable"] == true {
        let p256dh = sub["keys"]["p256dh"].as_str().unwrap_or_default();
        let auth = sub["keys"]["auth"].as_str().unwrap_or_default();
        if !provider(endpoint)
            || p256dh.len() > 100
            || auth.len() > 32
            || darude_web_push::validate_keys(p256dh, auth).is_err()
        {
            return Err(bad("Unsupported Web Push subscription"));
        }
        // Refresh the same browser subscription if its keys rotate.
        db.execute("INSERT INTO devices(endpoint,person,p256dh,auth) VALUES(?,?,?,?)
          ON CONFLICT(endpoint) DO UPDATE SET person=excluded.person,p256dh=excluded.p256dh,auth=excluded.auth",
          params![endpoint,me,p256dh,auth])?;
    } else if body["enable"] == false {
        db.execute("DELETE FROM devices WHERE endpoint=? AND person=?", params![endpoint, me])?;
    }
    let enabled = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM devices WHERE endpoint=? AND person=?)",
        params![endpoint, me],
        |r| r.get::<_, bool>(0),
    )?;
    Ok(json!({"key":vapid.public_key_b64(),"enabled":enabled}))
}

// Browser endpoints are user input. Only connect to actual push services,
// over standard HTTPS, without following redirects.
fn provider(endpoint: &str) -> bool {
    if endpoint.len() > 4096 {
        return false;
    }
    let Ok(url) = url::Url::parse(endpoint) else { return false };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.path().len() <= 1
    {
        return false;
    }
    let host = url.host_str().unwrap_or("");
    matches!(
        host,
        "fcm.googleapis.com" | "updates.push.services.mozilla.com" | "web.push.apple.com"
    ) || host.ends_with(".push.apple.com")
        || host.ends_with(".notify.windows.com")
}

struct Notice {
    room: i64,
    parent: Option<i64>,
    title: String,
    body: String,
    users: Vec<(i64, String)>,
}

fn handle_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-')
}

// The picker and push delivery must agree on the exact text to insert.
// Allocate across the workspace, even in DMs, so membership and read state
// can't change the meaning of a mention. Reserve agent handles first.
pub fn handles(db: &Connection) -> Result<HashMap<i64, String>> {
    let mut taken = db
        .prepare_cached("SELECT handle FROM channel_agents")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let mut stmt = db.prepare_cached(
        "SELECT p.id,p.name,a.handle FROM people p LEFT JOIN darude_agents a ON a.person=p.id
         WHERE p.identity NOT LIKE 'bot:%' ORDER BY a.handle IS NULL,p.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut handles = HashMap::new();
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        let mut handle = match row.get::<_, Option<String>>(2)? {
            Some(agent) => agent,
            None => row
                .get::<_, String>(1)?
                .split(|c| !handle_char(c))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("_"),
        };
        if handle.is_empty() {
            handle = format!("member_{id}");
        }
        if !taken.insert(handle.to_lowercase()) {
            handle.push_str(&format!("_{id}"));
            while !taken.insert(handle.to_lowercase()) {
                handle.push('_');
            }
        }
        handles.insert(id, handle);
    }
    Ok(handles)
}

pub fn mentions(text: &str) -> Vec<String> {
    text.split(|c| !handle_char(c) && c != '@')
        .filter_map(|s| s.strip_prefix('@'))
        .map(str::to_lowercase)
        .collect()
}

fn audience(db: &Connection, id: i64) -> Result<Option<Notice>> {
    let Some((room, parent, text, name, private)) = db
        .query_row(
            "SELECT m.room,m.parent,m.body,r.name,r.creator IS NOT NULL
         FROM messages m JOIN conversations r ON m.room=r.id WHERE m.id=? AND NOT m.deleted",
            [id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, bool>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut stmt = db.prepare(&format!(
        "SELECT p.id,p.identity,coalesce(a.level,'mentions'),
        EXISTS(SELECT 1 FROM messages prev WHERE (prev.id=m.parent OR prev.parent=m.parent)
                    AND prev.author=p.id AND NOT prev.deleted AND prev.id<m.id) AS participant
        FROM messages m JOIN conversations r ON m.room=r.id JOIN people p
        LEFT JOIN alerts a ON a.person=p.id AND a.room=m.room
        LEFT JOIN cursors c ON c.person=p.id AND c.room=m.room
        WHERE m.id=? AND p.id!=m.author AND {}
        AND p.identity NOT LIKE 'bot:%' AND coalesce(c.through,0)<m.id",
        store::VISIBLE.replace("?1", "p.id")
    ))?;
    let mut rows = stmt.query([id])?;
    let mut users = vec![];
    let mentions = mentions(&text);
    let handles = if mentions.is_empty() { HashMap::new() } else { handles(db)? };
    while let Some(r) = rows.next()? {
        let id = r.get(0)?;
        let mode: String = r.get(2)?;
        if mode != "off"
            && (mode == "all"
                || name.is_none()
                || r.get::<_, bool>(3)?
                || handles.get(&id).is_some_and(|h| mentions.contains(&h.to_lowercase())))
        {
            users.push((id, r.get(1)?));
        }
    }
    let title = match name {
        Some(_) if private => "Relay · Private channel".into(),
        Some(s) => format!("Relay · #{s}"),
        None => "Relay · Direct message".into(),
    };
    let body =
        if parent.is_some() { "New reply in a thread" } else { "You have a new message" }.into();
    Ok(Some(Notice { room, parent, title, body, users }))
}

pub fn dispatch(app: &Rc<App>, id: i64) {
    let app = app.clone();
    tokio::task::spawn_local(async move {
        // Acknowledge messages already seen in an active tab before buzzing a phone.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let Ok(Some(n)) = audience(&app.db.borrow(), id) else { return };
        if n.users.is_empty() {
            return;
        }
        let tag = format!("relay-{}", n.room);
        if matches!(app.mode, Mode::Grain) {
            let Some(cap) = app.notify.borrow().clone() else { return };
            let ids: Vec<_> = n
                .users
                .iter()
                .filter_map(|(_, identity)| identity.strip_prefix("darude:"))
                .collect();
            // The dedicated method is unavailable on owner-only hosts. Never
            // fall back to notify(), which would ignore recipient fields there.
            for group in ids.chunks(1024) {
                let mut req = cap.notify_users_request();
                let mut p = req.get();
                p.set_title(&n.title);
                p.set_body(&n.body);
                p.set_tag(&tag);
                let mut users = p.init_recipients(group.len() as u32);
                for (i, user) in group.iter().enumerate() {
                    users.set(i as u32, *user);
                }
                if req.send().promise.await.is_err() {
                    eprintln!("Relay notification declined or unavailable");
                }
            }
            return;
        }
        let Some(vapid) = &app.vapid else { return };
        let payload =
            json!({"title":n.title,"body":n.body,"tag":tag,"room":n.room,"parent":n.parent})
                .to_string();
        let Ok(devices) =
            store::list(&app.db.borrow(), "SELECT endpoint,person,p256dh,auth FROM devices", [])
        else {
            return;
        };
        let deliveries =
            devices.iter().filter(|d| n.users.iter().any(|(uid, _)| d["person"] == *uid));
        let contact =
            std::env::var("RELAY_PUSH_CONTACT").unwrap_or_else(|_| "https://localhost".into());
        stream::iter(deliveries)
            .for_each_concurrent(8, |d| async {
                let endpoint = d["endpoint"].as_str().unwrap_or_default();
                if !provider(endpoint) {
                    return;
                }
                match vapid
                    .deliver(
                        &app.client,
                        &contact,
                        endpoint,
                        d["p256dh"].as_str().unwrap_or_default(),
                        d["auth"].as_str().unwrap_or_default(),
                        payload.as_bytes(),
                    )
                    .await
                {
                    Ok(false) => {
                        let _ = app.db.borrow().execute(
                            "DELETE FROM devices WHERE endpoint=? AND auth=?",
                            params![endpoint, d["auth"].as_str()],
                        );
                    }
                    Err(_) => eprintln!("Relay Web Push delivery failed"),
                    _ => {}
                }
            })
            .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn push_hosts_are_restricted() {
        assert!(provider("https://fcm.googleapis.com/fcm/send/example"));
        assert!(provider("https://web.push.apple.com/example"));
        for url in [
            "http://fcm.googleapis.com/x",
            "https://127.0.0.1/x",
            "https://web.push.apple.com.example/x",
            "https://user@web.push.apple.com/x",
            "https://web.push.apple.com:444/x",
        ] {
            assert!(!provider(url));
        }
    }
    #[test]
    fn autocomplete_handles_notify_just_the_selected_member() -> Result<()> {
        let db = store::open(std::path::Path::new(":memory:"))?;
        db.execute_batch(
            "INSERT INTO people VALUES(1,'darude:a','Alice',0),(2,'darude:b','Sam Lee',1),
                (3,'darude:c','sam  lee',2),(4,'darude:d','Renée O’Neil',3),
                (5,'darude:e','Tars',4),(6,'darude:f','Team Assistant',5),
                (7,'darude:g','🌻',6),(8,'bot:model','Assistant',7);
             INSERT INTO darude_agents VALUES(6,'tars');
             INSERT INTO channel_agents VALUES(1,8,'helper',1);
             INSERT INTO people VALUES(9,'darude:h','Helper',0);",
        )?;
        let user = store::User { id: 1, edit: true, local: false };
        let state = store::state(&db, user, 1, None, None)?;
        for (id, handle) in [
            (2, "Sam_Lee"),
            (3, "sam_lee_3"),
            (4, "Renée_O_Neil"),
            (5, "Tars_5"),
            (6, "tars"),
            (7, "member_7"),
            (9, "Helper_9"),
        ] {
            let member =
                state["people"].as_array().unwrap().iter().find(|p| p["id"] == id).unwrap();
            assert_eq!(member["mentionHandle"], handle);
            db.execute(
                "INSERT INTO messages(id,author,room,body,created,nonce) VALUES(?,1,1,?,1,?)",
                params![id, format!("Hi @{handle}!"), handle],
            )?;
            let notice = audience(&db, id)?.unwrap();
            assert_eq!(notice.users.iter().map(|u| u.0).collect::<Vec<_>>(), vec![id]);
        }
        Ok(())
    }
    #[test]
    fn restricted_audience_checks_current_membership() -> Result<()> {
        let db = store::open(std::path::Path::new(":memory:"))?;
        db.execute_batch(
            "INSERT INTO people VALUES(1,'darude:a','Alice',0),(2,'darude:b','Bob',1),
                (3,'darude:c','Cathy',2),(4,'darude:d','Dan',3);
            INSERT INTO rooms(id,name) VALUES(4,'plans'),(5,'group:1,2,3');
            INSERT INTO restricted_rooms VALUES(4,1,NULL),(5,NULL,'1,2,3');
            INSERT INTO room_members VALUES(4,1),(4,2),(5,1),(5,2),(5,3);
            INSERT INTO messages(id,author,room,body,created,nonce) VALUES
                (1,1,4,'@Bob @Cathy',1,'a'),(2,1,5,'Hello',2,'b');
            INSERT INTO alerts VALUES(3,4,'all'),(4,5,'all');",
        )?;
        let notice = audience(&db, 1)?.unwrap();
        assert_eq!(notice.users, vec![(2, "darude:b".into())]);
        assert!(!notice.title.contains("plans"));
        assert_eq!(
            audience(&db, 2)?.unwrap().users,
            vec![(2, "darude:b".into()), (3, "darude:c".into())]
        );
        db.execute("DELETE FROM room_members WHERE room=4 AND person=2", [])?;
        assert!(audience(&db, 1)?.unwrap().users.is_empty());
        Ok(())
    }
    #[test]
    fn private_alerts_and_mutes() -> Result<()> {
        let db = store::open(std::path::Path::new(":memory:"))?;
        db.execute_batch("INSERT INTO people VALUES(1,'darude:a','Alice',0),(2,'darude:b','Bob',1),(3,'darude:c','Cathy',2);
            INSERT INTO rooms(id,a,b) VALUES(4,1,2);
            INSERT INTO messages(id,author,room,body,created,nonce) VALUES
            (1,1,4,'Secret @Cathy',1,'a'),(2,1,1,'Hello @Bob',2,'b');
            INSERT INTO messages(id,author,room,body,created,nonce,parent) VALUES(3,2,1,'Reply',3,'c',2);
            INSERT INTO alerts VALUES(3,4,'all');")?;
        assert_eq!(audience(&db, 1)?.unwrap().users, vec![(2, "darude:b".into())]);
        assert!(!audience(&db, 1)?.unwrap().body.contains("Secret"));
        assert_eq!(audience(&db, 2)?.unwrap().users, vec![(2, "darude:b".into())]);
        assert_eq!(audience(&db, 3)?.unwrap().users, vec![(1, "darude:a".into())]);
        db.execute_batch(
            "INSERT INTO alerts VALUES(2,4,'off');INSERT INTO cursors VALUES(2,1,2);",
        )?;
        assert!(audience(&db, 1)?.unwrap().users.is_empty());
        assert!(audience(&db, 2)?.unwrap().users.is_empty());
        Ok(())
    }
}
