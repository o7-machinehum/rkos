use anyhow::{Context, Result, ensure};
use c2kit_common::{
    CHECKIN_INTERVAL, CheckIn, CheckInReply, DEVICE_FRAME_LIMIT, DEVICE_PROTOCOL, DEVICE_REPLY,
    DeviceAction, FIRMWARE_TRANSFER_TIMEOUT, HANDSHAKE_TIMEOUT, JobResult, LegacyConfig,
    MAX_FIRMWARE_ZIP_BYTES, default_config_path, load_settings, parse_port, valid_token,
};
use openssl::{
    ssl::{Ssl, SslContext, SslContextBuilder, SslMethod, SslVerifyMode, SslVersion},
    x509::X509,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    ffi::CStr,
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
mod vision;

fn device_specs(local_ip: Option<IpAddr>) -> Value {
    let mut host = MaybeUninit::<libc::utsname>::zeroed();
    let mut memory = MaybeUninit::<libc::sysinfo>::zeroed();
    // These calls initialize the Linux structures on success.
    let host = unsafe { (libc::uname(host.as_mut_ptr()) == 0).then(|| host.assume_init()) };
    let memory = unsafe { (libc::sysinfo(memory.as_mut_ptr()) == 0).then(|| memory.assume_init()) };
    let text = |field: &[libc::c_char]| {
        // The fields returned by uname are NUL-terminated arrays.
        unsafe { CStr::from_ptr(field.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    let memory_bytes = memory.map_or(0, |info| {
        #[allow(
            clippy::unnecessary_cast,
            reason = "c_ulong is narrower on 32-bit Linux"
        )]
        let total_ram = info.totalram as u64;
        total_ram * u64::from(info.mem_unit)
    });
    let memory_info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let memory_free = memory_info.lines().find_map(|line| {
        let available = line.strip_prefix("MemAvailable:")?.split_whitespace().next()?;
        available.parse::<u64>().ok().map(|kib| kib * 1024)
    });
    let mut filesystem = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the structure on success.
    let disk = unsafe {
        (libc::statvfs(c"/".as_ptr(), filesystem.as_mut_ptr()) == 0).then(|| filesystem.assume_init())
    };
    #[allow(clippy::unnecessary_cast, reason = "statvfs field widths depend on the target")]
    let disk_usage = disk.map(|info| {
        let block_size = info.f_frsize as u64;
        (
            (info.f_blocks - info.f_bfree) as u64 * block_size,
            info.f_bavail as u64 * block_size,
        )
    });
    let os_release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let os_version = os_release
        .lines()
        .find_map(|line| line.strip_prefix("VERSION_ID="))
        .unwrap_or_default()
        .trim_matches(['"', '\'']);
    let hardware_model = std::fs::read_to_string("/sys/firmware/devicetree/base/model").unwrap_or_default();
    let compatible = std::fs::read_to_string("/sys/firmware/devicetree/base/compatible").unwrap_or_default();
    json!({
        "hostname": host.as_ref().map(|host| text(&host.nodename)).unwrap_or_default(),
        "system": host.as_ref().map(|host| text(&host.sysname)).unwrap_or_default(),
        "kernel": host.as_ref().map(|host| text(&host.release)).unwrap_or_default(),
        "architecture": host.as_ref().map(|host| text(&host.machine)).unwrap_or_default(),
        "cpus": unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) },
        "memoryBytes": memory_bytes,
        "memoryUsedBytes": memory_free.map(|free| memory_bytes.saturating_sub(free)),
        "memoryFreeBytes": memory_free,
        "diskUsedBytes": disk_usage.map(|(used, _)| used),
        "diskFreeBytes": disk_usage.map(|(_, free)| free),
        "localIp": local_ip,
        "osVersion": os_version,
        "c2kitVersion": c2kit_common::VERSION,
        "hardwareModel": hardware_model.trim_end_matches('\0'),
        "hardwareId": compatible.split('\0').next().unwrap_or_default(),
        "diagnostics": true,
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
) -> Result<Option<CheckInReply>> {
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
    if reply == DEVICE_REPLY {
        return Ok(None);
    }
    ensure!(
        reply.ends_with(b"\n"),
        "Check-in was not acknowledged. Verify the enrollment key."
    );
    Ok(Some(
        serde_json::from_slice(&reply).context("Invalid device check-in reply.")?,
    ))
}

async fn monitor(
    stream: SslStream<TcpStream>,
    config: &Settings,
    shell: &mut diagnostics::Shell,
) -> Result<()> {
    let local_ip = stream.get_ref().local_addr().ok().map(|address| address.ip());
    let mut stream = BufReader::new(stream);
    let key = &config.device_key;
    let mut report = network_ota::boot_result(key).await;
    let first = serde_json::to_string(&CheckIn {
        protocol: DEVICE_PROTOCOL,
        specs: Some(device_specs(local_ip)),
        result: report.clone(),
        vision: vision::report().await,
    })?;
    let reply = check_in(&mut stream, &format!("{key} {first}\n")).await?;
    println!("Device connected over TLS.");

    let Some(mut reply) = reply else {
        // Repair the system-info display when a newer device meets an older daemon.
        sleep(CHECKIN_INTERVAL).await;
        check_in(&mut stream, &format!("{key} {}\n", device_specs(local_ip))).await?;
        loop {
            sleep(CHECKIN_INTERVAL).await;
            check_in(&mut stream, &format!("{key}\n")).await?;
        }
    };
    loop {
        let long_poll = reply.diagnostic_poll == Some(true)
            && reply.job.as_ref().is_none_or(|job| matches!(job.action, DeviceAction::Diagnostic { .. }));
        report = None;
        if let Some(job) = reply.job {
            match job.action {
                DeviceAction::Diagnostic { command } => {
                    report = Some(match shell.run(&command).await {
                        Ok(output) => JobResult {
                            id: job.id,
                            success: output.status == 0,
                            detail: if output.status == 0 {
                                output.text
                            } else {
                                format!("{}[exit {}]", output.text, output.status)
                            },
                        },
                        Err(error) => JobResult {
                            id: job.id,
                            success: false,
                            detail: error.to_string(),
                        },
                    });
                }
                DeviceAction::Vision { settings } => {
                    let applied = vision::configure(settings).await;
                    report = Some(JobResult {
                        id: job.id,
                        success: applied.is_ok(),
                        detail: applied.map_or_else(
                            |error| error.to_string(),
                            |_| "Model settings saved.".into(),
                        ),
                    });
                }
                DeviceAction::FirmwareUpload { bytes, sha256 } => {
                    ensure!(
                        (1..=MAX_FIRMWARE_ZIP_BYTES).contains(&bytes),
                        "Invalid firmware transfer size."
                    );
                    let mut archive = (&mut stream).take(bytes);
                    let result = network_ota::install(job.id, key, &mut archive, &sha256).await;
                    if archive.limit() != 0 {
                        // A device-side rejection can happen before the ZIP is fully read.
                        // Drain this frame before returning to JSON check-ins.
                        timeout(FIRMWARE_TRANSFER_TIMEOUT, io::copy(&mut archive, &mut io::sink())).await??;
                        ensure!(archive.limit() == 0, "Firmware transfer ended early.");
                    }
                    match result {
                        Ok(()) => return Ok(()), // Next boot reports the installed filesystem.
                        Err(error) => {
                            report = Some(JobResult {
                                id: job.id,
                                success: false,
                                detail: error.to_string(),
                            })
                        }
                    }
                }
            }
        }
        if !long_poll {
            sleep(CHECKIN_INTERVAL).await;
        }
        let frame = serde_json::to_string(&CheckIn {
            protocol: DEVICE_PROTOCOL,
            specs: Some(device_specs(local_ip)),
            result: report.clone(),
            vision: vision::report().await,
        })?;
        reply = check_in(&mut stream, &format!("{key} {frame}\n"))
            .await?
            .context("The check-in protocol changed during the connection.")?;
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
    #[serde(rename = "firmware_repo")]
    _firmware_repo: Option<String>,
}

impl Settings {
    fn from_legacy(config: LegacyConfig<'_>) -> Result<Self> {
        Ok(Self {
            server: config.get("server")?.to_owned(),
            port: parse_port(config.get("port")?)?,
            device_key: config.get("device_key")?.to_owned(),
            server_name: config.optional("server_name").map(str::to_owned),
            ca_file: config.optional("ca_file").map(PathBuf::from),
            ca_pem: None,
            _firmware_repo: None,
        })
    }
}

async fn run(path: &Path) -> Result<()> {
    let (config, directory) = load_settings(path, Settings::from_legacy)?;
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
                    && load_settings(path, Settings::from_legacy).is_ok_and(|(settings, _)| !settings.device_key.is_empty())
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
        vision::initialize().await;
        tokio::spawn(managed());
        ota::serve().await
    } else {
        let path = arg
            .unwrap_or_else(|| default_config_path("/etc/c2kitc.toml", "/etc/c2kitc.conf").into());
        run(Path::new(&path)).await
    };
    if let Err(error) = result {
        eprintln!("c2kitc: {error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
