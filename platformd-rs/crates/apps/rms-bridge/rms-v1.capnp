@0xd3a1c8f04b6e9a27;
# rms.v1 — capnp bridge to a REMOTE RMS (Rusty Music Server).
#
# The music server stays on the user's own box, next to the library and
# the Squeezebox/squeezelite/WiiM/Chromecast/AirPlay players it finds on
# the LAN — ambient LAN authority a darude sandbox exists to deny. This
# grain is the trust terminus for reaching it (the home-assistant shape):
# the server URL and optional HTTP credentials live in this grain's
# private state, and all traffic to the server's native JSON API
# (/api/v1) rides the per-grain egress proxy, which audits each
# connection.
#
# Rights, frozen from the grant at handshake. Every grant can list
# players and what they play, search, browse and query the library
# (tempo, key, genre, history, similar songs). `announce` can also play
# announcements — a doorbell automation needs nothing more; `write` can
# do that too, control playback and the queue, save playlists and
# upload music files;
# `owner` also gets `request`, the raw Lyrion command escape hatch — it
# reaches server prefs (the password among them), rescans and restarts,
# so it never rides a delegated grant.
#
# Ids: players are MAC-style ids ("00:04:20:12:34:56") from listPlayers;
# library tracks, albums, artists, genres and playlists are numeric ids
# (as text in Ref, as Int64 in track lists); favorites, radio,
# ListenBrainz and Spotify menu items are the browse ids their menus give.

using Blob = import "/blob.capnp".Blob;

interface RmsV1 {
  # === Reads ===

  # Server name, version, library size and scan state. Doubles as the
  # connection test: errors if unconfigured or unreachable.
  info @0 () -> (info :ServerInfo);

  # Every player the server knows, with what it is playing. Call first to
  # learn player ids.
  listPlayers @1 () -> (players :List(Player));

  # One player's state plus the next few queued tracks.
  #
  # `upcoming` = how many queued tracks after the current one to include
  # (0 = none, capped at 50) — keep it small, a queue can be thousands of
  # tracks.
  status @2 (playerId :Text, upcoming :UInt32) -> (player :Player, upcoming :List(Track));

  # Search artists, albums, tracks and genres by name. The quickest way to
  # resolve "play some Miles Davis" to ids.
  #
  # Each word must start a word of the name, title, album or artist.
  # `limit` caps each kind (0 = 10, max 100).
  search @3 (query :Text, limit :UInt32) -> (artists :List(Ref), albums :List(Ref), tracks :List(Track), genres :List(Ref));

  # Find library tracks by tempo, key, genre, year, rating and listening
  # history — the playlist-building query. Every filter given must hold;
  # tracks come with their detail (bpm, key, plays, …).
  #
  # Tempo and key come from the server's audio analysis (else the BPM
  # tag), so freshly added tracks may lack them until analysed. Typical
  # use: findTracks(genreIds, bpmMin/Max, notPlayedSinceDays,
  # sort=random) for candidates, then similar() to extend around the ones
  # you like.
  findTracks @4 (req :FindRequest) -> (tracks :List(Track), total :UInt32);

  # Library songs similar to seeds — by how they sound (audio analysis),
  # shared genres/artists and listening history — without playing
  # anything. Use to grow a playlist around tracks you picked.
  #
  # Seeds are tracks, albums, artists, genres or years. At most one track
  # per album and two per artist; never a duplicate recording. `exclude`
  # leaves out tracks already chosen. `limit` 0 = 20, max 200.
  similar @5 (seeds :List(Ref), limit :UInt32, exclude :List(Int64)) -> (tracks :List(Track));

  # Full detail for specific library tracks (genres, tempo, key, rating,
  # plays, MusicBrainz id, …). Unknown ids are left out.
  trackInfo @6 (trackIds :List(Int64)) -> (tracks :List(Track));

  # List artists, albums, genres, years or saved playlists, or open a menu
  # (favorites, radio, ListenBrainz recommendations, Spotify) — `parentId`
  # opens a folder from a previous browse.
  #
  # Filters apply where they make sense: albums by artistId/genreId/year
  # and `sort` (title, artist, year, added). `search` filters by name;
  # for radio and Spotify menus, a `search`-type item's id plus the words
  # runs that search. Menu items with `playable` go to play(); folders
  # (`hasItems`) go back to browse as parentId.
  browse @7 (req :BrowseRequest) -> (items :List(Ref), total :UInt32);

