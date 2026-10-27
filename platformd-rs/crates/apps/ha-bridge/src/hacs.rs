// homeassistant.v1 HACS package management, over HACS's own admin
// websocket API (the one its panel uses): list and inspect repositories,
// install / upgrade / pin a version, uninstall, and add or drop custom
// repositories. HACS does the work; what lives here is the shaping —
// filtering its multi-thousand-entry store down to what was asked, the
// checks it skips (it will happily "download" a repo the running HA is
// too old for, and its add-repository reports failure only in its log),
// and saying what each install still needs (a restart, a browser
// reload) before it takes effect.

use std::time::Duration;

use serde_json::{json, Value};

use crate::ws::WsClient;

/// HACS fetches from GitHub on download; give it time.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub const DEFAULT_LIST_LIMIT: usize = 50;
pub const MAX_LIST_LIMIT: usize = 500;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Repo {
    pub id: String,
    pub full_name: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub installed: bool,
    pub installed_version: String,
    pub available_version: String,
    pub pending_upgrade: bool,
    pub can_download: bool,
    pub custom: bool,
    pub domain: String,
    pub stars: u32,
    pub status: String,
    pub min_home_assistant: String,
    pub last_updated: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub tag: String,
    pub name: String,
    pub published_at: String,
    pub prerelease: bool,
}

/// What an install or uninstall still needs before it takes effect.
#[derive(Debug, PartialEq)]
pub struct Followup {
    pub restart_required: bool,
    pub note: String,
}

fn bad(msg: String) -> capnp::Error {
    capnp::Error::failed(format!("homeassistant.v1: {msg}"))
}

/// One HACS command. A Home Assistant without HACS answers
/// `unknown_command`; say that plainly.
async fn hacs(ws: &WsClient, what: &str, payload: Value) -> Result<Value, capnp::Error> {
    hacs_within(ws, what, payload, None).await
}

async fn hacs_within(
    ws: &WsClient,
    what: &str,
    payload: Value,
    timeout: Option<Duration>,
) -> Result<Value, capnp::Error> {
    let res = match timeout {
        Some(t) => ws.command_within(what, payload, t).await,
        None => ws.command(what, payload).await,
    };
    res.map_err(|e| {
        if e.to_string().contains("unknown_command") {
            bad("HACS isn't installed (or hasn't loaded) in this Home Assistant".into())
        } else {
            e
        }
    })
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_repo(v: &Value) -> Repo {
    Repo {
        id: text(&v["id"]),
        full_name: text(&v["full_name"]),
        name: text(&v["name"]),
        category: text(&v["category"]),
        description: text(&v["description"]),
        installed: v["installed"].as_bool().unwrap_or(false),
        installed_version: text(&v["installed_version"]),
        available_version: text(&v["available_version"]),
        pending_upgrade: v["pending_upgrade"].as_bool().unwrap_or(false),
        can_download: v["can_download"].as_bool().unwrap_or(false),
        custom: v["custom"].as_bool().unwrap_or(false),
        domain: text(&v["domain"]),
        stars: v["stars"].as_u64().unwrap_or(0).min(u32::MAX as u64) as u32,
        status: text(&v["status"]),
        min_home_assistant: text(&v["homeassistant"]),
        last_updated: text(&v["last_updated"]),
    }
}

/// Filter HACS's store: one category (or all), installed-only, and a
/// case-insensitive `query` over name, full name, domain and
/// description. Installed first, then most-starred. Returns the page
/// plus how many matched in all.
fn filter(raw: &Value, installed_only: bool, query: &str, limit: usize) -> (Vec<Repo>, usize) {
    let q = query.trim().to_lowercase();
    let mut hits: Vec<Repo> = raw
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(parse_repo)
        .filter(|r| !installed_only || r.installed)
        .filter(|r| {
            q.is_empty()
                || [&r.name, &r.full_name, &r.domain, &r.description]
                    .iter()
                    .any(|f| f.to_lowercase().contains(&q))
        })
        .collect();
    hits.sort_by(|a, b| {
        (b.installed, b.stars, &a.full_name).cmp(&(a.installed, a.stars, &b.full_name))
    });
    let total = hits.len();
    let limit = if limit == 0 { DEFAULT_LIST_LIMIT } else { limit.min(MAX_LIST_LIMIT) };
    hits.truncate(limit);
    (hits, total)
}

async fn list_raw(ws: &WsClient, category: &str) -> Result<Value, capnp::Error> {
    let mut req = json!({"type": "hacs/repositories/list"});
    if !category.trim().is_empty() {
        req["categories"] = json!([category.trim().to_lowercase()]);
    }
    hacs(ws, "hacs list", req).await
}

pub async fn list(
    ws: &WsClient,
    category: &str,
    installed_only: bool,
    query: &str,
    limit: usize,
) -> Result<(Vec<Repo>, usize), capnp::Error> {
    Ok(filter(&list_raw(ws, category).await?, installed_only, query, limit))
}

async fn info(ws: &WsClient, id: &str) -> Result<Repo, capnp::Error> {
    let raw = hacs(
        ws,
        &format!("hacs repository {id}"),
        json!({"type": "hacs/repository/info", "repository_id": id}),
    )
    .await?;
    Ok(parse_repo(&raw))
}

/// One repository, its releases (newest first), and — with `refresh` —
/// after asking HACS to re-check GitHub for a newer version first.
pub async fn repository(
    ws: &WsClient,
    id: &str,
    refresh: bool,
) -> Result<(Repo, Vec<Release>), capnp::Error> {
    let id = id.trim();
    if refresh {
        hacs(
            ws,
            &format!("hacs refresh {id}"),
            json!({"type": "hacs/repository/refresh", "repository": id}),
        )
        .await?;
    }
    let repo = info(ws, id).await?;
    let releases = hacs(
        ws,
        &format!("hacs releases {id}"),
        json!({"type": "hacs/repository/releases", "repository_id": id}),
    )
    .await
    .map(|raw| parse_releases(&raw))
    // A repo without GitHub releases (installed from a branch) — or
    // GitHub refusing — still has an answer worth giving.
    .unwrap_or_default();
    Ok((repo, releases))
}

fn parse_releases(raw: &Value) -> Vec<Release> {
    raw.as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|r| Release {
            tag: text(&r["tag"]),
            name: text(&r["name"]),
            published_at: text(&r["published_at"]),
            prerelease: r["prerelease"].as_bool().unwrap_or(false),
        })
        .collect()
}

