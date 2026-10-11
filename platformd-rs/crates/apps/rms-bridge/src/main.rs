// rms-bridge — capnp rms.v1 <-> a remote RMS / Lyrion Music Server.
//
// The music server does not run here (and can't usefully: it lives next
// to the library and the players it discovers by UDP broadcast — the
// ambient LAN authority the empty-netns sandbox exists to deny). This
// grain is the trust terminus for reaching it, on the ha-bridge pattern:
// the server URL and optional HTTP credentials are entered through the
// grain's own web UI, live only in this grain's private state, and every
// outbound call rides the per-grain egress proxy.
//
// Two jobs:
//
//   serve capnp rms.v1 grain sessions, translating calls to the server's
//   JSON-RPC API (lms.rs) and gating them by the session's rights,
//   frozen at handshake: `read` sees players and the library, `write`
//   controls playback, `owner` alone gets the raw `request` escape
//   hatch (server prefs — the password among them — rescans, restarts);
//
//   run the durable player watches: re-read each watched player's status,
//   fingerprint what a listener cares about (track, mode, volume, power,
//   queue, sync — never the elapsed-time tick) and fire on a change. The
//   current state is the drain, so there is no changesSince: the payload
//   names the changed players and the Sink calls `status`. While a watch
//   exists, a Cometd push session (push.rs) triggers that check within
//   about a second of a server notification; a slow poll backs it up.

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
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

mod config_ui;
mod lms;
mod push;

use lms::{Item, Kind, LmsClient};

/// How often the watch poller probes watched players without a push.
/// Push (push.rs) carries latency; this only catches what a dropped
/// push session missed. Each probe is one `players` call plus one
/// `status` per watched player.
const POLL_INTERVAL: Duration = Duration::from_secs(60);
const DEFAULT_SEARCH_LIMIT: u32 = 10;
const MAX_SEARCH_LIMIT: u32 = 100;
const DEFAULT_BROWSE_LIMIT: u32 = 50;
const MAX_BROWSE_LIMIT: u32 = 500;
const MAX_UPCOMING: u32 = 50;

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
    client: Rc<LmsClient>,
    can_write: bool,
    is_owner: bool,
    watches: Watches,
}

fn require(granted: bool, what: &str, right: &str) -> Result<(), capnp::Error> {
    if granted {
        Ok(())
    } else {
        Err(capnp::Error::failed(format!("rms.v1: {what} needs a `{right}` grant")))
    }
}

impl RmsBridge {
    fn require_write(&self) -> Result<(), capnp::Error> {
        require(self.can_write, "controlling playback", "write")
    }
}

fn player_arg(t: capnp::text::Reader<'_>) -> Result<String, capnp::Error> {
    let p = t.to_str()?.trim().to_string();
    if p.is_empty() {
        return Err(capnp::Error::failed(
            "rms.v1: playerId is required (listPlayers gives valid ids)".into(),
        ));
    }
    Ok(p)
}

fn kind_from(k: rms_v1::ItemKind) -> Kind {
    match k {
        rms_v1::ItemKind::Track => Kind::Track,
        rms_v1::ItemKind::Album => Kind::Album,
        rms_v1::ItemKind::Artist => Kind::Artist,
        rms_v1::ItemKind::Genre => Kind::Genre,
        rms_v1::ItemKind::Playlist => Kind::Playlist,
        rms_v1::ItemKind::Favorite => Kind::Favorite,
        rms_v1::ItemKind::Url => Kind::Url,
    }
}

fn kind_to(k: Kind) -> rms_v1::ItemKind {
    match k {
        Kind::Track => rms_v1::ItemKind::Track,
        Kind::Album => rms_v1::ItemKind::Album,
        Kind::Artist => rms_v1::ItemKind::Artist,
        Kind::Genre => rms_v1::ItemKind::Genre,
        Kind::Playlist => rms_v1::ItemKind::Playlist,
        Kind::Favorite => rms_v1::ItemKind::Favorite,
        Kind::Url => rms_v1::ItemKind::Url,
    }
}

