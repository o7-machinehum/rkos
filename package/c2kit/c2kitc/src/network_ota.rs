use crate::{ota, provision};
use anyhow::{Context, Result, ensure};
use c2kit_common::{JobResult, valid_token};
use openssl::sha::sha256;
use serde::{Deserialize, Serialize};
use std::{path::Path, process::Command};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, SeekFrom},
};

const RECEIPT: &str = "/config/firmware-receipt.json";

#[derive(Deserialize, Serialize)]
struct Receipt {
    id: i64,
    uuid: [u8; 16],
    device: [u8; 32],
}

pub async fn boot_result(device_key: &str) -> Option<JobResult> {
    let receipt: Receipt = serde_json::from_slice(&fs::read(RECEIPT).await.ok()?).ok()?;
    if receipt.device != sha256(device_key.as_bytes()) {
        return None;
    }
    let mut root = fs::File::open("/dev/mmcblk0p1").await.ok()?;
    root.seek(SeekFrom::Start(ota::EXT4_UUID_OFFSET))
        .await
        .ok()?;
    let mut uuid = [0; 16];
    root.read_exact(&mut uuid).await.ok()?;
    (uuid == receipt.uuid).then(|| JobResult {
        id: receipt.id,
        success: true,
        detail: "Booted the verified firmware image.".into(),
    })
}

pub async fn install(
    id: i64,
    device_key: &str,
    reader: impl AsyncRead + Unpin,
    sha256: &str,
) -> Result<()> {
    ensure!(id > 0 && valid_token(sha256.as_bytes()), "Invalid firmware job.");
    provision::persistent_directory()?;
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&sha256[index * 2..index * 2 + 2], 16)?;
    }
    ota::install_zip(reader, Some(digest), |uuid| {
        provision::replace_file(
            Path::new(RECEIPT),
            &serde_json::to_vec(&Receipt {
                id,
                uuid,
                device: openssl::sha::sha256(device_key.as_bytes()),
            })?,
        )
    })
    .await
    .map_err(|(_, error)| error)?;
    Command::new("/sbin/reboot")
        .spawn()
        .context("Reboot into the verified image.")?;
    Ok(())
}
