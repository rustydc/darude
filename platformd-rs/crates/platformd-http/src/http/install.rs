//! Top-level launch surface on each grain's own origin. No changes to
//! proxied HTML, no root worker that would replace a grain's offline worker.
use super::*;
use darude_platformd_lib::snapshot::SnapshotEntry;
use image::{DynamicImage, ImageFormat, ImageReader, RgbaImage};
use resvg::{tiny_skia, usvg};
use std::io::Cursor;

pub(super) fn reserved(path: &str) -> bool {
    matches!(
        path,
        "/_darude/install"
            | "/_darude/manifest.webmanifest"
            | "/_darude/icon-192.png"
            | "/_darude/icon-512.png"
    )
}

// Rasterize the package's icon for both WebAPK and Android RemoteViews.
// Shell icons can be arbitrary package SVGs. Never resolve linked assets
// (including local files) or embedded images in the platform process.
fn rasterize(bytes: &[u8], svg: bool, size: u32) -> Option<Vec<u8>> {
    let image = if svg {
        let options = usvg::Options {
            image_href_resolver: usvg::ImageHrefResolver {
                resolve_data: Box::new(|_, _, _| None),
                resolve_string: Box::new(|_, _| None),
            },
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(std::str::from_utf8(bytes).ok()?, &options).ok()?;
        let mut pixels = tiny_skia::Pixmap::new(size, size)?;
        let (w, h) = (tree.size().width(), tree.size().height());
        let scale = size as f32 / w.max(h);
        let transform = tiny_skia::Transform::from_row(
            scale,
            0.,
            0.,
            scale,
            (size as f32 - w * scale) / 2.,
            (size as f32 - h * scale) / 2.,
        );
        resvg::render(&tree, transform, &mut pixels.as_mut());
        if pixels.pixels().iter().all(|p| p.alpha() == 0) {
            return None;
        }
        return pixels.encode_png().ok();
    } else {
        let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4096);
        limits.max_image_height = Some(4096);
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        reader.decode().ok()?.resize(size, size, image::imageops::FilterType::Triangle)
    };
    let mut square = RgbaImage::new(size, size);
    image::imageops::overlay(
        &mut square,
        &image,
        i64::from((size - image.width()) / 2),
        i64::from((size - image.height()) / 2),
    );
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(square).write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

pub(super) fn icon(state: &AppState, package: &str, size: u32) -> Vec<u8> {
    let png = darude_platformd_lib::rpc::offer::read_manifest_for_package(&state.db, package)
        .ok()
        .and_then(|m| m.icon)
        .and_then(|rel| package_icon(state, package, &rel))
        .and_then(|(mime, data)| rasterize(&data, mime == "image/svg+xml", size));
    png.unwrap_or_else(|| if size == 512 { ICON_512.to_vec() } else { ICON_192.to_vec() })
}

pub(super) async fn serve(state: &AppState, grain: &SnapshotEntry, path: &str) -> Response {
    let (mime, body) = match path {
        "/_darude/install" => (
            CT_HTML,
            Body::from(
                include_str!("../shell/install.html").replace("{{name}}", &xml_escape(&grain.name)),
            ),
        ),
        "/_darude/manifest.webmanifest" => {
            // A grain's HTTPS origin remains stable across renames and updates.
            // Root also matches the identity of an existing start_url="./" app.
            let manifest = serde_json::json!({
                "id":"/", "start_url":"/", "scope":"/",
                "name":grain.name,"short_name":grain.name,"display":"standalone",
                "background_color":"#ffffff","theme_color":"#2557d6",
                "icons":[
                    {"src":"/_darude/icon-192.png","sizes":"192x192","type":"image/png"},
                    {"src":"/_darude/icon-512.png","sizes":"512x512","type":"image/png"}
                ]
            });
            (CT_MANIFEST, Body::from(manifest.to_string()))
        }
        "/_darude/icon-192.png" | "/_darude/icon-512.png" => {
            let Some(pkg) = instance_package(state, &grain.instance_id) else {
                return err(StatusCode::NOT_FOUND, "No such grain");
            };
            let size = if path.ends_with("512.png") { 512 } else { 192 };
            let st = state.clone();
            let Ok(bytes) = tokio::task::spawn_blocking(move || icon(&st, &pkg, size)).await else {
                return err(StatusCode::INTERNAL_SERVER_ERROR, "Cannot render the grain icon");
            };
            (CT_PNG, Body::from(bytes))
        }
        _ => return err(StatusCode::NOT_FOUND, "Not found"),
    };
    let policy = "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'";
    Response::builder()
        .header("content-type", mime)
        .header("cache-control", "private, no-store")
        .header("referrer-policy", "no-referrer")
        .header("content-security-policy", policy)
        .body(body)
        .unwrap()
}
