// Users + grain ownership — direct port of packages/platformd/src/users.ts.
//
// A user is a row in the unified `objects` table (type='user') with a
// matching row in `users`. Capabilities reference users by their object
// id, so a sharing grant looks exactly like an app-to-app grant —
// subject=user:<uuid>, object=instance:<uuid>, interface=http.route.v1.

use anyhow::{anyhow, Result};
use darude_broker::{Broker, Db, EgressScope};
use rusqlite::params;
use uuid::Uuid;

use crate::auth::{hash_password, wall_clock_millis};

pub mod invites;

#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: String,
    pub handle: String,
    pub display_name: String,
    pub is_admin: bool,
    pub is_anonymous: bool,
    pub created_at: i64,
    /// 'user' for humans, 'agent' for service accounts. Agents have no
    /// credentials and an interior-rooted root cap (see
    /// create_service_account).
    pub kind: String,
}

impl UserRow {
    pub fn is_agent(&self) -> bool {
        self.kind == "agent"
    }
}

pub fn create_user(
    db: &Db,
    handle: &str,
    display_name: &str,
    password: &str,
    is_admin: bool,
) -> Result<UserRow> {
    prepare_user(db, handle, display_name, password, is_admin)?(db)
}

/// Validate and hash before reserving a limited-use invitation. The returned
/// operation only does local database work and owns no plaintext credentials.
pub fn prepare_user(
    db: &Db,
    handle: &str,
    display_name: &str,
    password: &str,
    is_admin: bool,
) -> Result<impl FnOnce(&Db) -> Result<UserRow> + Send + 'static + use<>> {
    let handle = handle.trim().to_lowercase();
    if !is_valid_handle(&handle) {
        return Err(anyhow!("handle must be 2-32 chars of [a-z0-9_-]"));
    }
    if password.len() < 8 {
        return Err(anyhow!("password must be at least 8 characters"));
    }
    if handle_taken(db, &handle)? {
        return Err(anyhow!("handle {handle} is taken"));
    }
    let hashed = hash_password(password)?;
    let display_name = display_name.to_owned();
    Ok(move |db: &Db| {
        db.with(|c| {
            let tx = c.unchecked_transaction()?;
            let user = insert_user(&tx, handle, display_name, hashed, is_admin)?;
            tx.commit()?;
            Ok(user)
        })
    })
}

fn insert_user(
    tx: &rusqlite::Transaction,
    handle: String,
    display_name: String,
    hashed: String,
    is_admin: bool,
) -> Result<UserRow> {
    let now = wall_clock_millis();
    let id = Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO objects (id, type, name, metadata_json, created_at)
         VALUES (?1, 'user', ?2, '{}', ?3)",
        params![id, display_name, now],
    )?;
    tx.execute(
        "INSERT INTO users (id, handle, display_name, is_admin, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, handle, display_name, if is_admin { 1 } else { 0 }, now],
    )?;
    tx.execute(
        "INSERT INTO user_credentials (user_id, kind, identifier, secret_blob, created_at)
         VALUES (?1, 'password', '', ?2, ?3)",
        params![id, hashed, now],
    )?;
    insert_root_cap(tx, &id, now)?;
    Ok(UserRow {
        id,
        handle,
        display_name,
        is_admin,
        is_anonymous: false,
        created_at: now,
        kind: "user".into(),
    })
}

/// Ephemeral anonymous user — no creds, no admin. Used when a
/// logged-out visitor redeems a share link marked allow_anonymous.
pub fn create_anonymous_user(db: &Db) -> Result<UserRow> {
    let now = wall_clock_millis();
    let id = Uuid::new_v4().to_string();
    let handle = format!("anon-{}", &Uuid::new_v4().to_string().replace('-', "")[..12]);
    db.with(|c| -> Result<()> {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO objects (id, type, name, metadata_json, created_at)
             VALUES (?1, 'user', 'Anonymous', '{\"anonymous\":true}', ?2)",
            params![id, now],
        )?;
        tx.execute(
            "INSERT INTO users (id, handle, display_name, is_admin, is_anonymous, created_at)
             VALUES (?1, ?2, 'Anonymous', 0, 1, ?3)",
            params![id, handle, now],
        )?;
        insert_root_cap(&tx, &id, now)?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(UserRow {
        id,
        handle,
        display_name: "Anonymous".into(),
        is_admin: false,
        is_anonymous: true,
        created_at: now,
        kind: "user".into(),
    })
}

// --- the user's place in the capability lattice -------------------------
//
// Every user has a root capability (logical='user-root', subject =
// object = the user, no parent) minted at signup. Their owner caps
// chain under it, so severing the root suspends the account: every
// grain they own, and every share/introduction chained beneath those,
// dies transitively. Parentless, so a plain INSERT is safe — the
// broker's in-memory mirror only tracks parent edges and severs.

fn insert_root_cap(tx: &rusqlite::Connection, user_id: &str, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO capabilities (id, subject_id, object_id, rights_json, logical, created_at)
         VALUES (?1, ?2, ?2, '[\"root\"]', 'user-root', ?3)",
        params![Uuid::new_v4().to_string(), user_id, now],
    )?;
    Ok(())
}

