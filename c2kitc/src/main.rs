use anyhow::{Context, Result, ensure};
use c2kit_common::{
    CHECKIN_INTERVAL, DEVICE_REPLY, HANDSHAKE_TIMEOUT, LegacyConfig, default_config_path,
    load_settings, parse_port, valid_token,
};
use openssl::ssl::{Ssl, SslContext, SslContextBuilder, SslMethod, SslVerifyMode, SslVersion};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    ffi::CStr,
    mem::MaybeUninit,
    net::Ipv4Addr,
    num::NonZeroU16,
    path::{Path, PathBuf},
    pin::Pin,
    process::ExitCode,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, lookup_host},
    time::{sleep, timeout},
};
use tokio_openssl::SslStream;

fn device_specs() -> Value {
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
    json!({
        "hostname": host.as_ref().map(|host| text(&host.nodename)).unwrap_or_default(),
        "system": host.as_ref().map(|host| text(&host.sysname)).unwrap_or_default(),
        "kernel": host.as_ref().map(|host| text(&host.release)).unwrap_or_default(),
        "architecture": host.as_ref().map(|host| text(&host.machine)).unwrap_or_default(),
        "cpus": unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) },
        "memoryBytes": memory_bytes,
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

async fn check_in(stream: &mut SslStream<TcpStream>, frame: &str) -> Result<()> {
    let deadline = CHECKIN_INTERVAL + HANDSHAKE_TIMEOUT;
    timeout(deadline, stream.write_all(frame.as_bytes())).await??;
    let mut reply = [0; DEVICE_REPLY.len()];
    timeout(deadline, stream.read_exact(&mut reply))
        .await
        .context("Timed out waiting for a check-in acknowledgment.")?
        .context("Check-in was not acknowledged. Verify that device_key matches an active enrollment in the dashboard.")?;
    ensure!(reply == DEVICE_REPLY, "Unexpected check-in reply.");
    Ok(())
}

async fn monitor(mut stream: SslStream<TcpStream>, key: &str) -> Result<()> {
    check_in(&mut stream, &format!("{key} {}\n", device_specs())).await?;
    println!("Device connected over TLS.");

    let frame = format!("{key}\n");
    let mut unsolicited = [0; 1];
    loop {
        tokio::select! {
            _ = sleep(CHECKIN_INTERVAL) => check_in(&mut stream, &frame).await?,
            result = stream.read(&mut unsolicited) => {
                let result = result?;
                ensure!(result == 0, "Unexpected check-in reply.");
                return Ok(());
            }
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
}

impl Settings {
    fn from_legacy(config: LegacyConfig<'_>) -> Result<Self> {
        Ok(Self {
            server: config.get("server")?.to_owned(),
            port: parse_port(config.get("port")?)?,
            device_key: config.get("device_key")?.to_owned(),
            server_name: config.optional("server_name").map(str::to_owned),
            ca_file: config.optional("ca_file").map(PathBuf::from),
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
    match config.ca_file {
        Some(path) => tls.set_ca_file(directory.join(path)),
        None => tls.set_default_verify_paths(),
    }
    .context("Could not load trusted certificates.")?;
    let tls = tls.build();

    loop {
        let result = match timeout(HANDSHAKE_TIMEOUT, connect(&tls, server, port, identity)).await {
            Ok(Ok(stream)) => monitor(stream, key).await,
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let path = args
        .next()
        .unwrap_or_else(|| default_config_path("/etc/c2kitc.toml", "/etc/c2kitc.conf").into());
    if args.next().is_some() {
        eprintln!("Usage: c2kitc [CONFIG_FILE]");
        return ExitCode::from(2);
    }
    if let Err(error) = run(Path::new(&path)).await {
        eprintln!("c2kitc: {error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
