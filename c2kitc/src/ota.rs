use anyhow::{Context, Result, ensure};
use async_zip::base::read1::{ZipOptions, seek::ZipArchiveReader};
use c2kit_common::{FIRMWARE_TRANSFER_TIMEOUT, MAX_FIRMWARE_ZIP_BYTES};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Bytes, body::Incoming, header,
    server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use openssl::sha::Sha256;
use std::{convert::Infallible, io, mem::MaybeUninit, os::fd::AsRawFd, path::Path, process::Command, time::Duration};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, SeekFrom},
    net::TcpSocket,
    sync::Mutex,
    time::{sleep, timeout},
};
use tokio_util::{compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt}, io::StreamReader};

const ADDRESS: &str = "192.168.77.1:8080";
const CAMERA_ORIGIN: &str = "http://192.168.77.1";
const DISK: &str = "/dev/mmcblk0";
const UPDATE_FILE: &str = "/boot/sdcard.img";
const SECTOR: u64 = 512;
const SPL_OFFSET: u64 = 32 * 1024;
const ROOT_START: u64 = 48 * 1024 * 1024 / SECTOR;
const ROOT_SECTORS: u64 = 512 * 1024 * 1024 / SECTOR;
const MAX_IMAGE_BYTES: u64 = (ROOT_START + ROOT_SECTORS) * SECTOR;
const ARCHIVE_DIRECTORY: &str = "/boot";
pub const EXT4_UUID_OFFSET: u64 = 1024 + 104;
const DISK_SIGNATURE: [u8; 4] = 0x4f544134u32.to_le_bytes();
const UPDATE_MAGIC: &[u8; 8] = b"RKLOTA01";
static UPLOAD_LOCK: Mutex<()> = Mutex::const_new(());

const DASHBOARD: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Rookit Labs Software Update</title>
<link rel="stylesheet" href="/style.css">
<h1>Rookit Labs Software Update</h1>
<nav><a href="/setup">Device setup</a> · <a href="/models">Models</a></nav>
<form id="upload">
  <div id="local-image">
    <label for="image">Select a firmware ZIP</label>
    <input id="image" type="file" accept=".zip" required>
  </div>
  <p id="dashboard-image" hidden></p>
  <button>Install update</button>
</form>
<p id="status" role="status"></p>
<script src="/dashboard-link.js"></script>
<script>
const form = document.querySelector('#upload');
const button = form.querySelector('button');
const status = document.querySelector('#status');
const file = document.querySelector('#image');
let dashboardImage;
const updated = connectDashboard('update', (image, origin) => {
  if (!(image instanceof File) || !image.size || !/\.zip$/i.test(image.name)) return;
  dashboardImage = image;
  const message = document.querySelector('#dashboard-image');
  message.textContent = `Install ${image.name} selected at ${origin}?`;
  message.hidden = false;
  document.querySelector('#local-image').hidden = true;
  file.required = false;
});
form.addEventListener('submit', async (event) => {
  event.preventDefault();
  button.disabled = true;
  status.textContent = 'Uploading firmware ZIP…';
  try {
    const image = dashboardImage ?? file.files[0];
    if (!/\.zip$/i.test(image.name)) {
      status.textContent = 'Choose a firmware ZIP.';
      button.disabled = false;
      return;
    }
    const response = await fetch('/update', {
      method: 'POST',
      headers: {'Content-Type': 'application/zip'},
      body: image,
    });
    status.textContent = await response.text();
    button.disabled = response.ok;
    if (response.ok && dashboardImage) updated();
  } catch {
    status.textContent = 'The upload connection closed.';
    button.disabled = false;
  }
});
</script>
</html>"#;

async fn sysfs_number(path: &str) -> Result<u64> {
    Ok(fs::read_to_string(path).await?.trim().parse()?)
}

