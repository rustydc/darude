// RMS native API client (/api/v1) + its JSON types.
//
// RMS serves a typed JSON API next to its Lyrion interfaces: resources
// under /api/v1 (snake_case fields, absent values left out, errors as
// {"error": …} with 400/404/422), player commands as tagged JSON bodies,
// and a Server-Sent Events stream of player state (push.rs). Everything
// here goes through the grain's egress proxy (reqwest reads the
// supervisor-injected HTTP(S)_PROXY), with HTTP Basic auth when the
// server has `authorize` on.
//
// The one Lyrion surface kept is `lms_request` (POST /jsonrpc.js) for the
// owner-only raw-command escape hatch: the native API deliberately has no
// "run anything" endpoint.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

/// Grain-private connection config, shared between the capnp server,
/// the watch poller, the push session, and the config web UI (which
/// mutates it).
#[derive(Default, Clone, PartialEq)]
pub struct Config {
    pub base_url: String,
    pub username: String,
    pub password: String,
}

impl Config {
    pub fn configured(&self) -> bool {
        !self.base_url.is_empty()
    }
}

pub type SharedConfig = Rc<RefCell<Config>>;

/// Normalize a user-entered base URL: require http(s), strip a trailing
/// slash and the paths people copy from the address bar.
pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let mut s = raw.trim().trim_end_matches('/');
    for suffix in ["/api/v1", "/jsonrpc.js", "/material"] {
        s = s.strip_suffix(suffix).unwrap_or(s);
    }
    if !(s.starts_with("http://") || s.starts_with("https://")) {
        return Err("base URL must start with http:// or https://".into());
    }
    if s.len() <= "https://".len() {
        return Err("base URL has no host".into());
    }
    Ok(s.to_string())
}

fn fail(msg: impl Into<String>) -> capnp::Error {
    capnp::Error::failed(msg.into())
}

/// A player id in a URL path (`00:04:20:…` → `00%3A04%3A20%3A…`).
pub fn path_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len() * 3);
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub struct ApiClient {
    http: reqwest::Client,
    cfg: SharedConfig,
}

impl ApiClient {
    pub fn new(cfg: SharedConfig) -> anyhow::Result<Self> {
        // No client-wide timeout: the event stream is meant to stay open
        // (push.rs); ordinary calls set their own per request.
        let http = reqwest::Client::builder().build()?;
        Ok(Self { http, cfg })
    }

    fn config(&self) -> Result<Config, capnp::Error> {
        let cfg = self.cfg.borrow().clone();
        if !cfg.configured() {
            return Err(fail("rms.v1: not configured — set the server URL in the grain's web UI"));
        }
        Ok(cfg)
    }

    /// A request to `path` on the configured server, with Basic auth when
    /// credentials are set.
    pub fn builder(
        &self,
        method: reqwest::Method,
        path: &str,
    ) -> Result<reqwest::RequestBuilder, capnp::Error> {
        let cfg = self.config()?;
        let req = self.http.request(method, format!("{}{path}", cfg.base_url));
        Ok(if cfg.username.is_empty() && cfg.password.is_empty() {
            req
        } else {
            req.basic_auth(&cfg.username, Some(&cfg.password))
        })
    }

    async fn send<T: DeserializeOwned>(
        &self,
        what: &str,
        req: reqwest::RequestBuilder,
    ) -> Result<T, capnp::Error> {
        self.send_within(what, req, std::time::Duration::from_secs(30)).await
    }

