// PhotoPrism bridge — capnp-rpc <-> PhotoPrism REST.
//
// Trust posture: the grain runs PhotoPrism in public mode (the shell
// owns auth, see apps/photoprism/darude.app.yaml), so there is no
// token/cookie dance and no per-principal identity inside PhotoPrism —
// the grain IS one photo library. This bridge's authority model is the
// miniflux one: every cap-holder operates on the grain's library, and
// per-cap authority is the read/write distinction frozen from the
// grant's rights at session-handshake time.
//
// Two transport quirks worth knowing:
//   - Thumbnails/downloads need PhotoPrism's preview/download tokens
//     even in public mode; the bridge reads them from
//     GET /api/v1/config once and caches them ("public" fallback).
//   - Upload doesn't use the multipart upload API at all: the bridge
//     runs in the same sandbox as photoprism, so it writes the bytes
//     straight into the import dir (PHOTOPRISM_IMPORT_PATH, exported
//     by start.sh) and triggers POST /api/v1/import/<subdir> — fewer
//     moving parts than the session-scoped upload endpoints, and
//     import-time album filing comes for free.
//
// Like the other loopback bridges, the HTTP client is built with
// `.no_proxy()` so calls to PhotoPrism never ride an injected proxy.

use anyhow::{anyhow, Result};
use capnp::capability::FromClientHook;
use capnp::capability::Promise;
use capnp_rpc::pry;
// capnpc-generated code triggers style lints; we don't own it, so
// silence them rather than patch generated output.
#[allow(unused_parens, dead_code, clippy::all)]
pub mod photoprism_v1_capnp {
    include!(concat!(env!("OUT_DIR"), "/photoprism_v1_capnp.rs"));
}
use photoprism_v1_capnp::photoprism_v1;
const PHOTOPRISM_V1_SCHEMA: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/photoprism-v1.schema.bin"));
use darude_runtime::rights;
use darude_runtime::sessions::{serve_sessions, SessionContext, SessionProvides};
use serde::Deserialize;
use std::cell::RefCell;
use std::rc::Rc;

const DEFAULT_BASE: &str = "http://127.0.0.1:2342";
const DEFAULT_COUNT: u32 = 20;
const HARD_COUNT_CAP: u32 = 100;
const DEFAULT_THUMB: &str = "tile_500";
// Stay under capnp's default message read limit (8M words = 64 MiB)
// with headroom for the enclosing message.
const MAX_TRANSFER_BYTES: usize = 60 * 1024 * 1024;

struct Inner {
    http: reqwest::Client,
    base: String,
    import_dir: std::path::PathBuf,
    /// (previewToken, downloadToken) from /api/v1/config, fetched on
    /// first use. Even public-mode instances require them on the /t/
    /// and /dl/ routes.
    tokens: RefCell<Option<(String, String)>>,
}

