//! Link cards are message data. Only the sender can initiate a fetch, and
//! readers get an authorized, local thumbnail, never the upstream image URL.
use crate::{bad, denied, store, App, Mode, Reply, Result, User};
use html5gum::{DefaultEmitter, Token, Tokenizer};
use hyper::StatusCode;
use image::{ImageFormat, ImageReader, Limits};
use regex::Regex;
use reqwest::{header, Client, Proxy};
use rusqlite::{params, Connection, OptionalExtension};
use std::{env, io::Cursor, rc::Rc, sync::LazyLock, time::Duration};
use tokio::sync::Semaphore;
use url::{Host, Url};

const HTML_LIMIT: usize = 256 * 1024;
const IMAGE_LIMIT: usize = 2 * 1024 * 1024;
static FETCHES: Semaphore = Semaphore::const_new(4);

pub fn client(mode: &Mode) -> Option<Client> {
    // The bridge resolves DNS and checks addresses and grants at connect time.
    // No implicit system proxy settings, NO_PROXY exceptions or direct fallback.
    let key = match mode {
        Mode::Grain => "HTTPS_PROXY",
        Mode::Standalone { .. } => "RELAY_PREVIEW_PROXY",
    };
    let proxy = Url::parse(&env::var(key).ok()?).ok()?;
    if matches!(mode, Mode::Grain)
        && (proxy.scheme() != "http" || proxy.host_str() != Some("127.0.0.1"))
    {
        return None;
    }
    builder(proxy)?.build().ok()
}

fn builder(proxy: Url) -> Option<reqwest::ClientBuilder> {
    Some(
        Client::builder()
            .no_proxy()
            .proxy(Proxy::https(proxy).ok()?)
            .https_only(true)
            .pool_max_idle_per_host(0)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("Relay-LinkPreview/1.0")
            .timeout(Duration::from_secs(6)),
    )
}

