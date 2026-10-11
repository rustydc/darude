@0xd3a1c8f04b6e9a27;
# rms.v1 — capnp bridge to a REMOTE RMS (Rusty Music Server) or Lyrion
# Music Server.
#
# The music server stays on the user's own box, next to the library and
# the Squeezebox/squeezelite/WiiM players it discovers by UDP broadcast —
# ambient LAN authority a darude sandbox exists to deny. This grain is
# the trust terminus for reaching it (the home-assistant shape): the
# base URL and optional HTTP credentials live in this grain's private
# state, and all traffic to the server's JSON-RPC endpoint (/jsonrpc.js)
# rides the per-grain egress proxy, which audits each connection. RMS speaks
# Lyrion's API byte-for-byte, so a stock Lyrion server works too.
#
# Rights, frozen from the grant at handshake: `read` lists players,
# reads now-playing and browses the library; `write` also controls
# playback (play/pause, volume, queue, power, sync); `owner` also gets
# `request`, the raw command escape hatch — it reaches server prefs
# (including the server password), rescans and restarts, so it never
# rides a delegated grant.
#
# Ids: players are addressed by MAC-style id ("00:04:20:12:34:56") or
# name, as listPlayers reports them. Library items are addressed by
# (kind, id) pairs that browse/search return and play accepts.

interface RmsV1 {
  # === Reads ===

  # Server version, library size and scan state. Doubles as the
  # connection test: errors if unconfigured or unreachable.
  info @0 () -> (info :ServerInfo);

  # Every player the server knows, with power/playing/connection state
  # and sync group. Call first to learn player ids.
  listPlayers @1 () -> (players :List(Player));

  # What one player is doing: mode, volume, position, the current track
  # and the next few queued tracks.
  #
  # `upcoming` = how many queued tracks after the current one to include
  # (0 = none, capped at 50) — keep it small, the whole queue can be
  # thousands of tracks.
  status @2 (playerId :Text, upcoming :UInt32) -> (status :PlayerStatus);

  # Search the library for artists, albums and tracks matching free text
  # (substring, case-insensitive). The fastest way to find something to
  # play.
  #
  # `limit` caps each kind separately (0 = 10, max 100).
  search @3 (query :Text, limit :UInt32) -> (artists :List(Item), albums :List(Item), tracks :List(Item));

  # Page through one kind of library item, optionally filtered — e.g.
  # an artist's albums (kind=albums, artistId) or an album's tracks
  # (kind=tracks, albumId).
  browse @4 (req :BrowseRequest) -> (resp :BrowseResponse);

  # === Writes ===

  # Play library items, a favorite or a URL on a player: replace the
  # queue and start (`replace`), append (`add`), or queue as next
  # (`next`).
  #
  # `kind`/`id` are what browse/search return. kind=url plays an
  # http(s) stream or a playlist URL directly; kind=favorite takes a
  # favorites item id (browse kind=favorites). Synced players share one
  # queue, so playing on any member plays on the whole group.
  play @5 (playerId :Text, kind :ItemKind, id :Text, mode :PlayMode) -> (queued :UInt32);

  # Transport control: play, pause, resume, toggle pause, stop, next or
  # previous track.
  control @6 (playerId :Text, action :Action) -> ();

  # Set the volume 0-100, or change it by a signed step when `relative`
  # is true (+5 / -10).
  setVolume @7 (playerId :Text, volume :Int32, relative :Bool) -> (volume :Int32);

  # Seek within the current track to an absolute position in seconds.
  seek @8 (playerId :Text, seconds :Float64) -> ();

  # Turn a player on or off (off = standby; playback stops).
  setPower @9 (playerId :Text, on :Bool) -> ();

  # Change the queue: jump to an index, remove one, move one to
  # `toIndex`, or clear it. Indexes are 0-based, as status reports them.
  editQueue @10 (playerId :Text, op :QueueOp, index :UInt32, toIndex :UInt32) -> ();

  # Set shuffle and/or repeat; `unchanged` leaves that setting alone.
  setPlayMode @11 (playerId :Text, shuffle :Shuffle, repeat :Repeat) -> ();

  # Join `playerId` to the sync group of `toPlayerId` (it adopts that
  # group's queue), or take it out of its group when `toPlayerId` is
  # empty.
  sync @12 (playerId :Text, toPlayerId :Text) -> ();

  # === Owner only ===

  # Run one raw Lyrion command (e.g. ["rescan"], ["pref", "x", "?"]) and
  # return the JSON result. Owner-only escape hatch for anything the
  # typed methods don't cover.
  #
  # `playerId` may be empty for server-level commands. The command
  # tokens are exactly what the Lyrion CLI / JSON-RPC take
  # (https://lyrion.org/reference/cli/). Owner-only because the command
  # set includes server prefs (the password among them), rescans,
  # stopserver and wipecache.
  request @13 (playerId :Text, command :List(Text)) -> (resultJson :Text);