async fn check_capacity(length: u64) -> Result<u64> {
    let sectors = length / SECTOR;
    ensure!(
        length.is_multiple_of(SECTOR)
            && sectors > ROOT_START + 3
            && sectors <= ROOT_START + ROOT_SECTORS,
        "Invalid update image size."
    );
    let disk = sysfs_number("/sys/class/block/mmcblk0/size").await?;
    let start = sysfs_number("/sys/class/block/mmcblk0p1/start").await?;
    let size = sysfs_number("/sys/class/block/mmcblk0p1/size").await?;
    ensure!(
        start == ROOT_START && size == ROOT_SECTORS,
        "The card does not have the OTA partition layout."
    );
    ensure!(
        disk > start + size + sectors,
        "The SD card has insufficient space after the root partition."
    );
    Ok(disk)
}

async fn check_nor_boot() -> Result<()> {
    let boot_args = fs::read_to_string("/proc/cmdline").await?;
    ensure!(
        boot_args
            .split_whitespace()
            .any(|arg| arg == "rkl.ota=sdcard"),
        "Boot from the updated SPI NOR bootloader before applying an SD update."
    );
    Ok(())
}

fn validate_mbr(mbr: &[u8; 512]) -> Result<()> {
    let part = &mbr[446..462];
    ensure!(
        mbr[440..444] == DISK_SIGNATURE
            && mbr[510..] == [0x55, 0xaa]
            && part[4] == 0x83
            && part[8..12] == (ROOT_START as u32).to_le_bytes()
            && part[12..16] == (ROOT_SECTORS as u32).to_le_bytes()
            && mbr[462..510].iter().all(|byte| *byte == 0),
        "Invalid SD partition table."
    );
    Ok(())
}

async fn stage_image(
    disk: &mut File,
    mut reader: impl AsyncRead + Unpin,
    offset: u64,
    length: u64,
) -> Result<[u8; 32]> {
    let mut mbr = [0; 512];
    reader.read_exact(&mut mbr).await?;
    validate_mbr(&mbr).context("Upload is not a Rookit Labs sdcard.img")?;

    let mut hash = Sha256::new();
    hash.update(&mbr);
    disk.seek(SeekFrom::Start(offset)).await?;
    disk.write_all(&mbr).await?;
    let mut buffer = vec![0; 64 * 1024];
    let mut remaining = length - SECTOR;
    while remaining != 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        reader.read_exact(&mut buffer[..count]).await?;
        hash.update(&buffer[..count]);
        disk.write_all(&buffer[..count]).await?;
        remaining -= count as u64;
    }
    ensure!(
        reader.read(&mut buffer[..1]).await? == 0,
        "The unpacked image exceeds its declared size."
    );
    disk.sync_all().await?;
    Ok(hash.finish())
}

async fn publish_update(
    disk: &mut File,
    offset: u64,
    length: u64,
    marker_offset: u64,
    digest: [u8; 32],
    before_pending: impl FnOnce([u8; 16]) -> Result<()>,
) -> Result<()> {
    // Discard clean cached staging pages before reading back the update.
    unsafe {
        libc::posix_fadvise(
            disk.as_raw_fd(),
            offset as libc::off_t,
            length as libc::off_t,
            libc::POSIX_FADV_DONTNEED,
        );
    }
    disk.seek(SeekFrom::Start(offset + SPL_OFFSET)).await?;
    let mut signature = [0; 4];
    disk.read_exact(&mut signature).await?;
    ensure!(
        signature == *b"RKNS",
        "The image has no Rockchip SPL at 32 KiB."
    );

    disk.seek(SeekFrom::Start(offset + ROOT_START * SECTOR + 1024 + 56))
        .await?;
    let mut magic = [0; 2];
    disk.read_exact(&mut magic).await?;
    ensure!(
        magic == [0x53, 0xef],
        "The image has no ext4 root filesystem."
    );

    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut remaining = length;
    disk.seek(SeekFrom::Start(offset)).await?;
    while remaining != 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        disk.read_exact(&mut buffer[..count]).await?;
        hash.update(&buffer[..count]);
        remaining -= count as u64;
    }
    ensure!(hash.finish() == digest, "SD staging verification failed.");

    let mut uuid = [0; 16];
    disk.seek(SeekFrom::Start(
        offset + ROOT_START * SECTOR + EXT4_UUID_OFFSET,
    ))
    .await?;
    disk.read_exact(&mut uuid).await?;
    before_pending(uuid)?;

    // board/luckfox/pico/rkl_ota.c reads this record after reboot.
    let mut marker = [0; 512];
    marker[..8].copy_from_slice(UPDATE_MAGIC);
    marker[8..12].copy_from_slice(&((length / SECTOR) as u32).to_le_bytes());
    marker[12..44].copy_from_slice(&digest);
    disk.seek(SeekFrom::Start(marker_offset)).await?;
    disk.write_all(&marker).await?;
    disk.sync_all().await?;
    Ok(())
}