fn set_item(mut b: rms_v1::item::Builder<'_>, it: &Item) {
    b.set_kind(kind_to(it.kind));
    b.set_id(&it.id);
    b.set_title(&it.title);
    b.set_artist(&it.artist);
    b.set_album(&it.album);
    b.set_artist_id(&it.artist_id);
    b.set_album_id(&it.album_id);
    b.set_year(it.year);
    b.set_duration_secs(it.duration);
    b.set_track_number(it.track_number);
    b.set_url(&it.url);
    b.set_has_items(it.has_items);
}

fn set_items(mut list: capnp::struct_list::Builder<'_, rms_v1::item::Owned>, items: &[Item]) {
    for (i, it) in items.iter().enumerate() {
        set_item(list.reborrow().get(i as u32), it);
    }
}

fn set_texts(mut list: capnp::text_list::Builder<'_>, items: &[String]) {
    for (i, s) in items.iter().enumerate() {
        list.set(i as u32, s);
    }
}

fn shuffle_to(v: u8) -> rms_v1::Shuffle {
    match v {
        1 => rms_v1::Shuffle::Songs,
        2 => rms_v1::Shuffle::Albums,
        _ => rms_v1::Shuffle::Off,
    }
}

fn repeat_to(v: u8) -> rms_v1::Repeat {
    match v {
        1 => rms_v1::Repeat::Song,
        2 => rms_v1::Repeat::All,
        _ => rms_v1::Repeat::Off,
    }
}

/// Fingerprint every player matching `filter` (ids or names; empty =
/// all). Ids are the canonical keys.
async fn snapshot(
    client: &LmsClient,
    filter: &[String],
) -> Result<BTreeMap<String, String>, capnp::Error> {
    let players = client.request("", &["players", "0", "999"]).await?;
    let ps = lms::parse_players(&players, &serde_json::Value::Null);
    let mut out = BTreeMap::new();
    for p in ps {
        if !filter.is_empty() && !filter.iter().any(|f| *f == p.id || *f == p.name) {
            continue;
        }
        let st = client.request(&p.id, &["status", "-", "1", "tags:u"]).await?;
        out.insert(p.id, lms::fingerprint(&st));
    }
    Ok(out)
}

