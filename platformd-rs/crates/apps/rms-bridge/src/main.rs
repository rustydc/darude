// rms-bridge — capnp rms.v1 <-> a remote RMS (Rusty Music Server).
//
// The music server does not run here (and can't usefully: it lives next
// to the library and the players it finds on the LAN — the ambient LAN
// authority the empty-netns sandbox exists to deny). This grain is the
// trust terminus for reaching it, on the ha-bridge pattern: the server
// URL and optional HTTP credentials are entered through the grain's own
// web UI, live only in this grain's private state, and all traffic rides
// the per-grain egress proxy.
//
// Two jobs:
//
//   serve capnp rms.v1 grain sessions, translating calls to the server's
//   native JSON API (api.rs) and gating them by the session's rights,
//   frozen at handshake: `read` sees players and queries the library,
//   `write` controls playback and saves playlists, `owner` alone gets the
//   raw Lyrion `request` escape hatch (server prefs — the password among
//   them — rescans, restarts);
//
//   run the durable player watches: re-read the players, fingerprint
//   what a listener cares about (track, mode, volume, power, queue, sync
//   — never the position ticking along) and fire on a change. The
//   current state is the drain, so there is no changesSince: the payload
//   names the changed players and the Sink calls `status`. While a watch
//   exists, the server's event stream (push.rs) triggers that check
//   within about a second; a slow poll backs it up.

use anyhow::{anyhow, Result};
use capnp::capability::{FromClientHook, Promise};
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod rms_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/rms_v1_capnp.rs"));
}
use rms_v1_capnp::rms_v1;
const RMS_V1_SCHEMA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rms-v1.schema.bin"));
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use darude_runtime::watch::{now_millis, Hit, WatchSet};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

mod analysis;
mod api;
mod config_ui;
mod push;

use api::{path_id, ApiClient, ListedJson, PageJson, PlayerJson, SearchJson, TrackJson};

/// How often the watch poller re-reads the players without a push. The
/// event stream (push.rs) carries latency; this only catches what a
/// dropped stream missed. One `GET /players` per probe.
const POLL_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_SEARCH_LIMIT: u32 = 10;
const MAX_SEARCH_LIMIT: u32 = 100;
const DEFAULT_FIND_LIMIT: u32 = 25;
const MAX_FIND_LIMIT: u32 = 500;
const DEFAULT_BROWSE_LIMIT: u32 = 50;
const MAX_BROWSE_LIMIT: u32 = 500;
const MAX_UPCOMING: u32 = 50;
const MAX_TRACK_INFO: usize = 200;
const MAX_TRACK_LIST: usize = 2000;
/// Largest announcement clip (the server's own limit).
const MAX_CLIP_BYTES: usize = 20 * 1024 * 1024;
/// Largest uploaded file: what fits in one capability message (~64 MiB).
const MAX_UPLOAD_BYTES: usize = 60 * 1024 * 1024;

/// The file name for an upload: the blob's own (only its last component), else
/// `upload.<ext>` with the extension its MIME type stands for.
fn upload_name(file_name: &str, mime: &str) -> Result<String, capnp::Error> {
    let base = file_name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if std::path::Path::new(base).extension().is_some() {
        return Ok(base.to_string());
    }
    let ext = match mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/aac" | "audio/x-m4a" | "audio/m4a" => "m4a",
        "audio/ogg" | "audio/vorbis" | "application/ogg" => "ogg",
        "audio/opus" => "opus",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/aiff" | "audio/x-aiff" => "aiff",
        other => {
            return Err(failed(format!(
                "rms.v1: give the file a name with its extension (fileName), or an audio \
                 mimeType (not {other:?})"
            )))
        }
    };
    let stem = if base.is_empty() { "upload" } else { base };
    Ok(format!("{stem}.{ext}"))
}

/// A durable watch's scope: the player filter (ids or names; empty =
/// all) and the last seen fingerprint per player — the probe re-reads
/// and compares, so change detection survives restarts.
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
struct WatchScope {
    players: Vec<String>,
    prints: BTreeMap<String, String>,
}

type Watches = WatchSet<WatchScope>;

/// One rms.v1 capability; `can_write`/`is_owner` are frozen from the
/// grant's rights at session-handshake time.
struct RmsBridge {
    client: Rc<ApiClient>,
    can_write: bool,
    can_announce: bool,
    is_owner: bool,
    watches: Watches,
}

fn failed(msg: impl Into<String>) -> capnp::Error {
    capnp::Error::failed(msg.into())
}

fn require(granted: bool, what: &str, right: &str) -> Result<(), capnp::Error> {
    if granted {
        Ok(())
    } else {
        Err(failed(format!("rms.v1: {what} needs a `{right}` grant")))
    }
}

impl RmsBridge {
    fn require_write(&self) -> Result<(), capnp::Error> {
        require(self.can_write, "controlling playback and playlists", "write")
    }
}

fn text(t: capnp::text::Reader<'_>) -> Result<String, capnp::Error> {
    Ok(t.to_str()?.trim().to_string())
}

fn player_arg(t: capnp::text::Reader<'_>) -> Result<String, capnp::Error> {
    let p = text(t)?;
    if p.is_empty() {
        return Err(failed("rms.v1: playerId is required (listPlayers gives valid ids)"));
    }
    Ok(p)
}

fn ids_arg(
    list: capnp::primitive_list::Reader<'_, i64>,
    max: usize,
) -> Result<Vec<i64>, capnp::Error> {
    if list.len() as usize > max {
        return Err(failed(format!("rms.v1: at most {max} track ids at once")));
    }
    Ok(list.iter().filter(|id| *id > 0).collect())
}

fn texts_arg(list: capnp::text_list::Reader<'_>) -> Result<Vec<String>, capnp::Error> {
    let mut out = Vec::with_capacity(list.len() as usize);
    for t in list.iter() {
        let t = t?.to_str()?.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
    }
    Ok(out)
}

/// The API's `Item` JSON for a Ref (kind + id).
fn item_json(kind: rms_v1::Kind, id: &str) -> Result<Value, capnp::Error> {
    use rms_v1::Kind as K;
    let num = || {
        id.parse::<i64>()
            .map_err(|_| failed(format!("rms.v1: a {kind:?} id is a number, not {id:?}")))
    };
    if id.is_empty() {
        return Err(failed("rms.v1: the item needs an id"));
    }
    Ok(match kind {
        K::Track => json!({"type": "track", "id": num()?}),
        K::Album => json!({"type": "album", "id": num()?}),
        K::Artist => json!({"type": "artist", "id": num()?}),
        K::Genre => json!({"type": "genre", "id": num()?}),
        K::Year => json!({"type": "year", "year": num()?}),
        K::Playlist => json!({"type": "playlist", "id": num()?}),
        K::Folder => json!({"type": "folder", "id": num()?}),
        K::Url => {
            if !(id.starts_with("http://") || id.starts_with("https://")) {
                return Err(failed("rms.v1: kind=url takes an http(s) URL"));
            }
            json!({"type": "url", "url": id})
        }
        K::Favorite => json!({"type": "favorite", "id": id}),
        K::Radio => json!({"type": "radio", "id": id}),
        K::Listenbrainz => json!({"type": "listenbrainz", "id": id}),
        K::Spotify => json!({"type": "spotify", "id": id}),
    })
}

fn read_ref(r: rms_v1::ref_::Reader<'_>) -> Result<Value, capnp::Error> {
    item_json(r.get_kind()?, &text(r.get_id()?)?)
}

fn shuffle_to(s: &str) -> rms_v1::Shuffle {
    match s {
        "songs" => rms_v1::Shuffle::Songs,
        "albums" => rms_v1::Shuffle::Albums,
        _ => rms_v1::Shuffle::Off,
    }
}

fn repeat_to(s: &str) -> rms_v1::Repeat {
    match s {
        "one" => rms_v1::Repeat::One,
        "all" => rms_v1::Repeat::All,
        _ => rms_v1::Repeat::Off,
    }
}

fn set_texts(mut list: capnp::text_list::Builder<'_>, items: &[String]) {
    for (i, s) in items.iter().enumerate() {
        list.set(i as u32, s);
    }
}