impl Inner {
    fn new() -> Result<Self> {
        let http = reqwest::Client::builder().no_proxy().build()?;
        let base = std::env::var("PHOTOPRISM_API_BASE").unwrap_or_else(|_| DEFAULT_BASE.into());
        let import_dir = std::env::var("PHOTOPRISM_IMPORT_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                let state =
                    std::env::var("DARUDE_STATE_DIR").unwrap_or_else(|_| "/darude/state".into());
                std::path::Path::new(&state).join("import")
            });
        Ok(Self { http, base, import_dir, tokens: RefCell::new(None) })
    }

    async fn tokens(&self) -> Result<(String, String), capnp::Error> {
        if let Some(t) = self.tokens.borrow().clone() {
            return Ok(t);
        }
        #[derive(Deserialize)]
        struct WireConfig {
            #[serde(default, rename = "previewToken")]
            preview_token: String,
            #[serde(default, rename = "downloadToken")]
            download_token: String,
        }
        let cfg: WireConfig = self
            .http
            .get(format!("{}/api/v1/config", self.base))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("photoprism config: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("photoprism config parse: {e}")))?;
        let or_public = |s: String| if s.is_empty() { "public".to_string() } else { s };
        let t = (or_public(cfg.preview_token), or_public(cfg.download_token));
        *self.tokens.borrow_mut() = Some(t.clone());
        Ok(t)
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(
        &self,
        path_and_query: &str,
        ctx: &str,
    ) -> Result<T, capnp::Error> {
        self.http
            .get(format!("{}{path_and_query}", self.base))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("photoprism {ctx}: {e}")))?
            .json()
            .await
            .map_err(|e| capnp::Error::failed(format!("photoprism {ctx} parse: {e}")))
    }

    /// GET raw bytes + content type, size-capped (see MAX_TRANSFER_BYTES).
    async fn get_bytes(
        &self,
        path_and_query: &str,
        ctx: &str,
    ) -> Result<(Vec<u8>, String), capnp::Error> {
        let resp = self
            .http
            .get(format!("{}{path_and_query}", self.base))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| capnp::Error::failed(format!("photoprism {ctx}: {e}")))?;
        if let Some(len) = resp.content_length() {
            if len as usize > MAX_TRANSFER_BYTES {
                return Err(capnp::Error::failed(format!(
                    "photoprism {ctx}: file is {len} bytes, over the {MAX_TRANSFER_BYTES}-byte cap"
                )));
            }
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| capnp::Error::failed(format!("photoprism {ctx} body: {e}")))?;
        if bytes.len() > MAX_TRANSFER_BYTES {
            return Err(capnp::Error::failed(format!(
                "photoprism {ctx}: body exceeds the {MAX_TRANSFER_BYTES}-byte cap"
            )));
        }
        Ok((bytes.to_vec(), content_type))
    }
}

/// One photoprism.v1 capability. `can_write` is frozen from the
/// grant's rights at handshake; mutating methods refuse without it.
struct PhotoprismBridge {
    inner: Rc<Inner>,
    can_write: bool,
}

impl PhotoprismBridge {
    fn deny_if_readonly(&self) -> Option<capnp::Error> {
        rights::deny_if_readonly("photoprism", "write", self.can_write)
    }
}

// --- REST wire shapes -------------------------------------------------
//
// Search results (search.Photo) carry Hash/Width/Height inline; the
// single-photo endpoint (entity.Photo) nests them in Files. One struct
// with defaults covers both; `primary_hash` resolves the difference.

#[derive(Deserialize, Default)]
struct WirePhoto {
    #[serde(default, rename = "UID")]
    uid: String,
    #[serde(default, rename = "Title")]
    title: String,
    // Upstream renamed Description to Caption.
    #[serde(default, rename = "Caption")]
    description: String,
    #[serde(default, rename = "TakenAt")]
    taken_at: String,
    #[serde(default, rename = "Type")]
    kind: String,
    #[serde(default, rename = "Width")]
    width: u32,
    #[serde(default, rename = "Height")]
    height: u32,
    #[serde(default, rename = "Favorite")]
    favorite: bool,
    #[serde(default, rename = "Private")]
    private: bool,
    #[serde(default, rename = "Hash")]
    hash: String,
    #[serde(default, rename = "FileName")]
    file_name: String,
    #[serde(default, rename = "Files", deserialize_with = "null_as_default")]
    files: Vec<WireFile>,
    #[serde(default, rename = "Labels", deserialize_with = "null_as_default")]
    labels: Vec<WirePhotoLabel>,
}

/// Go marshals a nil slice as `null` (unmerged search results carry
/// `"Files":null`), which `default` alone doesn't cover.
fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize, Default)]
struct WireFile {
    #[serde(default, rename = "Hash")]
    hash: String,
    #[serde(default, rename = "Name")]
    name: String,
    #[serde(default, rename = "Primary")]
    primary: bool,
    #[serde(default, rename = "Width")]
    width: u32,
    #[serde(default, rename = "Height")]
    height: u32,
}

#[derive(Deserialize, Default)]
struct WirePhotoLabel {
    #[serde(default, rename = "LabelID")]
    label_id: i64,
    #[serde(default, rename = "Label")]
    label: WireLabel,
}

#[derive(Deserialize, Default)]
struct WireLabel {
    #[serde(default, rename = "Name")]
    name: String,
}

