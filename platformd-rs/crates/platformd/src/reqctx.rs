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
    let owns = crate::owners::get_owner(&state.db, instance_id)
        .ok()
        .flatten()
        .as_deref()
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
            let route_path = e.http_socket.as_ref().map(|_| format!("/app/{}/", e.instance_id));
            // Pluck the manifest's `provides:` interface names so
            // the shell can filter which grains are valid powerbox
            // targets (must provide accept_cap.v1) vs valid sources
            // (must have at least one non-acceptCap interface).
            // Missing/unreadable manifest → empty list rather than
            // erroring the whole call.
            // Resolve THIS instance's grain within its package. For a
            // multi-grain package the primary grain (the provider) is
            // not the grain this instance runs, so we key off the
            // instance's own grain_id.
            let mani = crate::rpc::offer::read_manifest_and_grain_for_instance(
                &state.db, &e.instance_id,
            )
            .ok();
            // Which grain template this instance runs. The shell groups
            // grains into an app tree via parent_id and labels each app
            // by its root grain's (renameable) name — there's no separate
            // package "app name" in the running-grain UI.
            let grain_id = mani.as_ref().map(|(_, g)| g.clone());
            // "provides" in the payload = the grain's exports (api +
            // hook interfaces) — same contents the old provides list
            // carried, so the shell's filters keep working.
            let provides: Vec<String> = mani
                .as_ref()
                .and_then(|(m, grain_id)| m.grain(grain_id).map(|g| g.exports()))
                .unwrap_or_default();
            // interface -> the grain's declared rights, so the powerbox UI
            // can render a checkbox per right for the chosen source. Rights
            // are grain-level, so every provided interface maps to the same
            // vocabulary — an offer of any of the grain's interfaces grants
            // from that one set.
            let provides_rights: serde_json::Map<String, serde_json::Value> = mani
                .as_ref()
                .and_then(|(m, grain_id)| {
                    m.grain(grain_id).map(|g| {
                        let roles = crate::manifest::grain_declared_roles(g);
                        g.exports()
                            .into_iter()
                            .map(|i| (i, serde_json::json!(roles)))
                            .collect()
                    })
                })
                .unwrap_or_default();
            // Open `many:` requires slots, so the powerbox UI can offer
            // "bind into <slot>" alongside (or instead of) the opaque
            // accept_cap.v1 channel when the source interface matches.
            let slots: Vec<serde_json::Value> = mani
                .as_ref()
                .and_then(|(m, grain_id)| {
                    m.grain(grain_id).map(|g| {
                        g.requires
                            .iter()
                            .filter_map(|(logical, req)| match req {
                                crate::manifest::Requirement::Interface {
                                    interface,
                                    rights,
                                    many: true,
                                    ..
                                } => Some(serde_json::json!({
                                    "logical": logical,
                                    "interface": interface,
                                    "rights": rights,
                                })),
                                _ => None,
                            })
                            .collect()
                    })
                })
                .unwrap_or_default();
            // The grain's declared roles (grain-level `rights:`) — the ONE
            // vocabulary the share dialog offers, minus `owner` (conferred
            // by ownership, not shared). Same list the handshake and the
            // X-Darude-Permissions header carry.
            let permissions = mani
                .as_ref()
                .and_then(|(m, grain_id)| m.grain(grain_id).map(crate::manifest::grain_declared_roles))
                .unwrap_or_default();
            serde_json::json!({
                "id": e.instance_id,
                "name": e.name,
                "app_id": e.app_id,
                "grain_id": grain_id,
                "parent_id": parent_id,
                "status": e.status.as_str(),
                "owner_id": owner_id,
                "route_path": route_path,
                "route_host": e.route_host,
                "route_url": e.route_host.as_ref().map(|h| format!(
                    "{}://{}.{}/", state.public_scheme, h, state.public_host
                )),
                "provides": provides,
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
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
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
