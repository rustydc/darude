@0xd9c2e4a7b1f08355;
# photoprism.v1 — capnp wrapper around the PhotoPrism REST API.
#
# Wire model: the grain runs PhotoPrism in public mode (the shell owns
# auth; see apps/photoprism/darude.app.yaml), so the grain is ONE photo
# library and every cap-holder operates on it — the grist-per-doc /
# miniflux-per-feed-list analog. There is no per-principal identity
# inside PhotoPrism; per-cap authority is the read/write distinction,
# enforced by the bridge from the grant's rights. A `read` cap can
# search, fetch metadata, thumbnails, and originals; a `write` cap can
# also upload, edit metadata, label, and curate albums.
#
# Binary payloads (thumbnail/download) ride the platform-shared Blob
# (see schemas/blob.capnp) — the shape the agent loop shows to a model
# as vision input. Practical ceiling is the capnp message read limit
# (~64 MiB) — plenty for photos; videos may exceed it, in which case
# download errors rather than truncates.

using Blob = import "/blob.capnp".Blob;

interface PhotoprismV1 {
  # === Reads ===

  # Search the library. Mirrors GET /api/v1/photos; `query` is
  # PhotoPrism's search syntax (e.g. "label:cat", "original:IMG_1234*",
  # "before:2020-01-01", plain text matches titles/labels/places).
  searchPhotos @0 (req :SearchRequest) -> (photos :List(Photo));

  # Fetch one photo's metadata by uid.
  getPhoto @1 (uid :Text) -> (photo :Photo);

  # JPEG preview of a photo, by the photo's file hash (Photo.hash).
  # `size` is a PhotoPrism thumb name: tile_50 tile_100 tile_224
  # tile_500 fit_720 fit_1280 fit_1920 fit_2048 ... Empty = tile_500.
  getThumbnail @2 (hash :Text, size :Text) -> (blob :Blob);

  # Original file bytes, by file hash. Errors (rather than truncates)
  # if the file exceeds the capnp message ceiling.
  download @3 (hash :Text) -> (blob :Blob);

  # Search albums. Empty query lists them all (newest first).
  searchAlbums @4 (query :Text, count :UInt32) -> (albums :List(Album));

  # === Writes ===

  # Upload one file into the library; `albumUid` (optional) files the
  # import into that album. Indexing is asynchronous — the photo may
  # take a few seconds to appear in search after this returns.
  #
  # The bridge drops the bytes into the grain's import dir and triggers
  # an import; PhotoPrism moves the file into originals and indexes it.
  uploadPhoto @5 (req :UploadRequest) -> ();

  # Update photo metadata. Only fields named in `updateMask` are
  # applied ("title", "description", "favorite", "private").
  updatePhoto @6 (req :UpdatePhotoRequest) -> (photo :Photo);

  # Attach a label to a photo (creates the label if new).
  addLabel @7 (uid :Text, label :Text) -> (photo :Photo);

  # Detach a label by its numeric id (see Photo.labels).
  removeLabel @8 (uid :Text, labelId :Int64) -> (photo :Photo);

  # Create an album.
  createAlbum @9 (title :Text) -> (album :Album);

  # Add / remove photos (by uid) to / from an album.
  addToAlbum @10 (albumUid :Text, photoUids :List(Text)) -> ();
  removeFromAlbum @11 (albumUid :Text, photoUids :List(Text)) -> ();

  # === Types ===

  struct SearchRequest {
    # PhotoPrism search query; empty matches everything.
    query @0 :Text;
    # Max results. Default 20, capped at 100.
    count @1 :UInt32;
    # Offset into the result set, for paging.
    offset @2 :UInt32;
    # Sort order: newest oldest added edited name title relevance.
    # Empty = newest.
    order @3 :Text;
    # Restrict to one album's contents.
    albumUid @4 :Text;
  }

  struct UploadRequest {
    # The file to import. `blob.fileName` must be a bare name (no
    # directories); it gives the import a stable original name and its
    # extension drives type detection. `blob.mimeType` is advisory —
    # PhotoPrism types by extension.
    blob @0 :Blob;
    # Optional album to file the upload into.
    albumUid @1 :Text;
  }

  struct UpdatePhotoRequest {
    uid @0 :Text;
    title @1 :Text;
    description @2 :Text;
    favorite @3 :Bool;
    private @4 :Bool;
    # Which fields above to apply: "title", "description",
    # "favorite", "private". Empty mask = no-op.
    updateMask @5 :List(Text);
  }

  struct Photo {
    uid @0 :Text;
    title @1 :Text;
    description @2 :Text;
    takenAt @3 :Int64;   # unix millis
    # "image", "video", "raw", "live", "animated".
    type @4 :Text;
    width @5 :UInt32;
    height @6 :UInt32;
    favorite @7 :Bool;
    private @8 :Bool;
    # Primary file's SHA1 — the handle for getThumbnail/download.
    hash @9 :Text;
    # Original file name (path under originals).
    fileName @10 :Text;
    labels @11 :List(Label);
  }

  struct Label {
    # Numeric id used by removeLabel. 0 when the source endpoint
    # doesn't carry it (search results omit label details).
    id @0 :Int64;
    name @1 :Text;
  }

  struct Album {
    uid @0 :Text;
    title @1 :Text;
    photoCount @2 :UInt32;
    favorite @3 :Bool;
  }
}