  # The tracks of a saved playlist, or of an album, in order.
  tracksOf @8 (ref :Ref, offset :UInt32, limit :UInt32) -> (tracks :List(Track), total :UInt32);

  # What the server's audio analyses made of one library track: bliss
  # sound features and nearest tracks, tempo/beats/key/energy, the
  # Chromaprint fingerprint and duplicates, EffNet styles/moods, MusicBrainz.
  #
  # Each part has a status (done, failed, stale, pending, skipped, off);
  # results are filled only when done. Errors for an unknown track. Use it
  # to explain why tracks were picked as similar, to check a tempo or key
  # before beat-matching, or to find duplicate copies of a recording.
  trackAnalysis @25 (trackId :Int64) -> (analysis :TrackAnalysis);

  # How far each audio analysis has got over the library: done, failed
  # and pending counts, whether each is turned on, and whether the
  # background pass is running.
  analysisProgress @26 () -> (progress :AnalysisProgress);

  # === Writes ===

  # Play or queue one thing on a player: replace the queue and play
  # (`replace`), append (`add`), or queue after the current track (`next`).
  #
  # Any Ref from search/browse/findTracks: a track, album, artist, genre,
  # year, playlist, folder, favorite, radio station, ListenBrainz item,
  # Spotify item, or kind=url with an http(s) stream in `id`. Synced
  # players share one queue.
  play @9 (playerId :Text, item :Ref, mode :PlayMode) -> (queued :UInt32);

  # Play or queue a hand-picked list of library tracks, in this order —
  # how a playlist built with findTracks/similar gets played.
  playTracks @10 (playerId :Text, trackIds :List(Int64), mode :PlayMode) -> (queued :UInt32);

  # Replace the queue with ~20 songs similar to a seed and play them (the
  # server's Create Mix, which also mixes in ListenBrainz discoveries when
  # the server has that on).
  mix @11 (playerId :Text, seed :Ref) -> (queued :UInt32);

  # Transport control: play, pause, toggle pause, stop, next or previous.
  control @12 (playerId :Text, action :Action) -> ();

  # Set the volume 0-100, or change it by a signed step when `relative`.
  setVolume @13 (playerId :Text, volume :Int32, relative :Bool) -> (volume :Int32);

  # Seek within the current track to a position in seconds.
  seek @14 (playerId :Text, seconds :Float64) -> ();

  # Turn a player on or off (off = standby; playback stops).
  setPower @15 (playerId :Text, on :Bool) -> ();

  # Change the queue: jump to an index, remove one, move one to `toIndex`,
  # or clear it. Indexes are 0-based.
  editQueue @16 (playerId :Text, op :QueueOp, index :UInt32, toIndex :UInt32) -> ();

  # Set shuffle and/or repeat; `unchanged` leaves that one alone.
  setPlayMode @17 (playerId :Text, shuffle :Shuffle, repeat :Repeat) -> ();

  # Join `playerId` to the sync group of `toPlayerId` (it adopts that
  # group's queue), or take it out of its group when `toPlayerId` is empty.
  sync @18 (playerId :Text, toPlayerId :Text) -> ();

  # Save a list of library tracks as a new named playlist (or a player's
  # current queue, when `fromPlayerId` is set). Returns the playlist id.
  savePlaylist @19 (name :Text, trackIds :List(Int64), fromPlayerId :Text) -> (playlistId :Int64);

  # Add library tracks to a saved playlist, at `position` (-1 = the end).
  addToPlaylist @20 (playlistId :Int64, trackIds :List(Int64), position :Int32 = -1) -> (added :UInt32);

  # Add a music file to the server's library, then return the tracks it
  # became (with their detail). Needs `write`, and the server must allow
  # file changes (its edit_files setting and a login).
  #
  # `file.fileName` names it (e.g. "01 Song.flac"; its extension must be an
  # audio type; else one is derived from file.mimeType). It lands in the
  # first music folder's Uploads/, inside `folder` ("Artist/Album") when
  # given; a taken name gets a number, nothing is overwritten. At most
  # 60 MB here (the capability message limit). A file the server can't
  # read as audio is refused and removed.
  uploadTrack @24 (file :Blob, folder :Text) -> (tracks :List(Track));