    async fn send_within<T: DeserializeOwned>(
        &self,
        what: &str,
        req: reqwest::RequestBuilder,
        timeout: std::time::Duration,
    ) -> Result<T, capnp::Error> {
        let resp = req
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| fail(format!("music server: {what}: {e}")))?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| fail(format!("music server: {what}: {e}")))?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(fail(
                "music server refused the credentials — check the username/password in the \
                 grain's web UI",
            ));
        }
        if !status.is_success() {
            let msg = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| format!("HTTP {status}"));
            // the router's fallback: an endpoint this server doesn't have
            if status == reqwest::StatusCode::NOT_FOUND && msg == "no such resource" {
                return Err(fail(format!(
                    "music server: {what} is not supported by this server — it needs a newer \
                     RMS (the native API with track queries)"
                )));
            }
            return Err(fail(format!("music server: {what}: {msg}")));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| fail(format!("music server: {what}: unexpected answer: {e}")))
    }

    pub async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T, capnp::Error> {
        let req = self.builder(reqwest::Method::GET, path)?.query(query);
        self.send(path, req).await
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &Value,
    ) -> Result<T, capnp::Error> {
        let req = self.builder(reqwest::Method::POST, path)?.json(body);
        self.send(path, req).await
    }

    /// `POST /api/v1/tracks`: a music file as the body; the tracks it became.
    pub async fn upload_track(
        &self,
        name: &str,
        folder: &str,
        data: Vec<u8>,
    ) -> Result<Vec<TrackJson>, capnp::Error> {
        let mut query = vec![("name", name.to_string())];
        if !folder.is_empty() {
            query.push(("folder", folder.to_string()));
        }
        let req = self
            .builder(reqwest::Method::POST, "/api/v1/tracks")?
            .query(&query)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(data);
        // a big file over a slow link, then the scan, take longer than a query
        self.send_within("upload", req, std::time::Duration::from_secs(300)).await
    }

    /// `POST /api/v1/players/{id}/announce`: the clip as the body.
    pub async fn announce(
        &self,
        player: &str,
        clip: Vec<u8>,
        mime: &str,
        volume: Option<i32>,
    ) -> Result<(), capnp::Error> {
        let path = format!("/api/v1/players/{}/announce", path_id(player));
        let query: Vec<(&str, String)> =
            volume.map(|v| ("volume", v.to_string())).into_iter().collect();
        let req = self
            .builder(reqwest::Method::POST, &path)?
            .query(&query)
            .header(reqwest::header::CONTENT_TYPE, mime)
            .body(clip);
        let _: Value = self.send("announce", req).await?;
        Ok(())
    }

    /// `POST /api/v1/players/{id}/command`; the `count` it reports, if any.
    pub async fn command(&self, player: &str, body: Value) -> Result<u32, capnp::Error> {
        let what = body.get("command").and_then(Value::as_str).unwrap_or("command").to_string();
        let path = format!("/api/v1/players/{}/command", path_id(player));
        let req = self.builder(reqwest::Method::POST, &path)?.json(&body);
        let v: Value = self.send(&what, req).await?;
        Ok(v.get("count").and_then(Value::as_u64).unwrap_or(0) as u32)
    }

    pub async fn player(&self, id: &str) -> Result<PlayerJson, capnp::Error> {
        self.get(&format!("/api/v1/players/{}", path_id(id)), &[]).await
    }

    pub async fn players(&self) -> Result<Vec<PlayerJson>, capnp::Error> {
        self.get("/api/v1/players", &[]).await
    }

    /// One raw Lyrion command over JSON-RPC (the owner-only escape hatch);
    /// returns its `result` object.
    pub async fn lms_request(
        &self,
        player: &str,
        command: &[String],
    ) -> Result<Value, capnp::Error> {
        let body = json!({"id": 1, "method": "slim.request", "params": [player, command]});
        let req = self
            .builder(reqwest::Method::POST, "/jsonrpc.js")?
            .json(&body)
            .timeout(std::time::Duration::from_secs(30));
        let what = command.first().map(String::as_str).unwrap_or("request");
        let resp = req.send().await.map_err(|e| fail(format!("music server: {what}: {e}")))?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(fail("music server refused the credentials"));
        }
        let bytes = resp.bytes().await.map_err(|e| fail(format!("music server: {what}: {e}")))?;
        if bytes.is_empty() {
            // LMS's "close without response": unknown player or command
            return Err(fail(format!(
                "music server rejected `{}`{}",
                command.join(" "),
                if player.is_empty() { String::new() } else { format!(" for player \"{player}\"") }
            )));
        }
        let v: Value = serde_json::from_slice(&bytes)
            .map_err(|e| fail(format!("music server: {what}: bad JSON: {e}")))?;
        Ok(v.get("result").cloned().unwrap_or(json!({})))
    }
}

