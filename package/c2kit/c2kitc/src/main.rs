use anyhow::{Context, Result, ensure};
use c2kit_common::{
    CHECKIN_INTERVAL, CheckIn, CheckInReply, DEVICE_FRAME_LIMIT, DEVICE_PROTOCOL, DeviceAction,
    FIRMWARE_TRANSFER_TIMEOUT, HANDSHAKE_TIMEOUT, JobResult, MAX_FIRMWARE_ZIP_BYTES, load_settings,
    valid_token,
};
use openssl::{
    ssl::{Ssl, SslContext, SslContextBuilder, SslMethod, SslVerifyMode, SslVersion},
    x509::X509,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    mem::MaybeUninit,
    net::{IpAddr, Ipv4Addr},
    num::NonZeroU16,
    path::{Path, PathBuf},
    pin::Pin,
    process::ExitCode,
    time::Duration,
};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpStream, lookup_host},
    time::{sleep, timeout},
};
use tokio_openssl::SslStream;

mod diagnostics;
mod network_ota;
mod ota;
mod provision;
mod web;

fn device_specs(local_ip: Option<IpAddr>) -> Value {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let memory = read("/proc/meminfo");
    let bytes = |label: &str| {
        let value = memory.lines().find_map(|line| line.strip_prefix(label))?;
        Some(value.split_whitespace().next()?.parse::<u64>().ok()? * 1024)
    };
    let free = bytes("MemAvailable:");
    let used = bytes("MemTotal:")
        .zip(free)
        .map(|(total, free)| total.saturating_sub(free));

    let mut filesystem = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the structure on success.
    let disk = unsafe {
        (libc::statvfs(c"/".as_ptr(), filesystem.as_mut_ptr()) == 0)
            .then(|| filesystem.assume_init())
    };
    #[allow(
        clippy::unnecessary_cast,
        reason = "statvfs field widths depend on the target"
    )]
    let disk_usage = disk.map(|info| {
        let block_size = info.f_frsize as u64;
        (
            (info.f_blocks - info.f_bfree) as u64 * block_size,
            info.f_bavail as u64 * block_size,
        )
    });
    let os_release = read("/etc/os-release");
    let os_version = os_release
        .lines()
        .find_map(|line| line.strip_prefix("VERSION_ID="))
        .unwrap_or_default()
        .trim_matches(['"', '\'']);
    let hardware_model = read("/sys/firmware/devicetree/base/model");
    let compatible = read("/sys/firmware/devicetree/base/compatible");
    json!({
        "hostname": read("/proc/sys/kernel/hostname").trim(),
        "system": "Linux",
        "memoryUsedBytes": used,
        "memoryFreeBytes": free,
        "diskUsedBytes": disk_usage.map(|(used, _)| used),
        "diskFreeBytes": disk_usage.map(|(_, free)| free),
        "localIp": local_ip,
        "osVersion": os_version,
        "c2kitVersion": c2kit_common::VERSION,
        "hardwareModel": hardware_model.trim_end_matches('\0'),
        "hardwareId": compatible.split('\0').next().unwrap_or_default(),
        "diagnostic_poll": true,
        "firmware_upload": true,
    })
}

async fn connect(
    context: &SslContext,
    server: &str,
    port: u16,
    identity: &str,
) -> Result<SslStream<TcpStream>> {
    let addresses: Vec<_> = lookup_host((server, port))
        .await?
        .filter(|addr| addr.is_ipv4())
        .collect();
    let stream = TcpStream::connect(addresses.as_slice()).await?;
    let mut ssl = Ssl::new(context)?;
    if let Ok(ip) = identity.parse::<Ipv4Addr>() {
        ssl.param_mut().set_ip(ip.into())?;
    } else {
        ssl.param_mut().set_host(identity)?;
        ssl.set_hostname(identity)?;
    }
    let mut stream = SslStream::new(ssl, stream)?;
    Pin::new(&mut stream)
        .connect()
        .await
        .context("TLS connection failed")?;
    Ok(stream)
}

async fn check_in(
    stream: &mut BufReader<SslStream<TcpStream>>,
    frame: &str,
) -> Result<CheckInReply> {
    let deadline = CHECKIN_INTERVAL + HANDSHAKE_TIMEOUT;
    timeout(deadline, stream.write_all(frame.as_bytes())).await??;
    let mut reply = Vec::new();
    timeout(
        deadline,
        stream
            .take(DEVICE_FRAME_LIMIT as u64)
            .read_until(b'\n', &mut reply),
    )
    .await
    .context("Timed out waiting for a check-in acknowledgment.")??;
    ensure!(
        reply.ends_with(b"\n"),
        "Check-in was not acknowledged. Verify the enrollment key."
    );
    serde_json::from_slice(&reply).context("Invalid device check-in reply.")
}

