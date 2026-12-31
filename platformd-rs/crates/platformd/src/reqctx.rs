// Request-context helpers shared between the HTTP layer (the darude-platformd-http
// crate) and the core handler modules that live here (events, grain_log,
// backup). These used to live in http.rs, but events/grain_log/backup import
// them, which pinned http into this crate. Hoisting them here breaks that edge
// so http can be its own crate — they only need AppState + auth/users/owners,
// all of which live at or below this layer. See docs/plan-crate-split.md.

use anyhow::Result;
use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;

use crate::auth::{find_session, parse_cookies, SESSION_COOKIE_NAME};
use crate::state::AppState;
use crate::users::{get_user_by_id, UserRow};

pub fn json<T: Serialize>(status: StatusCode, body: T) -> Response {
    let mut r = Json(body).into_response();
    *r.status_mut() = status;
    r
}

pub fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    json(status, serde_json::json!({ "error": msg.into() }))
}

// --- Session extraction ---------------------------------------------------

pub fn session_user(state: &AppState, headers: &HeaderMap) -> Option<UserRow> {
    let cookie = headers.get("cookie").and_then(|v| v.to_str().ok());
    let cookies = parse_cookies(cookie);
    let token = cookies.get(SESSION_COOKIE_NAME)?;
    let session = find_session(&state.db, token).ok().flatten()?;
    get_user_by_id(&state.db, &session.user_id).ok().flatten()
}

pub fn require_instance_manager(
    state: &AppState,
    headers: &HeaderMap,
    instance_id: &str,
) -> Result<(), Response> {
    let Some(user) = session_user(state, headers) else {
        return Err(err(StatusCode::UNAUTHORIZED, "not logged in"));
    };
    let owns = crate::owners::get_owner(&state.db, instance_id).ok().flatten().as_deref()
        == Some(&user.id);
    if !owns && !user.is_admin {
        return Err(err(StatusCode::FORBIDDEN, "not your instance"));
    }
    Ok(())
}

/// Like require_instance_manager, but for grain-held instances too:
/// spawned grains have no user owner row, so managership derives from
/// the nearest user-owned ancestor — the same walk derived shell
/// access and the spawn gate's owner resolution use. Returns the
/// user, since callers usually need it next.
pub fn require_subtree_manager(
    state: &AppState,
    headers: &HeaderMap,
    instance_id: &str,
) -> Result<UserRow, Response> {
    let Some(user) = session_user(state, headers) else {
        return Err(err(StatusCode::UNAUTHORIZED, "not logged in"));
    };
    if user.is_admin {
        return Ok(user);
    }
    let owner = crate::rpc::spawner::resolve_subtree_owner(&state.db, &state.broker, instance_id)
        .ok()
        .flatten();
    if owner.map(|o| o.id) != Some(user.id.clone()) {
        return Err(err(StatusCode::FORBIDDEN, "not your instance"));
    }
    Ok(user)
}

/// Share the shell's receiver discovery with the bind handler. In addition
/// to manifest slots, a running grain can register multi-value slots.
pub fn agent_receiver(
    state: &AppState,
    instance_id: &str,
    grain: &crate::manifest::GrainConfig,
) -> (bool, Vec<serde_json::Value>) {
    use crate::manifest::Requirement;
    let mut tools = grain.embodied;
    let mut slots = Vec::new();
    for (logical, req) in &grain.requires {
        if let Requirement::Interface { interface, rights, many, .. } = req {
            tools |= interface == "self.v1";
            if *many {
                slots.push(serde_json::json!({
                    "logical": logical, "interface": interface, "rights": rights,
                }));
            }
        }
    }
    // As in offer::merge_slot_claims, the manifest wins a name collision.
    for claim in state.broker.list_slot_claims(instance_id).unwrap_or_default() {
        if claim.many && !grain.requires.contains_key(&claim.name) {
            slots.push(serde_json::json!({
                "logical": claim.name, "interface": claim.interface, "rights": claim.rights,
            }));
        }
    }
    (tools, slots)
}