/// What a change to a repo of `category` needs before it shows.
fn followup(category: &str, installing: bool) -> Followup {
    let (restart_required, note) = match category {
        "integration" if installing => (
            true,
            "Restart Home Assistant to load it (callService homeassistant.restart); if it \
             sets up through the UI, add it as an integration after the restart.",
        ),
        "integration" => (
            true,
            "Restart Home Assistant to unload it. Config entries for it stay behind and fail \
             to load until deleted (listIntegrations with its domain).",
        ),
        "plugin" => (false, "Reload the browser (dashboards cache their resources)."),
        "theme" => (false, "Call frontend.reload_themes to pick it up."),
        "python_script" => (false, "Call python_script.reload to pick it up."),
        _ => (false, ""),
    };
    Followup { restart_required, note: note.to_string() }
}

/// Install `id` at `version` ("" = the latest HACS offers), or move an
/// installed one to it — upgrade, downgrade, and pin are all this.
pub async fn install(
    ws: &WsClient,
    id: &str,
    version: &str,
) -> Result<(Repo, Followup), capnp::Error> {
    let id = id.trim();
    let before = info(ws, id).await?;
    if !before.can_download {
        let needs = if before.min_home_assistant.is_empty() {
            String::new()
        } else {
            format!(" (it needs Home Assistant {})", before.min_home_assistant)
        };
        return Err(bad(format!("HACS says {} can't be downloaded here{needs}", before.full_name)));
    }
    let mut req = json!({"type": "hacs/repository/download", "repository": id});
    if !version.trim().is_empty() {
        req["version"] = json!(version.trim());
    }
    hacs_within(ws, &format!("hacs download {}", before.full_name), req, Some(DOWNLOAD_TIMEOUT))
        .await?;
    let after = info(ws, id).await?;
    let f = followup(&after.category, true);
    Ok((after, f))
}

/// Uninstall `id`: HACS deletes its files (the repository stays listed).
pub async fn uninstall(ws: &WsClient, id: &str) -> Result<(Repo, Followup), capnp::Error> {
    let id = id.trim();
    let before = info(ws, id).await?;
    if !before.installed {
        return Err(bad(format!("{} isn't installed", before.full_name)));
    }
    hacs(
        ws,
        &format!("hacs remove {}", before.full_name),
        json!({"type": "hacs/repository/remove", "repository": id}),
    )
    .await?;
    let after = info(ws, id).await?;
    let f = followup(&after.category, false);
    Ok((after, f))
}

