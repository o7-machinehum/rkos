use crate::{
    AppError, AppResult,
    config::DeviceSettings,
    mail::Mailer,
    store::{Login, SESSION_AGE, SharedStore, Store, TERMS_VERSION, hex, with_store},
};
use anyhow::{Context, Result, bail, ensure};
use c2kit_common::{
    DeviceAction, DeviceProvision, VisionSettings, parse_port,
    FIRMWARE_TRANSFER_TIMEOUT, MAX_FIRMWARE_ZIP_BYTES, valid_device_host,
};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use openssl::{sha::Sha256, x509::X509};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{fs, io::AsyncWriteExt, net::TcpListener, time::timeout};

const HTTP_LIMIT: usize = 8192;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const TERMS_ORIGIN: &str = "https://c2kit.ca";
const TERMS_DOCUMENT: &str = include_str!("../terms/v1.txt");

type Reply = Response<Full<Bytes>>;

pub fn canonical_origin(origin: &str) -> Result<String> {
    let Some((scheme @ ("http" | "https"), authority)) = origin.split_once("://") else {
        bail!("Use http://127.0.0.1 locally or an HTTPS origin.");
    };
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    if !host
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || host.len() > 253
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        || (scheme == "http" && host != "127.0.0.1")
        || (host != authority
            && (port.is_empty()
                || port.len() > 5
                || !port.bytes().all(|byte| byte.is_ascii_digit())))
    {
        bail!("Use http://127.0.0.1 locally or an HTTPS origin.");
    }
    let host = host.to_ascii_lowercase();
    let default_port = if scheme == "https" { 443 } else { 80 };
    let port = if port.is_empty() {
        default_port
    } else {
        parse_port(port)?.get()
    };
    if port == default_port {
        Ok(format!("{scheme}://{host}"))
    } else {
        Ok(format!("{scheme}://{host}:{port}"))
    }
}

pub struct Dashboard {
    pub mail: Option<Arc<Mailer>>,
    pub origin: String,
    pub root: PathBuf,
    pub store: SharedStore,
    pub provisioning: Option<Arc<Provisioning>>,
}

pub struct Provisioning {
    server: String,
    port: NonZeroU16,
    ca_pem: Option<String>,
}

impl Provisioning {
    pub fn from_settings(config: &DeviceSettings, directory: &Path, origin: &str) -> Result<Self> {
        let dashboard_host = origin
            .split_once("://")
            .unwrap()
            .1
            .split(':')
            .next()
            .unwrap();
        let server = config.public_host.as_deref().unwrap_or(dashboard_host);
        ensure!(
            valid_device_host(server),
            "Set device.public_host to the public DNS name or IPv4 address."
        );
        let certificate = config
            .tls_cert
            .as_ref()
            .context("Missing device TLS certificate.")?;
        let ca_pem = if let Some(path) = &config.provision_ca {
            Some(std::fs::read_to_string(directory.join(path)).context("Read provisioning CA.")?)
        } else {
            let pem = std::fs::read(directory.join(certificate))?;
            let cert = X509::from_pem(&pem)?;
            let key = cert.public_key()?;
            if cert.subject_name().to_der()? == cert.issuer_name().to_der()? && cert.verify(&key)? {
                Some(String::from_utf8(cert.to_pem()?)?)
            } else {
                None
            }
        };
        if let Some(pem) = &ca_pem {
            ensure!(
                pem.len() <= 24 * 1024 && !X509::stack_from_pem(pem.as_bytes())?.is_empty(),
                "Provisioning CA must be a PEM certificate or chain of at most 24 KiB."
            );
        }
        Ok(Self {
            server: server.to_owned(),
            port: config.port.context("Missing device TLS port.")?,
            ca_pem,
        })
    }
}

pub async fn serve(listener: TcpListener, app: Dashboard) -> Result<()> {
    let app = Arc::new(app);
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .context("Could not accept dashboard connection")?;
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let app = Arc::clone(&app);
                async move { Ok::<_, Infallible>(app.reply(request).await) }
            });
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HTTP_TIMEOUT)
                .max_buf_size(HTTP_LIMIT)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