pub fn instances_payload(state: &AppState, user: &UserRow) -> Vec<serde_json::Value> {
    let snap = state.snapshot.list();
    let allowed: Option<std::collections::HashSet<String>> = if user.is_admin {
        None
    } else {
        match crate::owners::list_instances_for_user(&state.broker, &state.db, &user.id) {
            Ok(v) => Some(v.into_iter().collect()),
            Err(_) => Some(std::collections::HashSet::new()),
        }
    };
    let mut rows: Vec<serde_json::Value> = snap
        .iter()
        .filter(|e| match &allowed {
            None => true,
            Some(set) => set.contains(&e.instance_id),
        })
        .map(|e| {
            // shell HTML expects owner_id and route_path on each row:
            //   - owner_id == me.id   → role "owner"   → share button rendered
            //   - owner_id == null    → platform-owned (provider/enforcer)
            //   - otherwise           → role "shared"
            // route_path truthy means "has HTTP routes" → eligible for sharing.
            let owner_id = crate::owners::get_owner(&state.db, &e.instance_id).ok().flatten();
            // Parent instance in the app tree (NULL = a root). The shell
            // groups grains into apps by walking these links.
            let parent_id: Option<String> = state
                .db
                .with(|c| -> Result<Option<String>> {
                    Ok(c.query_row(
                        "SELECT parent_id FROM app_instances WHERE id = ?1",
                        rusqlite::params![e.instance_id],
                        |r| r.get::<_, Option<String>>(0),
                    )?)
                })
                .ok()
                .flatten();
            let update_available = (user.is_admin || owner_id.as_deref() == Some(&user.id))
                && crate::supervisor::update::needs_owner(&state.db, &e.instance_id)
                    .unwrap_or(false);
            let route_path = e.http_socket.as_ref().map(|_| format!("/app/{}/", e.instance_id));
            // Pluck the grain's exported interface names so the shell
            // can filter which grains are valid powerbox sources (must
            // export an offerable interface). Missing/unreadable
            // manifest → empty list rather than erroring the whole
            // call.
            // Resolve THIS instance's grain within its package. For a
            // multi-grain package the primary grain (the provider) is
            let mani =
                crate::rpc::offer::read_manifest_for_instance(&state.db, &e.instance_id).ok();
            // Which grain template this instance runs — always the
            // package's one grain now. The shell groups grains into an
            // app tree via parent_id and labels each app by its root
            // grain's (renameable) name.
            let grain_id = mani.as_ref().map(|m| m.grain.id.clone());
            // "provides" in the payload = the grain's exports (api +
            // hook interfaces) — same contents the old provides list
            // carried, so the shell's filters keep working.
            let provides: Vec<String> =
                mani.as_ref().map(|m| m.grain.exports()).unwrap_or_default();
            // interface -> the grain's declared rights, so the powerbox UI
            // can render a checkbox per right for the chosen source. Rights
            // are grain-level, so every provided interface maps to the same
            // vocabulary — an offer of any of the grain's interfaces grants
            // from that one set.
            let provides_rights: serde_json::Map<String, serde_json::Value> = mani
                .as_ref()
                .map(|m| {
                    let g = &m.grain;
                    let roles = crate::manifest::grain_declared_roles(g);
                    g.exports().into_iter().map(|i| (i, serde_json::json!(roles))).collect()
                })
                .unwrap_or_default();
            let (accepts_tools, slots) = mani
                .as_ref()
                .map(|m| agent_receiver(state, &e.instance_id, &m.grain))
                .unwrap_or_default();
            // The grain's declared roles (grain-level `rights:`) — the ONE
            // vocabulary the share dialog offers, minus `owner` (conferred
            // by ownership, not shared). Same list the handshake and the
            // X-Darude-Permissions header carry.
            let permissions = mani
                .as_ref()
                .map(|m| crate::manifest::grain_declared_roles(&m.grain))
                .unwrap_or_default();
            let can_notify = mani.as_ref().is_some_and(|m| m.grain.requires.values().any(|req| {
                matches!(req, crate::manifest::Requirement::Interface { interface, .. } if interface == "user-notify.v1")
            }));
            serde_json::json!({
                "id": e.instance_id,
                "name": e.name,
                "app_id": e.app_id,
                "grain_id": grain_id,
                "parent_id": parent_id,
                // An app update is waiting on whoever manages this grain.
                "update_available": update_available,
                "status": e.status.as_str(),
                "owner_id": owner_id,
                "route_path": route_path,
                "route_host": e.route_host,
                "route_url": e.route_host.as_ref().map(|h| format!(
                    "{}://{}.{}/", state.public_scheme, h, state.public_host
                )),
                "provides": provides,
                "primary_interface": mani.as_ref().and_then(|m| m.grain.api.as_deref()),
                "embodied": mani.as_ref().is_some_and(|m| m.grain.embodied),
                "accepts_tools": accepts_tools,
                "can_notify": can_notify,
                "device_access": mani.as_ref().is_some_and(|m| m.grain.device_access),
                "provides_rights": provides_rights,
                "permissions": permissions,
                "slots": slots,
            })
        })
        .collect();

    // Tombstoned grains aren't in the snapshot, but the audit and
    // capability tabs resolve a grain's name from this list. Surface
    // them (flagged) to owner/admin so a deleted grain's history stays
    // legible; the frontend hides them from the live list + sidebar.
    let tombstones: Vec<(String, String, Option<String>)> = state
        .db
        .with(|c| -> Result<Vec<(String, String, Option<String>)>> {
            let mut stmt = c.prepare(
                "SELECT ai.id, ai.name, io.user_id
                   FROM app_instances ai
                   LEFT JOIN instance_owners io ON io.instance_id = ai.id
                  WHERE ai.deleted_at IS NOT NULL",
            )?;
            let mapped = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
            })?;
            let mut out = Vec::new();
            for x in mapped {
                out.push(x?);
            }
            Ok(out)
        })
        .unwrap_or_default();
    for (id, name, owner) in tombstones {
        if !user.is_admin && owner.as_deref() != Some(&user.id) {
            continue;
        }
        rows.push(serde_json::json!({
            "id": id,
            "name": name,
            "status": "deleted",
            "owner_id": owner,
            "route_path": serde_json::Value::Null,
            "route_host": serde_json::Value::Null,
            "route_url": serde_json::Value::Null,
            "provides": [],
            "deleted": true,
        }));
    }
    rows
}