fn response(status: StatusCode, mime: &'static str, message: String) -> Response<Full<Bytes>> {
    let mut reply = Response::new(Full::new(Bytes::from(message)));
    *reply.status_mut() = status;
    reply
        .headers_mut()
        .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
    reply
}

async fn handle(request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let (status, message) = match (request.method(), request.uri().path()) {
        (&Method::GET, "/") => {
            return Ok(response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                DASHBOARD.into(),
            ));
        }
        (&Method::GET, "/setup") => {
            return Ok(response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                include_str!("setup.html").into(),
            ));
        }
        (&Method::GET, "/password") => {
            return Ok(response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                include_str!("password.html").into(),
            ));
        }
        (&Method::GET, "/style.css") => {
            return Ok(response(
                StatusCode::OK,
                "text/css; charset=utf-8",
                include_str!("style.css").into(),
            ));
        }
        (&Method::GET, "/dashboard-link.js") => {
            return Ok(response(
                StatusCode::OK,
                "text/javascript; charset=utf-8",
                include_str!("dashboard-link.js").into(),
            ));
        }
        (&Method::GET, "/models") => {
            return Ok(response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                include_str!("models.html").into(),
            ));
        }
        (&Method::GET, path @ ("/models/status" | "/models/preview")) if local_host(&request) => {
            let preview = path == "/models/preview";
            if preview
                && !request
                    .headers()
                    .get(header::ORIGIN)
                    .is_some_and(|origin| origin == CAMERA_ORIGIN)
            {
                return Ok(response(
                    StatusCode::FORBIDDEN,
                    "text/plain",
                    "Open the camera dashboard for model images.".into(),
                ));
            }
            let (report, frame) = if preview {
                crate::vision::preview().await
            } else {
                (crate::vision::report().await, None)
            };
            let labels = fs::read_to_string(crate::vision::LABELS)
                .await
                .unwrap_or_default();
            let json = serde_json::json!({
                "report": report,
                "labels": labels.lines().collect::<Vec<_>>(),
                "frame": frame.as_deref().map(openssl::base64::encode_block),
            });
            let mut reply = response(StatusCode::OK, "application/json", json.to_string());
            reply.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            if preview {
                reply.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_ORIGIN,
                    header::HeaderValue::from_static(CAMERA_ORIGIN),
                );
            }
            return Ok(reply);
        }
        (&Method::POST, "/models/settings") => match configure_vision(request).await {
            Ok(()) => (StatusCode::OK, "Model settings saved.".into()),
            Err((status, error)) => (status, error.to_string()),
        },
        (&Method::POST, "/setup") => match provision_device(request).await {
            Ok(()) => (
                StatusCode::OK,
                "Settings saved. The device will check in when it can reach c2kitd.".into(),
            ),
            Err((status, error)) => (status, error.to_string()),
        },
        (&Method::POST, "/password") => match change_root_password(request).await {
            Ok(()) => (StatusCode::OK, "Root password updated.".into()),
            Err((status, error)) => (status, error.to_string()),
        },
        (&Method::POST, "/update") => match upload(request).await {
            Ok(()) => {
                tokio::spawn(async {
                    sleep(Duration::from_secs(2)).await;
                    if let Err(error) = Command::new("/sbin/reboot").spawn() {
                        eprintln!("c2kitc OTA: reboot: {error}");
                    }
                });
                (
                    StatusCode::ACCEPTED,
                    "Image received. The device is rebooting.".into(),
                )
            }
            Err((status, error)) => (status, error.to_string()),
        },
        _ => (StatusCode::NOT_FOUND, "Not found.".into()),
    };
    Ok(response(status, "text/plain; charset=utf-8", message))
}