/// "owner/repo" from a GitHub URL or a bare full name.
fn full_name_of(url: &str) -> Option<String> {
    let s = url.trim().trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let s = s.strip_prefix("www.").unwrap_or(s);
    let s = s.strip_prefix("github.com/").unwrap_or(s);
    let mut parts = s.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(o), Some(r), None) if !o.is_empty() && !r.is_empty() => Some(format!("{o}/{r}")),
        _ => None,
    }
}

pub const CATEGORIES: &[&str] =
    &["integration", "plugin", "theme", "python_script", "appdaemon", "template"];

/// Add a custom repository (a GitHub repo outside HACS's default
/// store) under `category`. Not installed yet — follow with install.
pub async fn add_repository(
    ws: &WsClient,
    url: &str,
    category: &str,
) -> Result<Repo, capnp::Error> {
    let category = category.trim().to_lowercase();
    if !CATEGORIES.contains(&category.as_str()) {
        return Err(bad(format!(
            "unknown HACS category {category:?} (one of {})",
            CATEGORIES.join(", ")
        )));
    }
    let Some(full) = full_name_of(url) else {
        return Err(bad(format!("{url:?} isn't a GitHub repository (owner/repo or its URL)")));
    };
    hacs(
        ws,
        &format!("hacs add {full}"),
        json!({"type": "hacs/repositories/add", "repository": full, "category": category}),
    )
    .await?;
    // HACS answers {} whether or not it worked (failures go to its log),
    // so look for the repository.
    let raw = list_raw(ws, &category).await?;
    raw.as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(parse_repo)
        .find(|r| r.full_name.eq_ignore_ascii_case(&full))
        .ok_or_else(|| {
            bad(format!(
                "HACS didn't add {full} as a {category} — it logs why (errorLog): commonly \
                 the repository isn't a valid HACS {category}, or it's already in the store \
                 under another category"
            ))
        })
}