  # === Change notification ===

  # Subscribe durably to player changes (track, play/pause/stop, volume,
  # power, queue, sync, connect/disconnect) — fires the caller's Trigger
  # with the changed `playerIds`, surviving hibernation. Returns a
  # `Watch` to stop.
  #
  # Durable subscription (docs/durable-held-caps.md): `notifyMe` is a
  # persistable Trigger the caller owns; the bridge save()s it and fires
  # it on each change, waking a hibernated Sink per its wakeup policy.
  # Changes are noticed within about a second via the server's Cometd
  # notifications, with a 60 s poll as the backstop. The payload carries
  # `playerIds` (comma-separated); call `status` for the details — the
  # current state is the drain. Elapsed-time ticks never fire.
  watch @14 (req :WatchRequest) -> (watch :Watch);

  interface Watch {
    stop @0 ();
  }

  struct ServerInfo {
    version @0 :Text;        # the Lyrion API version, e.g. "9.2.0"
    albums @1 :UInt32;
    artists @2 :UInt32;
    tracks @3 :UInt32;
    players @4 :UInt32;
    scanning @5 :Bool;       # a library rescan is in progress
  }

  struct Player {
    id @0 :Text;             # "00:04:20:12:34:56" — pass as playerId
    name @1 :Text;           # "Kitchen"
    model @2 :Text;          # "squeezelite", "baby", "WiiM Player", …
    connected @3 :Bool;
    power @4 :Bool;
    playing @5 :Bool;
    syncedWith @6 :List(Text); # ids of the other members of its sync group
  }

  struct PlayerStatus {
    playerId @0 :Text;
    name @1 :Text;
    connected @2 :Bool;
    power @3 :Bool;
    mode @4 :Text;            # "play", "pause" or "stop"
    volume @5 :Int32;         # 0-100 (negative = muted at that level)
    shuffle @6 :Shuffle;
    repeat @7 :Repeat;
    elapsedSecs @8 :Float64;
    durationSecs @9 :Float64; # 0 for live streams
    queueIndex @10 :UInt32;   # 0-based index of the current track
    queueLength @11 :UInt32;
    current @12 :Item;        # absent when the queue is empty
    upcoming @13 :List(Item);
    syncedWith @14 :List(Text);
    streamTitle @15 :Text;    # live radio's now-playing text, else ""
  }

  # A library item, favorite or queue entry. Only the fields that apply
  # to its kind are set.
  struct Item {
    kind @0 :ItemKind;
    id @1 :Text;             # pass to play / browse filters
    title @2 :Text;          # track/album title, artist/genre/playlist name
    artist @3 :Text;
    album @4 :Text;
    artistId @5 :Text;
    albumId @6 :Text;
    year @7 :UInt32;
    durationSecs @8 :Float64;
    trackNumber @9 :UInt32;
    url @10 :Text;           # tracks/favorites: the playable URL
    hasItems @11 :Bool;      # favorites: a folder — browse it with parentId
  }

  enum ItemKind {
    track @0;
    album @1;
    artist @2;
    genre @3;
    playlist @4;
    favorite @5;
    url @6;
  }

  struct BrowseRequest {
    kind @0 :ItemKind;       # what to list (url is not browsable)
    search @1 :Text;         # substring filter on the name/title
    artistId @2 :Text;       # albums/tracks of one artist
    albumId @3 :Text;        # tracks of one album
    genreId @4 :Text;        # artists/albums/tracks of one genre
    parentId @5 :Text;       # favorites: the folder to list ("" = top)
    offset @6 :UInt32;
    limit @7 :UInt32;        # 0 = 50, max 500
  }

  struct BrowseResponse {
    items @0 :List(Item);
    total @1 :UInt32;        # matches before paging
  }

  enum PlayMode {
    replace @0;              # clear the queue and play these now
    add @1;                  # append to the queue
    next @2;                 # insert after the current track
  }

  enum Action {
    play @0;
    pause @1;
    resume @2;
    togglePause @3;
    stop @4;
    next @5;
    previous @6;
  }

  enum QueueOp {
    jump @0;                 # play the track at `index`
    remove @1;               # delete the track at `index`
    move @2;                 # move `index` to `toIndex`
    clear @3;                # empty the queue (stops playback)
  }

  enum Shuffle {
    unchanged @0;
    off @1;
    songs @2;
    albums @3;
  }

  enum Repeat {
    unchanged @0;
    off @1;
    song @2;
    all @3;
  }

  struct WatchRequest {
    notifyMe @0 :Capability;
    playerIds @1 :List(Text); # only these players (empty = all)
  }
}