impl Dashboard {
    async fn reply(&self, request: Request<Incoming>) -> Reply {
        match self.handle(request).await {
            Ok(reply) => reply,
            Err(AppError::Rejected(status, message)) => {
                json_reply(status, json!({ "error": message }))
            }
            Err(AppError::Internal(error)) => {
                eprintln!("Request failed: {error:#}");
                json_reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "An internal error occurred." }),
                )
            }
        }
    }

    async fn upload_firmware(
        &self, id: i64, token: String, headers: &HeaderMap, body: Incoming,
    ) -> AppResult<Reply> {
        let directory = with_store(self.store.clone(), {
            let token = token.clone();
            move |store| {
                let username = store.account(&token, "Sign in to manage firmware.")?;
                store.firmware_upload_dir(&username, id)
            }
        }).await?;
        if headers.get(header::CONTENT_TYPE).is_none_or(|value| value != "application/zip") {
            return Err(AppError::Rejected(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Upload a firmware ZIP."));
        }
        let bytes = headers.get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
            .ok_or(AppError::Rejected(StatusCode::LENGTH_REQUIRED, "Missing ZIP size."))?;
        if bytes > MAX_FIRMWARE_ZIP_BYTES {
            return Err(AppError::Rejected(StatusCode::PAYLOAD_TOO_LARGE, "Firmware ZIP is too large."));
        }
        let (archive, sha256) = timeout(FIRMWARE_TRANSFER_TIMEOUT, receive_firmware(directory, body, bytes))
            .await.map_err(|_| AppError::Rejected(StatusCode::REQUEST_TIMEOUT, "Firmware upload timed out."))??;
        with_store(self.store.clone(), move |store| {
            let username = store.account(&token, "Sign in to manage firmware.")?;
            store.queue_firmware_upload(&username, id, archive, bytes, sha256)?;
            Ok(no_content())
        }).await
    }

    async fn handle(&self, request: Request<Incoming>) -> AppResult<Reply> {
        let (parts, body) = request.into_parts();
        if !matches!(parts.method, Method::GET | Method::POST) {
            return Err(AppError::Rejected(
                StatusCode::NOT_IMPLEMENTED,
                "Method not allowed.",
            ));
        }

        let path = parts.uri.to_string();
        let token = session_token(&parts.headers).to_owned();
        if parts.method == Method::GET {
            match path.as_str() {
                "/" | "/provision" => {
                    return self.asset("index.html", "text/html; charset=utf-8").await;
                }
                "/app.css" => return self.asset("app.css", "text/css; charset=utf-8").await,
                "/app.js" => return self.asset("app.js", "text/javascript; charset=utf-8").await,
                "/api/terms" => {
                    let terms = (self.origin == TERMS_ORIGIN)
                        .then(|| json!({ "version": TERMS_VERSION, "text": TERMS_DOCUMENT }));
                    return Ok(json_reply(StatusCode::OK, json!(terms)));
                }
                "/img/c2kit.png" => return self.asset("img/c2kit.png", "image/png").await,
                "/img/favicon.png" => return self.asset("img/favicon.png", "image/png").await,
                "/api/device" => {
                    return with_store(self.store.clone(), move |store| {
                        let username = store.account(&token, "Sign in to view your devices.")?;
                        Ok(json_reply(StatusCode::OK, store.devices(&username)?))
                    })
                    .await;
                }
                _ => return Err(AppError::Rejected(StatusCode::NOT_FOUND, "Page not found.")),
            }
        }

        if parts
            .headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            != Some(self.origin.as_str())
        {
            return Err(AppError::Rejected(
                StatusCode::FORBIDDEN,
                "Request must come from the dashboard origin.",
            ));
        }
        if let Some(id) = path.strip_prefix("/api/device/firmware/") {
            let id = id.parse::<i64>().ok().filter(|id| *id > 0)
                .ok_or(AppError::Rejected(StatusCode::BAD_REQUEST, "Invalid device ID."))?;
            return self.upload_firmware(id, token, &parts.headers, body).await;
        }
        let body = match timeout(HTTP_TIMEOUT, Limited::new(body, HTTP_LIMIT).collect()).await {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(error)) if error.is::<LengthLimitError>() => {
                return Err(AppError::Rejected(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Request body is too large.",
                ));
            }
            Ok(Err(_)) => {
                return Err(AppError::Rejected(
                    StatusCode::BAD_REQUEST,
                    "Could not read the request body.",
                ));
            }
            Err(_) => {
                return Err(AppError::Rejected(
                    StatusCode::REQUEST_TIMEOUT,
                    "Request body timed out.",
                ));
            }
        };
        let data = if parts
            .headers
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value == "application/json")
        {
            serde_json::from_slice::<Value>(&body)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_default()
        } else {
            Value::Null
        };
        let secure = self.origin.starts_with("https://");
        if matches!(
            path.as_str(),
            "/api/register" | "/api/login" | "/api/request-reset"
        ) {
            return self.email_or_login(&path, data, token, secure).await;
        }
        if path == "/api/provision" {
            let provisioning = self.provisioning.clone();
            return with_store(self.store.clone(), move |store| {
                let username = store.account(&token, "Sign in to provision a device.")?;
                let provisioning = provisioning.ok_or(AppError::Rejected(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The device TLS listener is disabled.",
                ))?;
                if !data.is_object() {
                    return Err(AppError::Rejected(
                        StatusCode::BAD_REQUEST,
                        "Expected device setup data.",
                    ));
                }
                let id = data.get("id").map(device_id).transpose()?;
                let (id, device_key) = if let Some(key) = data.get("device_key") {
                    let (Some(id), Some(key)) = (id, key.as_str()) else {
                        return Err(AppError::Rejected(
                            StatusCode::BAD_REQUEST,
                            "Provide a device ID and its key.",
                        ));
                    };
                    store.verify_device_key(&username, id, key)?;
                    (id, key.to_owned())
                } else {
                    store.issue_device_key(&username, id)?
                };
                let bundle = DeviceProvision {
                    server: provisioning.server.clone(),
                    port: provisioning.port,
                    device_key,
                    ca_pem: provisioning.ca_pem.clone(),
                };
                Ok(json_reply(
                    StatusCode::OK,
                    json!({"id": id, "bundle": bundle}),
                ))
            })
            .await;
        }
        if path == "/api/device/vision" {
            return with_store(self.store.clone(), move |store| {
                let username = store.account(&token, "Sign in to manage models.")?;
                let id = device_id(&data["id"])?;
                let settings: VisionSettings = serde_json::from_value(data["settings"].clone())
                    .ok()
                    .filter(|settings: &VisionSettings| {
                        settings.trigger_class.is_none_or(|class| class < 80)
                    })
                    .ok_or(AppError::Rejected(
                        StatusCode::BAD_REQUEST,
                        "Invalid model settings.",
                    ))?;
                store.queue_job(&username, id, &DeviceAction::Vision { settings })?;
                Ok(no_content())
            })
            .await;
        }
        if path == "/api/device/diagnostic" {
            let reply = with_store(self.store.clone(), move |store| {
                let username = store.account(&token, "Sign in to use the remote shell.")?;
                let id = device_id(&data["id"])?;
                let command = field(&data, "command");
                if !(1..=1024).contains(&command.len()) {
                    return Err(AppError::Rejected(
                        StatusCode::BAD_REQUEST,
                        "Enter a command of up to 1024 bytes.",
                    ));
                }
                store.start_diagnostic(&username, id, command.to_owned())
            })
            .await?;
            let result = timeout(Duration::from_secs(30), reply).await
                .map_err(|_| AppError::Rejected(StatusCode::GATEWAY_TIMEOUT, "The device did not return output in time."))?
                .map_err(|_| AppError::Rejected(StatusCode::SERVICE_UNAVAILABLE, "The device connection closed."))?;
            return Ok(json_reply(StatusCode::OK, json!({
                "success": result.success,
                "output": result.detail,
            })));
        }
        with_store(self.store.clone(), move |store| {
            post(store, &path, &data, &token, secure)
        })
        .await
    }

    async fn email_or_login(
        &self,
        path: &str,
        data: Value,
        token: String,
        secure: bool,
    ) -> AppResult<Reply> {
        let disabled = || {
            AppError::Rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                "Email delivery is not configured.",
            )
        };
        let path = path.to_owned();
        let mail = self.mail.clone();
        let enabled = mail.is_some();
        let terms_version = if path == "/api/register" && self.origin == TERMS_ORIGIN {
            if data["accepted"].as_bool() != Some(true) || data["lawful_use"].as_bool() != Some(true) {
                return Err(AppError::Rejected(
                    StatusCode::BAD_REQUEST,
                    "Confirm both statements to create an account.",
                ));
            }
            if field(&data, "terms_version") != TERMS_VERSION {
                return Err(AppError::Rejected(
                    StatusCode::CONFLICT,
                    "The terms changed. Reload the page and review the current version.",
                ));
            }
            Some(TERMS_VERSION)
        } else {
            None
        };
        let (reply, link, background) = with_store(self.store.clone(), move |store| {
            if path != "/api/login" && !enabled {
                return Err(disabled());
            }
            let email = field(&data, "email");
            let (reply, link) = match path.as_str() {
                "/api/login" => match store.login(email, field(&data, "password"), &token)? {
                    Login::Session(session) => (
                        with_cookie(no_content(), &session, SESSION_AGE, secure),
                        None,
                    ),
                    Login::Verify(link) if enabled => (
                        json_reply(StatusCode::OK, json!({ "verificationRequired": true })),
                        link,
                    ),
                    Login::Verify(_) => return Err(disabled()),
                },
                "/api/register" => (
                    no_content(),
                    store.register(email, confirmed_password(&data)?, terms_version)?,
                ),
                "/api/request-reset" => (no_content(), store.request_reset(email)?),
                _ => unreachable!(),
            };
            Ok((reply, link, path == "/api/request-reset"))
        })
        .await?;
        if let Some(link) = link {
            let mail = mail.ok_or_else(disabled)?;
            if background {
                tokio::spawn(async move {
                    if let Err(error) = mail.send(link).await {
                        eprintln!("Could not send password reset email: {error:#}");
                    }
                });
            } else {
                mail.send(link).await.map_err(|error| {
                    eprintln!("Could not send verification email: {error:#}");
                    AppError::Rejected(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Could not send the verification email. Try again in a minute.",
                    )
                })?;
            }
        }
        Ok(reply)
    }

    async fn asset(&self, file: &str, content_type: &'static str) -> AppResult<Reply> {
        let bytes = fs::read(self.root.join(file))
            .await
            .map_err(|_| AppError::Rejected(StatusCode::NOT_FOUND, "Frontend file not found."))?;
        Ok(response(StatusCode::OK, content_type, bytes.into()))
    }
}