pub fn user_root_cap_id(db: &Db, user_id: &str) -> Result<Option<String>> {
    db.with(|c| user_root_cap_id_on(c, user_id))
}

pub(crate) fn user_root_cap_id_on(
    c: &rusqlite::Connection,
    user_id: &str,
) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(c.query_row(
        "SELECT id FROM capabilities
             WHERE subject_id = ?1 AND logical = 'user-root'
             ORDER BY created_at ASC LIMIT 1",
        params![user_id],
        |r| r.get(0),
    )
    .optional()?)
}

/// Root cap id for `user_id`, minting one if absent (users that predate
/// the lattice migration in odd ways, or install-time owner ids the
/// platform never saw sign up).
pub fn ensure_user_root_cap(db: &Db, user_id: &str) -> Result<String> {
    if let Some(id) = user_root_cap_id(db, user_id)? {
        return Ok(id);
    }
    let now = wall_clock_millis();
    db.with(|c| insert_root_cap(c, user_id, now))?;
    Ok(user_root_cap_id(db, user_id)?.expect("root cap just inserted"))
}

// --- the user's egress root (docs/egress-caps.md) ------------------------
//
// Every user gets one platform-reach egress root, chained under their user
// root, from which all their egress caps are attenuated. Suspending the
// user severs the user root, which cascades here, which cascades to every
// egress cap they ever minted or shared — the kill switch falls out of the
// existing walk.
//
// Minted through the BROKER rather than by raw SQL beside `insert_root_cap`,
// and that is load-bearing: this row has a parent, and the broker's
// in-memory `parent_of` map (which `is_severed` walks) is only updated by
// `grant_capability`. A raw INSERT would be invisible to the sever walk
// until the next restart, silently breaking exactly the cascade this exists
// for. Hence lazy-ensure at the first point that needs it, rather than
// threading a Broker through user creation.

/// The user's platform-reach egress root, if it exists.
pub fn user_egress_root_cap_id(db: &Db, user_id: &str) -> Result<Option<String>> {
    db.with(|c| -> Result<Option<String>> {
        Ok(c.query_row(
            "SELECT id FROM capabilities
             WHERE subject_id = ?1 AND logical = 'egress-root' AND revoked_at IS NULL
             ORDER BY created_at ASC LIMIT 1",
            params![user_id],
            |r| r.get(0),
        )
        .ok())
    })
}

/// The user's LAN egress root, minting one if absent.
///
/// `reach: lan` is the platform's own dial with private ranges permitted.
/// It is a real network the platform can reach — it sits on the LAN — so
/// unlike a tailnet it needs no transport grain; what it needs is
/// authority, and that is what this root subdivides.
///
/// Chained under the user's root like the platform egress root, so
/// suspending the account takes it down. **Minting one is an operator
/// decision**: the broker cannot tell who may open the LAN, so the HTTP
/// layer admin-gates it, preserving the posture the `private_egress`
/// table had (owning a grain must never become a path onto the LAN).
///
/// Scope defaults to nothing — an empty host set. A LAN root that granted
/// everything by default would be exactly the hole this replaces.
pub fn ensure_lan_egress_root(broker: &Broker, db: &Db, user_id: &str) -> Result<String> {
    let existing: Option<String> = db.with(|c| -> Result<Option<String>> {
        Ok(c.query_row(
            "SELECT c.id FROM capabilities c
             JOIN egress_scopes e ON e.cap_id = c.id
             WHERE c.subject_id = ?1 AND e.reach = 'lan' AND c.logical = 'egress-root'
               AND c.revoked_at IS NULL
             ORDER BY c.created_at ASC LIMIT 1",
            params![user_id],
            |r| r.get(0),
        )
        .ok())
    })?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let user_root = ensure_user_root_cap(db, user_id)?;
    broker.mint_egress_root(
        user_id,
        user_id,
        &user_root,
        &EgressScope::Hosts(Vec::new()),
        "lan",
        Some("egress-root"),
    )
}