fn set_track(mut b: rms_v1::track::Builder<'_>, t: &TrackJson) {
    b.set_track_id(t.id.unwrap_or(0).max(0));
    b.set_title(&t.title);
    b.set_artist(t.artist.as_deref().unwrap_or(""));
    b.set_artist_id(t.artist_id.unwrap_or(0));
    b.set_album(t.album.as_deref().unwrap_or(""));
    b.set_album_id(t.album_id.unwrap_or(0));
    b.set_year(t.year.unwrap_or(0));
    b.set_duration_secs(t.duration.unwrap_or(0.0));
    b.set_track_number(t.track_number.unwrap_or(0));
    b.set_url(&t.url);
    b.set_station(t.station.as_deref().unwrap_or(""));
    b.set_rating(-1);
    if let Some(d) = &t.detail {
        set_texts(b.reborrow().init_genres(d.genres.len() as u32), &d.genres);
        b.set_bpm(d.bpm.unwrap_or(0.0));
        b.set_key(d.key.as_deref().unwrap_or(""));
        b.set_rating(d.rating.unwrap_or(-1));
        b.set_play_count(d.play_count);
        b.set_skip_count(d.skip_count);
        b.set_last_played(d.last_played.unwrap_or(0));
        b.set_added(d.added.unwrap_or(0));
        b.set_mbid(d.mbid.as_deref().unwrap_or(""));
        b.set_analyzed(d.analyzed);
    }
}

fn set_tracks(
    mut list: capnp::struct_list::Builder<'_, rms_v1::track::Owned>,
    tracks: &[TrackJson],
) {
    for (i, t) in tracks.iter().enumerate() {
        set_track(list.reborrow().get(i as u32), t);
    }
}

fn set_player(mut b: rms_v1::player::Builder<'_>, p: &PlayerJson) {
    b.set_id(&p.id);
    b.set_name(&p.name);
    b.set_model(if p.model_name.is_empty() { &p.model } else { &p.model_name });
    b.set_connected(p.connected);
    b.set_power(p.power);
    b.set_mode(&p.mode);
    b.set_volume(p.volume);
    b.set_muted(p.muted);
    b.set_shuffle(shuffle_to(&p.shuffle));
    b.set_repeat(repeat_to(&p.repeat));
    b.set_elapsed_secs(p.elapsed);
    b.set_queue_index(p.queue.index.map(|i| i as i32).unwrap_or(-1));
    b.set_queue_length(p.queue.length);
    b.set_sleep_secs(p.sleep.unwrap_or(0.0));
    if let Some(t) = &p.now_playing {
        set_track(b.reborrow().init_now_playing(), t);
    }
    set_texts(b.init_synced_with(p.synced_with.len() as u32), &p.synced_with);
}

fn set_ref(mut b: rms_v1::ref_::Builder<'_>, kind: rms_v1::Kind, it: &ListedJson) {
    b.set_kind(kind);
    b.set_id(it.id_text());
    b.set_name(it.display());
    b.set_artist(it.artist.as_deref().unwrap_or(""));
    b.set_year(it.year.unwrap_or(0));
    let menu = it.kind.as_deref();
    b.set_playable(it.playable.unwrap_or(menu.is_none()));
    b.set_has_items(menu == Some("folder"));
}

fn set_refs(
    mut list: capnp::struct_list::Builder<'_, rms_v1::ref_::Owned>,
    kind: rms_v1::Kind,
    items: &[ListedJson],
) {
    for (i, it) in items.iter().enumerate() {
        set_ref(list.reborrow().get(i as u32), kind, it);
    }
}

/// Unix seconds `days` ago.
fn days_ago(days: u32) -> i64 {
    now_millis() / 1000 - i64::from(days) * 86_400
}

/// `findTracks` → `GET /api/v1/tracks` query parameters.
fn find_query(
    r: rms_v1::find_request::Reader<'_>,
) -> Result<Vec<(&'static str, String)>, capnp::Error> {
    let mut q: Vec<(&'static str, String)> = vec![("detail", "true".into())];
    let search = text(r.get_search()?)?;
    if !search.is_empty() {
        q.push(("q", search));
    }
    let mut pos = |k: &'static str, v: i64| {
        if v > 0 {
            q.push((k, v.to_string()));
        }
    };
    pos("artist", r.get_artist_id());
    pos("album", r.get_album_id());
    pos("year_from", r.get_year_from().into());
    pos("year_to", r.get_year_to().into());
    pos("rating_min", r.get_rating_min().into());
    let mut posf = |k: &'static str, v: f64| {
        if v > 0.0 {
            q.push((k, v.to_string()));
        }
    };
    posf("bpm_min", r.get_bpm_min());
    posf("bpm_max", r.get_bpm_max());
    posf("duration_min", r.get_duration_min_secs());
    posf("duration_max", r.get_duration_max_secs());
    let genres: Vec<String> =
        r.get_genre_ids()?.iter().filter(|g| *g > 0).map(|g| g.to_string()).collect();
    if !genres.is_empty() {
        q.push(("genre", genres.join(",")));
    }
    let keys = texts_arg(r.get_keys()?)?;
    if !keys.is_empty() {
        q.push(("key", keys.join(",")));
    }
    let compatible = text(r.get_compatible_with()?)?;
    if !compatible.is_empty() {
        q.push(("compatible_with", compatible));
    }
    match r.get_played()? {
        rms_v1::Played::Any => {}
        rms_v1::Played::Yes => q.push(("played", "true".into())),
        rms_v1::Played::Never => q.push(("played", "false".into())),
    }
    if r.get_not_played_since_days() > 0 {
        q.push(("not_played_since", days_ago(r.get_not_played_since_days()).to_string()));
    }
    if r.get_played_within_days() > 0 {
        q.push(("played_since", days_ago(r.get_played_within_days()).to_string()));
    }
    if r.get_added_within_days() > 0 {
        q.push(("added_since", days_ago(r.get_added_within_days()).to_string()));
    }
    let sort = match r.get_sort()? {
        rms_v1::Sort::Title => "title",
        rms_v1::Sort::Random => "random",
        rms_v1::Sort::Added => "added",
        rms_v1::Sort::MostPlayed => "most_played",
        rms_v1::Sort::LeastRecentlyPlayed => "least_recently_played",
        rms_v1::Sort::RecentlyPlayed => "recently_played",
        rms_v1::Sort::Rating => "rating",
        rms_v1::Sort::Bpm => "bpm",
        rms_v1::Sort::Year => "year",
    };
    // always the finder (a sort is what tells the server so), even with no filter
    q.push(("sort", sort.into()));
    q.push(("offset", r.get_offset().to_string()));
    let limit = match r.get_limit() {
        0 => DEFAULT_FIND_LIMIT,
        n => n.min(MAX_FIND_LIMIT),
    };
    q.push(("limit", limit.to_string()));
    Ok(q)
}

/// Tracks that should carry `detail` but don't came from a server
/// without the track queries (it ignores the parameters it doesn't know).
fn need_detail(tracks: &[TrackJson]) -> Result<(), capnp::Error> {
    if tracks.iter().any(|t| t.id.is_some() && t.detail.is_none()) {
        return Err(failed(
            "music server: this server doesn't support track queries — it needs a newer RMS",
        ));
    }
    Ok(())
}

/// Fingerprint every player matching `filter` (ids or names; empty =
/// all). Ids are the canonical keys.
async fn snapshot(
    client: &ApiClient,
    filter: &[String],
) -> Result<BTreeMap<String, String>, capnp::Error> {
    Ok(client
        .players()
        .await?
        .iter()
        .filter(|p| filter.is_empty() || filter.iter().any(|f| *f == p.id || *f == p.name))
        .map(|p| (p.id.clone(), api::fingerprint(p)))
        .collect())
}

