mod config;
mod device;
mod mail;
mod store;
mod web;

use anyhow::{Context, Result, ensure};
use c2kit_common::load_settings;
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
use store::{Accounts, Store};
use tokio::{net::TcpListener, sync::Mutex};

#[derive(Debug)]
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
    let (config, directory) = load_settings::<Settings>(path)?;
    ensure!(
        !config.database.as_os_str().is_empty(),
        "Set database to a SQLite database path."
    );
    ensure!(
        !config.web.root.as_os_str().is_empty(),
        "Set web.root to the dashboard asset directory."
    );
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, config.web.port.get());
    let origin = config::canonical_origin(&config.web.origin)?;
    let root = directory.join(&config.web.root);
    File::open(root.join("index.html"))
        .with_context(|| format!("Frontend not found at {}", root.display()))?;
    let store = Arc::new(Mutex::new(Store::open(&config.database)?));
    let http = TcpListener::bind(address)
        .await
        .with_context(|| format!("Could not listen on {address}"))?;
    let (devices, provisioning) = match &config.device {
        Some(settings) => (
            Some(device::listener(settings, &directory).await?),
            Some(Arc::new(config::Provisioning::from_settings(
                settings, &directory, &origin,
            )?)),
        ),
        None => (None, None),
    };
    println!("Listening on {address} | Dashboard: {origin}");

    let dashboard = web::Dashboard {
        mail: config
            .email
            .map(|settings| mail::Mailer::new(settings, origin.clone()).map(Arc::new))
            .transpose()?,
        accounts: Arc::new(Mutex::new(Accounts::new(store.clone())?)),
        provisioning,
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
    let path = args.next().unwrap_or_else(|| "/etc/c2kitd.toml".into());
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