impl rms_v1::Server for RmsBridge {
    fn info(
        &mut self,
        _params: rms_v1::InfoParams,
        mut results: rms_v1::InfoResults,
    ) -> Promise<(), capnp::Error> {
        let client = self.client.clone();
        Promise::from_future(async move {
            let v = client.request("", &["serverstatus", "0", "0"]).await?;
            let mut b = results.get().init_info();
            b.set_version(lms::text(v.get("version")));
            b.set_albums(lms::num(v.get("info total albums")) as u32);
            b.set_artists(lms::num(v.get("info total artists")) as u32);
            b.set_tracks(lms::num(v.get("info total songs")) as u32);
            b.set_players(lms::num(v.get("player count")) as u32);
            b.set_scanning(lms::num(v.get("rescan")) != 0.0);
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
            let (players, groups) = futures::try_join!(
                client.request("", &["players", "0", "999"]),
                client.request("", &["syncgroups", "?"]),
            )?;
            let ps = lms::parse_players(&players, &groups);
            let mut list = results.get().init_players(ps.len() as u32);
            for (i, p) in ps.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_id(&p.id);
                b.set_name(&p.name);
                b.set_model(&p.model);
                b.set_connected(p.connected);
                b.set_power(p.power);
                b.set_playing(p.playing);
                set_texts(b.init_synced_with(p.synced_with.len() as u32), &p.synced_with);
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
            let qty = (upcoming + 1).to_string();
            let v = client.request(&player, &["status", "-", &qty, lms::STATUS_TAGS]).await?;
            let s = lms::parse_status(&player, &v, upcoming);
            let mut b = results.get().init_status();
            b.set_player_id(&s.player_id);
            b.set_name(&s.name);
            b.set_connected(s.connected);
            b.set_power(s.power);
            b.set_mode(&s.mode);
            b.set_volume(s.volume);
            b.set_shuffle(shuffle_to(s.shuffle));
            b.set_repeat(repeat_to(s.repeat));
            b.set_elapsed_secs(s.elapsed);
            b.set_duration_secs(s.duration);
            b.set_queue_index(s.queue_index);
            b.set_queue_length(s.queue_length);
            b.set_stream_title(&s.stream_title);
            if let Some(c) = &s.current {
                set_item(b.reborrow().init_current(), c);
            }
            set_items(b.reborrow().init_upcoming(s.upcoming.len() as u32), &s.upcoming);
            set_texts(b.init_synced_with(s.synced_with.len() as u32), &s.synced_with);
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
            Ok::<_, capnp::Error>((p.get_query()?.to_str()?.trim().to_string(), p.get_limit()))
        })());
        if query.is_empty() {
            return Promise::err(capnp::Error::failed("rms.v1: search needs a query".into()));
        }
        let limit = match limit {
            0 => DEFAULT_SEARCH_LIMIT,
            n => n.min(MAX_SEARCH_LIMIT),
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            let q = |kind| lms::BrowseQuery {
                kind,
                search: query.clone(),
                artist_id: String::new(),
                album_id: String::new(),
                genre_id: String::new(),
                parent_id: String::new(),
                offset: 0,
                limit,
            };
            let run = |kind| {
                let client = client.clone();
                let bq = q(kind);
                async move {
                    let (cmd, loop_name) =
                        lms::browse_command(&bq).map_err(capnp::Error::failed)?;
                    let v = client.request("", &cmd).await?;
                    Ok::<_, capnp::Error>(lms::parse_browse(kind, "", &v, loop_name).0)
                }
            };
            let (artists, albums, tracks) =
                futures::try_join!(run(Kind::Artist), run(Kind::Album), run(Kind::Track))?;
            let mut r = results.get();
            set_items(r.reborrow().init_artists(artists.len() as u32), &artists);
            set_items(r.reborrow().init_albums(albums.len() as u32), &albums);
            set_items(r.init_tracks(tracks.len() as u32), &tracks);
            Ok(())
        })
    }

    fn browse(
        &mut self,
        params: rms_v1::BrowseParams,
        mut results: rms_v1::BrowseResults,
    ) -> Promise<(), capnp::Error> {
        let bq = pry!((|| {
            let r = params.get()?.get_req()?;
            let s = |t: capnp::text::Reader<'_>| -> Result<String, capnp::Error> {
                Ok(t.to_str()?.trim().to_string())
            };
            Ok::<_, capnp::Error>(lms::BrowseQuery {
                kind: kind_from(r.get_kind()?),
                search: s(r.get_search()?)?,
                artist_id: s(r.get_artist_id()?)?,
                album_id: s(r.get_album_id()?)?,
                genre_id: s(r.get_genre_id()?)?,
                parent_id: s(r.get_parent_id()?)?,
                offset: r.get_offset(),
                limit: match r.get_limit() {
                    0 => DEFAULT_BROWSE_LIMIT,
                    n => n.min(MAX_BROWSE_LIMIT),
                },
            })
        })());
        let (cmd, loop_name) = pry!(
            lms::browse_command(&bq).map_err(|e| capnp::Error::failed(format!("rms.v1: {e}")))
        );
        let client = self.client.clone();
        Promise::from_future(async move {
            let v = client.request("", &cmd).await?;
            let (items, total) = lms::parse_browse(bq.kind, &bq.search, &v, loop_name);
            let mut out = results.get().init_resp();
            out.set_total(total);
            set_items(out.init_items(items.len() as u32), &items);
            Ok(())
        })
    }

    fn play(
        &mut self,
        params: rms_v1::PlayParams,
        mut results: rms_v1::PlayResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, kind, id, mode) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                kind_from(p.get_kind()?),
                p.get_id()?.to_str()?.trim().to_string(),
                p.get_mode()?,
            ))
        })());
        if id.is_empty() {
            return Promise::err(capnp::Error::failed(
                "rms.v1: play needs an id (from browse/search, or a URL for kind=url)".into(),
            ));
        }
        // LMS spells the three modes per command family.
        let (pc_cmd, pl_cmd) = match mode {
            rms_v1::PlayMode::Replace => ("load", "play"),
            rms_v1::PlayMode::Add => ("add", "add"),
            rms_v1::PlayMode::Next => ("insert", "insert"),
        };
        let cmd: Vec<String> = match kind {
            Kind::Favorite => {
                vec!["favorites".into(), "playlist".into(), pl_cmd.into(), format!("item_id:{id}")]
            }
            Kind::Url => vec!["playlist".into(), pl_cmd.into(), id],
            k => vec![
                "playlistcontrol".into(),
                format!("cmd:{pc_cmd}"),
                format!("{}:{id}", k.id_param().unwrap_or_default()),
            ],
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            let v = client.request(&player, &cmd).await?;
            // playlistcontrol reports how many tracks it queued; the
            // favorites/URL forms don't say (0 = unknown).
            results.get().set_queued(lms::num(v.get("count")) as u32);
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
        let cmd: &[&str] = match action {
            rms_v1::Action::Play => &["play"],
            rms_v1::Action::Pause => &["pause", "1"],
            rms_v1::Action::Resume => &["pause", "0"],
            rms_v1::Action::TogglePause => &["pause"],
            rms_v1::Action::Stop => &["stop"],
            rms_v1::Action::Next => &["playlist", "index", "+1"],
            rms_v1::Action::Previous => &["playlist", "index", "-1"],
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            client.request(&player, cmd).await?;
            Ok(())
        })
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
        let arg = if relative { format!("{volume:+}") } else { volume.clamp(0, 100).to_string() };
        let client = self.client.clone();
        Promise::from_future(async move {
            client.request(&player, &["mixer", "volume", &arg]).await?;
            let v = client.request(&player, &["mixer", "volume", "?"]).await?;
            results.get().set_volume(lms::num(v.get("_volume")) as i32);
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
        let client = self.client.clone();
        Promise::from_future(async move {
            client.request(&player, &["time", &secs.max(0.0).to_string()]).await?;
            Ok(())
        })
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
        let client = self.client.clone();
        Promise::from_future(async move {
            client.request(&player, &["power", if on { "1" } else { "0" }]).await?;
            Ok(())
        })
    }

    fn edit_queue(
        &mut self,
        params: rms_v1::EditQueueParams,
        _results: rms_v1::EditQueueResults,
    ) -> Promise<(), capnp::Error> {
        pry!(self.require_write());
        let (player, op, index, to) = pry!((|| {
            let p = params.get()?;
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                p.get_op()?,
                p.get_index().to_string(),
                p.get_to_index().to_string(),
            ))
        })());
        let cmd: Vec<&str> = match op {
            rms_v1::QueueOp::Jump => vec!["playlist", "index", &index],
            rms_v1::QueueOp::Remove => vec!["playlist", "delete", &index],
            rms_v1::QueueOp::Move => vec!["playlist", "move", &index, &to],
            rms_v1::QueueOp::Clear => vec!["playlist", "clear"],
        };
        let cmd: Vec<String> = cmd.into_iter().map(str::to_string).collect();
        let client = self.client.clone();
        Promise::from_future(async move {
            client.request(&player, &cmd).await?;
            Ok(())
        })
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
            rms_v1::Shuffle::Off => Some("0"),
            rms_v1::Shuffle::Songs => Some("1"),
            rms_v1::Shuffle::Albums => Some("2"),
        };
        let repeat = match repeat {
            rms_v1::Repeat::Unchanged => None,
            rms_v1::Repeat::Off => Some("0"),
            rms_v1::Repeat::Song => Some("1"),
            rms_v1::Repeat::All => Some("2"),
        };
        let client = self.client.clone();
        Promise::from_future(async move {
            if let Some(s) = shuffle {
                client.request(&player, &["playlist", "shuffle", s]).await?;
            }
            if let Some(r) = repeat {
                client.request(&player, &["playlist", "repeat", r]).await?;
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
            Ok::<_, capnp::Error>((
                player_arg(p.get_player_id()?)?,
                p.get_to_player_id()?.to_str()?.trim().to_string(),
            ))
        })());
        let client = self.client.clone();
        Promise::from_future(async move {
            let target = if to.is_empty() { "-".to_string() } else { to };
            client.request(&player, &["sync", &target]).await?;
            Ok(())
        })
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
            Ok::<_, capnp::Error>((p.get_player_id()?.to_str()?.trim().to_string(), cmd))
        })());
        if cmd.is_empty() {
            return Promise::err(capnp::Error::failed("rms.v1: request needs a command".into()));
        }
        let client = self.client.clone();
        Promise::from_future(async move {
            let v = client.request(&player, &cmd).await?;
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
            let list = req.get_player_ids()?;
            let mut players = Vec::with_capacity(list.len() as usize);
            for t in list.iter() {
                let t = t?.to_str()?.trim();
                if !t.is_empty() {
                    players.push(t.to_string());
                }
            }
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
        let cfg: lms::SharedConfig = Rc::new(RefCell::new(initial));
        let client = Rc::new(LmsClient::new(cfg.clone())?);

        // Durable watches: persisted rows reload cap-less; each is
        // re-armed via Self.restore at the next handshake. The poller
        // re-fingerprints each watch's players and fires on a change;
        // the push session pokes it on server notifications.
        // Unconfigured/unreachable probes just log and retry — the
        // subscription outlives a server outage.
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
                        let changed = lms::changed_players(&scope.prints, &now);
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
                    let is_owner = rights::owner(&ctx.rights);
                    // Re-arm persisted watches: re-derive each saved
                    // token's durable Trigger via Self.restore.
                    if let Some(sc) = ctx.requires.take::<darude_runtime::self_::Client>("self") {
                        watches.rearm_from_self(&sc).await;
                    }
                    let bridge = RmsBridge { client, can_write, is_owner, watches };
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

    /// End to end against a real server: RMS_TEST_URL=http://host:9000
    /// (with at least one connected player and a non-empty library).
    /// Drives the capnp surface in-process, so it covers the request
    /// lowering and result building, not just the parsers. Skipped when
    /// the variable is unset.
    #[test]
    fn live_server() {
        let Ok(url) = std::env::var("RMS_TEST_URL") else {
            eprintln!("RMS_TEST_URL unset; skipping");
            return;
        };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let cfg = Rc::new(RefCell::new(lms::Config {
                base_url: url,
                username: std::env::var("RMS_TEST_USER").unwrap_or_default(),
                password: std::env::var("RMS_TEST_PASSWORD").unwrap_or_default(),
            }));
            let client = Rc::new(LmsClient::new(cfg).unwrap());
            let dir = std::env::temp_dir().join(format!("rms-bridge-test-{}", std::process::id()));
            let mk = |can_write, is_owner| -> rms_v1::Client {
                capnp_rpc::new_client(RmsBridge {
                    client: client.clone(),
                    can_write,
                    is_owner,
                    watches: WatchSet::load("rms.players.changed", dir.clone()),
                })
            };
            let ro = mk(false, false);
            let rw = mk(true, false);

            let info = ro.info_request().send().promise.await.unwrap();
            let info = info.get().unwrap().get_info().unwrap();
            assert!(info.get_tracks() > 0, "library is empty");

            let players = ro.list_players_request().send().promise.await.unwrap();
            let players = players.get().unwrap().get_players().unwrap();
            assert!(!players.is_empty(), "no players");
            let pid = players.get(0).get_id().unwrap().to_str().unwrap().to_string();

            // read grants can't touch playback or the escape hatch
            let mut req = ro.control_request();
            req.get().set_player_id(&pid);
            req.get().set_action(rms_v1::Action::Pause);
            let err = req.send().promise.await.err().expect("read grant paused");
            assert!(err.to_string().contains("`write` grant"), "{err}");
            let mut req = rw.request_request();
            req.get().init_command(1).set(0, "rescan");
            assert!(req.send().promise.await.is_err(), "write grant reached request");

            // find a track, play its album, check status
            let mut req = ro.browse_request();
            req.get().init_req().set_kind(rms_v1::ItemKind::Track);
            let tracks = req.send().promise.await.unwrap();
            let resp = tracks.get().unwrap().get_resp().unwrap();
            let first = resp.get_items().unwrap().get(0);
            let title = first.get_title().unwrap().to_str().unwrap().to_string();
            let album_id = first.get_album_id().unwrap().to_str().unwrap().to_string();
            assert!(!album_id.is_empty());

            let mut req = ro.search_request();
            req.get().set_query(&title);
            let found = req.send().promise.await.unwrap();
            assert!(!found.get().unwrap().get_tracks().unwrap().is_empty());

            let mut req = rw.play_request();
            req.get().set_player_id(&pid);
            req.get().set_kind(rms_v1::ItemKind::Album);
            req.get().set_id(&album_id);
            req.get().set_mode(rms_v1::PlayMode::Replace);
            let queued = req.send().promise.await.unwrap().get().unwrap().get_queued();
            assert!(queued > 0);

            let mut req = rw.set_volume_request();
            req.get().set_player_id(&pid);
            req.get().set_volume(30);
            let v = req.send().promise.await.unwrap().get().unwrap().get_volume();
            assert_eq!(v, 30);
            let mut req = rw.set_volume_request();
            req.get().set_player_id(&pid);
            req.get().set_volume(5);
            req.get().set_relative(true);
            let v = req.send().promise.await.unwrap().get().unwrap().get_volume();
            assert_eq!(v, 35);

            let mut req = ro.status_request();
            req.get().set_player_id(&pid);
            req.get().set_upcoming(2);
            let st = req.send().promise.await.unwrap();
            let st = st.get().unwrap().get_status().unwrap();
            assert_eq!(st.get_volume(), 35);
            assert_eq!(st.get_queue_length(), queued);
            assert!(st.has_current());
            assert_eq!(
                st.get_current().unwrap().get_album_id().unwrap().to_str().unwrap(),
                album_id
            );
            assert_eq!(st.get_upcoming().unwrap().len(), (queued - 1).min(2));

            let mut req = rw.set_play_mode_request();
            req.get().set_player_id(&pid);
            req.get().set_repeat(rms_v1::Repeat::All);
            req.send().promise.await.unwrap();
            let mut req = ro.status_request();
            req.get().set_player_id(&pid);
            let st = req.send().promise.await.unwrap();
            let st = st.get().unwrap().get_status().unwrap();
            assert_eq!(st.get_repeat().unwrap(), rms_v1::Repeat::All);
            assert_eq!(st.get_shuffle().unwrap(), rms_v1::Shuffle::Off);

            // unknown players come back as a readable error
            let mut req = ro.status_request();
            req.get().set_player_id("no-such-player");
            let err = req.send().promise.await.err().expect("unknown player");
            assert!(err.to_string().contains("unknown player"), "{err}");

            // fingerprints change with the volume, not with time
            let a = snapshot(&client, std::slice::from_ref(&pid)).await.unwrap();
            let mut req = rw.set_volume_request();
            req.get().set_player_id(&pid);
            req.get().set_volume(40);
            req.send().promise.await.unwrap();
            let b = snapshot(&client, std::slice::from_ref(&pid)).await.unwrap();
            assert_eq!(lms::changed_players(&a, &b), vec![pid.clone()]);
            let c = snapshot(&client, std::slice::from_ref(&pid)).await.unwrap();
            assert!(lms::changed_players(&b, &c).is_empty());

            let owner = mk(true, true);
            let mut req = owner.request_request();
            req.get().init_command(2).set(0, "version");
            let mut cmd = req.get().get_command().unwrap();
            cmd.set(1, "?");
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
}
