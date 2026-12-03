use crate::{connect, ota, provision};
use anyhow::{Context, Result, bail, ensure};
use async_compression::tokio::bufread::GzipDecoder;
use c2kit_common::{JobResult, valid_firmware_repo, valid_release};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{
    Request, StatusCode, Uri,
    body::{Bytes, Incoming},
    client::conn::http1,
    header,
};
use hyper_util::rt::TokioIo;
use openssl::{
    sha::sha256,
    ssl::{SslContextBuilder, SslMethod, SslVerifyMode, SslVersion},
};
use serde::{Deserialize, Serialize};
use std::{io, path::Path, process::Command, time::Duration};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
    time::timeout,
};
use tokio_util::io::StreamReader;

const RECEIPT: &str = "/config/firmware-receipt.json";

#[derive(Deserialize, Serialize)]
struct Receipt {
    id: i64,
    uuid: [u8; 16],
    device: [u8; 32],
}

fn asset_host(uri: &Uri) -> Result<&str> {
    let host = uri.host().context("Missing GitHub release hostname.")?;
    ensure!(
        uri.scheme_str() == Some("https")
            && uri.port_u16().is_none_or(|port| port == 443)
            && uri
                .authority()
                .is_some_and(|authority| !authority.as_str().contains('@'))
            && matches!(
                host,
                "github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
            ),
        "Unexpected host in the GitHub release download."
    );
    Ok(host)
}

async fn download(repo: &str, tag: &str) -> Result<Incoming> {
    let mut tls = SslContextBuilder::new(SslMethod::tls_client())?;
    tls.set_verify(SslVerifyMode::PEER);
    tls.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    tls.set_default_verify_paths()?;
    let tls = tls.build();
    let mut uri: Uri =
        format!("https://github.com/{repo}/releases/download/{tag}/sdcard.img.gz").parse()?;
    for _ in 0..5 {
        let host = asset_host(&uri)?;
        let stream = timeout(Duration::from_secs(15), connect(&tls, host, 443, host)).await??;
        let (mut client, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = Request::builder()
            .uri(
                uri.path_and_query()
                    .context("Missing release asset path.")?
                    .as_str(),
            )
            .header(header::HOST, host)
            .header(header::USER_AGENT, "c2kitc firmware updater")
            .body(Empty::<Bytes>::new())?;
        let response = timeout(Duration::from_secs(15), client.send_request(request)).await??;
        if response.status().is_redirection() {
            uri = response
                .headers()
                .get(header::LOCATION)
                .context("Missing GitHub redirect.")?
                .to_str()?
                .parse()
                .context("Invalid GitHub release redirect.")?;
            continue;
        }
        ensure!(
            response.status() == StatusCode::OK,
            "GitHub returned {} for the firmware asset.",
            response.status()
        );
        return Ok(response.into_body());
    }
    bail!("Too many redirects for the GitHub firmware asset.");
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
    repo: Option<&str>,
    tag: &str,
    image_bytes: u64,
    sha256: &str,
) -> Result<()> {
    let repo = repo
        .filter(|repo| valid_firmware_repo(repo))
        .context("No GitHub firmware repository is configured on the device.")?;
    ensure!(
        id > 0 && valid_release(tag, image_bytes, sha256),
        "Invalid firmware job."
    );
    provision::persistent_directory()?;
    let mut digest = [0; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&sha256[index * 2..index * 2 + 2], 16)?;
    }
    let body = download(repo, tag).await?;
    let reader = StreamReader::new(
        Limited::new(body, ota::MAX_IMAGE_BYTES as usize)
            .map_err(io::Error::other)
            .into_data_stream(),
    );
    let mut gzip = GzipDecoder::new(reader);
    gzip.multiple_members(true);
    ota::install_image(gzip, image_bytes, Some(digest), |uuid| {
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

#[cfg(test)]
mod tests {
    use super::asset_host;

    #[test]
    fn rejects_non_github_release_locations() {
        assert!(
            asset_host(
                &"https://release-assets.githubusercontent.com/a?token=x"
                    .parse()
                    .unwrap()
            )
            .is_ok()
        );
        assert!(
            asset_host(
                &"https://github.com/a/b/releases/download/v1/sdcard.img.gz"
                    .parse()
                    .unwrap()
            )
            .is_ok()
        );
        for url in [
            "https://github.com.example.net/a",
            "http://github.com/a",
            "https://github.com:8443/a",
            "https://127.0.0.1/a",
        ] {
            assert!(asset_host(&url.parse().unwrap()).is_err());
        }
    }
}
