//! Host evidence from deploy/darude-storage, bind-mounted read-only. A bare
//! environment flag or the presence of Btrfs alone doesn't prove encryption.
use anyhow::{ensure, Context, Result};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use darude_platformd_lib::{
    reqctx::{err, json, session_user},
    state::AppState,
};
use serde::{Deserialize, Serialize};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

#[derive(Deserialize, Serialize, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Unlock {
    Kms,
    Tpm2,
}

#[derive(Deserialize)]
struct HostStatus {
    device: u64,
    unlock: Unlock,
    boot_id: String,
}

fn verify(data: &Path, status: &Path) -> Result<Unlock> {
    let host: HostStatus = serde_json::from_slice(&fs::read(status)?)?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    ensure!(host.boot_id == boot.trim(), "storage check is from another boot");
    ensure!(data.is_dir() && fs::metadata(data)?.dev() == host.device, "wrong storage device");
    Ok(host.unlock)
}

/// Call before opening the database, including on a first boot.
pub fn check(data: &Path) -> Result<Option<Unlock>> {
    std::env::var_os("DARUDE_STORAGE_STATUS")
        .map(|path| {
            verify(data, Path::new(&path))
                .context("required encrypted data mount could not be verified")
        })
        .transpose()
}

pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(user) = session_user(&state, &headers) else {
        return err(StatusCode::UNAUTHORIZED, "not logged in");
    };
    if !user.is_admin {
        return err(StatusCode::FORBIDDEN, "admin only");
    }
    let (mount, unlock) = match check(&state.data_dir) {
        Ok(Some(unlock)) => ("luks2", Some(unlock)),
        Ok(None) => ("unmanaged", None),
        Err(_) => ("failed", None),
    };
    json(
        StatusCode::OK,
        serde_json::json!({
            "mount": mount, "unlock": unlock, "backup": "age"
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_must_match_this_boot_and_data_filesystem() {
        let data = std::env::temp_dir();
        let path = data.join(format!("storage-{}.json", uuid::Uuid::new_v4()));
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        let dev = data.metadata().unwrap().dev();
        let write = |device: u64, boot_id: &str, unlock: &str| {
            fs::write(
                &path,
                serde_json::json!({ "device":device, "boot_id":boot_id, "unlock":unlock })
                    .to_string(),
            )
            .unwrap();
        };
        assert!(verify(&data, &path).is_err());
        write(dev, boot.trim(), "kms");
        assert_eq!(verify(&data, &path).unwrap(), Unlock::Kms);
        write(dev, boot.trim(), "tpm2");
        assert_eq!(verify(&data, &path).unwrap(), Unlock::Tpm2);
        write(dev + 1, boot.trim(), "kms");
        assert!(verify(&data, &path).is_err());
        write(dev, "old", "kms");
        assert!(verify(&data, &path).is_err());
        write(dev, boot.trim(), "none");
        assert!(verify(&data, &path).is_err());
        fs::remove_file(path).unwrap();
    }
}
