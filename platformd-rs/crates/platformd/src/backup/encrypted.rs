//! Binary age v1 wrapping around the existing gzip tar format. Never pass
//! credentials to tar, put them in a URL or serialize them into metadata.
use age::{secrecy::SecretString, x25519};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{FromRequest, Multipart, Request},
    http::StatusCode,
    response::Response,
};
use futures::TryStreamExt;
use serde::Deserialize;
use std::{
    fs::File,
    io::{self, BufReader, Seek},
    path::Path,
    process::{Command, Stdio},
};
use tokio::{io::AsyncWriteExt, sync::Semaphore};

use crate::reqctx::err;

// Bound memory for scrypt across concurrent requests. Fix the export cost
// so a faster host never creates a backup our restore limit rejects.
const LOG_N: u8 = 17;
const MAX_CREDENTIAL: usize = 4096;
static KDF: Semaphore = Semaphore::const_new(1);

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Destination {
    Recipient(String),
    Passphrase(String),
}

pub(super) async fn prepare(body: axum::body::Body) -> Result<age::Encryptor, Response> {
    let invalid = || {
        err(
            StatusCode::BAD_REQUEST,
            "Use an age1 public key or a passphrase of at least 12 characters.",
        )
    };
    let bytes = axum::body::to_bytes(body, MAX_CREDENTIAL).await.map_err(|_| invalid())?;
    let dest: Destination = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    // Derive the file key before taking a maintenance hold.
    let make = |recipient: &dyn age::Recipient| {
        age::Encryptor::with_recipients(std::iter::once(recipient))
    };
    match dest {
        Destination::Recipient(key) => {
            let recipient = key.trim().parse::<x25519::Recipient>().map_err(|_| invalid())?;
            make(&recipient).map_err(|_| invalid())
        }
        Destination::Passphrase(secret) if secret.trim().chars().count() >= 12 => {
            let permit = KDF.acquire().await.expect("static semaphore");
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let mut recipient = age::scrypt::Recipient::new(secret.into());
                recipient.set_work_factor(LOG_N);
                make(&recipient)
            })
            .await
            .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "backup worker failed"))?
            .map_err(|_| invalid())
        }
        _ => Err(invalid()),
    }
}

pub(super) fn pack(mut tar: Command, dest: &Path, encryptor: age::Encryptor) -> Result<()> {
    let file = File::create_new(dest)?;
    let mut encrypted = encryptor.wrap_output(file)?;
    let mut child = tar.stdout(Stdio::piped()).spawn()?;
    let result = io::copy(&mut child.stdout.take().unwrap(), &mut encrypted);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "tar exited {status}");
    encrypted.finish()?;
    Ok(())
}

enum Credential {
    Identity(x25519::Identity),
    Passphrase(SecretString),
}

impl Credential {
    fn decrypt(self, file: File) -> Result<impl io::Read> {
        let encrypted = age::Decryptor::new_buffered(BufReader::new(file))?;
        let identity: Box<dyn age::Identity> = match self {
            Self::Identity(key) => Box::new(key),
            Self::Passphrase(secret) => {
                let mut id = age::scrypt::Identity::new(secret);
                id.set_max_work_factor(18);
                Box::new(id)
            }
        };
        Ok(encrypted.decrypt(std::iter::once(identity.as_ref()))?)
    }
}

// Multipart credentials precede the file. Only the file part reaches the
// anonymous scratch file. Legacy raw .tgz uploads don't carry credentials.
async fn receive(req: Request, file: File) -> Result<(Option<Credential>, File)> {
    let mut out = tokio::fs::File::from_std(file);
    let content_type =
        req.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
    let credential = if content_type.starts_with("multipart/") {
        let mut parts = Multipart::from_request(req, &()).await?;
        let mut field = parts.next_field().await?.context("missing credential")?;
        let mut bytes = Vec::new();
        while let Some(chunk) = field.chunk().await? {
            ensure!(bytes.len() + chunk.len() <= MAX_CREDENTIAL, "credential too long");
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8(bytes)?;
        let credential = match field.name() {
            Some("passphrase") if !text.is_empty() => Credential::Passphrase(text.into()),
            Some("identity") => {
                Credential::Identity(text.trim().parse().map_err(anyhow::Error::msg)?)
            }
            _ => anyhow::bail!("invalid credential"),
        };
        drop(field);
        let mut archive = parts.next_field().await?.context("missing backup")?;
        ensure!(archive.name() == Some("backup"), "missing backup");
        while let Some(chunk) = archive.chunk().await? {
            out.write_all(&chunk).await?;
        }
        drop(archive);
        ensure!(parts.next_field().await?.is_none(), "unexpected part");
        Some(credential)
    } else {
        let mut stream = req.into_body().into_data_stream();
        while let Some(chunk) = stream.try_next().await? {
            out.write_all(&chunk).await?;
        }
        None
    };
    out.flush().await?;
    let mut file = out.into_std().await;
    file.rewind()?;
    Ok((credential, file))
}

fn extract(reader: &mut dyn io::Read, scratch: &Path) -> Result<()> {
    let mut child = Command::new("tar")
        .args(["--no-same-owner", "-xzf", "-", "-C"])
        .arg(scratch)
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // Always read through the authenticated final chunk. Even a complete
    // tar tree is discarded if age reports truncation or trailing bytes.
    let result = io::copy(reader, &mut child.stdin.take().unwrap());
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "invalid archive");
    Ok(())
}