// --- the API's JSON (only what the bridge reads; everything defaulted,
// since absent values are left out) ------------------------------------

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub struct ServerJson {
    pub name: String,
    pub version: String,
    pub scan: Option<Value>,
    pub library: LibraryJson,
}

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub struct LibraryJson {
    pub albums: u32,
    pub artists: u32,
    pub genres: u32,
    pub tracks: u32,
    pub duration: f64,
}

#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct QueueInfoJson {
    pub version: f64,
    pub length: u32,
    pub index: Option<u32>,
}

#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct PlayerJson {
    pub id: String,
    pub name: String,
    pub model: String,
    pub model_name: String,
    pub connected: bool,
    pub power: bool,
    pub mode: String,
    pub elapsed: f64,
    pub volume: i32,
    pub muted: bool,
    pub shuffle: String,
    pub repeat: String,
    pub queue: QueueInfoJson,
    pub now_playing: Option<TrackJson>,
    pub synced_with: Vec<String>,
    pub sleep: Option<f64>,
}

#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct TrackJson {
    pub id: Option<i64>,
    pub url: String,
    pub title: String,
    pub artist: Option<String>,
    pub artist_id: Option<i64>,
    pub album: Option<String>,
    pub album_id: Option<i64>,
    pub duration: Option<f64>,
    pub track_number: Option<u32>,
    pub year: Option<u32>,
    pub station: Option<String>,
    pub detail: Option<DetailJson>,
}

#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct DetailJson {
    pub genres: Vec<String>,
    pub bpm: Option<f64>,
    pub key: Option<String>,
    pub rating: Option<i32>,
    pub play_count: u32,
    pub skip_count: u32,
    pub last_played: Option<i64>,
    pub added: Option<i64>,
    pub mbid: Option<String>,
    pub analyzed: bool,
}

#[derive(Deserialize, Debug, Clone)]
pub struct PageJson<T> {
    #[serde(default)]
    pub total: u32,
    #[serde(default = "Vec::new")]
    pub items: Vec<T>,
}

impl<T> Default for PageJson<T> {
    fn default() -> Self {
        PageJson { total: 0, items: Vec::new() }
    }
}

/// An artist, album, genre, year, playlist or menu item, as listed: all
/// of them read into one shape (the bridge's Ref).
#[derive(Deserialize, Default, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct ListedJson {
    pub id: Option<Value>,
    pub name: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub year: Option<u32>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub playable: Option<bool>,
    pub url: Option<String>,
}

impl ListedJson {
    /// The id as text: library ids are numbers, menu ids strings, years
    /// have only `year`.
    pub fn id_text(&self) -> String {
        match &self.id {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => self.year.map(|y| y.to_string()).unwrap_or_default(),
        }
    }

    pub fn display(&self) -> String {
        self.name.clone().or_else(|| self.title.clone()).unwrap_or_else(|| {
            self.year
                .map(|y| if y == 0 { "Unknown".into() } else { y.to_string() })
                .unwrap_or_default()
        })
    }
}

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default)]
pub struct SearchJson {
    pub artists: PageJson<ListedJson>,
    pub albums: PageJson<ListedJson>,
    pub tracks: PageJson<TrackJson>,
    pub genres: PageJson<ListedJson>,
}

/// What a watch compares for one player: everything a listener cares
/// about, nothing that ticks (elapsed time).
pub fn fingerprint(p: &PlayerJson) -> String {
    let np = p.now_playing.as_ref();
    [
        p.connected.to_string(),
        p.power.to_string(),
        p.mode.clone(),
        p.volume.to_string(),
        p.muted.to_string(),
        p.shuffle.clone(),
        p.repeat.clone(),
        p.queue.version.to_string(),
        p.queue.index.map(|i| i.to_string()).unwrap_or_default(),
        np.map(|t| t.url.clone()).unwrap_or_default(),
        // radio: the song changes under the same URL
        np.map(|t| format!("{}|{}", t.title, t.artist.clone().unwrap_or_default()))
            .unwrap_or_default(),
        p.synced_with.join(","),
    ]
    .join("|")
}

