use anyhow::{Context, Result, ensure};
use async_zip::base::read1::{ZipOptions, seek::ZipArchiveReader};
use c2kit_common::{FIRMWARE_TRANSFER_TIMEOUT, MAX_FIRMWARE_ZIP_BYTES};
use openssl::sha::Sha256;
use std::{io, mem::MaybeUninit, os::fd::AsRawFd, path::Path, time::Duration};
use tokio::{
    fs::{self, File, OpenOptions},
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, SeekFrom},
    sync::Mutex,
    time::timeout,
};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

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

    // Write the bootloader marker last so interrupted uploads never become pending.
    let mut marker = [0; 512];
    marker[..8].copy_from_slice(UPDATE_MAGIC);
    marker[8..12].copy_from_slice(&((length / SECTOR) as u32).to_le_bytes());
    marker[12..44].copy_from_slice(&digest);
    disk.seek(SeekFrom::Start(marker_offset)).await?;
    disk.write_all(&marker).await?;
    disk.sync_all().await?;
    Ok(())
}

async fn receive_zip(
    mut reader: impl AsyncRead + Unpin,
    expected: Option<[u8; 32]>,
) -> Result<File> {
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
    let limit = available
        .saturating_sub(4 * 1024 * 1024)
        .min(MAX_FIRMWARE_ZIP_BYTES.into()) as u64;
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
        ensure!(
            received <= limit,
            "The firmware ZIP exceeds the available upload space."
        );
        let bytes = &buffer[..count];
        if expected.is_some() {
            hash.update(bytes);
        }
        file.write_all(bytes).await?;
    }
    if let Some(expected) = expected {
        ensure!(
            hash.finish() == expected,
            "The firmware ZIP SHA-256 does not match the queued release."
        );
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
    let manifest: UpdateManifest =
        toml::from_str(metadata).context("Read the hardware ID from update.toml.")?;
    ensure!(
        manifest.hardware_id.as_bytes() == board,
        "This firmware ZIP does not target {}.",
        String::from_utf8_lossy(board)
    );
    Ok(())
}

#[derive(Debug)]
pub struct Conflict(&'static str);

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

// Both USB and network updates pass through the same checks before touching the card.
pub async fn install_zip(
    reader: impl AsyncRead + Unpin,
    expected: Option<[u8; 32]>,
    before_pending: impl FnOnce([u8; 16]) -> Result<()>,
) -> Result<()> {
    check_nor_boot().await?;
    let _lock = UPLOAD_LOCK
        .try_lock()
        .context(Conflict("An upload is in progress."))?;
    let file = timeout(FIRMWARE_TRANSFER_TIMEOUT, receive_zip(reader, expected)).await??;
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
        .context(invalid_zip)?;
    let find_entry = |name: &[u8]| {
        archive
            .cdrs()
            .iter()
            .position(|entry| entry.insecure_file_name == name)
    };
    let (Some(image_index), Some(manifest_index)) =
        (find_entry(b"sdcard.img"), find_entry(b"update.toml"))
    else {
        anyhow::bail!(invalid_zip);
    };
    let mut metadata = String::new();
    archive
        .file(manifest_index)
        .await
        .context("Open update.toml in the ZIP.")?
        .compat()
        .take(1025)
        .read_to_string(&mut metadata)
        .await
        .context("Read update.toml in the ZIP.")?;
    ensure!(metadata.len() <= 1024, "update.toml exceeds 1024 bytes.");
    let compatible = fs::read("/sys/firmware/devicetree/base/compatible")
        .await
        .context("Read the board's device-tree compatible property.")?;
    check_firmware_target(&compatible, &metadata)?;
    let entry = archive
        .file(image_index)
        .await
        .context("Open sdcard.img in the ZIP")?;
    let length = entry
        .lf()
        .uncompressed_size()
        .context("Read the ZIP image size")?;
    install_image(entry.compat(), length, before_pending).await
}

async fn install_image(
    reader: impl AsyncRead + Unpin,
    length: u64,
    before_pending: impl FnOnce([u8; 16]) -> Result<()>,
) -> Result<()> {
    let disk_sectors = check_capacity(length).await?;
    let marker_offset = (disk_sectors - 1) * SECTOR;
    let offset = marker_offset - length;
    let mut disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open(DISK)
        .await
        .context("Open the SD card")?;
    let mut sector = [0; 512];
    disk.read_exact(&mut sector)
        .await
        .context("Read the SD partition table")?;
    validate_mbr(&sector).context("Check the installed SD partition table")?;
    disk.seek(SeekFrom::Start(marker_offset))
        .await
        .context("Seek to the update record")?;
    disk.read_exact(&mut sector)
        .await
        .context("Read the update record")?;
    if &sector[..8] == UPDATE_MAGIC || Path::new(UPDATE_FILE).exists() {
        anyhow::bail!(Conflict("An update is already pending."));
    }
    let digest = timeout(
        Duration::from_secs(300),
        stage_image(&mut disk, reader, offset, length),
    )
    .await??;
    publish_update(
        &mut disk,
        offset,
        length,
        marker_offset,
        digest,
        before_pending,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::check_firmware_target;

    #[test]
    fn firmware_must_target_the_board() {
        let compatible = b"rookitlabs,4reel-rv1103g1\0rockchip,rv1103\0";
        assert!(
            check_firmware_target(compatible, r#"hardware_id = "rookitlabs,4reel-rv1103g1""#)
                .is_ok()
        );
        assert!(check_firmware_target(compatible, r#"hardware_id = "rockchip,rv1103""#).is_err());
        assert!(
            check_firmware_target(compatible, r#"hardware_id = "rookitlabs,other-board""#).is_err()
        );
        assert!(check_firmware_target(compatible, "").is_err());
    }
}
