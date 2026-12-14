use super::{Dashboard, Reply, no_content};
use crate::{
    AppError, AppResult,
    store::{hex, with_store},
};
use anyhow::Context;
use c2kit_common::{FIRMWARE_TRANSFER_TIMEOUT, MAX_FIRMWARE_ZIP_BYTES};
use http_body_util::BodyExt;
use hyper::{HeaderMap, StatusCode, body::Incoming, header};
use openssl::sha::Sha256;
use std::path::PathBuf;
use tokio::{fs, io::AsyncWriteExt, time::timeout};

impl Dashboard {
    pub(super) async fn upload_firmware(
        &self,
        id: i64,
        token: String,
        headers: &HeaderMap,
        body: Incoming,
    ) -> AppResult<Reply> {
        let directory = with_store(self.store.clone(), {
            let token = token.clone();
            move |store| {
                let username = store.account(&token, "Sign in to manage firmware.")?;
                store.firmware_upload_dir(&username, id)
            }
        })
        .await?;
        if headers
            .get(header::CONTENT_TYPE)
            .is_none_or(|value| value != "application/zip")
        {
            return Err(AppError::Rejected(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Upload a firmware ZIP.",
            ));
        }
        let bytes = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
            .ok_or(AppError::Rejected(
                StatusCode::LENGTH_REQUIRED,
                "Missing ZIP size.",
            ))?;
        if bytes > MAX_FIRMWARE_ZIP_BYTES {
            return Err(AppError::Rejected(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Firmware ZIP is too large.",
            ));
        }
        let (archive, sha256) = timeout(
            FIRMWARE_TRANSFER_TIMEOUT,
            receive_firmware(directory, body, bytes),
        )
        .await
        .map_err(|_| {
            AppError::Rejected(StatusCode::REQUEST_TIMEOUT, "Firmware upload timed out.")
        })??;
        with_store(self.store.clone(), move |store| {
            let username = store.account(&token, "Sign in to manage firmware.")?;
            store.queue_firmware_upload(&username, id, archive, bytes, sha256)?;
            Ok(no_content())
        })
        .await
    }
}

async fn receive_firmware(
    directory: PathBuf,
    mut body: Incoming,
    bytes: u64,
) -> AppResult<(tempfile::NamedTempFile, String)> {
    let invalid = || AppError::Rejected(StatusCode::BAD_REQUEST, "Upload a complete firmware ZIP.");
    let magic = b"PK\x03\x04";
    if bytes < magic.len() as u64 {
        return Err(invalid());
    }
    fs::create_dir_all(&directory)
        .await
        .context("Create firmware upload directory.")?;
    let archive = tempfile::NamedTempFile::new_in(directory).context("Create firmware upload.")?;
    let mut file = fs::File::from_std(archive.reopen().context("Open firmware upload.")?);
    let mut sha = Sha256::new();
    let mut received = 0;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|_| invalid())?.into_data() else {
            continue;
        };
        let offset = received.min(magic.len() as u64) as usize;
        let count = data.len().min(magic.len() - offset);
        if data[..count] != magic[offset..offset + count] {
            return Err(invalid());
        }
        received += data.len() as u64;
        if received > bytes {
            return Err(invalid());
        }
        sha.update(&data);
        file.write_all(&data)
            .await
            .context("Write firmware upload.")?;
    }
    if received != bytes {
        return Err(invalid());
    }
    file.flush().await.context("Finish firmware upload.")?;
    Ok((archive, hex(&sha.finish())))
}
