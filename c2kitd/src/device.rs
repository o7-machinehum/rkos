use crate::{
    AppError, AppResult,
    config::DeviceSettings,
    store::{SharedStore, with_store},
};
use anyhow::{Context, Result, bail, ensure};
use c2kit_common::{
    CHECKIN_INTERVAL, CheckIn, CheckInReply, DEVICE_FRAME_LIMIT, DEVICE_PROTOCOL, DEVICE_REPLY,
    HANDSHAKE_TIMEOUT, valid_token,
};
use openssl::{
    asn1::Asn1Time,
    pkey::PKey,
    ssl::{Ssl, SslContext, SslContextBuilder, SslMethod, SslVersion},
};
use serde_json::Value;
use std::{cmp::Ordering, fs, net::SocketAddrV4, path::Path, pin::Pin, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::{Instant, timeout},
};
use tokio_openssl::SslStream;

pub async fn listener(
    config: &DeviceSettings,
    directory: &Path,
) -> Result<Option<(TcpListener, SslContext)>> {
    let (cert, key) = match (&config.tls_cert, &config.tls_key) {
        (None, None) => return Ok(None),
        (Some(cert), Some(key)) => (directory.join(cert), directory.join(key)),
        _ => bail!("Set both tls_cert and tls_key to enable device TLS."),
    };

    let mut tls = SslContextBuilder::new(SslMethod::tls_server())?;
    tls.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    tls.set_certificate_chain_file(&cert)
        .with_context(|| format!("Could not load device TLS certificate {}", cert.display()))?;
    (|| -> Result<()> {
        let key = PKey::private_key_from_pem_callback(&fs::read(&key)?, |_| Ok(0))?;
        tls.set_private_key(&key)?;
        tls.check_private_key()?;
        Ok(())
    })()
    .with_context(|| {
        format!(
            "Could not load a matching device TLS private key from {}",
            key.display()
        )
    })?;
    let tls = tls.build();
    let leaf = tls
        .certificate()
        .context("Could not load certificate leaf.")?;
    let now = Asn1Time::days_from_now(0)?;
    ensure!(
        leaf.not_before().compare(&now)? != Ordering::Greater
            && leaf.not_after().compare(&now)? == Ordering::Greater,
        "Device TLS certificate is expired or not yet valid: {}",
        cert.display()
    );

    let bind = config
        .bind
        .context("Set the device listener bind address to an IPv4 address.")?;
    let port = config.port.context("Set the device listener port.")?;
    let address = SocketAddrV4::new(bind, port.get());
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("Could not listen for devices on {address}"))?;
    println!("Device TLS listener: {address}");
    Ok(Some((listener, tls)))
}

pub async fn serve(listener: TcpListener, tls: SslContext, store: SharedStore) -> Result<()> {
    let peers = Arc::new(Semaphore::new(128));
    loop {
        let (stream, address) = listener
            .accept()
            .await
            .context("Could not accept device connection")?;
        let Ok(permit) = Arc::clone(&peers).try_acquire_owned() else {
            continue;
        };
        let tls = tls.clone();
        let store = store.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(AppError::Internal(error)) =
                monitor(stream, &tls, store, address.ip().to_string()).await
            {
                eprintln!("Device check-in failed: {error:#}");
            }
        });
    }
}

async fn monitor(
    stream: TcpStream,
    tls: &SslContext,
    store: SharedStore,
    address: String,
) -> AppResult<()> {
    let ssl = Ssl::new(tls).context("Could not create TLS session")?;
    let mut stream = SslStream::new(ssl, stream).context("Could not create TLS connection")?;
    if !matches!(
        timeout(HANDSHAKE_TIMEOUT, Pin::new(&mut stream).accept()).await,
        Ok(Ok(()))
    ) {
        return Ok(());
    }

    let mut stream = BufReader::new(stream);
    let mut frame = Vec::with_capacity(DEVICE_FRAME_LIMIT);
    let mut deadline = HANDSHAKE_TIMEOUT;
    let mut registered = None;
    let mut next_checkin = Instant::now();
    loop {
        frame.clear();
        let result = timeout(
            deadline,
            (&mut stream)
                .take(DEVICE_FRAME_LIMIT as u64)
                .read_until(b'\n', &mut frame),
        )
        .await;
        if !matches!(result, Ok(Ok(1..))) || frame.pop() != Some(b'\n') {
            return Ok(());
        }
        let now = Instant::now();
        if now < next_checkin {
            return Ok(());
        }
        let Ok(frame) = std::str::from_utf8(&frame) else {
            return Ok(());
        };

        // Earlier clients send a bare key or a key followed by system specs.
        let (key, data) = match frame.split_once(' ') {
            Some((key, data)) => match serde_json::from_str::<Value>(data) {
                Ok(value) if value.is_object() => (key, Some(value)),
                _ => return Ok(()),
            },
            None => (frame, None),
        };
        if !valid_token(key.as_bytes())
            || registered
                .as_deref()
                .is_some_and(|previous| previous != key)
        {
            return Ok(());
        }
        let (specs, report, vision, modern) = match data {
            Some(value) if value.get("protocol").is_some() => {
                let Ok(checkin) = serde_json::from_value::<CheckIn>(value) else {
                    return Ok(());
                };
                if checkin.protocol != DEVICE_PROTOCOL
                    || checkin.specs.as_ref().is_some_and(|s| !s.is_object())
                    || checkin
                        .vision
                        .as_ref()
                        .is_some_and(|vision| !vision.valid())
                {
                    return Ok(());
                }
                (checkin.specs, checkin.result, checkin.vision, true)
            }
            data => (data, None, None, false),
        };
        let specs = specs.map(|value| value.to_string());
        let key = key.to_owned();
        let first = registered.is_none();
        let reply = with_store(store.clone(), {
            let address = address.clone();
            let key = key.clone();
            move |store| {
                if !store.check_in(&key, &address, first, specs.as_deref())? {
                    return Ok(None);
                }
                if !modern {
                    return Ok(Some(DEVICE_REPLY.to_vec()));
                }
                let job = store.device_job(&key, report, vision)?;
                let mut message =
                    serde_json::to_vec(&CheckInReply { job }).context("Encode device reply.")?;
                message.push(b'\n');
                Ok(Some(message))
            }
        })
        .await?;
        let Some(reply) = reply else {
            return Ok(());
        };
        registered = Some(key);
        next_checkin = now + Duration::from_secs(5);
        deadline = CHECKIN_INTERVAL * 3;
        if !matches!(
            timeout(deadline, stream.write_all(&reply)).await,
            Ok(Ok(()))
        ) {
            return Ok(());
        }
    }
}
