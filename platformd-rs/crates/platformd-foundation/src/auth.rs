// Shell auth — scrypt passwords, cookie sessions, single-use setup
// tokens. Direct port of packages/platformd/src/auth.ts; same scrypt
// parameters and same hash format so existing user_credentials rows
// roundtrip without rehashing.
//
// Hash format on disk:  scrypt$N$r$p$saltHex$hashHex
//                       N=32768 r=8 p=1 keylen=32, matching the TS.

use anyhow::{anyhow, Result};
use base64::Engine;
use darude_broker::Db;
use rand::RngCore;
use rusqlite::params;
use scrypt::{scrypt, Params};

const SCRYPT_LOG_N: u8 = 15; // N=32768
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const SCRYPT_KEYLEN: usize = 32;

pub const SESSION_COOKIE_NAME: &str = "darude_session";
pub const TAB_COOKIE_NAME: &str = "darude_tab";
/// Sliding idle timeout: a session expires this long after its LAST use,
/// and every use pushes it out again — a login in daily use never lapses.
pub const SESSION_IDLE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

pub fn hash_password(password: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let params = Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, SCRYPT_KEYLEN)
        .map_err(|e| anyhow!("scrypt params: {e}"))?;
    let mut out = vec![0u8; SCRYPT_KEYLEN];
    scrypt(password.as_bytes(), &salt, &params, &mut out).map_err(|e| anyhow!("scrypt: {e}"))?;
    Ok(format!(
        "scrypt${}${}${}${}${}",
        1u32 << SCRYPT_LOG_N,
        SCRYPT_R,
        SCRYPT_P,
        hex::encode(salt),
        hex::encode(&out),
    ))
}

pub fn verify_password(password: &str, encoded: &str) -> bool {
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 6 || parts[0] != "scrypt" {
        return false;
    }
    let n: u32 = match parts[1].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let r: u32 = match parts[2].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let p: u32 = match parts[3].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let salt = match hex::decode(parts[4]) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let expected = match hex::decode(parts[5]) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let log_n = (n as f64).log2() as u8;
    let params = match Params::new(log_n, r, p, expected.len()) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mut actual = vec![0u8; expected.len()];
    if scrypt(password.as_bytes(), &salt, &params, &mut actual).is_err() {
        return false;
    }
    constant_time_eq(&actual, &expected)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: String,
    pub user_id: String,
    pub created_at: i64,
    pub last_used_at: i64,
    pub expires_at: i64,
    pub user_agent: Option<String>,
}

pub(crate) fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&buf)
}

pub fn create_session(db: &Db, user_id: &str, user_agent: Option<&str>) -> Result<SessionRow> {
    let now = wall_clock_millis();
    let token = random_token(32);
    let expires = now + SESSION_IDLE_TTL_MS;
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO sessions (id, user_id, created_at, last_used_at, expires_at, user_agent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![token, user_id, now, now, expires, user_agent],
        )?;
        Ok(())
    })?;
    Ok(SessionRow {
        id: token,
        user_id: user_id.into(),
        created_at: now,
        last_used_at: now,
        expires_at: expires,
        user_agent: user_agent.map(|s| s.into()),
    })
}

pub fn find_session(db: &Db, token: &str) -> Result<Option<SessionRow>> {
    let now = wall_clock_millis();
    let row =
        db.with(|c| -> Result<Option<SessionRow>> {
            let res: Option<(String, String, i64, i64, i64, Option<String>)> = c
                .query_row(
                    "SELECT id, user_id, created_at, last_used_at, expires_at, user_agent
                 FROM sessions WHERE id = ?1",
                    params![token],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .ok();
            Ok(res.map(|(id, user_id, created_at, last_used_at, expires_at, user_agent)| {
                SessionRow { id, user_id, created_at, last_used_at, expires_at, user_agent }
            }))
        })?;
    let Some(row) = row else { return Ok(None) };
    if row.expires_at < now {
        delete_session(db, token)?;
        return Ok(None);
    }
    let expires_at = now + SESSION_IDLE_TTL_MS;
    db.with(|c| -> Result<()> {
        c.execute(
            "UPDATE sessions SET last_used_at = ?1, expires_at = ?2 WHERE id = ?3",
            params![now, expires_at, token],
        )?;
        Ok(())
    })?;
    Ok(Some(SessionRow { last_used_at: now, expires_at, ..row }))
}

pub fn delete_session(db: &Db, token: &str) -> Result<()> {
    db.with(|c| -> Result<()> {
        c.execute("DELETE FROM sessions WHERE id = ?1", params![token])?;
        Ok(())
    })
}

/// Single-use setup token. Generated and printed when there's no admin
/// user yet; the operator visits /setup?token=... to create the first
/// admin. Reuses an existing unexpired token if one is around.
pub fn ensure_setup_token(db: &Db) -> Result<Option<String>> {
    let now = wall_clock_millis();
    let admin_count: i64 = db
        .with(|c| c.query_row("SELECT COUNT(*) FROM users WHERE is_admin = 1", [], |r| r.get(0)))?;
    if admin_count > 0 {
        return Ok(None);
    }
    let existing: Option<(String, i64, Option<i64>)> = db.with(|c| {
        c.query_row(
            "SELECT token, expires_at, used_at FROM setup_tokens ORDER BY created_at DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    });
    if let Some((tok, expires_at, used_at)) = existing {
        if used_at.is_none() && expires_at > now {
            return Ok(Some(tok));
        }
    }
    let token = random_token(24);
    let expires = now + 24 * 60 * 60 * 1000;
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO setup_tokens (token, created_at, expires_at, used_at)
             VALUES (?1, ?2, ?3, NULL)",
            params![token, now, expires],
        )?;
        Ok(())
    })?;
    Ok(Some(token))
}

pub fn consume_setup_token(db: &Db, token: &str) -> Result<bool> {
    let now = wall_clock_millis();
    let row: Option<(String, i64, Option<i64>)> = db.with(|c| {
        c.query_row(
            "SELECT token, expires_at, used_at FROM setup_tokens WHERE token = ?1",
            params![token],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok()
    });
    let Some((_, expires_at, used_at)) = row else {
        return Ok(false);
    };
    if used_at.is_some() || expires_at < now {
        return Ok(false);
    }
    db.with(|c| -> Result<()> {
        c.execute("UPDATE setup_tokens SET used_at = ?1 WHERE token = ?2", params![now, token])?;
        Ok(())
    })?;
    Ok(true)
}

pub fn parse_cookies(header: Option<&str>) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Some(h) = header else { return out };
    for part in h.split(';') {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            let v =
                urlencoding::decode(v).map(|c| c.into_owned()).unwrap_or_else(|_| v.to_string());
            out.insert(k.to_string(), v);
        }
    }
    out
}

