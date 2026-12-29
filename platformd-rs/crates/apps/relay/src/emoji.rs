//! Workspace emoji live independently of conversations and their attachments.
//! Messages keep the plain :shortcode: for copying, search and API readers.
use crate::{bad, store, App, Error, Reply, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use hyper::StatusCode;
use image::{
    codecs::gif::{GifDecoder, GifEncoder, Repeat},
    AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageFormat, ImageReader, Limits,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::io::Cursor;

const UPLOAD_LIMIT: usize = 2 * 1024 * 1024;
const STORED_LIMIT: usize = 512 * 1024;
const SIZE: u32 = 128;
static DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub fn catalog(db: &Connection) -> Result<Value> {
    Ok(Value::Array(store::list(db, "SELECT id,name,creator FROM custom_emoji ORDER BY name", [])?))
}

pub fn image(db: &Connection, id: i64) -> Result<Reply> {
    let (mime, data): (String, Vec<u8>) = db
        .query_row("SELECT mime,data FROM custom_emoji WHERE id=?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?
        .ok_or(Error(StatusCode::NOT_FOUND, "Emoji unavailable"))?;
    Ok(crate::response(StatusCode::OK, &mime, data))
}

pub fn exists(db: &Connection, code: &str) -> Result<bool> {
    let Some(name) = code.strip_prefix(':').and_then(|s| s.strip_suffix(':')) else {
        return Ok(false);
    };
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM custom_emoji WHERE name=?)", [name], |r| {
        r.get(0)
    })?)
}

pub async fn add(app: &App, me: i64, body: &Value) -> Result<Value> {
    let name = body["name"].as_str().unwrap_or_default().trim().to_ascii_lowercase();
    if name.is_empty()
        || name.len() > 30
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(bad("Use 1–30 letters, numbers, hyphens or underscores"));
    }
    let data = body["data"].as_str().ok_or_else(|| bad("Choose an image"))?;
    if data.len() > UPLOAD_LIMIT.div_ceil(3) * 4 {
        return Err(bad("Choose an image up to 2 MB"));
    }
    // Keep decoding off the main loop and bound concurrent image allocations.
    let permit = DECODERS
        .try_acquire()
        .map_err(|_| Error(StatusCode::TOO_MANY_REQUESTS, "Please retry in a moment"))?;
    let data = data.to_owned();
    let (mime, bytes) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        normalize(&data)
    })
    .await
    .map_err(|_| bad("Could not process that image"))??;
    let db = app.db.borrow();
    if db.query_row("SELECT count(*) FROM custom_emoji", [], |r| r.get::<_, i64>(0))? >= 256 {
        return Err(bad("This workspace has reached the 256 emoji limit"));
    }
    if db.execute(
        "INSERT INTO custom_emoji(name,creator,mime,data) VALUES(?,?,?,?)
        ON CONFLICT(name) DO NOTHING",
        params![name, me, mime, bytes],
    )? == 0
    {
        return Err(Error(StatusCode::CONFLICT, "That emoji name is already taken"));
    }
    Ok(json!({"id": db.last_insert_rowid(), "name": name, "creator": me}))
}

pub fn remove(db: &mut Connection, me: i64, owner: bool, id: i64) -> Result<()> {
    let tx = db.transaction()?;
    let name: String = tx
        .query_row(
            "DELETE FROM custom_emoji WHERE id=? AND (creator=? OR ?) RETURNING name",
            params![id, me, owner],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error(
            StatusCode::FORBIDDEN,
            "Only the uploader or workspace owner can remove this emoji",
        ))?;
    tx.execute("DELETE FROM reactions WHERE emoji=?", [format!(":{name}:")])?;
    tx.commit()?;
    Ok(())
}

fn shrink(img: DynamicImage) -> DynamicImage {
    if img.width().max(img.height()) <= SIZE {
        img
    } else {
        img.thumbnail(SIZE, SIZE)
    }
}