impl rms_v1::Server for RmsBridge {
    fn info(
        &mut self,
        _params: rms_v1::InfoParams,
        mut results: rms_v1::InfoResults,
    ) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            let s: api::ServerJson = client.get("/api/v1/server", &[]).await?;
            let mut b = results.get().init_info();
            b.set_name(&s.name);
            b.set_version(&s.version);
            b.set_albums(s.library.albums);
            b.set_artists(s.library.artists);
            b.set_genres(s.library.genres);
            b.set_tracks(s.library.tracks);
            b.set_duration_secs(s.library.duration);
            b.set_scanning(s.scan.is_some());
            Ok(())
        })
    }

    fn list_players(
        &mut self,
        _params: rms_v1::ListPlayersParams,
        mut results: rms_v1::ListPlayersResults,
    ) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            let ps = client.players().await?;
            let mut list = results.get().init_players(ps.len() as u32);
            for (i, p) in ps.iter().enumerate() {
                set_player(list.reborrow().get(i as u32), p);
            }
            Ok(())
        })
    }

    fn status(
        &mut self,
        params: rms_v1::StatusParams,
        mut results: rms_v1::StatusResults,
    ) -> Promise<(), capnp::Error> {
        let (player, upcoming) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((player_arg(p.get_player_id()?)?, p.get_upcoming()))
        })());
        let upcoming = upcoming.min(MAX_UPCOMING);
        let client = self.client.clone();
        Promise::from_future(async move {
            let p = client.player(&player).await?;
            let next: Vec<TrackJson> = match p.queue.index {
                Some(i) if upcoming > 0 => {
                    let q: QueueJson = client
                        .get(
                            &format!("/api/v1/players/{}/queue", path_id(&p.id)),
                            &[("offset", (i + 1).to_string()), ("limit", upcoming.to_string())],
                        )
                        .await?;
                    q.items
                }
                _ => Vec::new(),
            };
            let mut r = results.get();
            set_player(r.reborrow().init_player(), &p);
            set_tracks(r.init_upcoming(next.len() as u32), &next);
            Ok(())
        })
    }

    fn search(
        &mut self,
        params: rms_v1::SearchParams,
        mut results: rms_v1::SearchResults,
    ) -> Promise<(), capnp::Error> {
        let (query, limit) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((text(p.get_query()?)?, p.get_limit()))
        })());
        if query.is_empty() {
            return Promise::err(failed("rms.v1: search needs a query"));
        }
        let limit = match limit {
            0 => DEFAULT_SEARCH_LIMIT,
            n => n.min(MAX_SEARCH_LIMIT),
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            let s: SearchJson =
                client.get("/api/v1/search", &[("q", query), ("limit", limit.to_string())]).await?;
            let mut r = results.get();
            set_refs(
                r.reborrow().init_artists(s.artists.items.len() as u32),
                rms_v1::Kind::Artist,
                &s.artists.items,
            );
            set_refs(
                r.reborrow().init_albums(s.albums.items.len() as u32),
                rms_v1::Kind::Album,
                &s.albums.items,
            );
            set_tracks(r.reborrow().init_tracks(s.tracks.items.len() as u32), &s.tracks.items);
            set_refs(
                r.init_genres(s.genres.items.len() as u32),
                rms_v1::Kind::Genre,
                &s.genres.items,
            );
            Ok(())
        })
    }

    fn find_tracks(
        &mut self,
        params: rms_v1::FindTracksParams,
        mut results: rms_v1::FindTracksResults,
    ) -> Promise<(), capnp::Error> {
        let query = pry!((|| find_query(params.get()?.get_req()?))());
        let client = self.client.clone();
        Promise::from_future(async move {
            let page: PageJson<TrackJson> = client.get("/api/v1/tracks", &query).await?;
            need_detail(&page.items)?;
            let mut r = results.get();
            r.set_total(page.total);
            set_tracks(r.init_tracks(page.items.len() as u32), &page.items);
            Ok(())
        })
    }

    fn similar(
        &mut self,
        params: rms_v1::SimilarParams,
        mut results: rms_v1::SimilarResults,
    ) -> Promise<(), capnp::Error> {
        let body = pry!((|| {
            let p = params.get()?;
            let mut seeds = Vec::new();
            for s in p.get_seeds()?.iter() {
                seeds.push(read_ref(s)?);
            }
            if seeds.is_empty() {
                return Err(failed("rms.v1: similar needs at least one seed"));
            }
            let exclude = ids_arg(p.get_exclude()?, MAX_TRACK_LIST)?;
            let limit = match p.get_limit() {
                0 => 20,
                n => n.min(200),
            };
            Ok::<_, capnp::Error>(
                json!({"seeds": seeds, "limit": limit, "exclude": exclude, "detail": true}),
            )
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let tracks: Vec<TrackJson> = client.post("/api/v1/similar", &body).await?;
            set_tracks(results.get().init_tracks(tracks.len() as u32), &tracks);
            Ok(())
        })
    }

    fn track_info(
        &mut self,
        params: rms_v1::TrackInfoParams,
        mut results: rms_v1::TrackInfoResults,
    ) -> Promise<(), capnp::Error> {
        let ids = pry!((|| ids_arg(params.get()?.get_track_ids()?, MAX_TRACK_INFO))());
        let client = self.client.clone();
        Promise::from_future(async move {
            let mut tracks = Vec::with_capacity(ids.len());
            for id in ids {
                match client.get::<TrackJson>(&format!("/api/v1/tracks/{id}"), &[]).await {
                    Ok(t) => tracks.push(t),
                    // unknown ids are left out; anything else is an error
                    Err(e) if e.to_string().contains("no such track") => {}
                    Err(e) => return Err(e),
                }
            }
            need_detail(&tracks)?;
            set_tracks(results.get().init_tracks(tracks.len() as u32), &tracks);
            Ok(())
        })
    }

    fn track_analysis(
        &mut self,
        params: rms_v1::TrackAnalysisParams,
        mut results: rms_v1::TrackAnalysisResults,
    ) -> Promise<(), capnp::Error> {
        let id = pry!(params.get()).get_track_id();
        if id <= 0 {
            return Promise::err(failed("rms.v1: trackAnalysis needs a library track id"));
        }
        let client = self.client.clone();
        Promise::from_future(async move {
            let a: Value = client.get(&format!("/api/v1/tracks/{id}/analysis"), &[]).await?;
            analysis::set_analysis(results.get().init_analysis(), &a);
            Ok(())
        })
    }

    fn analysis_progress(
        &mut self,
        _params: rms_v1::AnalysisProgressParams,
        mut results: rms_v1::AnalysisProgressResults,
    ) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            let p: Value = client.get("/api/v1/library/analysis", &[]).await?;
            analysis::set_progress(results.get().init_progress(), &p);
            Ok(())
        })
    }

    fn browse(
        &mut self,
        params: rms_v1::BrowseParams,
        mut results: rms_v1::BrowseResults,
    ) -> Promise<(), capnp::Error> {
        use rms_v1::Kind as K;
        let (kind, path, query) = pry!((|| {
            let r = params.get()?.get_req()?;
            let kind = r.get_kind()?;
            let parent = text(r.get_parent_id()?)?;
            let search = text(r.get_search()?)?;
            let limit = match r.get_limit() {
                0 => DEFAULT_BROWSE_LIMIT,
                n => n.min(MAX_BROWSE_LIMIT),
            };
            let mut q: Vec<(&'static str, String)> =
                vec![("offset", r.get_offset().to_string()), ("limit", limit.to_string())];
            let push_q = |q: &mut Vec<(&'static str, String)>| {
                if !search.is_empty() {
                    q.push(("q", search.clone()));
                }
            };
            let path =
                match kind {
                    K::Artist => {
                        push_q(&mut q);
                        "/api/v1/artists"
                    }
                    K::Album => {
                        push_q(&mut q);
                        if r.get_artist_id() > 0 {
                            q.push(("artist", r.get_artist_id().to_string()));
                        }
                        if r.get_genre_id() > 0 {
                            q.push(("genre", r.get_genre_id().to_string()));
                        }
                        if r.get_year() > 0 {
                            q.push(("year", r.get_year().to_string()));
                        }
                        let sort = text(r.get_sort()?)?;
                        if !sort.is_empty() {
                            q.push(("sort", sort));
                        }
                        "/api/v1/albums"
                    }
                    K::Genre => {
                        push_q(&mut q);
                        "/api/v1/genres"
                    }
                    K::Year => "/api/v1/years",
                    K::Playlist => {
                        push_q(&mut q);
                        "/api/v1/playlists"
                    }
                    K::Folder => {
                        if !parent.is_empty() {
                            q.push(("id", parent.clone()));
                        }
                        "/api/v1/folders"
                    }
                    K::Favorite | K::Radio | K::Listenbrainz | K::Spotify => {
                        // a search box's id plus the words runs that search
                        let id = if search.is_empty() {
                            parent.clone()
                        } else {
                            if parent.is_empty() {
                                return Err(failed(
                                    "rms.v1: a menu search needs parentId = the search item's id",
                                ));
                            }
                            format!("{parent}_{}", path_id(&search))
                        };
                        if !id.is_empty() {
                            q.push(("id", id));
                        }
                        match kind {
                            K::Favorite => "/api/v1/favorites",
                            K::Radio => "/api/v1/radio",
                            K::Listenbrainz => "/api/v1/listenbrainz",
                            _ => "/api/v1/spotify/items",
                        }
                    }
                    K::Track | K::Url => return Err(failed(
                        "rms.v1: tracks are listed by findTracks, search and tracksOf, not browse",
                    )),
                };
            Ok::<_, capnp::Error>((kind, path, q))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let page: PageJson<ListedJson> = client.get(path, &query).await?;
            let mut r = results.get();
            r.set_total(page.total);
            let mut list = r.init_items(page.items.len() as u32);
            for (i, it) in page.items.iter().enumerate() {
                // folder listings mix folders, tracks and playlist files
                let k = match (kind, it.kind.as_deref()) {
                    (K::Folder, Some("track")) => K::Track,
                    (K::Folder, Some("playlist")) => K::Playlist,
                    _ => kind,
                };
                let mut b = list.reborrow().get(i as u32);
                set_ref(b.reborrow(), k, it);
                if kind == K::Folder {
                    b.set_has_items(it.kind.as_deref() == Some("folder"));
                    b.set_playable(it.kind.as_deref() != Some("other"));
                }
            }
            Ok(())
        })
    }

    fn tracks_of(
        &mut self,
        params: rms_v1::TracksOfParams,
        mut results: rms_v1::TracksOfResults,
    ) -> Promise<(), capnp::Error> {
        let (kind, id, offset, limit) = pry!((|| {
            let p = params.get()?;
            let r = p.get_ref()?;
            let limit = match p.get_limit() {
                0 => DEFAULT_BROWSE_LIMIT,
                n => n.min(MAX_BROWSE_LIMIT),
            };
            Ok::<_, capnp::Error>((r.get_kind()?, text(r.get_id()?)?, p.get_offset(), limit))
        })());
        let id: i64 = pry!(id
            .parse()
            .map_err(|_| failed(format!("rms.v1: tracksOf needs a numeric id, not {id:?}"))));
        let client = self.client.clone();
        Promise::from_future(async move {
            let page: PageJson<TrackJson> = match kind {
                rms_v1::Kind::Playlist => {
                    client
                        .get(
                            &format!("/api/v1/playlists/{id}/tracks"),
                            &[("offset", offset.to_string()), ("limit", limit.to_string())],
                        )
                        .await?
                }
                rms_v1::Kind::Album => {
                    let a: AlbumJson = client.get(&format!("/api/v1/albums/{id}"), &[]).await?;
                    let total = a.tracks.len() as u32;
                    let items =
                        a.tracks.into_iter().skip(offset as usize).take(limit as usize).collect();
                    PageJson { total, items }
                }
                _ => return Err(failed("rms.v1: tracksOf takes a playlist or an album")),
            };
            let mut r = results.get();
            r.set_total(page.total);
            set_tracks(r.init_tracks(page.items.len() as u32), &page.items);
            Ok(())
        })
    }

    fn play(
        &mut self,
        params: rms_v1::PlayParams,
        mut results: rms_v1::PlayResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, body) = pry!((|| {
            let p = params.get()?;
            let item = read_ref(p.get_item()?)?;
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                json!({"command": "enqueue", "item": item, "mode": play_mode(p.get_mode()?)}),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            results.get().set_queued(client.command(&player, body).await?);
            Ok(())
        })
    }

    fn play_tracks(
        &mut self,
        params: rms_v1::PlayTracksParams,
        mut results: rms_v1::PlayTracksResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, body) = pry!((|| {
            let p = params.get()?;
            let ids = ids_arg(p.get_track_ids()?, MAX_TRACK_LIST)?;
            if ids.is_empty() {
                return Err(failed("rms.v1: playTracks needs track ids"));
            }
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                json!({"command": "enqueue", "item": {"type": "tracks", "ids": ids},
                       "mode": play_mode(p.get_mode()?)}),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            results.get().set_queued(client.command(&player, body).await?);
            Ok(())
        })
    }

    fn mix(
        &mut self,
        params: rms_v1::MixParams,
        mut results: rms_v1::MixResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, body) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                json!({"command": "mix", "seed": read_ref(p.get_seed()?)?}),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            results.get().set_queued(client.command(&player, body).await?);
            Ok(())
        })
    }

    fn control(
        &mut self,
        params: rms_v1::ControlParams,
        _results: rms_v1::ControlResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, action) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((player_arg(p.get_player_id()?)?, p.get_action()?))
        })());
        let command = match action {
            rms_v1::Action::Play => "play",
            rms_v1::Action::Pause => "pause",
            rms_v1::Action::TogglePause => "toggle_pause",
            rms_v1::Action::Stop => "stop",
            rms_v1::Action::Next => "next",
            rms_v1::Action::Previous => "previous",
        };
        self.send(player, json!({"command": command}))
    }

    fn set_volume(
        &mut self,
        params: rms_v1::SetVolumeParams,
        mut results: rms_v1::SetVolumeResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, volume, relative) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                p.get_volume(),
                p.get_relative(),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let target =
                if relative { client.player(&player).await?.volume + volume } else { volume }
                    .clamp(0, 100);
            client.command(&player, json!({"command": "volume", "value": target})).await?;
            results.get().set_volume(target);
            Ok(())
        })
    }

    fn seek(
        &mut self,
        params: rms_v1::SeekParams,
        _results: rms_v1::SeekResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, secs) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((player_arg(p.get_player_id()?)?, p.get_seconds()))
        })());
        self.send(player, json!({"command": "seek", "position": secs.max(0.0)}))
    }

    fn set_power(
        &mut self,
        params: rms_v1::SetPowerParams,
        _results: rms_v1::SetPowerResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, on) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((player_arg(p.get_player_id()?)?, p.get_on()))
        })());
        self.send(player, json!({"command": "power", "on": on}))
    }

    fn edit_queue(
        &mut self,
        params: rms_v1::EditQueueParams,
        _results: rms_v1::EditQueueResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, body) = pry!((|| {
            let p = params.get()?;
            let (i, to) = (p.get_index(), p.get_to_index());
            let body = match p.get_op()? {
                rms_v1::QueueOp::Jump => json!({"command": "jump", "index": i}),
                rms_v1::QueueOp::Remove => json!({"command": "remove", "index": i}),
                rms_v1::QueueOp::Move => json!({"command": "move", "from": i, "to": to}),
                rms_v1::QueueOp::Clear => json!({"command": "clear"}),
            };
            Ok::<_, capnp::Error>((player_arg(p.get_player_id()?)?, body))
        })());
        self.send(player, body)
    }

    fn set_play_mode(
        &mut self,
        params: rms_v1::SetPlayModeParams,
        _results: rms_v1::SetPlayModeResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, shuffle, repeat) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                p.get_shuffle()?,
                p.get_repeat()?,
            ))
        })());
        let shuffle = match shuffle {
            rms_v1::Shuffle::Unchanged => None,
            rms_v1::Shuffle::Off => Some("off"),
            rms_v1::Shuffle::Songs => Some("songs"),
            rms_v1::Shuffle::Albums => Some("albums"),
        };
        let repeat = match repeat {
            rms_v1::Repeat::Unchanged => None,
            rms_v1::Repeat::Off => Some("off"),
            rms_v1::Repeat::One => Some("one"),
            rms_v1::Repeat::All => Some("all"),
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            if let Some(m) = shuffle {
                client.command(&player, json!({"command": "shuffle", "mode": m})).await?;
            }
            if let Some(m) = repeat {
                client.command(&player, json!({"command": "repeat", "mode": m})).await?;
            }
            Ok(())
        })
    }

    fn sync(
        &mut self,
        params: rms_v1::SyncParams,
        _results: rms_v1::SyncResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, to) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((player_arg(p.get_player_id()?)?, text(p.get_to_player_id()?)?))
        })());
        let body = if to.is_empty() {
            json!({"command": "unsync"})
        } else {
            json!({"command": "sync", "with": to})
        };
        self.send(player, body)
    }

    fn save_playlist(
        &mut self,
        params: rms_v1::SavePlaylistParams,
        mut results: rms_v1::SavePlaylistResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let body = pry!((|| {
            let p = params.get()?;
            let name = text(p.get_name()?)?;
            if name.is_empty() {
                return Err(failed("rms.v1: the playlist needs a name"));
            }
            let ids = ids_arg(p.get_track_ids()?, MAX_TRACK_LIST)?;
            let from = text(p.get_from_player_id()?)?;
            Ok::<_, capnp::Error>(match (ids.is_empty(), from.is_empty()) {
                (false, true) => json!({"name": name, "item": {"type": "tracks", "ids": ids}}),
                (true, false) => json!({"name": name, "from_player": from}),
                (true, true) => json!({"name": name}),
                (false, false) => {
                    return Err(failed("rms.v1: save trackIds or a player's queue, not both"))
                }
            })
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let v: Value = client.post("/api/v1/playlists", &body).await?;
            results.get().set_playlist_id(v.get("id").and_then(Value::as_i64).unwrap_or(0));
            Ok(())
        })
    }

    fn add_to_playlist(
        &mut self,
        params: rms_v1::AddToPlaylistParams,
        mut results: rms_v1::AddToPlaylistResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (id, body) = pry!((|| {
            let p = params.get()?;
            let ids = ids_arg(p.get_track_ids()?, MAX_TRACK_LIST)?;
            if ids.is_empty() {
                return Err(failed("rms.v1: addToPlaylist needs track ids"));
            }
            let mut body = json!({"item": {"type": "tracks", "ids": ids}});
            if p.get_position() >= 0 {
                body["position"] = json!(p.get_position());
            }
            Ok::<_, capnp::Error>((p.get_playlist_id(), body))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let v: Value = client.post(&format!("/api/v1/playlists/{id}/tracks"), &body).await?;
            results.get().set_added(v.get("count").and_then(Value::as_u64).unwrap_or(0) as u32);
            Ok(())
        })
    }

    fn upload_track(
        &mut self,
        params: rms_v1::UploadTrackParams,
        mut results: rms_v1::UploadTrackResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (name, folder, data) = pry!((|| {
            let p = params.get()?;
            let blob = p.get_file()?;
            let data = blob.get_data()?;
            if data.is_empty() {
                return Err(failed("rms.v1: the file is empty"));
            }
            if data.len() > MAX_UPLOAD_BYTES {
                return Err(failed(format!(
                    "rms.v1: the file is larger than {} MB",
                    MAX_UPLOAD_BYTES >> 20
                )));
            }
            let name =
                upload_name(blob.get_file_name()?.to_str()?, blob.get_mime_type()?.to_str()?)?;
            Ok::<_, capnp::Error>((name, text(p.get_folder()?)?, data.to_vec()))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let tracks = client.upload_track(&name, &folder, data).await?;
            set_tracks(results.get().init_tracks(tracks.len() as u32), &tracks);
            Ok(())
        })
    }

    fn announce(
        &mut self,
        params: rms_v1::AnnounceParams,
        _results: rms_v1::AnnounceResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require(self.can_announce, "announcing", "announce"));
        let (player, clip, mime, volume) = pry!((|| {
            let p = params.get()?;
            let blob = p.get_clip()?;
            let data = blob.get_data()?;
            if data.is_empty() {
                return Err(failed("rms.v1: the clip is empty"));
            }
            if data.len() > MAX_CLIP_BYTES {
                return Err(failed(format!(
                    "rms.v1: the clip is larger than {} MB",
                    MAX_CLIP_BYTES >> 20
                )));
            }
            let mime = text(blob.get_mime_type()?)?;
            if !mime.to_ascii_lowercase().starts_with("audio/") && mime != "application/ogg" {
                return Err(failed(format!(
                    "rms.v1: the clip must be audio (its mimeType is {mime:?})"
                )));
            }
            let volume = match p.get_volume() {
                v if v < 0 => None,
                v if v <= 100 => Some(v),
                _ => return Err(failed("rms.v1: volume is 0-100, or -1 for the players' own")),
            };
            Ok::<_, capnp::Error>((player_arg(p.get_player_id()?)?, data.to_vec(), mime, volume))
        })());
        let client = self.client.clone();
        Promise::from_future(async move { client.announce(&player, clip, &mime, volume).await })
    }

    fn request(
        &mut self,
        params: rms_v1::RequestParams,
        mut results: rms_v1::RequestResults,
    ) -> Promise<(), capnp::Error> {
        pry!(require(self.is_owner, "the raw `request` escape hatch", "owner"));
        let (player, cmd) = pry!((|| {
            let p = params.get()?;
            let list = p.get_command()?;
            let mut cmd = Vec::with_capacity(list.len() as usize);
            for t in list.iter() {
                cmd.push(t?.to_str()?.to_string());
            }
            Ok::<_, capnp::Error>((text(p.get_player_id()?)?, cmd))
        })());
        if cmd.is_empty() {
            return Promise::err(failed("rms.v1: request needs a command"));
        }
        let client = self.client.clone();
        Promise::from_future(async move {
            let v = client.lms_request(&player, &cmd).await?;
            results.get().set_result_json(v.to_string());
            Ok(())
        })
    }

    fn watch(
        &mut self,
        params: rms_v1::WatchParams,
        mut results: rms_v1::WatchResults,
    ) -> Promise<(), capnp::Error> {
        let (players, notify_hook) = pry!((|| {
            let req = params.get()?.get_req()?;
            let players = texts_arg(req.get_player_ids()?)?;
            let hook = req
                .get_notify_me()
                .get_as_capability::<darude_runtime::cap_v1::Client>()?
                .into_client_hook();
            Ok::<_, capnp::Error>((players, hook))
        })());
        let client = self.client.clone();
        let watches = self.watches.clone();
        Promise::from_future(async move {
            // Baseline now, so the first poll fires only on a real
            // change. An unreachable server leaves it empty: the first
            // successful probe then reports every player once.
            let prints = match snapshot(&client, &players).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("rms-bridge: watch baseline: {e}");
                    BTreeMap::new()
                }
            };
            let tok =
                watches.register(notify_hook, WatchScope { players, prints }, now_millis()).await?;
            let watch_cap: rms_v1::watch::Client =
                capnp_rpc::new_client(WatchImpl { token: tok, watches });
            results.get().set_watch(watch_cap);
            Ok(())
        })
    }
}