  # === Announcements (the `announce` right, or `write`) ===

  # Interrupt a player (and its sync group) to play a short audio clip —
  # a doorbell, a spoken message — then put back what it was playing and
  # where. `volume` 0-100 plays it at that volume; -1 = the players' own.
  #
  # `clip` is the audio itself (mp3, wav, flac, ogg, opus, m4a or aiff,
  # by its mimeType; at most 20 MB). Returns once the clip is queued; the
  # server then restores the queue, track, position, power and volume.
  # The music stops for the clip rather than mixing under it. A paused
  # player comes back stopped at its track. Fails while another
  # announcement plays in the same group.
  announce @23 (playerId :Text, clip :Blob, volume :Int32 = -1) -> ();

  # === Owner only ===

  # Run one raw Lyrion command (e.g. ["rescan"], ["pref", "x", "?"]) and
  # return the JSON result. Owner-only escape hatch for anything the
  # typed methods don't cover.
  #
  # `playerId` may be empty for server-level commands. The tokens are what
  # the Lyrion CLI / JSON-RPC take (https://lyrion.org/reference/cli/).
  # Owner-only because the command set includes server prefs (the password
  # among them), rescans, stopserver and wipecache.
  request @21 (playerId :Text, command :List(Text)) -> (resultJson :Text);

  # === Change notification ===

  # Subscribe durably to player changes (track, play/pause/stop, volume,
  # power, queue, sync, connect/disconnect) — fires the caller's Trigger
  # with the changed `playerIds`, surviving hibernation. Returns a `Watch`
  # to stop.
  #
  # Durable subscription (docs/durable-held-caps.md): `notifyMe` is a
  # persistable Trigger the caller owns; the bridge save()s it and fires
  # it on each change, waking a hibernated Sink per its wakeup policy.
  # Changes arrive within about a second over the server's event stream,
  # with a 60 s poll as the backstop. The payload carries `playerIds`
  # (comma-separated); call `status` for the details — the current state
  # is the drain. Playback position ticks never fire.
  watch @22 (req :WatchRequest) -> (watch :Watch);

  interface Watch {
    stop @0 ();
  }

  struct ServerInfo {
    name @0 :Text;
    version @1 :Text;
    albums @2 :UInt32;
    artists @3 :UInt32;
    genres @4 :UInt32;
    tracks @5 :UInt32;
    durationSecs @6 :Float64; # the whole library
    scanning @7 :Bool;        # a library scan is in progress
  }

  struct Player {
    id @0 :Text;              # "00:04:20:12:34:56" — pass as playerId
    name @1 :Text;            # "Kitchen"
    model @2 :Text;           # "SqueezeLite", "WiiM Player", "Chromecast", …
    connected @3 :Bool;
    power @4 :Bool;
    mode @5 :Text;            # "play", "pause" or "stop"
    volume @6 :Int32;         # 0-100
    muted @7 :Bool;
    shuffle @8 :Shuffle;
    repeat @9 :Repeat;
    elapsedSecs @10 :Float64; # position when read; grows while playing
    queueIndex @11 :Int32;    # 0-based current entry; -1 when empty
    queueLength @12 :UInt32;
    nowPlaying @13 :Track;    # absent when nothing is loaded
    syncedWith @14 :List(Text);
    sleepSecs @15 :Float64;   # sleep timer left; 0 when none
  }

  # A track: library (trackId > 0) or a stream / service track (0).
  # Detail fields are filled by findTracks, similar and trackInfo.
  struct Track {
    trackId @0 :Int64;        # library id; 0 for streams
    title @1 :Text;
    artist @2 :Text;
    artistId @3 :Int64;
    album @4 :Text;
    albumId @5 :Int64;
    year @6 :UInt32;
    durationSecs @7 :Float64;
    trackNumber @8 :UInt32;
    url @9 :Text;
    station @10 :Text;        # radio: the station; title/artist are the song
    genres @11 :List(Text);
    bpm @12 :Float64;         # 0 when unknown
    key @13 :Text;            # Camelot ("8A" = A minor, "8B" = C major); "" when unknown
    rating @14 :Int32;        # 0-100; -1 when unrated
    playCount @15 :UInt32;
    skipCount @16 :UInt32;    # left within 30 seconds
    lastPlayed @17 :Int64;    # unix seconds; 0 = never
    added @18 :Int64;         # unix seconds
    mbid @19 :Text;           # MusicBrainz recording id
    analyzed @20 :Bool;       # its sound is analysed (similar() can use it)
  }