// Re-encode every accepted image. No original file metadata or active content
// is served, and all frames of an animation are checked before publication.
fn normalize(data: &str) -> Result<(&'static str, Vec<u8>)> {
    let invalid = |_| bad("Choose a valid PNG, JPEG, WebP or GIF");
    let raw = STANDARD.decode(data).map_err(|_| bad("Invalid image data"))?;
    if raw.len() > UPLOAD_LIMIT {
        return Err(bad("Choose an image up to 2 MB"));
    }
    let format = image::guess_format(&raw).map_err(invalid)?;
    let mut out = Vec::new();
    let mut limits = Limits::default();
    limits.max_alloc = Some(32 << 20);
    if format == ImageFormat::Gif {
        limits.max_image_width = Some(256);
        limits.max_image_height = Some(256);
        let mut decoder = GifDecoder::new(Cursor::new(raw)).map_err(invalid)?;
        decoder.set_limits(limits).map_err(|_| bad("GIFs can be up to 256 × 256 pixels"))?;
        let mut encoder = GifEncoder::new_with_speed(&mut out, 20);
        encoder.set_repeat(Repeat::Infinite).map_err(invalid)?;
        for (i, frame) in decoder.into_frames().enumerate() {
            if i >= 100 {
                return Err(bad("Choose a GIF with up to 100 frames"));
            }
            let frame = frame.map_err(invalid)?;
            let delay = frame.delay();
            let pixels = shrink(DynamicImage::ImageRgba8(frame.into_buffer())).into_rgba8();
            encoder.encode_frame(Frame::from_parts(pixels, 0, 0, delay)).map_err(invalid)?;
        }
        drop(encoder);
        if out.is_empty() || out.len() > STORED_LIMIT {
            return Err(bad("Choose a smaller or shorter GIF"));
        }
        return Ok(("image/gif", out));
    }
    if !matches!(format, ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP) {
        return Err(bad("Choose a PNG, JPEG, WebP or GIF"));
    }
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    let mut reader = ImageReader::with_format(Cursor::new(raw), format);
    reader.limits(limits);
    let mut decoder =
        reader.into_decoder().map_err(|_| bad("Choose a valid image up to 2048 × 2048 pixels"))?;
    let orientation = decoder.orientation().map_err(invalid)?;
    let mut img = shrink(DynamicImage::from_decoder(decoder).map_err(invalid)?);
    img.apply_orientation(orientation);
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).map_err(invalid)?;
    Ok(("image/png", out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, RgbImage, Rgba, RgbaImage};

    #[test]
    fn preserves_animation_and_rejects_excessive_frames() {
        fn gif(frames: usize) -> String {
            let mut data = Vec::new();
            let mut encoder = GifEncoder::new(&mut data);
            for i in 0..frames {
                let pixels = RgbaImage::from_pixel(3, 2, Rgba([i as u8, 0, 0, 255]));
                encoder
                    .encode_frame(Frame::from_parts(
                        pixels,
                        0,
                        0,
                        Delay::from_numer_denom_ms(150, 1),
                    ))
                    .unwrap();
            }
            drop(encoder);
            STANDARD.encode(data)
        }
        let (mime, data) = normalize(&gif(2)).unwrap();
        assert_eq!(mime, "image/gif");
        let frames =
            GifDecoder::new(Cursor::new(data)).unwrap().into_frames().collect_frames().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].delay(), Delay::from_numer_denom_ms(150, 1));
        assert!(normalize(&gif(101)).is_err());
    }

    #[test]
    fn static_images_keep_proportions_and_drop_trailing_bytes() {
        for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::WebP] {
            let mut data = Vec::new();
            RgbImage::new(320, 160).write_to(&mut Cursor::new(&mut data), format).unwrap();
            data.extend_from_slice(b"private metadata");
            let (mime, png) = normalize(&STANDARD.encode(data)).unwrap();
            assert_eq!(mime, "image/png");
            let image = image::load_from_memory(&png).unwrap();
            assert_eq!((image.width(), image.height()), (128, 64));
            assert!(!png.ends_with(b"private metadata"));
        }
        let mut data = Vec::new();
        RgbImage::new(2049, 1).write_to(&mut Cursor::new(&mut data), ImageFormat::Png).unwrap();
        assert!(normalize(&STANDARD.encode(data)).is_err());
    }
}
