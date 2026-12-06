mod config;
mod device;
mod mail;
mod store;
mod web;

use anyhow::{Context, Result, ensure};
use c2kit_common::{default_config_path, load_settings};
use config::Settings;
use hyper::StatusCode;
use std::{
    env,
    fs::File,
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    process::ExitCode,
    sync::Arc,
};
use store::Store;
use tokio::{net::TcpListener, sync::Mutex};

enum AppError {
    Rejected(StatusCode, &'static str),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for AppError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(error.into())
    }
}

type AppResult<T> = std::result::Result<T, AppError>;

async fn run(path: &Path) -> Result<()> {
    let (config, directory) = load_settings(path, Settings::from_legacy)?;
    ensure!(
        !config.database.as_os_str().is_empty(),
        "Set database to a SQLite database path."
    );
    ensure!(
        !config.web.root.as_os_str().is_empty(),
        "Set web.root to the dashboard asset directory."
    );
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, config.web.port.get());
    let origin = web::canonical_origin(&config.web.origin)?;
    let root = directory.join(&config.web.root);
    File::open(root.join("index.html"))
        .with_context(|| format!("Frontend not found at {}", root.display()))?;
    let store = Arc::new(Mutex::new(Store::open(&config.database)?));
    let http = TcpListener::bind(address)
        .await
        .with_context(|| format!("Could not listen on {address}"))?;
    let devices = device::listener(&config.device, &directory).await?;
    if devices.is_none() {
        println!("Device listener disabled. Set tls_cert and tls_key to enable it.");
    }
    println!("Listening on {address} | Dashboard: {origin}");

    let dashboard = web::Dashboard {
        mail: config
            .email
            .map(|settings| mail::Mailer::new(settings, origin.clone()).map(Arc::new))
            .transpose()?,
        provisioning: devices
            .as_ref()
            .map(|_| {
                web::Provisioning::from_settings(&config.device, &directory, &origin).map(Arc::new)
            })
            .transpose()?,
        origin,
        root,
        store: store.clone(),
    };
    if let Some((listener, tls)) = devices {
        tokio::select! {
            result = web::serve(http, dashboard) => result,
            result = device::serve(listener, tls, store) => result,
        }
    } else {
        web::serve(http, dashboard).await
    }
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let path = args
        .next()
        .unwrap_or_else(|| default_config_path("/etc/c2kitd.toml", "/etc/c2kitd.conf").into());
    if args.next().is_some() {
        eprintln!("Usage: c2kitd [CONFIG_FILE | --version]");
        return ExitCode::from(2);
    }
    if path == "--version" {
        println!("c2kitd {}", c2kit_common::VERSION);
        return ExitCode::SUCCESS;
    }

    // Apply private file permissions before the runtime starts any workers.
    unsafe { libc::umask(0o077) };
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("Could not create event loop")
        .and_then(|runtime| runtime.block_on(run(Path::new(&path))));
    if let Err(error) = result {
        eprintln!("c2kitd: {error:#}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