pub fn wall_clock_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_verifies() {
        let h = hash_password("hunter2").unwrap();
        assert!(verify_password("hunter2", &h));
        assert!(!verify_password("hunter3", &h));
    }

    #[test]
    fn hash_format_matches_ts() {
        let h = hash_password("abc").unwrap();
        let parts: Vec<&str> = h.split('$').collect();
        assert_eq!(parts.len(), 6);
        assert_eq!(parts[0], "scrypt");
        assert_eq!(parts[1], "32768");
        assert_eq!(parts[2], "8");
        assert_eq!(parts[3], "1");
        assert_eq!(parts[4].len(), 32); // 16 bytes hex
        assert_eq!(parts[5].len(), 64); // 32 bytes hex
    }

    #[test]
    fn session_roundtrip() {
        let db = Db::memory().unwrap();
        // Need a user for the foreign-key-less sessions insert.
        db.with(|c| {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES ('u1', 'user', 'x', 0)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO users (id, handle, display_name, is_admin, created_at) VALUES ('u1','u','U',0,0)",
                [],
            )
            .unwrap();
        });
        let s = create_session(&db, "u1", Some("ua")).unwrap();
        let found = find_session(&db, &s.id).unwrap().unwrap();
        assert_eq!(found.user_id, "u1");
        delete_session(&db, &s.id).unwrap();
        assert!(find_session(&db, &s.id).unwrap().is_none());
    }

    #[test]
    fn a_used_session_slides_and_an_idle_one_lapses() {
        let db = Db::memory().unwrap();
        db.with(|c| {
            c.execute(
                "INSERT INTO objects (id, type, name, created_at) VALUES ('u1', 'user', 'x', 0)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO users (id, handle, display_name, is_admin, created_at) VALUES ('u1','u','U',0,0)",
                [],
            )
            .unwrap();
        });
        let set_expiry = |id: &str, at: i64| {
            db.with(|c| {
                c.execute("UPDATE sessions SET expires_at = ?1 WHERE id = ?2", params![at, id])
                    .unwrap();
            });
        };
        // A session one minute from expiring is used: pushed out a full
        // idle window from now.
        let s = create_session(&db, "u1", None).unwrap();
        set_expiry(&s.id, wall_clock_millis() + 60_000);
        let found = find_session(&db, &s.id).unwrap().unwrap();
        assert!(found.expires_at > wall_clock_millis() + SESSION_IDLE_TTL_MS - 60_000);
        let stored: i64 = db.with(|c| {
            c.query_row("SELECT expires_at FROM sessions WHERE id = ?1", params![s.id], |r| {
                r.get(0)
            })
            .unwrap()
        });
        assert_eq!(stored, found.expires_at, "the new expiry is persisted");
        // One that sat idle past its window is gone.
        set_expiry(&s.id, wall_clock_millis() - 1);
        assert!(find_session(&db, &s.id).unwrap().is_none());
    }

    #[test]
    fn setup_token_lifecycle() {
        let db = Db::memory().unwrap();
        let t1 = ensure_setup_token(&db).unwrap().unwrap();
        let t2 = ensure_setup_token(&db).unwrap().unwrap();
        assert_eq!(t1, t2, "should reuse unexpired token");
        assert!(consume_setup_token(&db, &t1).unwrap());
        assert!(!consume_setup_token(&db, &t1).unwrap(), "already used");
    }
}