/// The user's egress root for ONE transport grain's network, minting it
/// if absent (docs/egress-caps.md).
///
/// Chained under the user's OWNER capability on that grain, not under
/// their platform egress root, because that is where the authority
/// actually comes from: holding the tailnet grain *is* holding the
/// tailnet. Sever your ownership of it and every cap you handed out over
/// its network dies with it, without touching your public egress.
///
/// Scope defaults to `Any` — any host reachable on that network. The
/// network itself is the bound, and it is a physical one.
pub fn ensure_transport_egress_root(
    broker: &Broker,
    db: &Db,
    user_id: &str,
    provider_instance_id: &str,
) -> Result<String> {
    let reach = format!("transport:{provider_instance_id}");
    let existing: Option<String> = db.with(|c| -> Result<Option<String>> {
        Ok(c.query_row(
            "SELECT c.id FROM capabilities c
             JOIN egress_scopes e ON e.cap_id = c.id
             WHERE c.subject_id = ?1 AND e.reach = ?2 AND c.logical = 'egress-root'
               AND c.revoked_at IS NULL
             ORDER BY c.created_at ASC LIMIT 1",
            params![user_id, reach],
            |r| r.get(0),
        )
        .ok())
    })?;
    if let Some(id) = existing {
        return Ok(id);
    }
    // The owner cap on the transport grain is the parent — the authority
    // this root subdivides.
    let owner_cap: Option<String> = db.with(|c| -> Result<Option<String>> {
        Ok(c.query_row(
            "SELECT id FROM capabilities
             WHERE object_id = ?1 AND subject_id = ?2 AND logical = 'owner'
               AND revoked_at IS NULL
             ORDER BY created_at DESC LIMIT 1",
            params![provider_instance_id, user_id],
            |r| r.get(0),
        )
        .ok())
    })?;
    let parent = owner_cap.ok_or_else(|| {
        anyhow!("ensure_transport_egress_root: {user_id} does not own {provider_instance_id}")
    })?;
    broker.mint_egress_root(
        user_id,
        provider_instance_id,
        &parent,
        &EgressScope::Any,
        &reach,
        Some("egress-root"),
    )
}

/// The user's platform-reach egress root, minting one if absent.
///
/// Default scope is `Any` — the public internet, still floored by the
/// platform's dial — which matches today's `egress: true` and keeps
/// narrowing as the deliberate act rather than making every fresh install a
/// permissions exercise.
///
/// Not concurrency-safe against itself (a check-then-mint), which is fine:
/// platformd runs a single-threaded runtime, so there is no interleaving.
pub fn ensure_user_egress_root(broker: &Broker, db: &Db, user_id: &str) -> Result<String> {
    if let Some(id) = user_egress_root_cap_id(db, user_id)? {
        return Ok(id);
    }
    let user_root = ensure_user_root_cap(db, user_id)?;
    broker.mint_egress_root(
        user_id,
        user_id,
        &user_root,
        &EgressScope::Any,
        "platform",
        Some("egress-root"),
    )
}

// --- agent service accounts ----------------------------------------------
//
// An agent is a principal like any other — a users row, shareable by
// handle through the exact same share endpoint as a human — with one
// structural difference: its root cap is parented to the OWNING user's
// root cap. Humans are the only parentless roots; an agent's entire
// authority is, by construction, an interior subtree of its owner's —
// visible in the capabilities tab, severable in one cut, and gone
// transitively if the owner is suspended. Agents have no credentials
// (no login) and no sessions; what remains open is binding a grain to
// act *as* its service account on RPC sessions (today offers attribute
// to the offering human via offerer_username).

