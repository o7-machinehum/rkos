use crate::{ota, provision};
use anyhow::{Context, Result};
use c2kit_common::MAX_FIRMWARE_ZIP_BYTES;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Bytes, body::Incoming, header,
    server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{convert::Infallible, io, os::fd::AsRawFd, process::Command, time::Duration};
use tokio::{
    net::TcpSocket,
    time::{sleep, timeout},
};
use tokio_util::io::StreamReader;

const ADDRESS: &str = "192.168.77.1:8080";
type WebResult<T> = Result<T, (StatusCode, anyhow::Error)>;

fn response(status: StatusCode, mime: &'static str, message: String) -> Response<Full<Bytes>> {
    let mut reply = Response::new(Full::new(Bytes::from(message)));
    *reply.status_mut() = status;
    reply
        .headers_mut()
        .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
    reply
}

// POST identifies the staged image. GET identifies the image running on this boot.
fn firmware(status: StatusCode, uuid: [u8; 16]) -> Response<Full<Bytes>> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let mut info = serde_json::json!({
        "boot": boot.trim(),
        "image": format!("{:032x}", u128::from_be_bytes(uuid)),
    });
    if status == StatusCode::OK {
        info["version"] = crate::os_version().into();
    }
    let mut reply = response(status, "application/json", info.to_string());
    reply.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    reply
}

async fn handle(request: Request<Incoming>) -> Result<Response<Full<Bytes>>, Infallible> {
    let path = request.uri().path();
    if request.method() == Method::GET {
        let (mime, page) = match path {
            "/" => ("text/html; charset=utf-8", include_str!("update.html")),
            "/setup" => ("text/html; charset=utf-8", include_str!("setup.html")),
            "/update" => {
                return Ok(match ota::installed_uuid().await {
                    Ok(Some(uuid)) => firmware(StatusCode::OK, uuid),
                    Ok(None) => response(StatusCode::ACCEPTED, "application/json", "{}".into()),
                    Err(_) => response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "text/plain; charset=utf-8",
                        "Could not read the installed firmware.".into(),
                    ),
                });
            }
            "/style.css" => ("text/css; charset=utf-8", include_str!("style.css")),
            "/dashboard-link.js" => (
                "text/javascript; charset=utf-8",
                include_str!("dashboard-link.js"),
            ),
            _ => {
                return Ok(response(
                    StatusCode::NOT_FOUND,
                    "text/plain",
                    "Not found.".into(),
                ));
            }
        };
        return Ok(response(StatusCode::OK, mime, page.into()));
    }

    let result =
        match (request.method(), path) {
            (&Method::POST, "/setup") => save_form(request, 32 * 1024, provision::install)
                .await
                .map(|_| {
                    (
                        StatusCode::OK,
                        "Settings saved. The device will check in when it can reach c2kitd.",
                    )
                }),
            (&Method::POST, "/password") => save_form(request, 2048, provision::change_password)
                .await
                .map(|_| (StatusCode::OK, "Root password updated.")),
            (&Method::POST, "/update") => match upload(request).await {
                Ok(uuid) => {
                    // Give the browser time to receive the response before rebooting.
                    tokio::spawn(async {
                        sleep(Duration::from_secs(2)).await;
                        if let Err(error) = Command::new("/sbin/reboot").spawn() {
                            eprintln!("c2kitc OTA: reboot: {error}");
                        }
                    });
                    return Ok(firmware(StatusCode::ACCEPTED, uuid));
                }
                Err(error) => Err(error),
            },
            _ => Ok((StatusCode::NOT_FOUND, "Not found.")),
        };
    let (status, message) = match result {
        Ok((status, message)) => (status, message.into()),
        Err((status, error)) => (status, error.to_string()),
    };
    Ok(response(status, "text/plain; charset=utf-8", message))
}

async fn save_form<T: serde::de::DeserializeOwned + Send + 'static>(
    request: Request<Incoming>,
    limit: usize,
    save: fn(T) -> Result<()>,
) -> WebResult<()> {
    let headers = request.headers();
    if headers.get(header::HOST).is_none_or(|v| v != ADDRESS)
        || headers
            .get(header::ORIGIN)
            .is_none_or(|v| v != "http://192.168.77.1:8080")
    {
        return Err((
            StatusCode::FORBIDDEN,
            anyhow::anyhow!("Open the page directly on the device over USB."),
        ));
    }
    if headers
        .get(header::CONTENT_TYPE)
        .is_none_or(|v| v != "application/json")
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
    })?;
    let form = serde_json::from_slice(&body.to_bytes()).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            anyhow::anyhow!("Invalid settings."),
        )
    })?;
    tokio::task::spawn_blocking(move || save(form))
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                anyhow::anyhow!("Could not save settings."),
            )
        })?
        .map_err(|error| (StatusCode::BAD_REQUEST, error))
}

async fn upload(request: Request<Incoming>) -> WebResult<[u8; 16]> {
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
        request
            .into_body()
            .map_err(io::Error::other)
            .into_data_stream(),
    );
    ota::install_zip(reader, None, |_| Ok(()))
        .await
        .map_err(|error| {
            let status = if error.is::<ota::Conflict>() {
                StatusCode::CONFLICT
            } else if error.is::<tokio::time::error::Elapsed>() {
                StatusCode::REQUEST_TIMEOUT
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, error)
        })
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
