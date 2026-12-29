//! Channel lifecycle is shared. Sidebar layout belongs to a single member.
use crate::{bad, denied, store, Error, Result, User};
use hyper::StatusCode;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

pub fn active(db: &Connection, room: i64) -> Result<()> {
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM channel_info WHERE room=? AND archived)",
        [room],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(bad("This channel is archived and read-only"));
    }
    Ok(())
}

pub fn writable(db: &Connection, me: i64, room: i64) -> Result<()> {
    store::room_access(db, me, room)?;
    active(db, room)
}

// The caller must already have access. Keep the landing channel available
// for new accounts, invalid deep links and revoked memberships.
pub fn can_archive(db: &Connection, user: User, owner: bool, room: i64) -> Result<bool> {
    if !user.edit || room == 1 {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations r LEFT JOIN channel_info i ON i.room=r.id
         WHERE r.id=?1 AND r.name IS NOT NULL AND
         (r.creator=?2 OR (r.public AND (?3 OR i.created_by=?2))))",
        (room, user.id, owner),
        |r| r.get(0),
    )?)
}

pub fn archive(
    db: &mut Connection,
    user: User,
    owner: bool,
    room: i64,
    archived: bool,
) -> Result<()> {
    let tx = db.transaction()?;
    store::room_access(&tx, user.id, room)?;
    if !can_archive(&tx, user, owner, room)? {
        return Err(denied());
    }
    tx.execute(
        "INSERT INTO channel_info(room,archived) VALUES(?,?)
         ON CONFLICT(room) DO UPDATE SET archived=excluded.archived",
        (room, archived),
    )?;
    if archived {
        // Invalidate pending replies and preview tickets even if a channel is
        // restored before the provider responds. Keep completed history.
        tx.execute(
            "UPDATE agent_requests SET status='cancelled' WHERE status='working'
             AND message IN (SELECT id FROM messages WHERE room=?)",
            [room],
        )?;
        tx.execute(
            "DELETE FROM link_previews WHERE title IS NULL
             AND message IN (SELECT id FROM messages WHERE room=?)",
            [room],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[derive(Deserialize, Serialize, Default)]
pub struct Section {
    name: String,
    #[serde(default)]
    collapsed: bool,
    rooms: Vec<i64>,
}

#[derive(Deserialize, Serialize)]
pub struct Layout {
    revision: i64,
    sections: Vec<Section>,
}

pub fn layout(db: &Connection, me: i64, rooms: &[Value]) -> Result<Layout> {
    let saved: Option<(i64, String)> = db
        .query_row("SELECT revision,sections FROM sidebars WHERE person=?", [me], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    let (revision, mut sections) = match saved {
        Some((rev, data)) => (
            rev,
            serde_json::from_str::<Vec<Section>>(&data)
                .map_err(|_| bad("Invalid sidebar settings"))?,
        ),
        None => (0, vec![Section::default()]),
    };
    // Never return stale private room IDs after losing access. Unplaced
    // channels, including ones created while editing, go into Channels.
    let ids = rooms.iter().filter(|r| r["name"].is_string()).map(|r| r["id"].as_i64().unwrap());
    let mut remaining: HashSet<_> = ids.clone().collect();
    for section in &mut sections {
        section.rooms.retain(|id| remaining.remove(id));
    }
    let default = sections.last_mut().ok_or_else(|| bad("Missing Channels section"))?;
    default.rooms.extend(ids.filter(|id| remaining.contains(id)));
    Ok(Layout { revision, sections })
}

pub fn save(db: &Connection, me: i64, mut layout: Layout) -> Result<()> {
    let Some((default, custom)) = layout.sections.split_last_mut() else {
        return Err(bad("Missing Channels section"));
    };
    if !default.name.is_empty() || custom.len() > 50 {
        return Err(bad("Use up to 50 custom sections followed by Channels"));
    }
    let mut names = HashSet::new();
    for section in custom {
        let name = store::check_text(&section.name, 40)?;
        if name.is_empty()
            || name.chars().any(char::is_control)
            || !names.insert(name.to_lowercase())
        {
            return Err(bad("Give each section a unique name"));
        }
        section.name = name.to_owned();
    }
    let mut stmt = db.prepare(&format!(
        "SELECT r.id FROM conversations r WHERE r.name IS NOT NULL AND {}",
        store::VISIBLE
    ))?;
    let mut available =
        stmt.query_map([me], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
    for id in layout.sections.iter().flat_map(|s| &s.rooms) {
        if !available.remove(id) {
            return Err(bad("Channel unavailable or listed twice. Reopen the organizer."));
        }
    }
    let data = serde_json::to_string(&layout.sections).map_err(|_| bad("Invalid sections"))?;
    // Two devices may be editing the same layout. Never silently overwrite a
    // newer arrangement with a stale save or collapse gesture.
    let changed = db.execute(
        "INSERT INTO sidebars(person,revision,sections)
         SELECT ?1,?2+1,?3 WHERE ?2=coalesce((SELECT revision FROM sidebars WHERE person=?1),0)
         ON CONFLICT(person) DO UPDATE SET revision=excluded.revision, sections=excluded.sections",
        params![me, layout.revision, data],
    )?;
    if changed == 0 {
        return Err(Error(StatusCode::CONFLICT, "Your sidebar changed. Reopen the organizer."));
    }
    Ok(())
}