/// Create an agent service account owned by `owner_user_id`. The root
/// cap goes through the broker (not raw SQL) so its parent edge lands
/// in the live sever-chain mirror immediately.
pub fn create_service_account(
    broker: &darude_broker::Broker,
    owner_user_id: &str,
    handle: &str,
    display_name: &str,
) -> Result<UserRow> {
    let db = broker.db();
    let now = wall_clock_millis();
    let id = Uuid::new_v4().to_string();
    let handle = handle.trim().to_lowercase();
    if !is_valid_handle(&handle) {
        return Err(anyhow!("handle must be 2-32 chars of [a-z0-9_-]"));
    }
    if handle_taken(&db, &handle)? {
        return Err(anyhow!("handle {handle} is taken"));
    }
    let owner_root = ensure_user_root_cap(&db, owner_user_id)?;
    db.with(|c| -> Result<()> {
        let tx = c.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO objects (id, type, name, metadata_json, created_at)
             VALUES (?1, 'user', ?2, '{\"kind\":\"agent\"}', ?3)",
            params![id, display_name, now],
        )?;
        tx.execute(
            "INSERT INTO users (id, handle, display_name, is_admin, created_at, kind)
             VALUES (?1, ?2, ?3, 0, ?4, 'agent')",
            params![id, handle, display_name, now],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    broker.grant_capability(&darude_broker::GrantParams {
        subject_id: id.clone(),
        object_id: id.clone(),
        rights: vec!["root".into()],
        parent_id: Some(owner_root),
        logical: Some("user-root".into()),
        display_tag: Some("agent".into()),
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
    })?;
    Ok(UserRow {
        id,
        handle,
        display_name: display_name.into(),
        is_admin: false,
        is_anonymous: false,
        created_at: now,
        kind: "agent".into(),
    })
}

/// The owning user of a service account: whoever's root cap is the
/// parent of the agent's root cap. The lattice IS the registry — no
/// separate ownership table.
pub fn service_account_owner(db: &Db, agent_id: &str) -> Result<Option<String>> {
    db.with(|c| -> Result<Option<String>> {
        Ok(c.query_row(
            "SELECT p.subject_id FROM capabilities a
               JOIN capabilities p ON p.id = a.parent_id
              WHERE a.subject_id = ?1 AND a.logical = 'user-root'
                AND p.logical = 'user-root'",
            params![agent_id],
            |r| r.get(0),
        )
        .ok())
    })
}

/// Service accounts owned by `owner_user_id` (or all of them if None),
/// each with its root cap id so the caller can render/sever it.
pub fn list_service_accounts(
    db: &Db,
    owner_user_id: Option<&str>,
) -> Result<Vec<(UserRow, String)>> {
    db.with(|c| -> Result<Vec<(UserRow, String)>> {
        let sql = "SELECT u.id, u.handle, u.display_name, u.is_admin, u.is_anonymous,
                          u.created_at, u.kind, a.id AS root_cap_id
                     FROM users u
                     JOIN capabilities a ON a.subject_id = u.id AND a.logical = 'user-root'
                     LEFT JOIN capabilities p ON p.id = a.parent_id
                    WHERE u.kind = 'agent'
                      AND (?1 IS NULL OR p.subject_id = ?1)
                    ORDER BY u.created_at ASC";
        let mut stmt = c.prepare(sql)?;
        let rows = stmt
            .query_map(params![owner_user_id], |r| Ok((row_to_user(r)?, r.get::<_, String>(7)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

/// Suspend a principal: sever its root cap AND every live cap where it
/// is the subject. The root sever kills everything chained beneath the
/// principal's own caps; the subject sweep also cuts shares granted TO
/// it by others (those chain under the granter, not under this root).
pub fn suspend_user(broker: &darude_broker::Broker, db: &Db, user_id: &str) -> Result<()> {
    let root = ensure_user_root_cap(db, user_id)?;
    broker.sever(&root, "account suspended")?;
    let caps: Vec<String> = db.with(|c| -> Result<Vec<String>> {
        let mut stmt =
            c.prepare("SELECT id FROM capabilities WHERE subject_id = ?1 AND revoked_at IS NULL")?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for id in caps {
        broker.sever(&id, "account suspended")?;
    }
    Ok(())
}

// --- embodiment: a grain acting AS a service account ---------------------
//
// "Grain G acts as agent A" is itself a capability — a row
// (subject = G, object = A, logical = 'acts-as') parented to the
// agent's root cap, so suspending the agent (or its owner, transitively)
// severs the embodiment like any other authority. Caps shared TO the
// agent are delivered to its bound grains through the powerbox
// machinery, chained under the agent's own share cap and attributed to
// the agent's handle — so the audit trail reads actor: @agent,
// authority: owner → agent → grain.

/// Bind `instance_id` to act as agent `agent_id`. One embodiment per
/// grain: a grain already acting as some agent is refused. Returns the
/// acts-as cap id.
pub fn bind_agent_grain(
    broker: &darude_broker::Broker,
    db: &Db,
    agent_id: &str,
    instance_id: &str,
) -> Result<String> {
    if let Some((other, _)) = agent_for_grain(broker, db, instance_id)? {
        return Err(anyhow!("grain already acts as agent {other}"));
    }
    let root = ensure_user_root_cap(db, agent_id)?;
    if broker.is_severed(&root) {
        return Err(anyhow!("cannot bind a suspended agent"));
    }
    broker.grant_capability(&darude_broker::GrantParams {
        subject_id: instance_id.into(),
        object_id: agent_id.into(),
        rights: vec!["act-as".into()],
        parent_id: Some(root),
        logical: Some("acts-as".into()),
        display_tag: None,
        offerer_username: None,
        offer_label: None,
        offer_interface: None,
    })
}

/// Sever the embodiment AND every cap that was delivered to the grain
/// through it (powerbox introductions attributed to the agent's
/// handle) — an unbound grain keeps none of the agent's reach.
pub fn unbind_agent_grain(
    broker: &darude_broker::Broker,
    db: &Db,
    agent_id: &str,
    instance_id: &str,
) -> Result<bool> {
    let Some((bound_agent, cap_id)) = agent_for_grain(broker, db, instance_id)? else {
        return Ok(false);
    };
    if bound_agent != agent_id {
        return Ok(false);
    }
    broker.sever(&cap_id, "agent unbound")?;
    let Some(agent) = get_user_by_id(db, agent_id)? else {
        return Ok(true);
    };
    let delivered: Vec<String> = db.with(|c| -> Result<Vec<String>> {
        let mut stmt = c.prepare(
            "SELECT id FROM capabilities
             WHERE subject_id = ?1 AND offerer_username = ?2
               AND (display_tag LIKE 'powerbox:%' OR display_tag LIKE 'powerbox-slot:%')
               AND revoked_at IS NULL",
        )?;
        let rows = stmt.query_map(params![instance_id, agent.handle], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    for id in delivered {
        broker.sever(&id, "agent unbound")?;
    }
    Ok(true)
}

/// The agent `instance_id` currently acts as, with the acts-as cap id.
pub fn agent_for_grain(
    broker: &darude_broker::Broker,
    db: &Db,
    instance_id: &str,
) -> Result<Option<(String, String)>> {
    let rows: Vec<(String, String)> = db.with(|c| -> Result<Vec<(String, String)>> {
        let mut stmt = c.prepare(
            "SELECT id, object_id FROM capabilities
             WHERE subject_id = ?1 AND logical = 'acts-as' AND revoked_at IS NULL
             ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map(params![instance_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    Ok(rows
        .into_iter()
        .find(|(cap_id, _)| !broker.is_severed(cap_id))
        .map(|(cap_id, agent_id)| (agent_id, cap_id)))
}

/// Live (instance_id, acts_as_cap_id) embodiments of an agent.
pub fn bound_grains_for_agent(
    broker: &darude_broker::Broker,
    db: &Db,
    agent_id: &str,
) -> Result<Vec<(String, String)>> {
    let rows: Vec<(String, String)> = db.with(|c| -> Result<Vec<(String, String)>> {
        let mut stmt = c.prepare(
            "SELECT subject_id, id FROM capabilities
             WHERE object_id = ?1 AND logical = 'acts-as' AND revoked_at IS NULL
             ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![agent_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    Ok(rows.into_iter().filter(|(_, cap_id)| !broker.is_severed(cap_id)).collect())
}

/// The agent's live instance-shares: caps where the agent is subject,
/// the object is a live grain, and the cap isn't lattice plumbing
/// (root/acts-as). These are what a newly bound grain receives.
pub fn agent_instance_shares(
    broker: &darude_broker::Broker,
    db: &Db,
    agent_id: &str,
) -> Result<Vec<darude_broker::CapabilityRow>> {
    let rows: Vec<darude_broker::CapabilityRow> =
        db.with(|c| -> Result<Vec<darude_broker::CapabilityRow>> {
            let mut stmt = c.prepare(
                "SELECT c.* FROM capabilities c
                   JOIN app_instances ai ON ai.id = c.object_id
                  WHERE c.subject_id = ?1 AND c.revoked_at IS NULL
                    AND ai.deleted_at IS NULL
                    AND (c.logical IS NULL OR c.logical NOT IN ('user-root', 'acts-as'))
                  ORDER BY c.created_at ASC",
            )?;
            let rows = stmt.query_map(params![agent_id], darude_broker::CapabilityRow::from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
    Ok(rows.into_iter().filter(|r| !broker.is_severed(&r.id)).collect())
}

pub fn get_user_by_handle(db: &Db, handle: &str) -> Result<Option<UserRow>> {
    let h = handle.trim().to_lowercase();
    db.with(|c| -> Result<Option<UserRow>> {
        let res = c
            .query_row(
                "SELECT id, handle, display_name, is_admin, is_anonymous, created_at, kind
                 FROM users WHERE handle = ?1",
                params![h],
                row_to_user,
            )
            .ok();
        Ok(res)
    })
}

pub fn get_user_by_id(db: &Db, id: &str) -> Result<Option<UserRow>> {
    db.with(|c| -> Result<Option<UserRow>> {
        let res = c
            .query_row(
                "SELECT id, handle, display_name, is_admin, is_anonymous, created_at, kind
                 FROM users WHERE id = ?1",
                params![id],
                row_to_user,
            )
            .ok();
        Ok(res)
    })
}

pub fn get_password_hash(db: &Db, user_id: &str) -> Result<Option<String>> {
    db.with(|c| -> Result<Option<String>> {
        let res = c
            .query_row(
                "SELECT secret_blob FROM user_credentials
                 WHERE user_id = ?1 AND kind = 'password'",
                params![user_id],
                |r| r.get::<_, String>(0),
            )
            .ok();
        Ok(res)
    })
}

pub fn list_users(db: &Db) -> Result<Vec<UserRow>> {
    db.with(|c| -> Result<Vec<UserRow>> {
        let mut stmt = c.prepare(
            "SELECT id, handle, display_name, is_admin, is_anonymous, created_at, kind
             FROM users ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], row_to_user)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })
}

pub fn count_admins(db: &Db) -> Result<i64> {
    db.with(|c| {
        Ok(c.query_row("SELECT COUNT(*) FROM users WHERE is_admin = 1", [], |r| {
            r.get::<_, i64>(0)
        })?)
    })
}

// --- avatars -----------------------------------------------------------
//
// Stored in the control plane and served by platformd; see
// migrations/0025_user_avatars.sql for why we don't keep an external URL.

/// Content types we accept for an avatar upload, paired with the leading
/// magic bytes we sniff to confirm the body matches its declared type (a
/// declared content-type alone is attacker-controlled).
pub const AVATAR_MAX_BYTES: usize = 512 * 1024;

pub fn avatar_content_type(declared: &str, bytes: &[u8]) -> Option<&'static str> {
    let declared = declared.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let sniffed = sniff_image(bytes)?;
    // Only accept when the sniffed type matches what the caller claimed, so
    // a mislabelled body is rejected rather than silently re-typed.
    if declared == sniffed {
        Some(sniffed)
    } else {
        None
    }
}

fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

pub fn set_user_avatar(db: &Db, user_id: &str, content_type: &str, bytes: &[u8]) -> Result<()> {
    let now = wall_clock_millis();
    db.with(|c| -> Result<()> {
        c.execute(
            "INSERT INTO user_avatars (user_id, content_type, bytes, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_id) DO UPDATE SET
               content_type = excluded.content_type,
               bytes = excluded.bytes,
               updated_at = excluded.updated_at",
            params![user_id, content_type, bytes, now],
        )?;
        Ok(())
    })
}

pub fn delete_user_avatar(db: &Db, user_id: &str) -> Result<()> {
    db.with(|c| -> Result<()> {
        c.execute("DELETE FROM user_avatars WHERE user_id = ?1", params![user_id])?;
        Ok(())
    })
}

pub fn get_user_avatar(db: &Db, user_id: &str) -> Result<Option<(String, Vec<u8>)>> {
    db.with(|c| -> Result<Option<(String, Vec<u8>)>> {
        let res = c
            .query_row(
                "SELECT content_type, bytes FROM user_avatars WHERE user_id = ?1",
                params![user_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .ok();
        Ok(res)
    })
}

/// `updated_at` for a single user's avatar, or None if they have none. Used
/// to populate `avatar_updated_at` in API responses (a cache-buster for the
/// shell and a "has avatar?" signal so it can fall back to initials).
pub fn get_avatar_updated_at(db: &Db, user_id: &str) -> Result<Option<i64>> {
    db.with(|c| -> Result<Option<i64>> {
        let res = c
            .query_row(
                "SELECT updated_at FROM user_avatars WHERE user_id = ?1",
                params![user_id],
                |r| r.get::<_, i64>(0),
            )
            .ok();
        Ok(res)
    })
}

/// Bulk variant for the admin user list — one query instead of N.
pub fn avatar_updated_map(db: &Db) -> Result<std::collections::HashMap<String, i64>> {
    db.with(|c| -> Result<std::collections::HashMap<String, i64>> {
        let mut stmt = c.prepare("SELECT user_id, updated_at FROM user_avatars")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = std::collections::HashMap::new();
        for r in rows {
            let (id, ts) = r?;
            out.insert(id, ts);
        }
        Ok(out)
    })
}

fn row_to_user(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserRow> {
    Ok(UserRow {
        id: r.get(0)?,
        handle: r.get(1)?,
        display_name: r.get(2)?,
        is_admin: r.get::<_, i64>(3)? != 0,
        is_anonymous: r.get::<_, i64>(4)? != 0,
        created_at: r.get(5)?,
        kind: r.get(6)?,
    })
}

// Give ordinary signups a useful error before hashing. The database also
// enforces the reservation if one is made after this check.
fn handle_taken(db: &Db, handle: &str) -> Result<bool> {
    Ok(db.with(|c| {
        c.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE handle = ?1)
             OR EXISTS(SELECT 1 FROM account_invites WHERE handle = ?1)",
            params![handle],
            |r| r.get(0),
        )
    })?)
}

pub fn is_valid_handle(h: &str) -> bool {
    if h.len() < 2 || h.len() > 32 {
        return false;
    }
    h.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egress_root_is_idempotent_and_defaults_open() {
        let db = Db::memory().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        let u = create_user(&db, "Alice", "Alice", "hunter2hunter2", true).unwrap();
        // Lazily minted, then stable.
        assert!(user_egress_root_cap_id(&db, &u.id).unwrap().is_none());
        let root = ensure_user_egress_root(&broker, &db, &u.id).unwrap();
        assert_eq!(ensure_user_egress_root(&broker, &db, &u.id).unwrap(), root);
        // Default scope is the public internet (still floored at reach).
        let (scope, reach) = broker.effective_egress_scope(&root).unwrap().unwrap();
        assert_eq!(scope, EgressScope::Any);
        assert_eq!(reach, "platform");
    }

    #[test]
    fn suspending_a_user_kills_every_egress_cap_they_delegated() {
        // The kill switch, end to end through the real signup path: a
        // user's egress root chains under their user root, so one sever
        // takes down everything derived from it — including caps already
        // handed to grains.
        let db = Db::memory().unwrap();
        let broker = Broker::new(db.clone()).unwrap();
        let u = create_user(&db, "Alice", "Alice", "hunter2hunter2", true).unwrap();
        let root = ensure_user_egress_root(&broker, &db, &u.id).unwrap();
        let grain_cap = broker
            .attenuate_egress_cap(
                &root,
                "grain-a",
                &EgressScope::Hosts(vec!["api.example.com".into()]),
                None,
            )
            .unwrap();
        assert!(broker.egress_admits_host("grain-a", "api.example.com").unwrap().is_some());

        // Suspend the account: sever the user root, nothing egress-specific.
        let user_root = user_root_cap_id(&db, &u.id).unwrap().unwrap();
        broker.sever(&user_root, "suspended").unwrap();

        assert!(broker.effective_egress_scope(&grain_cap).unwrap().is_none());
        assert!(broker.egress_admits_host("grain-a", "api.example.com").unwrap().is_none());
    }

    #[test]
    fn create_and_lookup_user() {
        let db = Db::memory().unwrap();
        let u = create_user(&db, "Alice", "Alice", "hunter2hunter2", true).unwrap();
        assert_eq!(u.handle, "alice");
        assert!(u.is_admin);
        let back = get_user_by_handle(&db, "alice").unwrap().unwrap();
        assert_eq!(back.id, u.id);
        let by_id = get_user_by_id(&db, &u.id).unwrap().unwrap();
        assert_eq!(by_id.handle, "alice");
    }

    #[test]
    fn duplicate_handle_rejected() {
        let db = Db::memory().unwrap();
        create_user(&db, "alice", "A", "hunter2hunter2", false).unwrap();
        let err = create_user(&db, "ALICE", "A", "hunter2hunter2", false).unwrap_err();
        assert!(err.to_string().contains("taken"));
    }

    #[test]
    fn handle_validation() {
        let db = Db::memory().unwrap();
        assert!(create_user(&db, "a", "A", "hunter2hunter2", false).is_err());
        assert!(create_user(&db, "Alice!", "A", "hunter2hunter2", false).is_err());
    }

    #[test]
    fn avatar_roundtrip_and_resolve() {
        let db = Db::memory().unwrap();
        let u = create_user(&db, "alice", "Alice", "hunter2hunter2", false).unwrap();
        assert!(get_user_avatar(&db, &u.id).unwrap().is_none());
        assert!(get_avatar_updated_at(&db, &u.id).unwrap().is_none());

        let png = b"\x89PNG\r\n\x1a\nfake-body";
        set_user_avatar(&db, &u.id, "image/png", png).unwrap();
        let (ct, bytes) = get_user_avatar(&db, &u.id).unwrap().unwrap();
        assert_eq!(ct, "image/png");
        assert_eq!(bytes, png);
        assert!(get_avatar_updated_at(&db, &u.id).unwrap().is_some());
        assert_eq!(avatar_updated_map(&db).unwrap().len(), 1);

        delete_user_avatar(&db, &u.id).unwrap();
        assert!(get_user_avatar(&db, &u.id).unwrap().is_none());
    }

    #[test]
    fn avatar_content_type_sniffs_and_rejects_mismatch() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        assert_eq!(avatar_content_type("image/png", png), Some("image/png"));
        // Declared type must match the sniffed bytes.
        assert_eq!(avatar_content_type("image/jpeg", png), None);
        // Unknown/again non-image body is rejected outright.
        assert_eq!(avatar_content_type("image/png", b"<svg>"), None);
        assert_eq!(avatar_content_type("image/webp", b"RIFF\0\0\0\0WEBPmore"), Some("image/webp"));
    }

    #[test]
    fn service_account_lifecycle() {
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let alice = create_user(&db, "alice", "Alice", "hunter2hunter2", false).unwrap();
        let sa =
            create_service_account(&broker, &alice.id, "research-agent", "Research Agent").unwrap();
        assert!(sa.is_agent());

        // Interior rooting: the agent's root cap is parented to alice's.
        assert_eq!(service_account_owner(&db, &sa.id).unwrap().as_deref(), Some(alice.id.as_str()));
        let listed = list_service_accounts(&db, Some(&alice.id)).unwrap();
        assert_eq!(listed.len(), 1);
        let (listed_sa, sa_root) = &listed[0];
        assert_eq!(listed_sa.id, sa.id);

        // No credentials — an agent can never authenticate.
        assert!(get_password_hash(&db, &sa.id).unwrap().is_none());

        // A handle collision with a human is refused (one namespace).
        assert!(create_service_account(&broker, &alice.id, "alice", "X").is_err());

        // Suspending the OWNER suspends the agent transitively: the
        // agent's root chains under alice's root.
        let alice_root = ensure_user_root_cap(&db, &alice.id).unwrap();
        broker.sever(&alice_root, "test").unwrap();
        assert!(broker.is_severed(sa_root));
    }

    #[test]
    fn embodiment_lifecycle() {
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let alice = create_user(&db, "alice", "Alice", "hunter2hunter2", false).unwrap();
        let sa = create_service_account(&broker, &alice.id, "agent", "Agent").unwrap();

        let cap = bind_agent_grain(&broker, &db, &sa.id, "grain-1").unwrap();
        assert_eq!(
            agent_for_grain(&broker, &db, "grain-1").unwrap(),
            Some((sa.id.clone(), cap.clone()))
        );
        assert_eq!(
            bound_grains_for_agent(&broker, &db, &sa.id).unwrap(),
            vec![("grain-1".to_string(), cap.clone())]
        );

        // One embodiment per grain.
        let sa2 = create_service_account(&broker, &alice.id, "agent2", "Agent 2").unwrap();
        assert!(bind_agent_grain(&broker, &db, &sa2.id, "grain-1").is_err());

        // Suspending the agent severs the embodiment (acts-as chains
        // under the agent's root).
        suspend_user(&broker, &db, &sa.id).unwrap();
        assert!(broker.is_severed(&cap));
        assert!(agent_for_grain(&broker, &db, "grain-1").unwrap().is_none());
        assert!(bind_agent_grain(&broker, &db, &sa.id, "grain-1").is_err());
        // ...which frees the grain to act as another agent.
        bind_agent_grain(&broker, &db, &sa2.id, "grain-1").unwrap();
    }

    #[test]
    fn unbind_sweeps_delivered_introductions() {
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let alice = create_user(&db, "alice", "Alice", "hunter2hunter2", false).unwrap();
        let sa = create_service_account(&broker, &alice.id, "agent", "Agent").unwrap();
        bind_agent_grain(&broker, &db, &sa.id, "chat-grain").unwrap();

        // The shape the powerbox delivery mints: subject = bound grain,
        // attributed to the agent's handle.
        let delivered = broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: "chat-grain".into(),
                object_id: "tool-grain".into(),
                rights: vec![],
                parent_id: None,
                logical: None,
                display_tag: Some("powerbox:tool-grain".into()),
                offerer_username: Some("agent".into()),
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        // A typed or catch-all slot is another delivery of the same share.
        let slot = broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: "chat-grain".into(),
                object_id: "other-tool".into(),
                rights: vec![],
                parent_id: None,
                logical: Some("tools".into()),
                display_tag: Some("powerbox-slot:other-tool".into()),
                offerer_username: Some("agent".into()),
                offer_label: Some("other-tool".into()),
                offer_interface: Some("other.v1".into()),
            })
            .unwrap();
        // A cap the grain holds in its own right (a binding) survives.
        let own = broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: "chat-grain".into(),
                object_id: "llm-grain".into(),
                rights: vec![],
                parent_id: None,
                logical: Some("llm".into()),
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();

        assert!(unbind_agent_grain(&broker, &db, &sa.id, "chat-grain").unwrap());
        assert!(broker.is_severed(&delivered), "agent-delivered cap dies on unbind");
        assert!(broker.is_severed(&slot), "agent-delivered slot dies on unbind");
        assert!(!broker.is_severed(&own), "the grain's own bindings survive");
        // Idempotent-ish: a second unbind reports nothing bound.
        assert!(!unbind_agent_grain(&broker, &db, &sa.id, "chat-grain").unwrap());
    }

    #[test]
    fn suspend_user_cuts_subject_caps_and_delegations() {
        let db = Db::memory().unwrap();
        let broker = darude_broker::Broker::new(db.clone()).unwrap();
        let alice = create_user(&db, "alice", "Alice", "hunter2hunter2", false).unwrap();
        let sa = create_service_account(&broker, &alice.id, "agent", "Agent").unwrap();
        // A share granted TO the agent by someone else (parentless here,
        // i.e. not under the agent's root), and an onward delegation the
        // agent made beneath it.
        let granted = broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: sa.id.clone(),
                object_id: "some-grain".into(),
                rights: vec!["edit".into()],
                parent_id: None,
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();
        let onward = broker
            .grant_capability(&darude_broker::GrantParams {
                subject_id: "sub-agent".into(),
                object_id: "some-grain".into(),
                rights: vec!["edit".into()],
                parent_id: Some(granted.clone()),
                logical: None,
                display_tag: None,
                offerer_username: None,
                offer_label: None,
                offer_interface: None,
            })
            .unwrap();

        suspend_user(&broker, &db, &sa.id).unwrap();
        assert!(broker.is_severed(&granted), "caps granted to the agent die");
        assert!(broker.is_severed(&onward), "its onward delegations die transitively");
    }
}