fn local_host(request: &Request<Incoming>) -> bool {
    request
        .headers()
        .get(header::HOST)
        .is_some_and(|host| host == ADDRESS)
}

async fn configure_vision(request: Request<Incoming>) -> Result<(), (StatusCode, anyhow::Error)> {
    if !local_host(&request)
        || !request
            .headers()
            .get(header::ORIGIN)
            .is_some_and(|origin| origin == "http://192.168.77.1:8080")
    {
        return Err((
            StatusCode::FORBIDDEN,
            anyhow::anyhow!("Open Models directly on the device’s USB page."),
        ));
    }
    let request = read_json(request, 1024).await?;
    crate::vision::configure(request)
        .await
        .map_err(|error| (StatusCode::BAD_REQUEST, error))
}

async fn read_json<T: serde::de::DeserializeOwned>(
    request: Request<Incoming>,
    limit: usize,
) -> Result<T, (StatusCode, anyhow::Error)> {
    if !request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v == "application/json")
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            anyhow::anyhow!("Expected JSON settings."),
        ));
    }
    let body = timeout(
        Duration::from_secs(10),
        Limited::new(request.into_body(), limit).collect(),
    )
    .await
    .map_err(|error| (StatusCode::REQUEST_TIMEOUT, error.into()))?
    .map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            anyhow::anyhow!("Could not read the request."),
        )
    })?
    .to_bytes();
    serde_json::from_slice(&body).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            anyhow::anyhow!("Invalid settings."),
        )
    })
}

async fn read_local_form<T: serde::de::DeserializeOwned>(
    request: Request<Incoming>,
    limit: usize,
) -> Result<T, (StatusCode, anyhow::Error)> {
    if !local_host(&request)
        || !request
            .headers()
            .get(header::ORIGIN)
            .is_some_and(|origin| origin == "http://192.168.77.1:8080")
    {
        return Err((
            StatusCode::FORBIDDEN,
            anyhow::anyhow!("Open the page directly on the device over USB."),
        ));
    }
    read_json(request, limit).await
}

async fn provision_device(request: Request<Incoming>) -> Result<(), (StatusCode, anyhow::Error)> {
    let bad_request = |error| (StatusCode::BAD_REQUEST, error);
    let setup = read_local_form(request, 32 * 1024).await?;
    tokio::task::spawn_blocking(move || crate::provision::install(setup))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                anyhow::anyhow!("Could not apply the setup."),
            )
        })?
        .map_err(bad_request)
}

async fn change_root_password(request: Request<Incoming>) -> Result<(), (StatusCode, anyhow::Error)> {
    let change = read_local_form(request, 2048).await?;
    tokio::task::spawn_blocking(move || crate::provision::change_password(change))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                anyhow::anyhow!("Could not change the root password."),
            )
        })?
        .map_err(|error| (StatusCode::BAD_REQUEST, error))
}

async fn upload(request: Request<Incoming>) -> Result<(), (StatusCode, anyhow::Error)> {
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_none_or(|value| value != "application/zip")
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            anyhow::anyhow!("Upload a firmware ZIP as application/zip."),
        ));
    }
    let content_length: u64 = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .ok_or((
            StatusCode::LENGTH_REQUIRED,
            anyhow::anyhow!("The ZIP upload size is required."),
        ))?;
    if !(1..=MAX_FIRMWARE_ZIP_BYTES).contains(&content_length) {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            anyhow::anyhow!("Invalid ZIP upload size."),
        ));
    }
    let reader = StreamReader::new(
        request.into_body().map_err(io::Error::other).into_data_stream(),
    );
    install_zip(reader, None, |_| Ok(())).await
}

