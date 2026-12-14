use crate::{
    AppError, AppResult,
    config::DeviceSettings,
    store::{SharedStore, with_store},
};
use anyhow::{Context, Result, ensure};
use c2kit_common::{
    CHECKIN_INTERVAL, CheckIn, CheckInReply, DEVICE_FRAME_LIMIT, DEVICE_PROTOCOL, DeviceAction,
    DeviceJob, FIRMWARE_TRANSFER_TIMEOUT, HANDSHAKE_TIMEOUT, JobResult, valid_token,
};
use openssl::{
    asn1::Asn1Time,
    pkey::PKey,
    ssl::{Ssl, SslContext, SslContextBuilder, SslMethod, SslVersion},
};
use std::{cmp::Ordering, fs, net::SocketAddrV4, path::Path, pin::Pin, sync::Arc, time::Duration};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, oneshot},
    time::{Instant, timeout},
};
use tokio_openssl::SslStream;

const LIVE_DIAGNOSTIC_ID: i64 = -1;

pub async fn listener(
    config: &DeviceSettings,
    directory: &Path,
) -> Result<(TcpListener, SslContext)> {
    let cert = directory.join(&config.tls_cert);
    let key = directory.join(&config.tls_key);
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

    let address = SocketAddrV4::new(config.bind, config.port.get());
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("Could not listen for devices on {address}"))?;
    println!("Device TLS listener: {address}");
    Ok((listener, tls))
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

fn parse_frame(frame: &[u8]) -> Option<(&str, CheckIn)> {
    let (key, data) = std::str::from_utf8(frame).ok()?.split_once(' ')?;
    if !valid_token(key.as_bytes()) {
        return None;
    }
    let checkin: CheckIn = serde_json::from_str(data).ok()?;
    (checkin.protocol == DEVICE_PROTOCOL && checkin.specs.is_object()).then_some((key, checkin))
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
    let mut frame = Vec::new();
    let mut deadline = HANDSHAKE_TIMEOUT;
    let mut registered = None;
    let mut next_checkin = Instant::now();
    let mut diagnostic_reply: Option<oneshot::Sender<JobResult>> = None;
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
        let Some((key, checkin)) = parse_frame(&frame) else {
            return Ok(());
        };
        if registered
            .as_deref()
            .is_some_and(|previous| previous != key)
        {
            return Ok(());
        }
        let specs = checkin.specs;
        let mut report = checkin.result;
        // Live requests return to the waiting browser and never enter the firmware table.
        let live_result = if report
            .as_ref()
            .is_some_and(|result| result.id == LIVE_DIAGNOSTIC_ID)
        {
            let Some(reply) = diagnostic_reply.take() else {
                return Ok(());
            };
            report.take().map(|result| (reply, result))
        } else {
            diagnostic_reply = None;
            None
        };
        if now < next_checkin && live_result.is_none() {
            return Ok(());
        }
        let diagnostic_poll = specs["diagnostic_poll"] == true;
        let key = key.to_owned();
        let reply = with_store(store.clone(), {
            let address = address.clone();
            let key = key.clone();
            move |store| {
                let Some(id) = store.check_in(&key, &address, &specs, report)? else {
                    return Ok(None);
                };
                let firmware = if specs["firmware_upload"] == true {
                    store.pending_firmware(id)?
                } else {
                    None
                };
                let request = (diagnostic_poll && firmware.is_none())
                    .then(|| store.ready_for_diagnostics(id, &key));
                Ok(Some((firmware, request)))
            }
        })
        .await?;
        let Some((firmware, request)) = reply else {
            return Ok(());
        };
        let (mut job, archive) = match firmware {
            Some((job, file, bytes)) => (Some(job), Some((file, bytes))),
            None => (None, None),
        };
        if let Some((reply, result)) = live_result {
            let _ = reply.send(result);
        }
        if let Some(request) = request {
            tokio::select! {
                biased;
                // The device is waiting for our reply. An EOF or early frame ends the slot.
                _ = stream.fill_buf() => return Ok(()),
                request = timeout(CHECKIN_INTERVAL, request) => {
                    if let Ok(Ok(request)) = request
                        && !request.result.is_closed()
                    {
                        diagnostic_reply = Some(request.result);
                        job = Some(DeviceJob {
                            id: LIVE_DIAGNOSTIC_ID,
                            action: DeviceAction::Diagnostic { command: request.command },
                        });
                    }
                }
            }
        }
        let mut reply = serde_json::to_vec(&CheckInReply {
            job,
            diagnostic_poll,
        })
        .context("Encode device reply.")?;
        reply.push(b'\n');
        registered = Some(key);
        next_checkin = now + Duration::from_secs(5);
        deadline = CHECKIN_INTERVAL * 3;
        if !matches!(
            timeout(deadline, stream.write_all(&reply)).await,
            Ok(Ok(()))
        ) {
            return Ok(());
        }
        if let Some((file, bytes)) = archive {
            let mut archive = tokio::fs::File::from_std(file).take(bytes);
            if !matches!(
                timeout(FIRMWARE_TRANSFER_TIMEOUT, io::copy(&mut archive, &mut stream)).await,
                Ok(Ok(sent)) if sent == bytes
            ) {
                return Ok(());
            }
            deadline = FIRMWARE_TRANSFER_TIMEOUT * 2;
        }
    }
}
