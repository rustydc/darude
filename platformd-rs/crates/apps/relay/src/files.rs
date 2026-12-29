//! Browser sends use a single bounded JSON line followed by the raw file.
//! Stage outside SQLite so a slow sender never holds the write transaction.
use crate::{bad, denied, response, store, App, Error, Reply, Result};
use futures::{stream, StreamExt};
use http_body_util::{BodyExt, Either, StreamBody};
use hyper::{
    body::{Bytes, Frame, Incoming},
    StatusCode,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::Value;
use std::{
    fs::File,
    io::{self, Read, Seek},
    path::Path,
    rc::Rc,
};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

pub const MAX_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_METADATA: usize = 128 * 1024;
pub type Download = StreamBody<stream::LocalBoxStream<'static, io::Result<Frame<Bytes>>>>;

#[derive(Deserialize)]
pub struct Upload {
    name: String,
    // Small inline attachments from earlier clients and their offline outboxes.
    #[serde(default)]
    data: String,
    #[serde(skip)]
    staged: Option<File>,
}

pub struct IncomingFile {
    first: Bytes,
    rest: Incoming,
}

pub async fn split(mut body: Incoming) -> Result<(Value, IncomingFile)> {
    let mut header = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|_| bad("Incomplete upload"))?.into_data() else { continue };
        let end = data.iter().position(|&b| b == b'\n').unwrap_or(data.len());
        if header.len() + end > MAX_METADATA {
            return Err(bad("Upload metadata too large"));
        }
        header.extend_from_slice(&data[..end]);
        if end < data.len() {
            let value: Value =
                serde_json::from_slice(&header).map_err(|_| bad("Invalid upload"))?;
            if value["op"] != "send" {
                return Err(bad("Expected a message with a file"));
            }
            return Ok((value, IncomingFile { first: data.slice(end + 1..), rest: body }));
        }
    }
    Err(bad("Missing upload metadata"))
}

fn storage_error(_: io::Error) -> Error {
    Error(StatusCode::INSUFFICIENT_STORAGE, "Could not store attachment")
}

impl Upload {
    pub async fn stage(&mut self, dir: &Path, incoming: IncomingFile) -> Result<()> {
        if !self.data.is_empty() {
            return Err(bad("Expected one attachment"));
        }
        // Unlink immediately. Dropping the handle on disconnect, error or
        // process exit releases the file without leaving private drafts.
        let path = dir.join(format!(".upload-{}", Uuid::new_v4()));
        let file = File::create_new(&path).map_err(storage_error)?;
        std::fs::remove_file(path).map_err(storage_error)?;
        let mut writer =
            tokio::io::BufWriter::with_capacity(256 * 1024, tokio::fs::File::from_std(file));
        let IncomingFile { first, mut rest } = incoming;
        let mut size = first.len();
        writer.write_all(&first).await.map_err(storage_error)?;
        while let Some(frame) = rest.frame().await {
            let Ok(data) = frame.map_err(|_| bad("Incomplete upload"))?.into_data() else {
                continue;
            };
            size += data.len();
            if size > MAX_BYTES {
                return Err(Error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Files must be 100 MB or smaller",
                ));
            }
            writer.write_all(&data).await.map_err(storage_error)?;
        }
        writer.flush().await.map_err(storage_error)?;
        self.staged = Some(writer.into_inner().into_std().await);
        Ok(())
    }

    pub fn attach(self, db: &Connection, id: i64) -> Result<()> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let name = store::check_text(&self.name, 180)?;
        if name.is_empty() || name.contains(['/', '\\']) || name.chars().any(char::is_control) {
            return Err(bad("Choose a valid filename"));
        }
        if let Some(mut file) = self.staged {
            let size = file.metadata().map_err(storage_error)?.len() as usize;
            file.rewind().map_err(storage_error)?;
            insert(db, id, name, size, file)
        } else {
            let data = STANDARD.decode(self.data).map_err(|_| bad("Invalid attachment"))?;
            insert(db, id, name, data.len(), &data[..])
        }
    }
}

fn insert(db: &Connection, id: i64, name: &str, size: usize, mut reader: impl Read) -> Result<()> {
    if !(1..=MAX_BYTES).contains(&size) {
        return Err(bad("Choose a nonempty file up to 100 MB"));
    }
    let mut header = [0; 12];
    let data = &mut header[..size.min(12)];
    reader.read_exact(data).map_err(storage_error)?;
    let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(&[255, 216, 255]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF89a") || data.starts_with(b"GIF87a") {
        "image/gif"
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        "application/octet-stream"
    };
    db.execute(
        "INSERT INTO files VALUES(?,?,?,zeroblob(?))",
        params![id, name, mime, size as u32],
    )?;
    let mut dest = db.blob_open("main", "files", "data", id, false)?;
    let written = io::copy(&mut (&data[..]).chain(reader), &mut dest).map_err(storage_error)?;
    if written != size as u64 {
        return Err(bad("Incomplete upload"));
    }
    dest.close()?;
    Ok(())
}

pub struct Info {
    pub mime: String,
    pub name: String,
    pub size: usize,
}

pub fn info(db: &Connection, me: i64, id: i64) -> Result<Info> {
    store::message_room(db, me, id)?;
    db.query_row("SELECT mime,name,length(data) FROM files WHERE message=?", [id], |r| {
        Ok(Info { mime: r.get(0)?, name: r.get(1)?, size: r.get::<_, u32>(2)? as usize })
    })
    .optional()?
    .ok_or_else(denied)
}

pub fn read(db: &Connection, me: i64, id: i64, offset: usize, count: usize) -> Result<Vec<u8>> {
    store::message_room(db, me, id)?;
    let blob = db.blob_open("main", "files", "data", id, true)?;
    if offset >= blob.len() {
        return Err(bad("Invalid attachment offset"));
    }
    let mut data = vec![0; count.min(blob.len() - offset)];
    blob.read_at_exact(&mut data, offset)?;
    Ok(data)
}

pub fn download(app: Rc<App>, me: i64, id: i64) -> Result<Reply> {
    let Info { mime, size, .. } = info(&app.db.borrow(), me, id)?;
    let chunks = stream::try_unfold(0, move |offset| {
        let app = app.clone();
        async move {
            if offset == size {
                return Ok(None);
            }
            let bytes = read(&app.db.borrow(), me, id, offset, 256 * 1024)
                .map_err(|_| io::Error::other("Attachment unavailable"))?;
            let next = offset + bytes.len();
            Ok(Some((Frame::data(Bytes::from(bytes)), next)))
        }
    });
    let mut reply = response(StatusCode::OK, &mime, Bytes::new())
        .map(|_| Either::Right(StreamBody::new(chunks.boxed_local())));
    reply.headers_mut().insert("content-length", size.into());
    if !mime.starts_with("image/") {
        reply.headers_mut().insert("content-disposition", "attachment".parse().unwrap());
    }
    Ok(reply)
}