async fn receive_zip(mut reader: impl AsyncRead + Unpin, expected: Option<[u8; 32]>) -> Result<File> {
    // The ZIP directory is at the end of the archive. Keep it on disk while receiving it.
    let archive = tempfile::tempfile_in(ARCHIVE_DIRECTORY).context("Open firmware ZIP storage")?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    ensure!(
        unsafe { libc::fstatvfs(archive.as_raw_fd(), stat.as_mut_ptr()) } == 0,
        "Check space for the firmware ZIP: {}",
        io::Error::last_os_error(),
    );
    let stat = unsafe { stat.assume_init() };
    let available = u128::from(stat.f_bavail) * u128::from(stat.f_frsize);
    let limit = available.saturating_sub(4 * 1024 * 1024).min(MAX_FIRMWARE_ZIP_BYTES.into()) as u64;
    let mut file = File::from_std(archive);
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 32 * 1024];
    let mut received = 0;
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        received += count as u64;
        ensure!(received <= limit, "The firmware ZIP exceeds the available upload space.");
        let bytes = &buffer[..count];
        if expected.is_some() {
            hash.update(bytes);
        }
        file.write_all(bytes).await?;
    }
    if let Some(expected) = expected {
        ensure!(hash.finish() == expected, "The firmware ZIP SHA-256 does not match the queued release.");
    }
    file.flush().await?;
    file.rewind().await?;
    Ok(file)
}

#[derive(serde::Deserialize)]
struct UpdateManifest {
    hardware_id: String,
}

fn check_firmware_target(compatible: &[u8], metadata: &str) -> Result<()> {
    let board = compatible
        .split(|byte| *byte == 0)
        .next()
        .filter(|board| !board.is_empty())
        .context("The board has no device-tree compatible ID.")?;
    let manifest: UpdateManifest = toml::from_str(metadata).context("Read the hardware ID from update.toml.")?;
    ensure!(
        manifest.hardware_id.as_bytes() == board,
        "This firmware ZIP does not target {}.",
        String::from_utf8_lossy(board)
    );
    Ok(())
}

