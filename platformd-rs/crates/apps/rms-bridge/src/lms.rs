// Lyrion JSON-RPC client + the pure result parsers.
//
// RMS (and Lyrion) take every command as one POST to /jsonrpc.js:
//
//   {"id":1,"method":"slim.request","params":["<player>",["status","-",1,"tags:…"]]}
//
// and answer `{"result":{…}}` with LMS's quirky result shapes: keys with
// spaces ("mixer volume"), lists under `<name>_loop`, numbers that are
// sometimes strings, a `count` that is absent when zero. An unknown
// player or command gets HTTP 500 with an EMPTY body (LMS "closes
// without a response"). Everything here normalizes that into plain
// structs so main.rs only builds capnp.
//
// Every request goes through the grain's egress proxy (reqwest reads the
// supervisor-injected HTTP(S)_PROXY), with HTTP Basic auth when the
// server has `authorize` on.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use serde_json::{json, Value};

/// Grain-private connection config, shared between the capnp server,
/// the watch poller, and the config web UI (which mutates it).
#[derive(Default, Clone)]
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
/// slash and a pasted "/jsonrpc.js" or "/material" (the web UI paths
/// people copy from the address bar).
pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let mut s = raw.trim().trim_end_matches('/');
    for suffix in ["/jsonrpc.js", "/material"] {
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

pub struct LmsClient {
    http: reqwest::Client,
    cfg: SharedConfig,
}

fn fail(msg: impl Into<String>) -> capnp::Error {
    capnp::Error::failed(msg.into())
}

impl LmsClient {
    pub fn new(cfg: SharedConfig) -> anyhow::Result<Self> {
        // Default client: honors the supervisor-injected proxy env vars,
        // which is the only way out of the netns.
        let http =
            reqwest::Client::builder().timeout(std::time::Duration::from_secs(20)).build()?;
        Ok(Self { http, cfg })
    }

    /// Run one command; returns the `result` object.
    pub async fn request<S: AsRef<str>>(
        &self,
        player: &str,
        command: &[S],
    ) -> Result<Value, capnp::Error> {
        let cfg = self.cfg.borrow().clone();
        if !cfg.configured() {
            return Err(fail("rms.v1: not configured — set the server URL in the grain's web UI"));
        }
        let cmd: Vec<&str> = command.iter().map(AsRef::as_ref).collect();
        let what = cmd.first().copied().unwrap_or("");
        let body = json!({"id": 1, "method": "slim.request", "params": [player, cmd]});
        let req = self.post(&cfg, "/jsonrpc.js").json(&body);
        let resp = req.send().await.map_err(|e| fail(format!("music server: {what}: {e}")))?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(fail(
                "music server refused the credentials — check the username/password in \
                 the grain's web UI",
            ));
        }
        let bytes = resp.bytes().await.map_err(|e| fail(format!("music server: {what}: {e}")))?;
        if bytes.is_empty() {
            // LMS's "close without response": an unknown player, or a
            // command the server doesn't know / can't run for it.
            return Err(fail(if player.is_empty() {
                format!("music server rejected `{}`", cmd.join(" "))
            } else {
                format!(
                    "music server rejected `{}` for player \"{player}\" — unknown player? \
                     (listPlayers gives valid ids)",
                    cmd.join(" ")
                )
            }));
        }
        if !status.is_success() {
            return Err(fail(format!("music server: {what}: HTTP {status}")));
        }
        let v: Value = serde_json::from_slice(&bytes)
            .map_err(|e| fail(format!("music server: {what}: bad JSON: {e}")))?;
        Ok(v.get("result").cloned().unwrap_or(Value::Object(Default::default())))
    }

    /// A POST to `path` on the configured server, with Basic auth when
    /// credentials are set.
    fn post(&self, cfg: &Config, path: &str) -> reqwest::RequestBuilder {
        let req = self.http.post(format!("{}{path}", cfg.base_url));
        if cfg.username.is_empty() && cfg.password.is_empty() {
            req
        } else {
            req.basic_auth(&cfg.username, Some(&cfg.password))
        }
    }

    /// One Bayeux round trip to `/cometd`: a batch of messages in, the
    /// server's message array out. `timeout` must outlast a long-poll.
    pub async fn cometd(
        &self,
        messages: &Value,
        timeout: std::time::Duration,
    ) -> Result<Vec<Value>, String> {
        let cfg = self.cfg.borrow().clone();
        if !cfg.configured() {
            return Err("not configured".into());
        }
        let resp = self
            .post(&cfg, "/cometd")
            .json(messages)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.json().await.map_err(|e| format!("bad JSON: {e}"))
    }
}