#[derive(Deserialize, Default)]
struct WireAlbum {
    #[serde(default, rename = "UID")]
    uid: String,
    #[serde(default, rename = "Title")]
    title: String,
    #[serde(default, rename = "PhotoCount")]
    photo_count: u32,
    #[serde(default, rename = "Favorite")]
    favorite: bool,
}

impl WirePhoto {
    fn primary_file(&self) -> Option<&WireFile> {
        self.files.iter().find(|f| f.primary).or_else(|| self.files.first())
    }
}

fn write_photo(src: &WirePhoto, mut dest: photoprism_v1::photo::Builder) {
    dest.set_uid(&src.uid);
    dest.set_title(&src.title);
    dest.set_description(&src.description);
    dest.set_taken_at(parse_rfc3339_millis(&src.taken_at));
    dest.set_type(&src.kind);
    dest.set_favorite(src.favorite);
    dest.set_private(src.private);
    let (hash, file_name, width, height) = match src.primary_file() {
        Some(f) if src.hash.is_empty() => (f.hash.clone(), f.name.clone(), f.width, f.height),
        _ => (src.hash.clone(), src.file_name.clone(), src.width, src.height),
    };
    dest.set_hash(&hash);
    dest.set_file_name(&file_name);
    dest.set_width(width);
    dest.set_height(height);
    let mut labels = dest.init_labels(src.labels.len() as u32);
    for (i, l) in src.labels.iter().enumerate() {
        let mut out = labels.reborrow().get(i as u32);
        out.set_id(l.label_id);
        out.set_name(&l.label.name);
    }
}