/// Players whose fingerprint differs between two snapshots (including
/// ones that appeared or vanished).
pub fn changed_players(
    old: &BTreeMap<String, String>,
    new: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut ids: Vec<String> =
        new.iter().filter(|(k, v)| old.get(*k) != Some(*v)).map(|(k, _)| k.clone()).collect();
    ids.extend(old.keys().filter(|k| !new.contains_key(*k)).cloned());
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url() {
        assert_eq!(normalize_base_url("http://10.0.0.5:9000/").unwrap(), "http://10.0.0.5:9000");
        assert_eq!(normalize_base_url(" http://h:9000/api/v1 ").unwrap(), "http://h:9000");
        assert_eq!(normalize_base_url("http://h:9000/jsonrpc.js").unwrap(), "http://h:9000");
        assert!(normalize_base_url("h:9000").is_err());
        assert!(normalize_base_url("http://").is_err());
    }

    #[test]
    fn player_ids_in_paths() {
        assert_eq!(path_id("00:04:20:aa:bb:01"), "00%3A04%3A20%3Aaa%3Abb%3A01");
        assert_eq!(path_id("Kitchen speaker"), "Kitchen%20speaker");
    }

    // Shapes from RMS's docs/api.md and its golden native_api.json.
    fn player() -> PlayerJson {
        serde_json::from_value(json!({
            "id": "00:04:20:12:34:56", "name": "Kitchen", "model": "squeezelite",
            "model_name": "SqueezeLite", "connected": true, "power": true, "mode": "play",
            "buffering": false, "elapsed": 37.25, "duration": 241.0, "volume": 40,
            "muted": false, "shuffle": "off", "repeat": "all",
            "queue": {"version": 1791694516.45, "length": 12, "index": 2},
            "now_playing": {"id": 1234, "url": "file:///m/01.flac", "title": "Song",
                            "artist": "Artist", "album_id": 42, "remote": false},
            "synced_with": ["00:04:20:ab:cd:ef"], "sleep": 1200.0
        }))
        .unwrap()
    }

    #[test]
    fn players_parse() {
        let p = player();
        assert_eq!(p.queue.index, Some(2));
        assert_eq!(p.now_playing.as_ref().unwrap().id, Some(1234));
        assert_eq!(p.sleep, Some(1200.0));
        // an empty queue and nothing playing: fields left out
        let idle: PlayerJson = serde_json::from_value(json!({
            "id": "x", "name": "Idle", "connected": false, "power": false, "mode": "stop",
            "volume": 0, "muted": false, "shuffle": "off", "repeat": "off",
            "queue": {"version": 0.0, "length": 0}, "synced_with": []
        }))
        .unwrap();
        assert!(idle.now_playing.is_none() && idle.queue.index.is_none());
    }

    #[test]
    fn fingerprints_ignore_position() {
        let a = player();
        let mut b = a.clone();
        b.elapsed = 99.0;
        assert_eq!(fingerprint(&a), fingerprint(&b));
        b.queue.version += 1.0;
        assert_ne!(fingerprint(&a), fingerprint(&b));
        let mut c = a.clone();
        c.now_playing.as_mut().unwrap().title = "Next song on the radio".into();
        assert_ne!(fingerprint(&a), fingerprint(&c));
    }

    #[test]
    fn changed_player_sets() {
        let old: BTreeMap<_, _> =
            [("a".to_string(), "1".to_string()), ("b".to_string(), "1".to_string())].into();
        let new: BTreeMap<_, _> =
            [("a".to_string(), "1".to_string()), ("c".to_string(), "1".to_string())].into();
        let mut ch = changed_players(&old, &new);
        ch.sort();
        assert_eq!(ch, ["b", "c"]);
    }

    #[test]
    fn listed_items() {
        let album: ListedJson = serde_json::from_value(json!(
            {"id": 42, "title": "Kind of Blue", "artist": "Miles Davis", "year": 1959}))
        .unwrap();
        assert_eq!((album.id_text(), album.display()), ("42".into(), "Kind of Blue".into()));
        let year: ListedJson = serde_json::from_value(json!({"year": 0})).unwrap();
        assert_eq!((year.id_text(), year.display()), ("0".into(), "Unknown".into()));
        let fav: ListedJson = serde_json::from_value(json!(
            {"id": "0.1", "name": "Radio Paradise", "type": "audio", "playable": true}))
        .unwrap();
        assert_eq!(fav.id_text(), "0.1");
        assert_eq!(fav.playable, Some(true));
    }
}