  # trackAnalysis: one section per analysis.
  struct TrackAnalysis {
    trackId @0 :Int64;
    title @1 :Text;
    artist @2 :Text;
    file @3 :AnalysisFile;
    bliss @4 :BlissAnalysis;
    rhythm @5 :RhythmAnalysis;
    chromaprint @6 :ChromaprintAnalysis;
    effnet @7 :EffnetAnalysis;
    musicbrainz @8 :MusicBrainzAnalysis;
  }

  struct AnalysisFile {
    path @0 :Text;            # on the server; the URL for a non-file track
    format @1 :Text;          # flc, mp3, …
    bitrate @2 :UInt32;       # bits per second; 0 when unknown
    sampleRate @3 :UInt32;
    sampleSize @4 :UInt32;    # bits
    channels @5 :UInt32;
    lossless @6 :Bool;
    sizeBytes @7 :UInt64;
    durationSecs @8 :Float64;
    replayGain @9 :Float64;   # dB; NaN when none
    bpmTag @10 :UInt32;       # the BPM tag; 0 when none
    fingerprint @11 :Text;    # the audio's id; analyses are stored under it
  }

  # Where one analysis stands for a track.
  struct Stage {
    status @0 :AnalysisStatus;
    version @1 :Int64;        # of the stored results; -1 when none
    currentVersion @2 :Int64;
    analyzedAt @3 :Int64;     # unix seconds; 0 when unknown
  }

  enum AnalysisStatus {
    done @0;                  # current results
    failed @1;                # analysed, nothing came of it (unreadable, too short, not found)
    stale @2;                 # results of an older version, to be redone
    pending @3;               # not analysed yet
    skipped @4;               # never analysed: over 20 minutes, or not a local file
    off @5;                   # turned off on the server
  }

  # Another library track and how close it is.
  struct Neighbour {
    trackId @0 :Int64;
    title @1 :Text;
    artist @2 :Text;
    score @3 :Float32;        # bliss: distance (smaller = closer); EffNet: cosine similarity (larger = closer)
  }

  struct Feature {
    name @0 :Text;
    value @1 :Float32;
  }

  struct BlissAnalysis {
    stage @0 :Stage;
    loudnessLufs @1 :Float64;     # integrated loudness (EBU R128); NaN when unknown
    truePeak @2 :Float64;         # linear, 1.0 = full scale; NaN when unknown
    features @3 :List(Feature);   # bliss's numbers, about -1..1: tempo, timbre, loudness, chroma
    nearest @4 :List(Neighbour);  # the closest-sounding library tracks
    duplicateDistance @5 :Float32; # nearer than this = taken for the same recording
  }

  struct RhythmAnalysis {
    stage @0 :Stage;
    bpm @1 :Float32;              # 0 when there is no steady beat
    beatConfidence @2 :Float32;   # 0-1; below ~0.3 mixes don't beat-match
    beats @3 :UInt32;
    bars @4 :UInt32;              # of 4 beats, from the first downbeat
    firstDownbeatSecs @5 :Float32; # -1 when none
    key @6 :Text;                 # Camelot code, "8A"
    keyName @7 :Text;             # "A minor"
    keyConfidence @8 :Float32;    # 0-1
    energy @9 :List(Float32);     # loudness per bar (dB): intros, builds, outros
    energyStepSecs @10 :Float32;  # seconds per energy value
  }

  struct ChromaprintAnalysis {
    stage @0 :Stage;
    items @1 :UInt32;             # fingerprint length, ~8 per second
    durationSecs @2 :Float64;     # audio covered (the first two minutes at most)
    duplicates @3 :List(Duplicate);
  }

  # A library track that sounds like the same recording.
  struct Duplicate {
    trackId @0 :Int64;
    title @1 :Text;
    artist @2 :Text;
    sameRecording @3 :Bool;       # the fingerprints confirm it
  }

  struct EffnetAnalysis {
    stage @0 :Stage;
    styles @1 :List(Feature);       # Discogs "Genre---Style", likeliest first
    moods @2 :List(Feature);        # 0-1
    themes @3 :List(Feature);
    instruments @4 :List(Feature);
    nearest @5 :List(Neighbour);    # closest in kind
  }