impl photoprism_v1::Server for PhotoprismBridge {
    fn search_photos(
        &mut self,
        params: photoprism_v1::SearchPhotosParams,
        mut results: photoprism_v1::SearchPhotosResults,
    ) -> Promise<(), capnp::Error> {
        let req = pry!(pry!(params.get()).get_req());
        let query = pry!(pry!(req.get_query()).to_str()).to_string();
        let count = match req.get_count() {
            0 => DEFAULT_COUNT,
            n => n.min(HARD_COUNT_CAP),
        };
        let offset = req.get_offset();
        let order = pry!(pry!(req.get_order()).to_str()).to_string();
        let album = pry!(pry!(req.get_album_uid()).to_str()).to_string();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let url = search_photos_url(&query, count, offset, &order, &album);
            let photos: Vec<WirePhoto> = inner.get_json(&url, "search").await?;
            let mut out = results.get().init_photos(photos.len() as u32);
            for (i, p) in photos.iter().enumerate() {
                write_photo(p, out.reborrow().get(i as u32));
            }
            Ok(())
        })
    }

    fn get_photo(
        &mut self,
        params: photoprism_v1::GetPhotoParams,
        mut results: photoprism_v1::GetPhotoResults,
    ) -> Promise<(), capnp::Error> {
        let uid = pry!(pry!(pry!(params.get()).get_uid()).to_str()).to_string();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let photo: WirePhoto =
                inner.get_json(&format!("/api/v1/photos/{}", urlencode(&uid)), "get").await?;
            write_photo(&photo, results.get().init_photo());
            Ok(())
        })
    }

    fn get_thumbnail(
        &mut self,
        params: photoprism_v1::GetThumbnailParams,
        mut results: photoprism_v1::GetThumbnailResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let hash = pry!(pry!(p.get_hash()).to_str()).to_string();
        let size = match pry!(pry!(p.get_size()).to_str()) {
            "" => DEFAULT_THUMB.to_string(),
            s => s.to_string(),
        };
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let (preview, _) = inner.tokens().await?;
            let (data, content_type) = inner
                .get_bytes(
                    &format!(
                        "/api/v1/t/{}/{}/{}",
                        urlencode(&hash),
                        urlencode(&preview),
                        urlencode(&size)
                    ),
                    "thumbnail",
                )
                .await?;
            let mut blob = results.get().init_blob();
            blob.set_mime_type(&content_type);
            blob.set_data(&data);
            Ok(())
        })
    }

    fn download(
        &mut self,
        params: photoprism_v1::DownloadParams,
        mut results: photoprism_v1::DownloadResults,
    ) -> Promise<(), capnp::Error> {
        let hash = pry!(pry!(pry!(params.get()).get_hash()).to_str()).to_string();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let (_, download) = inner.tokens().await?;
            let (data, content_type) = inner
                .get_bytes(
                    &format!("/api/v1/dl/{}?t={}", urlencode(&hash), urlencode(&download)),
                    "download",
                )
                .await?;
            let mut blob = results.get().init_blob();
            blob.set_mime_type(&content_type);
            blob.set_data(&data);
            Ok(())
        })
    }

    fn search_albums(
        &mut self,
        params: photoprism_v1::SearchAlbumsParams,
        mut results: photoprism_v1::SearchAlbumsResults,
    ) -> Promise<(), capnp::Error> {
        let p = pry!(params.get());
        let query = pry!(pry!(p.get_query()).to_str()).to_string();
        let count = match p.get_count() {
            0 => DEFAULT_COUNT,
            n => n.min(HARD_COUNT_CAP),
        };
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let mut url = format!("/api/v1/albums?count={count}&type=album");
            if !query.is_empty() {
                url.push_str(&format!("&q={}", urlencode(&query)));
            }
            let albums: Vec<WireAlbum> = inner.get_json(&url, "albums").await?;
            let mut out = results.get().init_albums(albums.len() as u32);
            for (i, a) in albums.iter().enumerate() {
                let mut dest = out.reborrow().get(i as u32);
                dest.set_uid(&a.uid);
                dest.set_title(&a.title);
                dest.set_photo_count(a.photo_count);
                dest.set_favorite(a.favorite);
            }
            Ok(())
        })
    }

    fn upload_photo(
        &mut self,
        params: photoprism_v1::UploadPhotoParams,
        _results: photoprism_v1::UploadPhotoResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let blob = pry!(req.get_blob());
        let file_name = pry!(pry!(blob.get_file_name()).to_str()).to_string();
        let data = pry!(blob.get_data()).to_vec();
        let album_uid = pry!(pry!(req.get_album_uid()).to_str()).to_string();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let name = sanitize_file_name(&file_name)
                .ok_or_else(|| capnp::Error::failed("photoprism upload: bad file name".into()))?;
            if data.is_empty() {
                return Err(capnp::Error::failed("photoprism upload: empty data".into()));
            }
            // Unique per-upload subdir, so concurrent uploads can't
            // collide and the import scope is exactly this file.
            let subdir = format!(
                "darude-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            let dir = inner.import_dir.join(&subdir);
            std::fs::create_dir_all(&dir)
                .map_err(|e| capnp::Error::failed(format!("photoprism upload mkdir: {e}")))?;
            std::fs::write(dir.join(&name), &data)
                .map_err(|e| capnp::Error::failed(format!("photoprism upload write: {e}")))?;
            // Move (not copy) out of the import dir; albums filed at
            // import time. Indexing may finish after this returns.
            let mut albums: Vec<String> = Vec::new();
            if !album_uid.is_empty() {
                albums.push(album_uid);
            }
            inner
                .http
                .post(format!("{}/api/v1/import/{subdir}", inner.base))
                .json(&serde_json::json!({ "move": true, "albums": albums }))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("photoprism import: {e}")))?;
            Ok(())
        })
    }

    fn update_photo(
        &mut self,
        params: photoprism_v1::UpdatePhotoParams,
        mut results: photoprism_v1::UpdatePhotoResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let req = pry!(pry!(params.get()).get_req());
        let uid = pry!(pry!(req.get_uid()).to_str()).to_string();
        let title = pry!(pry!(req.get_title()).to_str()).to_string();
        let description = pry!(pry!(req.get_description()).to_str()).to_string();
        let favorite = req.get_favorite();
        let private = req.get_private();
        let mask_reader = pry!(req.get_update_mask());
        let mut mask = Vec::with_capacity(mask_reader.len() as usize);
        for i in 0..mask_reader.len() {
            mask.push(pry!(pry!(mask_reader.get(i)).to_str()).to_string());
        }
        let inner = self.inner.clone();
        Promise::from_future(async move {
            // The *Src fields mark the text as user-entered; without them
            // PhotoPrism treats it as generated and replaces it.
            let mut body = serde_json::Map::new();
            if mask.iter().any(|s| s == "title") {
                body.insert("Title".into(), title.into());
                body.insert("TitleSrc".into(), "manual".into());
            }
            if mask.iter().any(|s| s == "description") {
                body.insert("Caption".into(), description.into());
                body.insert("CaptionSrc".into(), "manual".into());
            }
            if mask.iter().any(|s| s == "favorite") {
                body.insert("Favorite".into(), favorite.into());
            }
            if mask.iter().any(|s| s == "private") {
                body.insert("Private".into(), private.into());
            }
            let photo: WirePhoto = inner
                .http
                .put(format!("{}/api/v1/photos/{}", inner.base, urlencode(&uid)))
                .json(&serde_json::Value::Object(body))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("photoprism update: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("photoprism update parse: {e}")))?;
            write_photo(&photo, results.get().init_photo());
            Ok(())
        })
    }

    fn add_label(
        &mut self,
        params: photoprism_v1::AddLabelParams,
        mut results: photoprism_v1::AddLabelResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let uid = pry!(pry!(p.get_uid()).to_str()).to_string();
        let label = pry!(pry!(p.get_label()).to_str()).to_string();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let photo: WirePhoto = inner
                .http
                .post(format!("{}/api/v1/photos/{}/label", inner.base, urlencode(&uid)))
                // Priority/uncertainty values photoprism's own UI sends
                // for a manually attached label.
                .json(&serde_json::json!({
                    "Name": label, "Priority": 10, "Uncertainty": 0
                }))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("photoprism addLabel: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("photoprism addLabel parse: {e}")))?;
            write_photo(&photo, results.get().init_photo());
            Ok(())
        })
    }

    fn remove_label(
        &mut self,
        params: photoprism_v1::RemoveLabelParams,
        mut results: photoprism_v1::RemoveLabelResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let p = pry!(params.get());
        let uid = pry!(pry!(p.get_uid()).to_str()).to_string();
        let label_id = p.get_label_id();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let photo: WirePhoto = inner
                .http
                .delete(format!(
                    "{}/api/v1/photos/{}/label/{label_id}",
                    inner.base,
                    urlencode(&uid)
                ))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("photoprism removeLabel: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("photoprism removeLabel parse: {e}")))?;
            write_photo(&photo, results.get().init_photo());
            Ok(())
        })
    }

    fn create_album(
        &mut self,
        params: photoprism_v1::CreateAlbumParams,
        mut results: photoprism_v1::CreateAlbumResults,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let title = pry!(pry!(pry!(params.get()).get_title()).to_str()).to_string();
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let album: WireAlbum = inner
                .http
                .post(format!("{}/api/v1/albums", inner.base))
                .json(&serde_json::json!({ "Title": title, "Favorite": false }))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("photoprism createAlbum: {e}")))?
                .json()
                .await
                .map_err(|e| capnp::Error::failed(format!("photoprism createAlbum parse: {e}")))?;
            let mut out = results.get().init_album();
            out.set_uid(&album.uid);
            out.set_title(&album.title);
            out.set_photo_count(album.photo_count);
            out.set_favorite(album.favorite);
            Ok(())
        })
    }

    fn add_to_album(
        &mut self,
        params: photoprism_v1::AddToAlbumParams,
        _results: photoprism_v1::AddToAlbumResults,
    ) -> Promise<(), capnp::Error> {
        self.album_selection(params, true)
    }

    fn remove_from_album(
        &mut self,
        params: photoprism_v1::RemoveFromAlbumParams,
        _results: photoprism_v1::RemoveFromAlbumResults,
    ) -> Promise<(), capnp::Error> {
        self.album_selection(params, false)
    }
}