pub(super) async fn unpack(req: Request, parent: &Path) -> Result<tempfile::TempDir, Response> {
    let invalid =
        || err(StatusCode::BAD_REQUEST, "Check the backup file and its passphrase or secret key.");
    let file = tempfile::tempfile_in(parent)
        .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "could not create restore file"))?;
    let (credential, file) = receive(req, file).await.map_err(|_| invalid())?;
    let permit = if matches!(credential, Some(Credential::Passphrase(_))) {
        Some(KDF.acquire().await.expect("static semaphore"))
    } else {
        None
    };
    let scratch =
        tempfile::Builder::new().prefix("restore-tmp-").tempdir_in(parent).map_err(|_| {
            err(StatusCode::INTERNAL_SERVER_ERROR, "could not create restore directory")
        })?;
    tokio::task::spawn_blocking(move || -> Result<_> {
        let mut reader: Box<dyn io::Read> = match credential {
            Some(key) => Box::new(key.decrypt(file)?),
            None => Box::new(file),
        };
        drop(permit);
        extract(&mut reader, scratch.path())?;
        Ok(scratch)
    })
    .await
    .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "restore worker failed"))?
    .map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use age::secrecy::ExposeSecret;
    use axum::body::Body;

    #[tokio::test]
    async fn no_plaintext_or_ambiguous_destination() {
        for value in [
            "{}",
            r#"{"passphrase":"short"}"#,
            r#"{"recipient":"invalid"}"#,
            r#"{"passphrase":"very long secret", "recipient":"age1"}"#,
        ] {
            assert_eq!(
                prepare(Body::from(value)).await.err().unwrap().status(),
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[tokio::test]
    async fn passphrase_export_round_trip() {
        use std::io::{Read, Write};
        let phrase = "generated test passphrase";
        let request = serde_json::json!({"passphrase": phrase});
        let encryptor = prepare(Body::from(request.to_string())).await.unwrap();
        let file = tempfile::tempfile().unwrap();
        let mut output = encryptor.wrap_output(file).unwrap();
        output.write_all(b"private state").unwrap();
        let mut file = output.finish().unwrap();
        file.rewind().unwrap();
        let mut reader = Credential::Passphrase(phrase.to_owned().into()).decrypt(file).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"private state");
    }

    #[tokio::test]
    async fn encrypted_tar_requires_key_and_complete_stream() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("state");
        std::fs::create_dir(&src).unwrap();
        let content: Vec<u8> = (0..180_000).map(|_| rand::random()).collect();
        std::fs::write(src.join("record"), &content).unwrap();
        let id = x25519::Identity::generate();
        let key = id.to_string();
        let request = serde_json::json!({"recipient":id.to_public().to_string()});
        let encryptor = prepare(Body::from(request.to_string())).await.unwrap();
        let mut tar = Command::new("tar");
        tar.args(["-czf", "-", "-C"]).arg(tmp.path()).arg("state");
        let archive = tmp.path().join("out.age");
        pack(tar, &archive, encryptor).unwrap();
        let mut bytes = std::fs::read(&archive).unwrap();
        assert!(bytes.starts_with(b"age-encryption.org/v1"));
        let restore = |archive: &[u8], secret: &str| {
            let mut body = format!("--b\r\nContent-Disposition: form-data; name=\"identity\"\r\n\r\n{secret}\r\n--b\r\nContent-Disposition: form-data; name=\"backup\"; filename=\"a.age\"\r\n\r\n").into_bytes();
            body.extend_from_slice(archive);
            body.extend_from_slice(b"\r\n--b--\r\n");
            let req = Request::builder()
                .header("content-type", "multipart/form-data; boundary=b")
                .body(Body::from(body))
                .unwrap();
            unpack(req, tmp.path())
        };
        let result = restore(&bytes, key.expose_secret()).await.unwrap();
        assert_eq!(std::fs::read(result.path().join("state/record")).unwrap(), content);
        let wrong = x25519::Identity::generate().to_string();
        assert!(restore(&bytes, wrong.expose_secret()).await.is_err());
        assert!(restore(&bytes[..bytes.len() - 1], key.expose_secret()).await.is_err());
        *bytes.last_mut().unwrap() ^= 1;
        assert!(restore(&bytes, key.expose_secret()).await.is_err());
        assert_eq!(std::fs::read(src.join("record")).unwrap(), content);
    }
}
