// Proof that an OCI archive is what it says it is.
//
// The platform caches unpacked images by the digest `index.json` names, and
// skopeo doesn't check that digest against the manifest it finds there. An
// archive could therefore claim another app's digest and leave its own
// files in that app's place. So: hash every blob, and refuse any archive
// this reader and skopeo's extractor might read differently.

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{BufReader, Read};
use std::path::Path;

const BLOCK: u64 = 512;

/// Check every blob in an image archive or layout directory, and that it
/// holds the image `digest` (`sha256:…`).
pub fn verify(archive: &Path, digest: &str) -> Result<()> {
    if archive.is_dir() {
        return verify_layout(archive, digest);
    }
    let mut tar = BufReader::with_capacity(1 << 20, std::fs::File::open(archive)?);
    let mut seen = HashSet::new();
    let mut header = [0u8; BLOCK as usize];
    loop {
        tar.read_exact(&mut header).context("the image archive is cut short")?;
        if header.iter().all(|b| *b == 0) {
            break;
        }
        let (name, size, is_dir) = entry(&header)?;
        ensure!(seen.insert(name.clone()), "the image archive has {name:?} twice");
        let mut data = (&mut tar).take(size);
        let mut hash = Sha256::new();
        let read = std::io::copy(&mut data, &mut hash)?;
        ensure!(read == size, "the image archive is cut short");
        let pad = (BLOCK - size % BLOCK) % BLOCK;
        std::io::copy(&mut (&mut tar).take(pad), &mut std::io::sink())?;
        match name.strip_prefix("blobs/sha256/") {
            _ if is_dir => ensure!(
                size == 0 && matches!(name.as_str(), "" | "." | "blobs" | "blobs/sha256"),
                "unexpected directory {name:?} in the image archive"
            ),
            Some(claimed) => ensure!(
                format!("{:x}", hash.finalize()) == claimed,
                "the image archive's contents don't match their digests"
            ),
            None => ensure!(
                matches!(
                    name.as_str(),
                    "oci-layout" | "index.json" | "manifest.json" | "repositories"
                ),
                "unexpected file {name:?} in the image archive"
            ),
        }
    }
    let image = digest.strip_prefix("sha256:").unwrap_or_default();
    ensure!(
        !image.is_empty() && seen.contains(&format!("blobs/sha256/{image}")),
        "the image archive doesn't contain the image it names"
    );
    Ok(())
}

fn verify_layout(dir: &Path, digest: &str) -> Result<()> {
    let mut found = false;
    for blob in std::fs::read_dir(dir.join("blobs/sha256")).context("read the image's blobs")? {
        let blob = blob?;
        ensure!(blob.file_type()?.is_file(), "unexpected entry among the image's blobs");
        let mut hash = Sha256::new();
        std::io::copy(&mut std::fs::File::open(blob.path())?, &mut hash)?;
        let actual = format!("{:x}", hash.finalize());
        ensure!(
            blob.file_name().to_str() == Some(actual.as_str()),
            "the image's contents don't match their digests"
        );
        found |= digest.strip_prefix("sha256:") == Some(actual.as_str());
    }
    ensure!(found, "the package doesn't contain the image it names");
    Ok(())
}

/// A header's name, size and whether it is a directory. Only the plainest
/// form is taken: no links, and none of the extensions that rename an entry.
fn entry(h: &[u8; BLOCK as usize]) -> Result<(String, u64, bool)> {
    let text = |r: std::ops::Range<usize>| {
        let field = &h[r];
        let end = field.iter().position(|b| *b == 0).unwrap_or(field.len());
        std::str::from_utf8(&field[..end]).context("unreadable image archive")
    };
    let is_dir = match h[156] {
        b'0' | 0 => false,
        b'5' => true,
        _ => bail!("the image archive must be a plain tar of files (as `skopeo` or GNU tar write)"),
    };
    ensure!(h[345..500].iter().all(|b| *b == 0), "unsupported name in the image archive");
    let size =
        u64::from_str_radix(text(124..136)?.trim(), 8).context("unreadable image archive")?;
    let name = text(0..100)?;
    let name = name.strip_prefix("./").unwrap_or(name);
    // A trailing slash marks a directory in the oldest tars.
    ensure!(is_dir || !name.ends_with('/'), "unexpected {name:?} in the image archive");
    Ok((name.trim_end_matches('/').to_string(), size, is_dir))
}