// add/remove photos share the selection body; only the method differs.
trait AlbumSelectionParams {
    fn read(self) -> Result<(String, Vec<String>), capnp::Error>;
}

macro_rules! impl_selection {
    ($t:ty) => {
        impl AlbumSelectionParams for $t {
            fn read(self) -> Result<(String, Vec<String>), capnp::Error> {
                let p = self.get()?;
                let album = p.get_album_uid()?.to_str()?.to_string();
                let uids_reader = p.get_photo_uids()?;
                let mut uids = Vec::with_capacity(uids_reader.len() as usize);
                for i in 0..uids_reader.len() {
                    uids.push(uids_reader.get(i)?.to_str()?.to_string());
                }
                Ok((album, uids))
            }
        }
    };
}
impl_selection!(photoprism_v1::AddToAlbumParams);
impl_selection!(photoprism_v1::RemoveFromAlbumParams);

impl PhotoprismBridge {
    fn album_selection<P: AlbumSelectionParams>(
        &self,
        params: P,
        add: bool,
    ) -> Promise<(), capnp::Error> {
        if let Some(e) = self.deny_if_readonly() {
            return Promise::err(e);
        }
        let (album, uids) = match params.read() {
            Ok(v) => v,
            Err(e) => return Promise::err(e),
        };
        let inner = self.inner.clone();
        Promise::from_future(async move {
            let url = format!("{}/api/v1/albums/{}/photos", inner.base, urlencode(&album));
            let body = serde_json::json!({ "Photos": uids });
            let req = if add { inner.http.post(&url) } else { inner.http.delete(&url) };
            req.json(&body)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|e| capnp::Error::failed(format!("photoprism album photos: {e}")))?;
            Ok(())
        })
    }
}