impl RmsBridge {
    /// Send a player command that answers nothing.
    fn send(&self, player: String, body: Value) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            client.command(&player, body).await?;
            Ok(())
        })
    }
}

fn play_mode(m: rms_v1::PlayMode) -> &'static str {
    match m {
        rms_v1::PlayMode::Replace => "play",
        rms_v1::PlayMode::Add => "add",
        rms_v1::PlayMode::Next => "next",
    }
}

/// `GET /api/v1/players/{id}/queue` (only its entries).
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct QueueJson {
    items: Vec<TrackJson>,
}

/// `GET /api/v1/albums/{id}` (only its tracks).
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct AlbumJson {
    tracks: Vec<TrackJson>,
}

struct WatchImpl {
    token: String,
    watches: Watches,
}

impl rms_v1::watch::Server for WatchImpl {
    fn stop(
        &mut self,
        _params: rms_v1::watch::StopParams,
        _results: rms_v1::watch::StopResults,
    ) -> Promise<(), capnp::Error> {
        let watches = self.watches.clone();
        let token = self.token.clone();
        Promise::from_future(async move {
            watches.stop(&token).await;
            Ok(())
        })
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        // The connection config is grain-private state: it comes only
        // from the state-dir files (set through the web UI, or seeded
        // once from init.dat) and lives in this grain alone.
        let state_dir = std::env::var("DARUDE_STATE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        config_ui::seed_from_init(&state_dir);
        let initial = config_ui::load_persisted(&state_dir);
        if !initial.configured() {
            tracing::info!(
                "rms-bridge: not configured yet; set the server URL via the grain's web UI"
            );
        }
        let cfg: api::SharedConfig = Rc::new(RefCell::new(initial));
        let client = Rc::new(ApiClient::new(cfg.clone())?);

        // Durable watches: persisted rows reload cap-less; each is
        // re-armed via Self.restore at the next handshake. The poller
        // re-fingerprints each watch's players and fires on a change;
        // the event stream pokes it.
        let watches: Watches =
            WatchSet::load("rms.players.changed", darude_runtime::watch::default_run_dir());
        let poke = Rc::new(tokio::sync::Notify::new());
        {
            let client = client.clone();
            let cfg = cfg.clone();
            tokio::task::spawn_local(watches.clone().poll_loop_poked(
                POLL_INTERVAL,
                poke.clone(),
                move |scope: WatchScope, _cursor| {
                    let client = client.clone();
                    let cfg = cfg.clone();
                    async move {
                        if !cfg.borrow().configured() {
                            return Ok(None); // quiet until the UI is filled in
                        }
                        let now =
                            snapshot(&client, &scope.players).await.map_err(|e| anyhow!("{e}"))?;
                        let changed = api::changed_players(&scope.prints, &now);
                        if changed.is_empty() {
                            return Ok(None);
                        }
                        let mut hit =
                            Hit::cursor(now_millis()).with_extra("playerIds", &changed.join(","));
                        hit.scope = Some(WatchScope { players: scope.players, prints: now });
                        Ok(Some(hit))
                    }
                },
            ));
        }
        {
            let watches = watches.clone();
            tokio::task::spawn_local(push::run(
                client.clone(),
                cfg.clone(),
                move || !watches.is_empty(),
                poke,
            ));
        }

        let factory: darude_runtime::sessions::SessionFactory = {
            let client = client.clone();
            let watches = watches.clone();
            Rc::new(move |mut ctx: SessionContext| {
                let client = client.clone();
                let watches = watches.clone();
                Box::pin(async move {
                    let can_write = rights::allow_write(&ctx.rights);
                    // `write` can do everything `announce` can
                    let can_announce = can_write || rights::allows(&ctx.rights, "announce");
                    let is_owner = rights::owner(&ctx.rights);
                    // Re-arm persisted watches: re-derive each saved
                    // token's durable Trigger via Self.restore.
                    if let Some(sc) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&sc).await;
                    }
                    let bridge = RmsBridge { client, can_write, can_announce, is_owner, watches };
                    let cap: rms_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "rms.v1",
                        cap.into_client_hook(),
                        <rms_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        RMS_V1_SCHEMA.to_vec(),
                    ))
                })
            })
        };
        tokio::task::spawn_local(async move {
            if let Err(e) = serve_sessions(factory).await {
                tracing::warn!("rms-bridge: serve_sessions ended: {e}");
            }
        });
        tracing::info!("rms-bridge: ready");

        // Serve the config UI last, so http.sock readiness implies the
        // capnp side is already up (the ha-bridge ordering).
        if let Ok(socket) = std::env::var("DARUDE_HTTP_SOCKET") {
            config_ui::serve(socket, cfg, client, state_dir).await?;
        } else {
            std::future::pending::<()>().await;
        }
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_names() {
        assert_eq!(upload_name("01 Song.flac", "").unwrap(), "01 Song.flac");
        assert_eq!(upload_name("../x/Song.mp3", "audio/mpeg").unwrap(), "Song.mp3");
        assert_eq!(upload_name("", "audio/flac").unwrap(), "upload.flac");
        assert_eq!(upload_name("Voice memo", "audio/mp4").unwrap(), "Voice memo.m4a");
        assert!(upload_name("", "image/png").is_err());
    }

    #[test]
    fn items_for_refs() {
        use rms_v1::Kind as K;
        assert_eq!(item_json(K::Album, "42").unwrap(), json!({"type": "album", "id": 42}));
        assert_eq!(item_json(K::Year, "1999").unwrap(), json!({"type": "year", "year": 1999}));
        assert_eq!(
            item_json(K::Favorite, "0.1").unwrap(),
            json!({"type": "favorite", "id": "0.1"})
        );
        assert_eq!(
            item_json(K::Url, "https://x/stream").unwrap(),
            json!({"type": "url", "url": "https://x/stream"})
        );
        assert!(item_json(K::Track, "seven").is_err());
        assert!(item_json(K::Url, "file:///etc/passwd").is_err());
        assert!(item_json(K::Artist, "").is_err());
    }

    /// End to end against a real server: RMS_TEST_URL=http://host:9000
    /// (RMS with the track queries, a connected player, an analysed
    /// library of a few tracks). Drives the capnp surface in-process, so
    /// it covers the request lowering and result building, not just the
    /// JSON types. Skipped when the variable is unset.
    #[test]
    fn live_server() {
        let Ok(url) = std::env::var("RMS_TEST_URL") else {
            eprintln!("RMS_TEST_URL unset; skipping");
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let cfg = Rc::new(RefCell::new(api::Config {
                base_url: url,
                username: std::env::var("RMS_TEST_USER").unwrap_or_default(),
                password: std::env::var("RMS_TEST_PASSWORD").unwrap_or_default(),
            }));
            let client = Rc::new(ApiClient::new(cfg).unwrap());
            let dir = std::env::temp_dir().join(format!("rms-bridge-test-{}", std::process::id()));
            let mk = |can_write, is_owner| -> rms_v1::Client {
                capnp_rpc::new_client(RmsBridge {
                    client: client.clone(),
                    can_write,
                    can_announce: can_write,
                    is_owner,
                    watches: WatchSet::load("rms.players.changed", dir.clone()),
                })
            };
            let (ro, rw, owner) = (mk(false, false), mk(true, false), mk(true, true));

            let info = ro.info_request().send().promise.await.unwrap();
            let info = info.get().unwrap().get_info().unwrap();
            assert!(info.get_tracks() >= 3, "library too small");

            let players = ro.list_players_request().send().promise.await.unwrap();
            let players = players.get().unwrap().get_players().unwrap();
            let pid = players.get(0).get_id().unwrap().to_str().unwrap().to_string();

            // findTracks: everything, with detail; then a tempo window
            let mut req = ro.find_tracks_request();
            req.get().init_req().set_limit(100);
            let all = req.send().promise.await.unwrap();
            let all = all.get().unwrap();
            let total = all.get_total();
            let tracks = all.get_tracks().unwrap();
            assert_eq!(tracks.len(), total);
            let analysed: Vec<_> = tracks.iter().filter(|t| t.get_bpm() > 0.0).collect();
            assert!(!analysed.is_empty(), "nothing analysed yet");
            let bpm = analysed[0].get_bpm();
            let key = analysed[0].get_key().unwrap().to_str().unwrap().to_string();
            let mut req = ro.find_tracks_request();
            {
                let mut r = req.get().init_req();
                r.set_bpm_min(bpm - 0.5);
                r.set_bpm_max(bpm + 0.5);
                r.reborrow().init_keys(1).set(0, &key);
                r.set_sort(rms_v1::Sort::Random);
                r.set_played(rms_v1::Played::Any);
            }
            let found = req.send().promise.await.unwrap();
            let found = found.get().unwrap().get_tracks().unwrap();
            assert!(!found.is_empty());
            assert!(found.iter().all(|t| (t.get_bpm() - bpm).abs() <= 0.5
                && t.get_key().unwrap().to_str().unwrap() == key));
            let first = found.get(0).get_track_id();

            // similar, excluding one; trackInfo
            let mut req = ro.similar_request();
            {
                let mut seeds = req.get().init_seeds(1);
                let mut s = seeds.reborrow().get(0);
                s.set_kind(rms_v1::Kind::Track);
                s.set_id(first.to_string());
            }
            req.get().set_limit(5);
            let sim = req.send().promise.await.unwrap();
            let sim: Vec<i64> =
                sim.get().unwrap().get_tracks().unwrap().iter().map(|t| t.get_track_id()).collect();
            assert!(!sim.is_empty() && !sim.contains(&first), "{sim:?}");
            let mut req = ro.track_info_request();
            {
                let mut ids = req.get().init_track_ids(2);
                ids.set(0, first);
                ids.set(1, 999_999);
            }
            let ti = req.send().promise.await.unwrap();
            let ti = ti.get().unwrap().get_tracks().unwrap();
            assert_eq!(ti.len(), 1);
            assert!(ti.get(0).get_analyzed());

            // browse genres and albums; an album's tracks
            let mut req = ro.browse_request();
            req.get().init_req().set_kind(rms_v1::Kind::Album);
            let albums = req.send().promise.await.unwrap();
            let albums = albums.get().unwrap().get_items().unwrap();
            let album = albums.get(0);
            assert_eq!(album.get_kind().unwrap(), rms_v1::Kind::Album);
            let album_id = album.get_id().unwrap().to_str().unwrap().to_string();
            let mut req = ro.tracks_of_request();
            {
                let mut r = req.get().init_ref();
                r.set_kind(rms_v1::Kind::Album);
                r.set_id(&album_id);
            }
            let at = req.send().promise.await.unwrap();
            assert!(at.get().unwrap().get_total() > 0);
            let mut req = ro.browse_request();
            req.get().init_req().set_kind(rms_v1::Kind::Genre);
            assert!(req.send().promise.await.unwrap().get().unwrap().get_total() > 0);
            let mut req = ro.browse_request();
            req.get().init_req().set_kind(rms_v1::Kind::Track);
            assert!(req.send().promise.await.is_err());

            // read grants can't play; write grants can't use the escape hatch
            let mut req = ro.play_tracks_request();
            req.get().set_player_id(&pid);
            req.get().init_track_ids(1).set(0, first);
            let err = req.send().promise.await.err().expect("read grant played");
            assert!(err.to_string().contains("`write` grant"), "{err}");
            let mut req = rw.request_request();
            req.get().init_command(1).set(0, "rescan");
            assert!(req.send().promise.await.is_err());

            // play a hand-picked list; status shows it in order
            let pick: Vec<i64> =
                std::iter::once(first).chain(sim.iter().copied()).take(3).collect();
            let mut req = rw.play_tracks_request();
            req.get().set_player_id(&pid);
            {
                let mut ids = req.get().init_track_ids(pick.len() as u32);
                for (i, id) in pick.iter().enumerate() {
                    ids.set(i as u32, *id);
                }
            }
            req.get().set_mode(rms_v1::PlayMode::Replace);
            let n = req.send().promise.await.unwrap().get().unwrap().get_queued();
            assert_eq!(n as usize, pick.len());
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut req = ro.status_request();
            req.get().set_player_id(&pid);
            req.get().set_upcoming(5);
            let st = req.send().promise.await.unwrap();
            let st = st.get().unwrap();
            let p = st.get_player().unwrap();
            assert_eq!(p.get_queue_length() as usize, pick.len());
            assert_eq!(p.get_now_playing().unwrap().get_track_id(), pick[0]);
            let next: Vec<i64> =
                st.get_upcoming().unwrap().iter().map(|t| t.get_track_id()).collect();
            assert_eq!(next, pick[1..]);

            // volume, absolute then relative
            let mut req = rw.set_volume_request();
            req.get().set_player_id(&pid);
            req.get().set_volume(30);
            assert_eq!(req.send().promise.await.unwrap().get().unwrap().get_volume(), 30);
            let mut req = rw.set_volume_request();
            req.get().set_player_id(&pid);
            req.get().set_volume(5);
            req.get().set_relative(true);
            assert_eq!(req.send().promise.await.unwrap().get().unwrap().get_volume(), 35);
            let mut req = rw.set_play_mode_request();
            req.get().set_player_id(&pid);
            req.get().set_repeat(rms_v1::Repeat::All);
            req.send().promise.await.unwrap();
            let p = client.player(&pid).await.unwrap();
            assert_eq!((p.volume, p.repeat.as_str()), (35, "all"));

            // save the list as a playlist, add to it, read it back
            let name = format!("bridge test {}", std::process::id());
            let mut req = rw.save_playlist_request();
            req.get().set_name(&name);
            {
                let mut ids = req.get().init_track_ids(2);
                ids.set(0, pick[1]);
                ids.set(1, pick[0]);
            }
            let pl = req.send().promise.await.unwrap().get().unwrap().get_playlist_id();
            assert!(pl > 0);
            let mut req = rw.add_to_playlist_request();
            req.get().set_playlist_id(pl);
            req.get().init_track_ids(1).set(0, pick[2]);
            req.get().set_position(0);
            assert_eq!(req.send().promise.await.unwrap().get().unwrap().get_added(), 1);
            let mut req = ro.tracks_of_request();
            {
                let mut r = req.get().init_ref();
                r.set_kind(rms_v1::Kind::Playlist);
                r.set_id(pl.to_string());
            }
            let pt = req.send().promise.await.unwrap();
            let pt: Vec<i64> =
                pt.get().unwrap().get_tracks().unwrap().iter().map(|t| t.get_track_id()).collect();
            assert_eq!(pt, [pick[2], pick[1], pick[0]]);

            // unknown players come back as a readable error
            let mut req = ro.status_request();
            req.get().set_player_id("no-such-player");
            let err = req.send().promise.await.err().expect("unknown player");
            assert!(err.to_string().contains("music server"), "{err}");

            // fingerprints change with the volume, not with time
            let a = snapshot(&client, std::slice::from_ref(&pid)).await.unwrap();
            client.command(&pid, json!({"command": "volume", "value": 40})).await.unwrap();
            let b = snapshot(&client, std::slice::from_ref(&pid)).await.unwrap();
            assert_eq!(api::changed_players(&a, &b), vec![pid.clone()]);

            // the owner's escape hatch reaches the Lyrion commands
            let mut req = owner.request_request();
            {
                let mut cmd = req.get().init_command(2);
                cmd.set(0, "version");
                cmd.set(1, "?");
            }
            let r = req.send().promise.await.unwrap();
            assert!(r
                .get()
                .unwrap()
                .get_result_json()
                .unwrap()
                .to_str()
                .unwrap()
                .contains("_version"));
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Announcements against a real server (RMS_TEST_URL, RMS with
    /// announcements, a connected player): who may announce, what the
    /// server is handed, one at a time per group. Skipped when unset.
    #[test]
    fn live_announce() {
        let Ok(url) = std::env::var("RMS_TEST_URL") else {
            eprintln!("RMS_TEST_URL unset; skipping");
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async move {
            let cfg = Rc::new(RefCell::new(api::Config {
                base_url: url,
                username: std::env::var("RMS_TEST_USER").unwrap_or_default(),
                password: std::env::var("RMS_TEST_PASSWORD").unwrap_or_default(),
            }));
            let client = Rc::new(ApiClient::new(cfg).unwrap());
            let dir =
                std::env::temp_dir().join(format!("rms-announce-test-{}", std::process::id()));
            let mk = |can_write, can_announce| -> rms_v1::Client {
                capnp_rpc::new_client(RmsBridge {
                    client: client.clone(),
                    can_write,
                    can_announce,
                    is_owner: false,
                    watches: WatchSet::load("rms.players.changed", dir.clone()),
                })
            };
            let (read, doorbell) = (mk(false, false), mk(false, true));
            let pid = client.players().await.unwrap()[0].id.clone();
            let wav = {
                let data = vec![0u8; 16_000];
                let mut w = b"RIFF".to_vec();
                w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
                w.extend_from_slice(b"WAVEfmt ");
                w.extend_from_slice(&16u32.to_le_bytes());
                for v in [1u16, 1] {
                    w.extend_from_slice(&v.to_le_bytes());
                }
                for v in [8000u32, 16_000] {
                    w.extend_from_slice(&v.to_le_bytes());
                }
                for v in [2u16, 16] {
                    w.extend_from_slice(&v.to_le_bytes());
                }
                w.extend_from_slice(b"data");
                w.extend_from_slice(&(data.len() as u32).to_le_bytes());
                w.extend_from_slice(&data);
                w
            };
            let announce = |cap: &rms_v1::Client, mime: &str, volume: i32| {
                let mut req = cap.announce_request();
                req.get().set_player_id(&pid);
                req.get().set_volume(volume);
                let mut b = req.get().init_clip();
                b.set_mime_type(mime);
                b.set_file_name("chime.wav");
                b.set_data(&wav);
                req.send().promise
            };

            // a read grant may not make a sound; an announce grant may not play music
            let err = announce(&read, "audio/wav", -1).await.err().expect("read announced");
            assert!(err.to_string().contains("`announce` grant"), "{err}");
            let mut req = doorbell.play_tracks_request();
            req.get().set_player_id(&pid);
            req.get().init_track_ids(1).set(0, 1);
            assert!(req.send().promise.await.is_err(), "announce grant played music");
            // not audio: refused in the bridge
            assert!(announce(&doorbell, "image/png", -1).await.is_err());

            let before = client.player(&pid).await.unwrap();
            announce(&doorbell, "audio/wav", 55).await.unwrap();
            let during = client.player(&pid).await.unwrap();
            assert_eq!(during.queue.length, 1, "the clip alone is queued");
            assert_eq!(during.volume, 55);
            // one at a time per group
            let err =
                announce(&doorbell, "audio/wav", -1).await.err().expect("second announcement");
            assert!(err.to_string().contains("already playing"), "{err}");
            // put something back by hand: the announcement then restores nothing
            client.command(&pid, json!({"command": "clear"})).await.unwrap();
            client
                .command(&pid, json!({"command": "volume", "value": before.volume}))
                .await
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// Uploads against a real server with a login (RMS_TEST_URL,
    /// RMS_TEST_USER/RMS_TEST_PASSWORD, ffmpeg to make the file): turns on
    /// the server's file changes, uploads a FLAC into a folder and gets the
    /// track back; junk is refused. Skipped without the variables.
    #[test]
    fn live_upload() {
        let (Ok(url), Ok(user), Ok(password)) = (
            std::env::var("RMS_TEST_URL"),
            std::env::var("RMS_TEST_USER"),
            std::env::var("RMS_TEST_PASSWORD"),
        ) else {
            eprintln!("RMS_TEST_URL / RMS_TEST_USER / RMS_TEST_PASSWORD unset; skipping");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rms-upload-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flac = dir.join("song.flac");
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=523:duration=3",
            ])
            .args(["-metadata", "title=Uploaded Tone", "-metadata", "artist=Bridge Test"])
            .arg(&flac)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !made {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        let flac = std::fs::read(&flac).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async move {
            let cfg =
                Rc::new(RefCell::new(api::Config { base_url: url, username: user, password }));
            let client = Rc::new(ApiClient::new(cfg).unwrap());
            let mk = |can_write| -> rms_v1::Client {
                capnp_rpc::new_client(RmsBridge {
                    client: client.clone(),
                    can_write,
                    can_announce: can_write,
                    is_owner: false,
                    watches: WatchSet::load("rms.players.changed", dir.join("watches")),
                })
            };
            let (ro, rw) = (mk(false), mk(true));
            let upload = |cap: &rms_v1::Client, name: &str, data: &[u8]| {
                let mut req = cap.upload_track_request();
                req.get().set_folder("Bridge Test");
                let mut b = req.get().init_file();
                b.set_file_name(name);
                b.set_mime_type("audio/flac");
                b.set_data(data);
                req.send().promise
            };
            let err = upload(&ro, "x.flac", &flac).await.err().expect("read grant uploaded");
            assert!(err.to_string().contains("`write` grant"), "{err}");

            let _: Value = client
                .builder(reqwest::Method::PATCH, "/api/v1/settings")
                .unwrap()
                .json(&json!({"edit_files": true}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let r = upload(&rw, "Uploaded Tone.flac", &flac).await.unwrap();
            let tracks = r.get().unwrap().get_tracks().unwrap();
            assert_eq!(tracks.len(), 1);
            let t = tracks.get(0);
            assert_eq!(t.get_title().unwrap().to_str().unwrap(), "Uploaded Tone");
            assert_eq!(t.get_artist().unwrap().to_str().unwrap(), "Bridge Test");
            assert!(t.get_track_id() > 0);
            assert!(t.get_url().unwrap().to_str().unwrap().contains("/Uploads/Bridge%20Test/"));

            let err = upload(&rw, "junk.flac", b"not audio").await.err().expect("junk uploaded");
            assert!(err.to_string().contains("could not be read"), "{err}");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// The analysis JSON (as RMS sends it, absent fields and all) into the capnp structs.
    #[test]
    fn analysis_json() {
        let a = json!({
            "track_id": 4, "title": "Song", "artist": "Band",
            "file": {"url": "file:///m/a.flac", "path": "/m/a.flac", "format": "flc",
                     "size": 1000, "lossless": true, "duration": 40.0, "fingerprint": "c8a3"},
            "bliss": {"status": "done", "version": 2, "current_version": 2, "analyzed_at": 7,
                      "result": {"features": [{"name": "tempo", "value": 0.18}],
                                 "loudness": -10.3, "peak": 0.76, "duplicate_distance": 0.12,
                                 "nearest": [{"id": 14, "title": "Copy", "score": 0.0}]}},
            "rhythm": {"status": "done", "version": 1, "current_version": 1,
                       "result": {"bpm": 120.0, "beat_confidence": 1.0, "beats": 80, "bars": 20,
                                  "key": "11B", "key_name": "A major", "key_confidence": 0.37,
                                  "energy": [-14.8, -14.5], "energy_step": 2.0}},
            "chromaprint": {"status": "failed", "version": 1, "current_version": 1},
            "effnet": {"status": "done", "version": 1, "current_version": 1,
                       "result": {"labels": {"styles": [{"name": "Electronic---Techno", "score": 0.8}],
                                             "moods": [], "themes": [], "instruments": []},
                                  "nearest": []}},
            "musicbrainz": {"status": "off", "current_version": 0}
        });
        let mut msg = capnp::message::Builder::new_default();
        analysis::set_analysis(msg.init_root::<rms_v1::track_analysis::Builder>(), &a);
        let r = msg.get_root_as_reader::<rms_v1::track_analysis::Reader>().unwrap();
        assert_eq!(r.get_track_id(), 4);
        assert_eq!(r.get_file().unwrap().get_path().unwrap().to_str().unwrap(), "/m/a.flac");
        assert!(r.get_file().unwrap().get_replay_gain().is_nan());
        let b = r.get_bliss().unwrap();
        assert_eq!(b.get_stage().unwrap().get_status().unwrap(), rms_v1::AnalysisStatus::Done);
        assert_eq!(b.get_features().unwrap().get(0).get_name().unwrap().to_str().unwrap(), "tempo");
        assert_eq!(b.get_nearest().unwrap().get(0).get_track_id(), 14);
        let rh = r.get_rhythm().unwrap();
        assert_eq!((rh.get_bpm(), rh.get_bars()), (120.0, 20));
        assert_eq!(rh.get_first_downbeat_secs(), -1.0);
        assert_eq!(rh.get_energy().unwrap().len(), 2);
        let c = r.get_chromaprint().unwrap().get_stage().unwrap();
        assert_eq!(c.get_status().unwrap(), rms_v1::AnalysisStatus::Failed);
        let e = r.get_effnet().unwrap();
        assert!((e.get_styles().unwrap().get(0).get_value() - 0.8).abs() < 1e-6);
        let m = r.get_musicbrainz().unwrap().get_stage().unwrap();
        assert_eq!(m.get_status().unwrap(), rms_v1::AnalysisStatus::Off);
        assert_eq!(m.get_version(), -1);
    }

    /// trackAnalysis and analysisProgress against a real RMS whose analysis has run.
    #[test]
    fn live_analysis() {
        let Ok(url) = std::env::var("RMS_TEST_URL") else {
            eprintln!("RMS_TEST_URL unset; skipping");
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, async move {
            let cfg = Rc::new(RefCell::new(api::Config {
                base_url: url,
                username: std::env::var("RMS_TEST_USER").unwrap_or_default(),
                password: std::env::var("RMS_TEST_PASSWORD").unwrap_or_default(),
            }));
            let dir =
                std::env::temp_dir().join(format!("rms-analysis-test-{}", std::process::id()));
            // a read-only grant can look
            let ro: rms_v1::Client = capnp_rpc::new_client(RmsBridge {
                client: Rc::new(ApiClient::new(cfg).unwrap()),
                can_write: false,
                can_announce: false,
                is_owner: false,
                watches: WatchSet::load("rms.players.changed", dir),
            });
            let p = ro.analysis_progress_request().send().promise.await.unwrap();
            let p = p.get().unwrap().get_progress().unwrap();
            let bliss = p.get_bliss().unwrap();
            assert!(bliss.get_total() > 0 && bliss.get_done() > 0, "nothing analysed");

            let mut req = ro.find_tracks_request();
            req.get().init_req().set_limit(1);
            let t = req.send().promise.await.unwrap();
            let id = t.get().unwrap().get_tracks().unwrap().get(0).get_track_id();
            let mut req = ro.track_analysis_request();
            req.get().set_track_id(id);
            let a = req.send().promise.await.unwrap();
            let a = a.get().unwrap().get_analysis().unwrap();
            assert_eq!(a.get_track_id(), id);
            assert!(!a.get_file().unwrap().get_format().unwrap().is_empty());
            let b = a.get_bliss().unwrap();
            assert_eq!(b.get_stage().unwrap().get_status().unwrap(), rms_v1::AnalysisStatus::Done);
            assert!(b.get_features().unwrap().len() >= 20);
            assert!(!b.get_nearest().unwrap().is_empty());
            let r = a.get_rhythm().unwrap();
            assert_eq!(r.get_stage().unwrap().get_status().unwrap(), rms_v1::AnalysisStatus::Done);
            assert!(!r.get_key().unwrap().is_empty());

            let mut req = ro.track_analysis_request();
            req.get().set_track_id(999_999);
            let err = req.send().promise.await.err().expect("unknown track");
            assert!(err.to_string().contains("no such track"), "{err}");
        });
    }
}