fn eligible(url: &Url) -> bool {
    let Some(Host::Domain(host)) = url.host() else { return false };
    let host = host.trim_end_matches('.');
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.as_str().len() <= 2048
        && host.contains('.')
        && ![".localhost", ".local", ".internal", ".home.arpa", ".onion"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

pub fn first(body: &str) -> Option<Url> {
    static LINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)(?:^|[\s(\[])(https://[^\s<>"'`\\]+)"#).unwrap());
    // Skip inline/fenced code and <https://...> (explicit opt-out).
    body.split('`').step_by(2).flat_map(|part| LINK.captures_iter(part)).find_map(|captures| {
        let mut raw = captures[1].trim_end_matches(['.', ',', '!', '?', ';', ':', ']']);
        if raw.ends_with(')') && raw.matches(')').count() > raw.matches('(').count() {
            raw = raw.strip_suffix(')').unwrap();
        }
        Url::parse(raw).ok().filter(eligible)
    })
}

async fn fetch(client: &Client, mut url: Url, image: bool) -> Option<(Url, Vec<u8>)> {
    for _ in 0..=3 {
        if !eligible(&url) {
            return None;
        }
        url.set_fragment(None);
        let mut response = client.get(url.clone()).send().await.ok()?;
        if response.status().is_redirection() {
            url = url.join(response.headers().get(header::LOCATION)?.to_str().ok()?).ok()?;
            continue;
        }
        let mime = response
            .headers()
            .get(header::CONTENT_TYPE)?
            .to_str()
            .ok()?
            .split(';')
            .next()?
            .trim()
            .to_ascii_lowercase();
        let limit = match (image, mime.as_str()) {
            (false, "text/html" | "application/xhtml+xml") => HTML_LIMIT,
            (true, "image/jpeg" | "image/png" | "image/gif" | "image/webp") => IMAGE_LIMIT,
            _ => return None,
        };
        if !response.status().is_success()
            || (image && response.content_length().is_some_and(|n| n > limit as u64))
        {
            return None;
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if data.len() + chunk.len() > limit {
                if image {
                    return None;
                }
                data.extend_from_slice(&chunk[..limit - data.len()]);
                break;
            }
            data.extend_from_slice(&chunk);
        }
        return Some((url, data));
    }
    None
}

#[derive(Default)]
struct Card {
    title: String,
    description: String,
    image: Option<Url>,
    thumbnail: Option<Vec<u8>>,
}

fn clean(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect()
}

fn metadata(base: &Url, html: &[u8]) -> Option<Card> {
    let mut emitter = DefaultEmitter::default();
    emitter.naively_switch_states(true);
    let mut page = Card::default();
    let mut in_title = false;
    let mut title = String::new();
    for token in Tokenizer::new_with_emitter(html, emitter).flatten() {
        match token {
            Token::EndTag(tag) if &*tag.name == b"head" => break,
            Token::EndTag(tag) if &*tag.name == b"title" => in_title = false,
            Token::String(s) if in_title => title.push_str(&String::from_utf8_lossy(&s)),
            Token::StartTag(tag) => match &tag.name[..] {
                b"body" => break,
                b"title" => in_title = true,
                b"meta" => {
                    let attr =
                        |key: &[u8]| tag.attributes.get(key).map(|s| String::from_utf8_lossy(s));
                    let Some(key) = attr(b"property").or_else(|| attr(b"name")) else { continue };
                    let Some(value) = attr(b"content") else { continue };
                    match key.to_ascii_lowercase().as_str() {
                        "og:title" | "twitter:title" if page.title.is_empty() => {
                            page.title = clean(&value, 160)
                        }
                        "description" | "twitter:description" | "og:description"
                            if page.description.is_empty() =>
                        {
                            page.description = clean(&value, 320)
                        }
                        "og:image" | "og:image:url" | "twitter:image" | "twitter:image:src"
                            if page.image.is_none() =>
                        {
                            page.image = base.join(value.trim()).ok().filter(eligible)
                        }
                        _ => {}
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    if page.title.is_empty() {
        page.title = clean(&title, 160);
    }
    if page.title.is_empty() && page.description.is_empty() && page.image.is_none() {
        return None;
    }
    if page.title.is_empty() {
        page.title = base.host_str()?.to_owned();
    }
    Some(page)
}

fn thumbnail(data: Vec<u8>) -> Option<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(48 << 20);
    reader.limits(limits);
    let image = reader.decode().ok()?.thumbnail(480, 270).into_rgb8();
    let mut jpeg = Vec::new();
    image.write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg).ok()?;
    (jpeg.len() <= 128 * 1024).then_some(jpeg)
}

async fn load(client: &Client, url: Url) -> Option<Card> {
    let (base, html) = fetch(client, url, false).await?;
    let mut card = tokio::task::spawn_blocking(move || metadata(&base, &html)).await.ok()??;
    if let Some(image) = card.image.take() {
        if let Some((_, data)) = fetch(client, image, true).await {
            card.thumbnail =
                tokio::task::spawn_blocking(move || thumbnail(data)).await.ok().flatten();
        }
    }
    Some(card)
}

pub fn image(db: &Connection, me: i64, id: i64) -> Result<Reply> {
    let bytes: Vec<u8> = db
        .query_row(
            &format!(
                "SELECT lp.thumbnail FROM link_previews lp JOIN messages m ON m.id=lp.message
         JOIN conversations r ON r.id=m.room WHERE {} AND lp.id=?2 AND NOT m.deleted
         AND lp.thumbnail IS NOT NULL",
                store::VISIBLE
            ),
            [me, id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(denied)?;
    Ok(crate::response(StatusCode::OK, "image/jpeg", bytes))
}

pub fn posted(app: &Rc<App>, id: i64) {
    if app.previews.is_none() {
        return;
    }
    let Ok(Some(body)) = app
        .db
        .borrow()
        .query_row(
            "SELECT m.body FROM messages m JOIN conversations r ON r.id=m.room
         WHERE m.id=? AND r.public AND NOT m.deleted",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()
    else {
        return;
    };
    if let Some(url) = first(&body) {
        let _ = start(app, id, url);
    }
}

pub async fn manage(
    app: &Rc<App>,
    user: User,
    id: i64,
    remove: bool,
    expected: Option<&str>,
) -> Result<()> {
    if !user.edit {
        return Err(denied());
    }
    let body: String = {
        let db = app.db.borrow();
        crate::channels::active(&db, store::message_room(&db, user.id, id)?)?;
        db.query_row(
            "SELECT body FROM messages WHERE id=? AND author=? AND NOT deleted",
            [id, user.id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(denied)?
    };
    if remove {
        app.db.borrow().execute("DELETE FROM link_previews WHERE message=?", [id])?;
        app.update();
        return Ok(());
    }
    let url = first(&body).ok_or_else(|| bad("No eligible HTTPS link"))?;
    if expected != Some(url.as_str()) {
        return Err(bad("The link has changed. Check the message and try again."));
    }
    start(app, id, url)?.await.map_err(|_| bad("Preview failed"))?
}

// Allocate a ticket before yielding. Editing or removing the message or card
// invalidates the ticket, even if the URL later changes back to the same one.
fn start(app: &Rc<App>, id: i64, url: Url) -> Result<tokio::task::JoinHandle<Result<()>>> {
    let client = app.previews.clone().ok_or_else(|| bad("Link previews are disabled"))?;
    let permit = FETCHES.try_acquire().map_err(|_| bad("Previews are busy. Try again shortly."))?;
    let ticket = app.db.borrow().query_row(
        "INSERT OR REPLACE INTO link_previews(message) VALUES (?) RETURNING id",
        [id],
        |r| r.get::<_, i64>(0),
    )?;
    let app = app.clone();
    Ok(tokio::task::spawn_local(async move {
        let _permit = permit;
        let result = tokio::time::timeout(Duration::from_secs(10), load(&client, url)).await;
        let db = app.db.borrow();
        let Ok(Some(card)) = result else {
            db.execute("DELETE FROM link_previews WHERE id=?", [ticket])?;
            return Err(bad("No preview available. Check network access or try another link."));
        };
        if db.execute(
            "UPDATE link_previews SET title=?, description=?, thumbnail=? WHERE id=?",
            params![card.title, card.description, card.thumbnail, ticket],
        )? > 0
        {
            app.update();
        }
        Ok(())
    }))
}

#[cfg(test)]
mod tests;