// --- helpers ----------------------------------------------------------

fn search_photos_url(query: &str, count: u32, offset: u32, order: &str, album: &str) -> String {
    let mut url = format!("/api/v1/photos?count={count}");
    if offset > 0 {
        url.push_str(&format!("&offset={offset}"));
    }
    if !query.is_empty() {
        url.push_str(&format!("&q={}", urlencode(query)));
    }
    if !order.is_empty() {
        url.push_str(&format!("&order={}", urlencode(order)));
    }
    if !album.is_empty() {
        url.push_str(&format!("&s={}", urlencode(album)));
    }
    url
}

/// Bare file name or nothing: rejects path separators, dotfiles, and
/// names that could escape the per-upload import subdir.
fn sanitize_file_name(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > 255 {
        return None;
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return None;
    }
    if name.starts_with('.') {
        return None;
    }
    Some(name.to_string())
}

/// "2023-07-14T10:30:00Z" -> unix millis (UTC, no sub-second).
fn parse_rfc3339_millis(s: &str) -> i64 {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return 0;
    }
    let parse = |start: usize, end: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[start..end]).ok()?.parse().ok()
    };
    let year = parse(0, 4).unwrap_or(0);
    let month = parse(5, 7).unwrap_or(0);
    let day = parse(8, 10).unwrap_or(0);
    let hour = parse(11, 13).unwrap_or(0);
    let min = parse(14, 16).unwrap_or(0);
    let sec = parse(17, 19).unwrap_or(0);
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400;
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86400 + hour * 3600 + min * 60 + sec) * 1000
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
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
        let inner = Rc::new(Inner::new()?);
        let factory: darude_runtime::sessions::SessionFactory =
            Rc::new(move |ctx: SessionContext| {
                let inner = inner.clone();
                Box::pin(async move {
                    // Mutating methods require an explicit `write`
                    // right; "owner" (the supervisor's owner-session
                    // grant) implies write.
                    let can_write = rights::allow_write(&ctx.rights);
                    let bridge = PhotoprismBridge { inner: inner.clone(), can_write };
                    let cap: photoprism_v1::Client = capnp_rpc::new_client(bridge);
                    Ok(SessionProvides::new().add_with_schema(
                        "photoprism.v1",
                        cap.into_client_hook(),
                        <photoprism_v1::Client as capnp::traits::HasTypeId>::TYPE_ID,
                        PHOTOPRISM_V1_SCHEMA.to_vec(),
                    ))
                })
            });
        tracing::info!("photoprism-bridge: ready");
        serve_sessions(factory).await.map_err(|e| anyhow!("serve_sessions: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Minimal HTTP/1.1 stub: answers every request with the body
    /// registered for its method+path (ignoring the query string) and
    /// records "METHOD path?query BODY" for assertions.
    struct MockServer {
        addr: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    fn spawn_mock(routes: Vec<(&'static str, &'static str, &'static str)>) -> MockServer {
        let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::task::spawn_local(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let routes = routes.clone();
                let log = log.clone();
                tokio::task::spawn_local(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    // Read until the full head + content-length body is in.
                    let (head_end, body_len) = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                            let len = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            break (pos + 4, len);
                        }
                    };
                    while buf.len() < head_end + body_len {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let request_line = head.lines().next().unwrap_or("").to_string();
                    let mut parts = request_line.split(' ');
                    let method = parts.next().unwrap_or("");
                    let target = parts.next().unwrap_or("");
                    let path = target.split('?').next().unwrap_or("");
                    let body =
                        String::from_utf8_lossy(&buf[head_end..head_end + body_len]).to_string();
                    log.lock().unwrap().push(format!("{method} {target} {body}"));
                    let resp_body = routes
                        .iter()
                        .find(|(m, p, _)| *m == method && *p == path)
                        .map(|(_, _, b)| *b)
                        .unwrap_or("{}");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        MockServer { addr, requests }
    }

    fn bridge_against(
        base: &str,
        import_dir: &std::path::Path,
        can_write: bool,
    ) -> photoprism_v1::Client {
        let inner = Rc::new(Inner {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base: base.to_string(),
            import_dir: import_dir.to_path_buf(),
            tokens: RefCell::new(None),
        });
        capnp_rpc::new_client(PhotoprismBridge { inner, can_write })
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, fut)
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("pp-bridge-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn search_marshalls_query_and_results() {
        block_on(async {
            let mock = spawn_mock(vec![(
                "GET",
                "/api/v1/photos",
                r#"[{"UID":"pqbcd1","Title":"Beach","TakenAt":"2024-06-01T12:00:00Z",
                    "Type":"image","Width":4000,"Height":3000,"Hash":"abc123",
                    "FileName":"2024/06/IMG_1.jpg","Favorite":true,
                    "Caption":"Low tide","Files":null}]"#,
            )]);
            let client = bridge_against(&mock.addr, &tmpdir("search"), false);
            let mut req = client.search_photos_request();
            {
                let mut r = req.get().init_req();
                r.set_query("label:beach");
                r.set_count(5);
            }
            let resp = req.send().promise.await.unwrap();
            let photos = resp.get().unwrap().get_photos().unwrap();
            assert_eq!(photos.len(), 1);
            let p = photos.get(0);
            assert_eq!(p.get_uid().unwrap().to_str().unwrap(), "pqbcd1");
            assert_eq!(p.get_title().unwrap().to_str().unwrap(), "Beach");
            assert_eq!(p.get_description().unwrap().to_str().unwrap(), "Low tide");
            assert_eq!(p.get_hash().unwrap().to_str().unwrap(), "abc123");
            assert!(p.get_favorite());
            assert_eq!(p.get_width(), 4000);
            // TakenAt mapped to millis.
            assert_eq!(p.get_taken_at(), 1717243200000);
            let reqs = mock.requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(
                reqs[0].starts_with("GET /api/v1/photos?count=5&q=label%3Abeach"),
                "{}",
                reqs[0]
            );
        });
    }

    #[test]
    fn get_photo_resolves_primary_file_hash() {
        block_on(async {
            // entity.Photo shape: hash lives in Files, not top level.
            let mock = spawn_mock(vec![(
                "GET",
                "/api/v1/photos/pqxyz9",
                r#"{"UID":"pqxyz9","Title":"Cat","TakenAt":"2024-01-01T00:00:00Z",
                    "Files":[{"Hash":"second","Primary":false,"Name":"b.jpg"},
                             {"Hash":"prim01","Primary":true,"Name":"a.jpg","Width":100,"Height":50}],
                    "Labels":[{"LabelID":7,"Label":{"Name":"cat"}}]}"#,
            )]);
            let client = bridge_against(&mock.addr, &tmpdir("get"), false);
            let mut req = client.get_photo_request();
            req.get().set_uid("pqxyz9");
            let resp = req.send().promise.await.unwrap();
            let r = resp.get().unwrap();
            let p = r.get_photo().unwrap();
            assert_eq!(p.get_hash().unwrap().to_str().unwrap(), "prim01");
            assert_eq!(p.get_file_name().unwrap().to_str().unwrap(), "a.jpg");
            assert_eq!(p.get_width(), 100);
            let labels = p.get_labels().unwrap();
            assert_eq!(labels.len(), 1);
            assert_eq!(labels.get(0).get_id(), 7);
            assert_eq!(labels.get(0).get_name().unwrap().to_str().unwrap(), "cat");
        });
    }

    #[test]
    fn readonly_cap_denies_writes() {
        block_on(async {
            let mock = spawn_mock(vec![]);
            let client = bridge_against(&mock.addr, &tmpdir("ro"), false);
            let mut req = client.create_album_request();
            req.get().set_title("Trip");
            let err = match req.send().promise.await {
                Ok(_) => panic!("write through a read-only cap should fail"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("read-only cap"), "{err}");
            // Never reached the REST API.
            assert!(mock.requests.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn upload_writes_import_dir_and_triggers_import() {
        block_on(async {
            let mock = spawn_mock(vec![]);
            let import = tmpdir("upload");
            let client = bridge_against(&mock.addr, &import, true);
            let mut req = client.upload_photo_request();
            {
                let mut r = req.get().init_req();
                {
                    let mut blob = r.reborrow().init_blob();
                    blob.set_file_name("IMG_42.jpg");
                    blob.set_mime_type("image/jpeg");
                    blob.set_data(b"jpegbytes");
                }
                r.set_album_uid("aqalbum1");
            }
            req.send().promise.await.unwrap();
            let reqs = mock.requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            // POST /api/v1/import/<subdir> with move+albums; the file
            // landed in that same subdir before the call.
            let line = &reqs[0];
            assert!(line.starts_with("POST /api/v1/import/darude-"), "{line}");
            assert!(line.contains("\"move\":true"), "{line}");
            assert!(line.contains("aqalbum1"), "{line}");
            let subdir = line.split(' ').nth(1).unwrap().strip_prefix("/api/v1/import/").unwrap();
            let on_disk = import.join(subdir).join("IMG_42.jpg");
            assert_eq!(std::fs::read(&on_disk).unwrap(), b"jpegbytes");
        });
    }

    #[test]
    fn upload_rejects_path_escapes() {
        for bad in ["../evil.jpg", "a/b.jpg", ".hidden", ""] {
            assert!(sanitize_file_name(bad).is_none(), "{bad:?} should be rejected");
        }
        assert_eq!(sanitize_file_name("IMG ok (1).jpg").as_deref(), Some("IMG ok (1).jpg"));
    }

    #[test]
    fn thumbnail_uses_config_tokens() {
        block_on(async {
            let mock = spawn_mock(vec![
                ("GET", "/api/v1/config", r#"{"previewToken":"pt1","downloadToken":"dt1"}"#),
                ("GET", "/api/v1/t/abc123/pt1/tile_500", r#"x"#),
            ]);
            let client = bridge_against(&mock.addr, &tmpdir("thumb"), false);
            let mut req = client.get_thumbnail_request();
            req.get().set_hash("abc123");
            req.get().set_size("");
            let resp = req.send().promise.await.unwrap();
            let r = resp.get().unwrap();
            let blob = r.get_blob().unwrap();
            assert_eq!(blob.get_data().unwrap(), b"x");
            let reqs = mock.requests.lock().unwrap();
            assert_eq!(reqs.len(), 2, "{reqs:?}");
            assert!(reqs[1].starts_with("GET /api/v1/t/abc123/pt1/tile_500"), "{}", reqs[1]);
        });
    }

    #[test]
    fn search_url_shape() {
        assert_eq!(
            search_photos_url("beach cat", 20, 40, "oldest", "aq1"),
            "/api/v1/photos?count=20&offset=40&q=beach%20cat&order=oldest&s=aq1"
        );
        assert_eq!(search_photos_url("", 20, 0, "", ""), "/api/v1/photos?count=20");
    }
}
