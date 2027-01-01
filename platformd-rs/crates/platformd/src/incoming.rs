//! Short-lived call invitations. The broker's single SQLite connection owns the
//! temporary table. A restart clears it. Only consent survives a restart.
//! The process-wide watch carries no data and is only a wakeup hint.
use anyhow::Result;
use darude_broker::{Broker, Db};
use darude_runtime::now_millis;
use rusqlite::{params, Connection};
use std::sync::LazyLock;
use tokio::sync::watch;
use uuid::Uuid;

use crate::{notifications, owners};

static CHANGED: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::channel(()).0);

pub fn subscribe() -> watch::Receiver<()> {
    CHANGED.subscribe()
}
pub fn wake() {
    CHANGED.send_replace(());
}

pub fn configure(
    broker: &Broker,
    user: &str,
    device: &str,
    instance: &str,
    enable: bool,
) -> Result<bool> {
    let db = broker.db();
    let grant = if enable {
        let Some(grant) = notifications::access(broker, user, instance)? else { return Ok(false) };
        if notifications::senders(broker, Some(instance))?.is_empty() {
            return Ok(false);
        }
        Some(grant)
    } else {
        None
    };
    let changed = db.with(|c| -> rusqlite::Result<bool> {
        let owned: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM launcher_devices
             WHERE id=? AND user_id=? AND challenge IS NULL)",
            params![device, user],
            |r| r.get(0),
        )?;
        if !owned {
            return Ok(false);
        }
        if let Some(grant) = grant {
            c.execute(
                "INSERT INTO launcher_call_grants(id,device_id,instance_id,grant_id)
                 VALUES(?,?,?,?) ON CONFLICT(device_id,instance_id) DO UPDATE SET
                    grant_id=excluded.grant_id, id=excluded.id
                 WHERE grant_id != excluded.grant_id",
                params![Uuid::new_v4().to_string(), device, instance, grant],
            )?;
        } else {
            c.execute(
                "DELETE FROM launcher_call_grants WHERE device_id=? AND instance_id=?",
                params![device, instance],
            )?;
        }
        Ok(true)
    })?;
    wake();
    Ok(changed)
}

fn init(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS ringing(
        event TEXT NOT NULL, consent TEXT NOT NULL, instance TEXT NOT NULL,
        authority TEXT NOT NULL, call TEXT NOT NULL, recipient TEXT NOT NULL,
        caller TEXT NOT NULL, required TEXT NOT NULL, expires INTEGER NOT NULL,
        PRIMARY KEY(consent,call))",
    )?;
    Ok(())
}

pub(crate) fn ring(
    db: &Db,
    instance: &str,
    authority: &str,
    call: &str,
    caller: &str,
    required: &str,
    users: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let expires = now_millis() + 30_000;
    let inserted = db.with(|c| -> rusqlite::Result<usize> {
        init(c)?;
        let mut insert = c.prepare(
            "INSERT OR IGNORE INTO ringing
              SELECT ?1,g.id,?2,?3,?4,?5,?6,?7,?8 FROM launcher_call_grants g
              JOIN launcher_devices d ON g.device_id=d.id
              WHERE g.instance_id=?2 AND d.user_id=?5 AND d.challenge IS NULL",
        )?;
        // Every enrolled device for one user shares a dismissal ID.
        let mut count = 0;
        for user in users {
            count += insert.execute(params![
                Uuid::new_v4().to_string(),
                instance,
                authority,
                call,
                user,
                caller,
                required,
                expires
            ])?;
        }
        Ok(count)
    })?;
    if inserted == 0 {
        return Ok(());
    }
    wake();
    let db = db.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        if db
            .with(|c| c.execute("DELETE FROM ringing WHERE expires<=?", [expires]))
            .is_ok_and(|n| n > 0)
        {
            wake();
        }
    });
    Ok(())
}

pub(crate) fn end(db: &Db, instance: &str, call: &str, recipient: &str) -> Result<()> {
    let n = db.with(|c| {
        init(c)?;
        c.execute(
            "DELETE FROM ringing WHERE instance=?1 AND call=?2 AND (?3='' OR recipient=?3)",
            params![instance, call, recipient],
        )
    })?;
    if n > 0 {
        wake();
    }
    Ok(())
}

pub struct Invite {
    pub event: String,
    pub instance: String,
    pub call: String,
    pub caller: String,
    pub remaining_ms: i64,
    pub rights: Vec<String>,
}

// A launcher credential never authorizes access to media or a grain session.
// Re-check both sides of the grant before showing or accepting an invitation.
pub fn current(
    broker: &Broker,
    device: &str,
    user: &str,
    event: Option<&str>,
) -> Result<Option<Invite>> {
    let db = broker.db();
    let now = now_millis();
    let rows = db.with(|c| {
        init(c)?;
        let mut stmt = c.prepare(
            "SELECT r.event,r.instance,r.call,r.caller,r.expires,r.required,r.authority,g.grant_id
            FROM ringing r JOIN launcher_call_grants g ON r.consent=g.id
            JOIN launcher_devices d ON d.id=g.device_id
            WHERE d.id=?1 AND d.user_id=?2 AND r.recipient=?2 AND r.expires>?3
            AND (?4 IS NULL OR r.event=?4) ORDER BY r.expires DESC,r.rowid DESC",
        )?;
        let rows = stmt.query_map(params![device, user, now, event], |r| {
            Ok((
                Invite {
                    event: r.get(0)?,
                    instance: r.get(1)?,
                    call: r.get(2)?,
                    caller: r.get(3)?,
                    remaining_ms: r.get::<_, i64>(4)? - now,
                    rights: Vec::new(),
                },
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })?;
    for (mut invite, required, authority, grant) in rows {
        if broker.is_severed(&authority) || broker.is_severed(&grant) {
            continue;
        }
        let Some(access) = owners::check_app_access_full(broker, &db, user, &invite.instance)?
        else {
            continue;
        };
        if access.cap_id.as_deref() != Some(&grant) {
            continue;
        }
        invite.rights = serde_json::from_str(&access.rights_json)?;
        if required.is_empty() || invite.rights.iter().any(|r| r == "owner" || r == &required) {
            return Ok(Some(invite));
        }
    }
    Ok(None)
}

// Exactly one phone can claim a still-live event. A later tap on a stale
// notification must never reopen an ended call or consume its replacement.
pub fn consume(db: &Db, device: &str, user: &str, event: &str) -> Result<bool> {
    let n = db.with(|c| {
        c.execute(
            "DELETE FROM ringing WHERE event=?1 AND recipient=?2
        AND expires>?3 AND EXISTS(SELECT 1 FROM ringing r
            JOIN launcher_call_grants g ON g.id=r.consent
            WHERE r.event=?1 AND g.device_id=?4)",
            params![event, user, now_millis(), device],
        )
    })?;
    if n > 0 {
        wake();
    }
    Ok(n > 0)
}