fn field<'a>(data: &'a Value, name: &str) -> &'a str {
    data.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn confirmed_password(data: &Value) -> AppResult<&str> {
    let password = field(data, "password");
    if password != field(data, "password_confirmation") {
        return Err(AppError::Rejected(
            StatusCode::BAD_REQUEST,
            "Passwords do not match.",
        ));
    }
    Ok(password)
}

async fn receive_firmware(
    directory: PathBuf, mut body: Incoming, bytes: u64,
) -> AppResult<(tempfile::NamedTempFile, String)> {
    let invalid = || AppError::Rejected(StatusCode::BAD_REQUEST, "Upload a complete firmware ZIP.");
    let magic = b"PK\x03\x04";
    if bytes < magic.len() as u64 {
        return Err(invalid());
    }
    fs::create_dir_all(&directory).await.context("Create firmware upload directory.")?;
    let archive = tempfile::NamedTempFile::new_in(directory).context("Create firmware upload.")?;
    let mut file = fs::File::from_std(archive.reopen().context("Open firmware upload.")?);
    let mut sha = Sha256::new();
    let mut received = 0;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.map_err(|_| invalid())?.into_data() else { continue };
        let offset = received.min(magic.len() as u64) as usize;
        let count = data.len().min(magic.len() - offset);
        if data[..count] != magic[offset..offset + count] {
            return Err(invalid());
        }
        received += data.len() as u64;
        if received > bytes {
            return Err(invalid());
        }
        sha.update(&data);
        file.write_all(&data).await.context("Write firmware upload.")?;
    }
    if received != bytes {
        return Err(invalid());
    }
    file.flush().await.context("Finish firmware upload.")?;
    Ok((archive, hex(&sha.finish())))
}