async fn monitor(
    stream: SslStream<TcpStream>,
    config: &Settings,
    shell: &mut diagnostics::Shell,
) -> Result<()> {
    let local_ip = stream
        .get_ref()
        .local_addr()
        .ok()
        .map(|address| address.ip());
    let mut stream = BufReader::new(stream);
    let key = &config.device_key;
    let mut report = network_ota::boot_result(key).await;
    loop {
        let frame = serde_json::to_string(&CheckIn {
            protocol: DEVICE_PROTOCOL,
            specs: device_specs(local_ip),
            result: report.take(),
        })?;
        let reply = check_in(&mut stream, &format!("{key} {frame}\n")).await?;
        // The server already waited for the next check-in unless it sent firmware.
        let mut wait = !reply.diagnostic_poll;
        if let Some(job) = reply.job {
            let (success, detail) = match job.action {
                DeviceAction::Diagnostic { command } => match shell.run(&command).await {
                    Ok(output) if output.status == 0 => (true, output.text),
                    Ok(output) => (false, format!("{}[exit {}]", output.text, output.status)),
                    Err(error) => (false, error.to_string()),
                },
                DeviceAction::FirmwareUpload { bytes, sha256 } => {
                    wait = true;
                    ensure!(
                        (1..=MAX_FIRMWARE_ZIP_BYTES).contains(&bytes),
                        "Invalid firmware transfer size."
                    );
                    let mut archive = (&mut stream).take(bytes);
                    let result = network_ota::install(job.id, key, &mut archive, &sha256).await;
                    if archive.limit() != 0 {
                        // A device-side rejection can happen before the ZIP is fully read.
                        // Drain this frame before returning to JSON check-ins.
                        timeout(
                            FIRMWARE_TRANSFER_TIMEOUT,
                            io::copy(&mut archive, &mut io::sink()),
                        )
                        .await??;
                        ensure!(archive.limit() == 0, "Firmware transfer ended early.");
                    }
                    match result {
                        Ok(()) => return Ok(()), // The next boot reports the installed filesystem.
                        Err(error) => (false, error.to_string()),
                    }
                }
            };
            report = Some(JobResult {
                id: job.id,
                success,
                detail,
            });
        }
        if wait {
            sleep(CHECKIN_INTERVAL).await;
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    server: String,
    port: NonZeroU16,
    device_key: String,
    server_name: Option<String>,
    ca_file: Option<PathBuf>,
    ca_pem: Option<String>,
}

async fn run(path: &Path) -> Result<()> {
    let (config, directory) = load_settings::<Settings>(path)?;
    let server = &config.server;
    let key = &config.device_key;
    ensure!(
        !server.is_empty(),
        "Set server to the device listener hostname or IPv4 address."
    );
    ensure!(
        valid_token(key.as_bytes()),
        "Set device_key to the 64-character lowercase enrollment key from the dashboard."
    );
    let port = config.port.get();
    let identity = config
        .server_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(server);

    let mut tls = SslContextBuilder::new(SslMethod::tls_client())?;
    tls.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    tls.set_verify(SslVerifyMode::PEER);
    match (&config.ca_file, &config.ca_pem) {
        (Some(path), None) => tls.set_ca_file(directory.join(path))?,
        (None, Some(pem)) => {
            let certs = X509::stack_from_pem(pem.as_bytes())?;
            ensure!(!certs.is_empty(), "No certificates in ca_pem.");
            for cert in certs {
                tls.cert_store_mut().add_cert(cert)?;
            }
        }
        (None, None) => tls.set_default_verify_paths()?,
        (Some(_), Some(_)) => anyhow::bail!("Use ca_file or ca_pem, not both."),
    }
    let tls = tls.build();

    let mut shell = diagnostics::Shell::default();
    loop {
        let result = match timeout(HANDSHAKE_TIMEOUT, connect(&tls, server, port, identity)).await {
            Ok(Ok(stream)) => monitor(stream, &config, &mut shell).await,
            Ok(Err(error)) => Err(error),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = result {
            eprintln!("c2kitc: {error:#}");
        }
        eprintln!("c2kitc: Device connection ended. Retrying in 5 seconds.");
        sleep(Duration::from_secs(5)).await;
    }
}

async fn managed() {
    let path = Path::new("/etc/c2kitc.toml");
    loop {
        tokio::select! {
            _ = provision::CONFIG_CHANGED.notified() => continue,
            result = run(path) => {
                if let Err(error) = result
                    && load_settings::<Settings>(path).is_ok_and(|(settings, _)| !settings.device_key.is_empty())
                {
                    eprintln!("c2kitc: {error:#}");
                }
            }
        }
        tokio::select! {
            _ = provision::CONFIG_CHANGED.notified() => {},
            _ = sleep(Duration::from_secs(5)) => {},
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let arg = args.next();
    if args.next().is_some() {
        eprintln!("Usage: c2kitc [CONFIG_FILE | --ota | --version]");
        return ExitCode::from(2);
    }
    if arg.as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!("c2kitc {}", c2kit_common::VERSION);
        return ExitCode::SUCCESS;
    }
    let result = if arg.as_deref() == Some(std::ffi::OsStr::new("--ota")) {
        tokio::spawn(managed());
        web::serve().await
    } else {
        let path = arg.unwrap_or_else(|| "/etc/c2kitc.toml".into());
        run(Path::new(&path)).await
    };
    if let Err(error) = result {
        eprintln!("c2kitc: {error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