  struct MusicBrainzAnalysis {
    stage @0 :Stage;
    mbid @1 :Text;                # recording id
    isrc @2 :Text;
    artistMbid @3 :Text;
    genres @4 :List(Text);
    how @5 :Text;                 # tag, isrc, acoustid, search; none = not found
  }

  struct AnalysisProgress {
    running @0 :Bool;             # the background pass over the audio is under way
    bliss @1 :AnalysisCount;
    rhythm @2 :AnalysisCount;
    chromaprint @3 :AnalysisCount;
    effnet @4 :AnalysisCount;
    musicbrainz @5 :AnalysisCount;
  }

  # One analysis over the library's distinct audio.
  struct AnalysisCount {
    enabled @0 :Bool;
    total @1 :UInt32;
    done @2 :UInt32;
    failed @3 :UInt32;
    pending @4 :UInt32;           # not yet, or by an older version
  }

  # Something to play, browse or seed with: a kind plus its id.
  struct Ref {
    kind @0 :Kind;
    id @1 :Text;              # library id as text, menu id, or a URL for kind=url
    name @2 :Text;            # display name (title for albums/tracks)
    artist @3 :Text;          # albums: the album artist
    year @4 :UInt32;
    playable @5 :Bool;        # menu items: can go to play()
    hasItems @6 :Bool;        # menu folders: browse again with parentId = id
  }

  enum Kind {
    track @0;
    album @1;
    artist @2;
    genre @3;
    year @4;
    playlist @5;
    folder @6;
    url @7;
    favorite @8;
    radio @9;
    listenbrainz @10;
    spotify @11;
  }

  struct FindRequest {
    search @0 :Text;            # name words; "" = any
    artistId @1 :Int64;         # 0 = any
    albumId @2 :Int64;
    genreIds @3 :List(Int64);   # any of them
    yearFrom @4 :UInt32;        # 0 = open
    yearTo @5 :UInt32;
    bpmMin @6 :Float64;         # 0 = open; tracks of unknown tempo drop out of a range
    bpmMax @7 :Float64;
    keys @8 :List(Text);        # Camelot codes, any of them
    compatibleWith @9 :Text;    # a Camelot code: keys that mix with it
    ratingMin @10 :Int32;       # 0 = any
    played @11 :Played;
    notPlayedSinceDays @12 :UInt32; # 0 = any; never played counts
    playedWithinDays @13 :UInt32;
    addedWithinDays @14 :UInt32;
    durationMinSecs @15 :Float64;
    durationMaxSecs @16 :Float64;
    sort @17 :Sort;
    offset @18 :UInt32;
    limit @19 :UInt32;          # 0 = 25, max 500
  }

  enum Played {
    any @0;
    yes @1;                     # played at least once
    never @2;
  }

  enum Sort {
    title @0;
    random @1;
    added @2;                   # newest first
    mostPlayed @3;
    leastRecentlyPlayed @4;     # never played first
    recentlyPlayed @5;
    rating @6;
    bpm @7;                     # slowest first
    year @8;                    # oldest first
  }

  struct BrowseRequest {
    kind @0 :Kind;              # artist, album, genre, year, playlist, favorite, radio, listenbrainz, spotify
    parentId @1 :Text;          # menus: the folder to open ("" = top)
    search @2 :Text;
    artistId @3 :Int64;         # albums of an artist
    genreId @4 :Int64;          # albums of a genre
    year @5 :UInt32;            # albums of a year
    sort @6 :Text;              # albums: title, artist, year, added
    offset @7 :UInt32;
    limit @8 :UInt32;           # 0 = 50, max 500
  }

  enum PlayMode {
    replace @0;                 # clear the queue and play these now
    add @1;                     # append
    next @2;                    # after the current track
  }

  enum Action {
    play @0;                    # or resume when paused
    pause @1;
    togglePause @2;
    stop @3;
    next @4;
    previous @5;
  }

  enum QueueOp {
    jump @0;
    remove @1;
    move @2;
    clear @3;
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
    one @2;
    all @3;
  }

  struct WatchRequest {
    notifyMe @0 :Capability;
    playerIds @1 :List(Text);   # only these players (empty = all)
  }
}