fn device_id(value: &Value) -> AppResult<i64> {
    value.as_i64().ok_or(AppError::Rejected(
        StatusCode::BAD_REQUEST,
        "Invalid device ID.",
    ))
}

fn post(
    store: &mut Store,
    path: &str,
    data: &Value,
    token: &str,
    secure: bool,
) -> AppResult<Reply> {
    match path {
        "/api/verify-email" => {
            store.verify_email(field(data, "token"))?;
            Ok(no_content())
        }
        "/api/reset-password" => {
            store.reset_password(field(data, "token"), confirmed_password(data)?)?;
            Ok(with_cookie(no_content(), "", 0, secure))
        }
        "/api/logout" => {
            store.logout(token)?;
            Ok(with_cookie(no_content(), "", 0, secure))
        }
        "/api/device/key" => {
            let username = store.account(token, "Sign in to create a device key.")?;
            let id = data.get("id").map(device_id).transpose()?;
            Ok(json_reply(StatusCode::OK, store.device_key(&username, id)?))
        }
        "/api/device/rename" | "/api/device/delete" => {
            let username = store.account(token, "Sign in to manage your devices.")?;
            let id = device_id(&data["id"])?;
            if path == "/api/device/delete" {
                store.delete_device(&username, id)?;
            } else {
                let name = data["name"].as_str().ok_or(AppError::Rejected(
                    StatusCode::BAD_REQUEST,
                    "A device name is required.",
                ))?;
                if name.len() > 256 || name.contains(['\r', '\n', '\0']) {
                    return Err(AppError::Rejected(
                        StatusCode::BAD_REQUEST,
                        "Use a single-line name of up to 256 bytes.",
                    ));
                }
                store.rename_device(&username, id, name)?;
            }
            Ok(no_content())
        }
        _ => Err(AppError::Rejected(StatusCode::NOT_FOUND, "Page not found.")),
    }
}

fn session_token(headers: &HeaderMap) -> &str {
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').find_map(|part| {
                part.trim_start_matches([' ', '\t'])
                    .strip_prefix("c2kit_session=")
            })
        })
        .unwrap_or_default()
}

fn with_cookie(mut reply: Reply, token: &str, age: i64, secure: bool) -> Reply {
    let secure = if secure { "; Secure" } else { "" };
    let cookie =
        format!("c2kit_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}{secure}");
    reply
        .headers_mut()
        .insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    reply
}

fn no_content() -> Reply {
    response(StatusCode::NO_CONTENT, "application/json", Bytes::new())
}

fn json_reply(status: StatusCode, data: Value) -> Reply {
    response(status, "application/json", data.to_string().into())
}

fn response(status: StatusCode, content_type: &'static str, bytes: Bytes) -> Reply {
    let mut reply = Response::new(Full::new(bytes));
    *reply.status_mut() = status;
    let headers = reply.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
    );
    reply
}