// --- value coercion (LMS mixes numbers and numeric strings) ----------

pub fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(Value::Bool(b)) => *b as i32 as f64,
        _ => 0.0,
    }
}

pub fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn flag(v: Option<&Value>) -> bool {
    num(v) != 0.0
}

fn uint(v: Option<&Value>) -> u32 {
    num(v).max(0.0) as u32
}

fn loop_of<'a>(v: &'a Value, name: &str) -> &'a [Value] {
    v.get(name).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

// --- parsed shapes ----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Track,
    Album,
    Artist,
    Genre,
    Playlist,
    Favorite,
    Url,
}

impl Kind {
    /// The `playlistcontrol` id parameter for library kinds.
    pub fn id_param(self) -> Option<&'static str> {
        match self {
            Kind::Track => Some("track_id"),
            Kind::Album => Some("album_id"),
            Kind::Artist => Some("artist_id"),
            Kind::Genre => Some("genre_id"),
            Kind::Playlist => Some("playlist_id"),
            Kind::Favorite | Kind::Url => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub artist_id: String,
    pub album_id: String,
    pub year: u32,
    pub duration: f64,
    pub track_number: u32,
    pub url: String,
    pub has_items: bool,
}

impl Item {
    fn new(kind: Kind) -> Self {
        Item {
            kind,
            id: String::new(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            artist_id: String::new(),
            album_id: String::new(),
            year: 0,
            duration: 0.0,
            track_number: 0,
            url: String::new(),
            has_items: false,
        }
    }
}

/// One row of a `titles`/`albums`/`artists`/`genres`/`playlists`/
/// `favorites items` loop, or a `status` playlist_loop entry.
pub fn parse_item(kind: Kind, v: &Value) -> Item {
    let mut it = Item::new(kind);
    it.id = text(v.get("id"));
    it.artist = text(v.get("artist"));
    it.album = text(v.get("album"));
    it.artist_id = text(v.get("artist_id"));
    it.album_id = text(v.get("album_id"));
    it.year = uint(v.get("year"));
    it.duration = num(v.get("duration"));
    it.track_number = uint(v.get("tracknum"));
    it.url = text(v.get("url"));
    it.has_items = flag(v.get("hasitems"));
    it.title = match kind {
        Kind::Track | Kind::Url => text(v.get("title")),
        Kind::Album => text(v.get("album")),
        Kind::Artist => text(v.get("artist")),
        Kind::Genre => text(v.get("genre")),
        Kind::Playlist => text(v.get("playlist")),
        Kind::Favorite => text(v.get("name")),
    };
    if kind == Kind::Album {
        it.album = String::new(); // it IS the album; title carries it
    }
    it
}

/// A queue entry: a library track (positive id), else a remote URL
/// (LMS gives remote tracks negative synthetic ids — not addressable).
pub fn parse_queue_item(v: &Value) -> Item {
    let lib = num(v.get("id")) > 0.0;
    let mut it = parse_item(if lib { Kind::Track } else { Kind::Url }, v);
    if !lib {
        it.id = it.url.clone();
    }
    it
}

/// The command + loop name + kind for a `browse`.
pub struct BrowseQuery {
    pub kind: Kind,
    pub search: String,
    pub artist_id: String,
    pub album_id: String,
    pub genre_id: String,
    pub parent_id: String,
    pub offset: u32,
    pub limit: u32,
}

/// Lower a browse to its LMS command tokens and the result loop name.
pub fn browse_command(q: &BrowseQuery) -> Result<(Vec<String>, &'static str), String> {
    let range = [q.offset.to_string(), q.limit.to_string()];
    let mut cmd: Vec<String>;
    let mut filters: Vec<(&str, &str)> = Vec::new();
    let loop_name = match q.kind {
        Kind::Track => {
            cmd = vec!["titles".into()];
            filters.extend([
                ("album_id", q.album_id.as_str()),
                ("artist_id", q.artist_id.as_str()),
                ("genre_id", q.genre_id.as_str()),
            ]);
            "titles_loop"
        }
        Kind::Album => {
            cmd = vec!["albums".into()];
            filters
                .extend([("artist_id", q.artist_id.as_str()), ("genre_id", q.genre_id.as_str())]);
            "albums_loop"
        }
        Kind::Artist => {
            cmd = vec!["artists".into()];
            filters.push(("genre_id", q.genre_id.as_str()));
            "artists_loop"
        }
        Kind::Genre => {
            cmd = vec!["genres".into()];
            "genres_loop"
        }
        Kind::Playlist => {
            cmd = vec!["playlists".into()];
            "playlists_loop"
        }
        Kind::Favorite => {
            cmd = vec!["favorites".into(), "items".into()];
            "loop_loop"
        }
        Kind::Url => return Err("kind=url is playable, not browsable".into()),
    };
    cmd.extend(range);
    for (k, v) in filters {
        if !v.is_empty() {
            cmd.push(format!("{k}:{v}"));
        }
    }
    match q.kind {
        Kind::Favorite => {
            if !q.parent_id.is_empty() {
                cmd.push(format!("item_id:{}", q.parent_id));
            }
            cmd.push("want_url:1".into());
        }
        _ if !q.search.is_empty() => cmd.push(format!("search:{}", q.search)),
        _ => {}
    }
    match q.kind {
        // a=artist l=album y=year d=duration t=tracknum u=url e=album_id s=artist_id
        Kind::Track => {
            cmd.push("tags:alydtues".into());
            if !q.album_id.is_empty() {
                cmd.push("sort:tracknum".into());
            }
        }
        // l=album a=artist S=artist_id y=year
        Kind::Album => cmd.push("tags:laSy".into()),
        _ => {}
    }
    Ok((cmd, loop_name))
}

/// Parse a browse result; favorites search is applied here (the
/// favorites command has no search filter of its own).
pub fn parse_browse(kind: Kind, search: &str, v: &Value, loop_name: &str) -> (Vec<Item>, u32) {
    let mut items: Vec<Item> = loop_of(v, loop_name).iter().map(|r| parse_item(kind, r)).collect();
    let mut total = uint(v.get("count"));
    if kind == Kind::Favorite && !search.is_empty() {
        let needle = search.to_lowercase();
        items.retain(|i| i.title.to_lowercase().contains(&needle));
        total = items.len() as u32;
    }
    (items, total)
}

#[derive(Debug, Clone, Default)]
pub struct Player {
    pub id: String,
    pub name: String,
    pub model: String,
    pub connected: bool,
    pub power: bool,
    pub playing: bool,
    pub synced_with: Vec<String>,
}

/// Join `players` with `syncgroups ?` (whose members are comma-joined
/// ids).
pub fn parse_players(players: &Value, syncgroups: &Value) -> Vec<Player> {
    let groups: Vec<Vec<String>> = loop_of(syncgroups, "syncgroups_loop")
        .iter()
        .map(|g| split_ids(&text(g.get("sync_members"))))
        .collect();
    loop_of(players, "players_loop")
        .iter()
        .map(|p| {
            let id = text(p.get("playerid"));
            let synced_with = groups
                .iter()
                .find(|g| g.contains(&id))
                .map(|g| g.iter().filter(|m| **m != id).cloned().collect())
                .unwrap_or_default();
            Player {
                name: text(p.get("name")),
                model: Some(text(p.get("modelname")))
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| text(p.get("model"))),
                connected: flag(p.get("connected")),
                power: flag(p.get("power")),
                playing: flag(p.get("isplaying")),
                synced_with,
                id,
            }
        })
        .collect()
}

fn split_ids(s: &str) -> Vec<String> {
    s.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect()
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub player_id: String,
    pub name: String,
    pub connected: bool,
    pub power: bool,
    pub mode: String,
    pub volume: i32,
    pub shuffle: u8, // 0 off, 1 songs, 2 albums (LMS values)
    pub repeat: u8,  // 0 off, 1 song, 2 all
    pub elapsed: f64,
    pub duration: f64,
    pub queue_index: u32,
    pub queue_length: u32,
    pub current: Option<Item>,
    pub upcoming: Vec<Item>,
    pub synced_with: Vec<String>,
    pub stream_title: String,
}

/// Tags for `status`: a=artist l=album y=year d=duration t=tracknum
/// u=url e=album_id s=artist_id.
pub const STATUS_TAGS: &str = "tags:alydtues";

/// Parse `status - <1+upcoming> tags:…` (the loop starts at the current
/// track). With repeat-all LMS wraps the loop back to index 0; stop at
/// the wrap so `upcoming` never repeats the queue.
pub fn parse_status(player_id: &str, v: &Value, upcoming: u32) -> Status {
    let entries = loop_of(v, "playlist_loop");
    let queue_length = uint(v.get("playlist_tracks"));
    let mut current = None;
    let mut next = Vec::new();
    let mut last_index: Option<u32> = None;
    for (n, e) in entries.iter().enumerate() {
        let idx = uint(e.get("playlist index"));
        if last_index.is_some_and(|l| idx <= l) {
            break;
        }
        last_index = Some(idx);
        if n == 0 {
            current = Some(parse_queue_item(e));
        } else if next.len() < upcoming as usize {
            next.push(parse_queue_item(e));
        }
    }
    let mut synced_with: Vec<String> = Vec::new();
    for key in ["sync_master", "sync_slaves"] {
        for id in split_ids(&text(v.get(key))) {
            if id != player_id && !synced_with.contains(&id) {
                synced_with.push(id);
            }
        }
    }
    let remote_title = text(v.get("current_title"));
    let stream_title = match &current {
        Some(c) if c.kind == Kind::Url && remote_title != c.title => remote_title,
        _ => String::new(),
    };
    Status {
        player_id: player_id.to_string(),
        name: text(v.get("player_name")),
        connected: flag(v.get("player_connected")),
        power: flag(v.get("power")),
        mode: text(v.get("mode")),
        volume: num(v.get("mixer volume")) as i32,
        shuffle: num(v.get("playlist shuffle")) as u8,
        repeat: num(v.get("playlist repeat")) as u8,
        elapsed: num(v.get("time")),
        duration: num(v.get("duration")),
        queue_index: uint(v.get("playlist_cur_index")),
        queue_length,
        current: if queue_length > 0 { current } else { None },
        upcoming: next,
        synced_with,
        stream_title,
    }
}

/// What a watch compares: everything a listener would care about,
/// nothing that ticks (elapsed time, signal strength).
pub fn fingerprint(v: &Value) -> String {
    let current_url = loop_of(v, "playlist_loop").first().map(|e| text(e.get("url")));
    [
        text(v.get("player_connected")),
        text(v.get("power")),
        text(v.get("mode")),
        text(v.get("mixer volume")),
        text(v.get("playlist shuffle")),
        text(v.get("playlist repeat")),
        text(v.get("playlist_cur_index")),
        text(v.get("playlist_timestamp")),
        current_url.unwrap_or_default(),
        text(v.get("current_title")),
        text(v.get("sync_master")),
        text(v.get("sync_slaves")),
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
        assert_eq!(normalize_base_url(" http://h:9000/jsonrpc.js ").unwrap(), "http://h:9000");
        assert_eq!(normalize_base_url("http://h:9000/material/").unwrap(), "http://h:9000");
        assert!(normalize_base_url("h:9000").is_err());
        assert!(normalize_base_url("http://").is_err());
    }

    #[test]
    fn coercion() {
        assert_eq!(num(Some(&json!("19000"))), 19000.0);
        assert_eq!(num(Some(&json!(2.5))), 2.5);
        assert_eq!(num(None), 0.0);
        assert_eq!(text(Some(&json!(7))), "7");
        assert_eq!(text(Some(&json!(null))), "");
    }

    // Captured from RMS (status - 3 tags:alydtues) with repeat=all.
    fn status_json() -> Value {
        json!({
            "player_name": "Kitchen", "player_connected": 1, "power": 1, "mode": "play",
            "remote": 1, "current_title": "Jazz FM - Some Song", "time": 5.03,
            "sync_master": "00:04:20:aa:bb:02", "sync_slaves": "00:04:20:aa:bb:01",
            "mixer volume": 45, "playlist repeat": 2, "playlist shuffle": 0,
            "playlist_cur_index": 0, "playlist_timestamp": 1791676715.09,
            "playlist_tracks": 2,
            "playlist_loop": [
                {"playlist index": 0, "id": -1430680172, "title": "Jazz FM",
                 "duration": 0.0, "url": "http://example.com/x.mp3"},
                {"playlist index": 1, "id": 7, "title": "Song 2", "artist": "A",
                 "album": "B", "album_id": 3, "tracknum": 2, "duration": 20,
                 "url": "file:///m/02.flac"},
                {"playlist index": 0, "id": -1430680172, "title": "Jazz FM",
                 "duration": 0.0, "url": "http://example.com/x.mp3"}
            ]
        })
    }

    #[test]
    fn status_parsing() {
        let s = parse_status("00:04:20:aa:bb:01", &status_json(), 5);
        assert_eq!(s.name, "Kitchen");
        assert!(s.connected && s.power);
        assert_eq!(s.volume, 45);
        assert_eq!(s.repeat, 2);
        let cur = s.current.unwrap();
        assert_eq!(cur.kind, Kind::Url);
        assert_eq!(cur.id, "http://example.com/x.mp3");
        assert_eq!(s.stream_title, "Jazz FM - Some Song");
        // the repeat-all wrap back to index 0 is dropped
        assert_eq!(s.upcoming.len(), 1);
        assert_eq!(s.upcoming[0].kind, Kind::Track);
        assert_eq!(s.upcoming[0].id, "7");
        assert_eq!(s.upcoming[0].album_id, "3");
        assert_eq!(s.synced_with, vec!["00:04:20:aa:bb:02".to_string()]);
    }

    #[test]
    fn empty_queue_has_no_current() {
        let s = parse_status("p", &json!({"mode": "stop", "playlist_tracks": 0}), 3);
        assert!(s.current.is_none());
        assert!(s.upcoming.is_empty());
    }

    #[test]
    fn players_join_syncgroups() {
        let players = json!({"count": 2, "players_loop": [
            {"playerid": "a", "name": "Office", "model": "squeezelite",
             "modelname": "SqueezeLite", "power": 1, "isplaying": 0, "connected": 1},
            {"playerid": "b", "name": "Kitchen", "model": "baby", "power": 0,
             "isplaying": 1, "connected": 0}
        ]});
        let groups = json!({"syncgroups_loop": [{"sync_members": "a,b"}]});
        let ps = parse_players(&players, &groups);
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].model, "SqueezeLite");
        assert_eq!(ps[1].model, "baby");
        assert_eq!(ps[0].synced_with, vec!["b".to_string()]);
        assert!(ps[1].playing && !ps[1].power);
        // no syncgroups result at all (none synced) is `{}`
        assert!(parse_players(&players, &json!({}))[0].synced_with.is_empty());
    }

    #[test]
    fn browse_lowering() {
        let q = BrowseQuery {
            kind: Kind::Track,
            search: String::new(),
            artist_id: String::new(),
            album_id: "4".into(),
            genre_id: String::new(),
            parent_id: String::new(),
            offset: 0,
            limit: 50,
        };
        let (cmd, l) = browse_command(&q).unwrap();
        assert_eq!(cmd, ["titles", "0", "50", "album_id:4", "tags:alydtues", "sort:tracknum"]);
        assert_eq!(l, "titles_loop");
        let fav = BrowseQuery { kind: Kind::Favorite, parent_id: "1".into(), ..q };
        let (cmd, l) = browse_command(&fav).unwrap();
        assert_eq!(cmd, ["favorites", "items", "0", "50", "item_id:1", "want_url:1"]);
        assert_eq!(l, "loop_loop");
        assert!(browse_command(&BrowseQuery { kind: Kind::Url, ..fav }).is_err());
    }

    #[test]
    fn browse_parsing() {
        let v = json!({"albums_loop": [{"id": 1, "album": "Test Album", "year": 1999,
            "artist_id": 2, "artist": "Test Artist"}], "count": 1});
        let (items, total) = parse_browse(Kind::Album, "", &v, "albums_loop");
        assert_eq!(total, 1);
        assert_eq!(items[0].title, "Test Album");
        assert_eq!(items[0].album, "");
        assert_eq!(items[0].artist_id, "2");
        assert_eq!(items[0].year, 1999);
        // `playlists` with no matches answers `{}` — no loop, no count
        assert_eq!(parse_browse(Kind::Playlist, "", &json!({}), "playlists_loop").1, 0);
        let fav = json!({"count": 2, "loop_loop": [
            {"id": "0", "name": "X Radio", "url": "http://x", "hasitems": 0},
            {"id": "1", "name": "Jazz", "hasitems": 1}]});
        let (items, total) = parse_browse(Kind::Favorite, "jaz", &fav, "loop_loop");
        assert_eq!((items.len(), total), (1, 1));
        assert!(items[0].has_items);
    }

    #[test]
    fn fingerprints_ignore_elapsed_time() {
        let a = status_json();
        let mut b = a.clone();
        b["time"] = json!(9.0);
        assert_eq!(fingerprint(&a), fingerprint(&b));
        b["mixer volume"] = json!(50);
        assert_ne!(fingerprint(&a), fingerprint(&b));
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
}