/// Drop a custom repository from HACS's list. Uninstall it first.
pub async fn remove_repository(ws: &WsClient, id: &str) -> Result<(), capnp::Error> {
    let id = id.trim();
    let repo = info(ws, id).await?;
    if !repo.custom {
        return Err(bad(format!(
            "{} is in HACS's default store, not a custom repository",
            repo.full_name
        )));
    }
    if repo.installed {
        return Err(bad(format!("{} is installed — uninstall it first", repo.full_name)));
    }
    hacs(
        ws,
        &format!("hacs drop {}", repo.full_name),
        json!({"type": "hacs/repositories/remove", "repository": id}),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Value {
        json!([
            {"id": "1", "full_name": "a/yoto", "name": "Yoto", "category": "integration",
             "installed": true, "installed_version": "v1.2", "available_version": "v1.3",
             "pending_upgrade": true, "stars": 10, "domain": "yoto", "can_download": true},
            {"id": 2, "full_name": "b/mushroom", "name": "Mushroom", "category": "plugin",
             "installed": false, "stars": 4000, "description": "Cards for dashboards"},
            {"id": "3", "full_name": "c/other", "name": "Other", "category": "plugin",
             "installed": false, "stars": 5},
        ])
    }

    #[test]
    fn list_puts_installed_first_then_stars_and_filters() {
        let (all, total) = filter(&store(), false, "", 0);
        assert_eq!(total, 3);
        let names: Vec<&str> = all.iter().map(|r| r.full_name.as_str()).collect();
        assert_eq!(names, ["a/yoto", "b/mushroom", "c/other"]);
        // Numeric ids read as text.
        assert_eq!(all[1].id, "2");
        assert!(all[0].pending_upgrade);

        let (inst, total) = filter(&store(), true, "", 0);
        assert_eq!((inst.len(), total), (1, 1));
        // Query matches description, case-insensitively.
        let (hit, _) = filter(&store(), false, "DASHBOARD", 0);
        assert_eq!(hit[0].full_name, "b/mushroom");
        // The limit pages; total still counts every match.
        let (page, total) = filter(&store(), false, "", 1);
        assert_eq!((page.len(), total), (1, 3));
    }

    #[test]
    fn full_names_come_from_urls_or_bare_names() {
        for u in [
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git",
            "github.com/owner/repo/",
            "owner/repo",
        ] {
            assert_eq!(full_name_of(u).as_deref(), Some("owner/repo"), "{u}");
        }
        assert_eq!(full_name_of("https://github.com/owner"), None);
        assert_eq!(full_name_of("https://github.com/owner/repo/tree/main"), None);
    }

    use crate::ws::testutil::*;
    use std::sync::{Arc, Mutex};

    /// A fake HACS: `installed` flips on download/remove, and every
    /// command is recorded.
    async fn fake_hacs(can_download: bool) -> (std::rc::Rc<WsClient>, Arc<Mutex<Vec<Value>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let installed = Arc::new(Mutex::new(false));
        let (seen2, inst) = (seen.clone(), installed.clone());
        let (base, _) = fake_ha(move |req| {
            seen2.lock().unwrap().push(req.clone());
            let repo = |installed: bool| {
                json!({"id": "7", "full_name": "a/yoto", "category": "integration",
                       "installed": installed, "can_download": can_download,
                       "homeassistant": "2099.1.0",
                       "installed_version": if installed { "v2" } else { "" }})
            };
            match req["type"].as_str().unwrap_or("") {
                "hacs/repository/info" => ok(repo(*inst.lock().unwrap())),
                "hacs/repository/download" => {
                    *inst.lock().unwrap() = true;
                    ok(json!({}))
                }
                "hacs/repository/remove" => {
                    *inst.lock().unwrap() = false;
                    ok(json!({}))
                }
                // HACS's add answers {} even when it refused.
                "hacs/repositories/add" => ok(json!({})),
                "hacs/repositories/list" => ok(json!([repo(*inst.lock().unwrap())])),
                _ => ha_err("unknown_command", "Unknown command."),
            }
        })
        .await;
        (WsClient::new(shared(base), None), seen)
    }

    #[tokio::test]
    async fn install_then_uninstall_reports_what_is_left_to_do() {
        with_local(async {
            let (ws, seen) = fake_hacs(true).await;
            let (repo, f) = install(&ws, "7", "v2").await.unwrap();
            assert!(repo.installed);
            assert_eq!(repo.installed_version, "v2");
            assert!(f.restart_required);
            let dl = seen
                .lock()
                .unwrap()
                .iter()
                .find(|r| r["type"] == "hacs/repository/download")
                .cloned()
                .unwrap();
            assert_eq!(
                (dl["repository"].as_str(), dl["version"].as_str()),
                (Some("7"), Some("v2"))
            );

            let (repo, f) = uninstall(&ws, "7").await.unwrap();
            assert!(!repo.installed);
            assert!(f.note.contains("Config entries"));
            // Not installed any more: refused, not sent.
            let e = uninstall(&ws, "7").await.unwrap_err();
            assert!(e.to_string().contains("isn't installed"), "{e}");
        })
        .await;
    }

    #[tokio::test]
    async fn install_refuses_what_hacs_says_this_ha_cant_take() {
        with_local(async {
            let (ws, seen) = fake_hacs(false).await;
            let e = install(&ws, "7", "").await.unwrap_err();
            assert!(e.to_string().contains("needs Home Assistant 2099.1.0"), "{e}");
            assert!(!seen.lock().unwrap().iter().any(|r| r["type"] == "hacs/repository/download"));
        })
        .await;
    }

    #[tokio::test]
    async fn an_add_hacs_silently_refused_is_an_error() {
        with_local(async {
            let (ws, _) = fake_hacs(true).await;
            // Listed afterwards: success.
            let r = add_repository(&ws, "https://github.com/a/yoto", "Integration").await.unwrap();
            assert_eq!(r.id, "7");
            // Not listed afterwards: HACS refused it.
            let e = add_repository(&ws, "b/nope", "plugin").await.unwrap_err();
            assert!(e.to_string().contains("HACS didn't add b/nope"), "{e}");
            let e = add_repository(&ws, "b/x", "widgets").await.unwrap_err();
            assert!(e.to_string().contains("unknown HACS category"), "{e}");
        })
        .await;
    }

    #[tokio::test]
    async fn no_hacs_says_so() {
        with_local(async {
            let (base, _) = fake_ha(|_| ha_err("unknown_command", "Unknown command.")).await;
            let ws = WsClient::new(shared(base), None);
            let e = list(&ws, "", false, "", 0).await.unwrap_err();
            assert!(e.to_string().contains("HACS isn't installed"), "{e}");
        })
        .await;
    }

    #[test]
    fn integrations_need_a_restart_cards_a_reload() {
        assert!(followup("integration", true).restart_required);
        assert!(followup("integration", false).note.contains("Config entries"));
        let card = followup("plugin", true);
        assert!(!card.restart_required);
        assert!(card.note.contains("browser"));
    }
}