pub async fn install_zip(
    reader: impl AsyncRead + Unpin,
    expected: Option<[u8; 32]>,
    before_pending: impl FnOnce([u8; 16]) -> Result<()>,
) -> Result<(), (StatusCode, anyhow::Error)> {
    let bad_request = |error| (StatusCode::BAD_REQUEST, error);
    check_nor_boot().await.map_err(bad_request)?;
    let _lock = UPLOAD_LOCK.try_lock().map_err(|_| {
        (
            StatusCode::CONFLICT,
            anyhow::anyhow!("An upload is in progress."),
        )
    })?;
    let file = timeout(FIRMWARE_TRANSFER_TIMEOUT, receive_zip(reader, expected))
        .await
        .map_err(|error| (StatusCode::REQUEST_TIMEOUT, error.into()))?
        .map_err(bad_request)?;
    let options = ZipOptions {
        max_cd_num_files: 2,
        max_cd_num_files_load: 2,
        max_cd_size_in_bytes: 128 * 1024,
        max_uncompressed_size_per_file: MAX_IMAGE_BYTES,
        max_compressed_size_per_file: MAX_FIRMWARE_ZIP_BYTES,
        ..ZipOptions::untrusted()
    };
    let invalid_zip = "Expected a valid ZIP containing sdcard.img and update.toml.";
    let mut archive = ZipArchiveReader::open_with_options(BufReader::new(file).compat(), options)
        .await
        .context(invalid_zip)
        .map_err(bad_request)?;
    let find_entry = |name: &[u8]| {
        archive.cdrs().iter().position(|entry| entry.insecure_file_name == name)
    };
    let (Some(image_index), Some(manifest_index)) = (find_entry(b"sdcard.img"), find_entry(b"update.toml"))
    else {
        return Err(bad_request(anyhow::anyhow!(invalid_zip)));
    };
    let mut metadata = String::new();
    archive.file(manifest_index)
        .await
        .context("Open update.toml in the ZIP.")
        .map_err(bad_request)?
        .compat()
        .take(1025)
        .read_to_string(&mut metadata)
        .await
        .context("Read update.toml in the ZIP.")
        .map_err(bad_request)?;
    if metadata.len() > 1024 {
        return Err(bad_request(anyhow::anyhow!("update.toml exceeds 1024 bytes.")));
    }
    let compatible = fs::read("/sys/firmware/devicetree/base/compatible")
        .await
        .context("Read the board's device-tree compatible property.")
        .map_err(bad_request)?;
    check_firmware_target(&compatible, &metadata).map_err(bad_request)?;
    let entry = archive.file(image_index).await.context("Open sdcard.img in the ZIP").map_err(bad_request)?;
    let length = entry.lf().uncompressed_size().context("Read the ZIP image size").map_err(bad_request)?;
    let disk_sectors = check_capacity(length).await.map_err(bad_request)?;
    let reader = entry.compat();
    let marker_offset = (disk_sectors - 1) * SECTOR;
    let offset = marker_offset - length;
    let mut disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open(DISK)
        .await
        .context("Open the SD card")
        .map_err(bad_request)?;
    let mut sector = [0; 512];
    disk.read_exact(&mut sector)
        .await
        .context("Read the SD partition table")
        .map_err(bad_request)?;
    validate_mbr(&sector)
        .context("Check the installed SD partition table")
        .map_err(bad_request)?;
    disk.seek(SeekFrom::Start(marker_offset))
        .await
        .context("Seek to the update record")
        .map_err(bad_request)?;
    disk.read_exact(&mut sector)
        .await
        .context("Read the update record")
        .map_err(bad_request)?;
    if &sector[..8] == UPDATE_MAGIC || Path::new(UPDATE_FILE).exists() {
        return Err((
            StatusCode::CONFLICT,
            anyhow::anyhow!("An update is already pending."),
        ));
    }
    let digest = timeout(
        Duration::from_secs(300),
        stage_image(&mut disk, reader, offset, length),
    )
    .await
    .map_err(|error| (StatusCode::REQUEST_TIMEOUT, error.into()))?
    .map_err(bad_request)?;
    publish_update(
        &mut disk,
        offset,
        length,
        marker_offset,
        digest,
        before_pending,
    )
    .await
    .map_err(bad_request)
}

#[cfg(test)]
mod tests {
    use super::check_firmware_target;

    #[test]
    fn firmware_must_target_the_board() {
        let compatible = b"rookitlabs,4reel-rv1103g1\0rockchip,rv1103\0";
        assert!(check_firmware_target(compatible, r#"hardware_id = "rookitlabs,4reel-rv1103g1""#).is_ok());
        assert!(check_firmware_target(compatible, r#"hardware_id = "rockchip,rv1103""#).is_err());
        assert!(check_firmware_target(compatible, r#"hardware_id = "rookitlabs,other-board""#).is_err());
        assert!(check_firmware_target(compatible, "").is_err());
    }
}

pub async fn serve() -> Result<()> {
    let socket = TcpSocket::new_v4()?;
    let interface = c"usb0".to_bytes_with_nul();
    // The local OTA service accepts connections only from the USB interface.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            interface.as_ptr().cast(),
            interface.len() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error()).context("Bind OTA to usb0");
    }
    socket.set_reuseaddr(true)?;
    socket.bind(ADDRESS.parse()?)?;
    let listener = socket.listen(8)?;
    println!("c2kitc OTA listening on http://{ADDRESS}/");
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            if let Err(error) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service_fn(handle))
                .await
            {
                eprintln!("c2kitc OTA: {error}");
            }
        });
    }
}
