mod upload;

use crate::{
    AppError, AppResult,
    config::Provisioning,
    mail::Mailer,
    store::{Accounts, Login, SESSION_AGE, SharedStore, Store, TERMS_VERSION, with_store},
};
use anyhow::{Context, Result};
use c2kit_common::DeviceProvision;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Value, json};
use std::{convert::Infallible, path::PathBuf, sync::Arc, time::Duration};
use tokio::{fs, net::TcpListener, sync::Mutex, time::timeout};

const HTTP_LIMIT: usize = 8192;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const TERMS_ORIGIN: &str = "https://c2kit.ca";
const TERMS_DOCUMENT: &str = include_str!("../terms/v1.txt");

type Reply = Response<Full<Bytes>>;

pub struct Dashboard {
    pub mail: Option<Arc<Mailer>>,
    pub origin: String,
    pub root: PathBuf,
    pub store: SharedStore,
    pub accounts: Arc<Mutex<Accounts>>,
    pub provisioning: Option<Arc<Provisioning>>,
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

    async fn handle(&self, request: Request<Incoming>) -> AppResult<Reply> {
        let (parts, body) = request.into_parts();
        let path = parts.uri.path();
        let token = session_token(&parts.headers).to_owned();
        match parts.method {
            Method::GET => return self.get(path, token).await,
            Method::POST => (),
            _ => {
                return Err(AppError::Rejected(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "Method not allowed.",
                ));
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
            let id = id
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or(AppError::Rejected(
                    StatusCode::BAD_REQUEST,
                    "Invalid device ID.",
                ))?;
            return self.upload_firmware(id, token, &parts.headers, body).await;
        }
        let data = read_json(&parts.headers, body).await?;
        let secure = self.origin.starts_with("https://");
        match path {
            "/api/register"
            | "/api/login"
            | "/api/request-reset"
            | "/api/reset-password"
            | "/api/verify-email" => self.auth(path, data, token, secure).await,
            "/api/device/diagnostic" => self.diagnostic(token, data).await,
            _ => {
                let path = path.to_owned();
                let provisioning = self.provisioning.clone();
                with_store(self.store.clone(), move |store| {
                    post(store, &path, &data, &token, secure, provisioning.as_deref())
                })
                .await
            }
        }
    }

    async fn get(&self, path: &str, token: String) -> AppResult<Reply> {
        match path {
            "/" => self.asset("index.html", "text/html; charset=utf-8").await,
            "/app.css" => self.asset("app.css", "text/css; charset=utf-8").await,
            "/app.js" | "/terminal.js" | "/usb.js" => {
                self.asset(&path[1..], "text/javascript; charset=utf-8")
                    .await
            }
            "/img/c2kit.png" | "/img/favicon.png" => self.asset(&path[1..], "image/png").await,
            "/api/terms" => {
                let terms = (self.origin == TERMS_ORIGIN)
                    .then(|| json!({ "version": TERMS_VERSION, "text": TERMS_DOCUMENT }));
                Ok(json_reply(StatusCode::OK, json!(terms)))
            }
            "/api/device" => {
                with_store(self.store.clone(), move |store| {
                    let username = store.account(&token, "Sign in to view your devices.")?;
                    Ok(json_reply(StatusCode::OK, store.devices(&username)?))
                })
                .await
            }
            _ => Err(AppError::Rejected(StatusCode::NOT_FOUND, "Page not found.")),
        }
    }

    async fn diagnostic(&self, token: String, data: Value) -> AppResult<Reply> {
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
        let result = timeout(Duration::from_secs(30), reply)
            .await
            .map_err(|_| {
                AppError::Rejected(
                    StatusCode::GATEWAY_TIMEOUT,
                    "The device did not return output in time.",
                )
            })?
            .map_err(|_| {
                AppError::Rejected(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The device connection closed.",
                )
            })?;
        Ok(json_reply(
            StatusCode::OK,
            json!({
                "success": result.success,
                "output": result.detail,
            }),
        ))
    }

    async fn auth(&self, path: &str, data: Value, token: String, secure: bool) -> AppResult<Reply> {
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
            if data["accepted"].as_bool() != Some(true)
                || data["lawful_use"].as_bool() != Some(true)
            {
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
        let (reply, link, background) = with_store(self.accounts.clone(), move |accounts| {
            if matches!(path.as_str(), "/api/register" | "/api/request-reset") && !enabled {
                return Err(disabled());
            }
            let email = field(&data, "email");
            let (reply, link) = match path.as_str() {
                "/api/login" => match accounts.login(email, field(&data, "password"), &token)? {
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
                    accounts.register(email, confirmed_password(&data)?, terms_version)?,
                ),
                "/api/request-reset" => (no_content(), accounts.request_reset(email)?),
                "/api/verify-email" => {
                    accounts.verify_email(field(&data, "token"))?;
                    (no_content(), None)
                }
                "/api/reset-password" => {
                    accounts.reset_password(field(&data, "token"), confirmed_password(&data)?)?;
                    (with_cookie(no_content(), "", 0, secure), None)
                }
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

async fn read_json(headers: &HeaderMap, body: Incoming) -> AppResult<Value> {
    if headers
        .get(header::CONTENT_TYPE)
        .is_none_or(|value| value != "application/json")
    {
        return Err(AppError::Rejected(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected JSON.",
        ));
    }
    let body = timeout(HTTP_TIMEOUT, Limited::new(body, HTTP_LIMIT).collect())
        .await
        .map_err(|_| AppError::Rejected(StatusCode::REQUEST_TIMEOUT, "Request body timed out."))?
        .map_err(|error| {
            if error.is::<LengthLimitError>() {
                AppError::Rejected(StatusCode::PAYLOAD_TOO_LARGE, "Request body is too large.")
            } else {
                AppError::Rejected(StatusCode::BAD_REQUEST, "Could not read the request body.")
            }
        })?;
    serde_json::from_slice::<Value>(&body.to_bytes())
        .ok()
        .filter(Value::is_object)
        .ok_or(AppError::Rejected(
            StatusCode::BAD_REQUEST,
            "Expected a JSON object.",
        ))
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
    provisioning: Option<&Provisioning>,
) -> AppResult<Reply> {
    match path {
        "/api/provision" => {
            let username = store.account(token, "Sign in to provision a device.")?;
            let settings = provisioning.ok_or(AppError::Rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                "The device TLS listener is disabled.",
            ))?;
            let id = device_id(&data["id"])?;
            let device_key = match data.get("device_key") {
                Some(Value::String(key)) => {
                    store.verify_device_key(&username, id, key)?;
                    key.clone()
                }
                Some(_) => {
                    return Err(AppError::Rejected(
                        StatusCode::BAD_REQUEST,
                        "Invalid device key.",
                    ));
                }
                None => store.issue_device_key(&username, Some(id))?.1,
            };
            let bundle = DeviceProvision {
                server: settings.server.clone(),
                port: settings.port,
                device_key,
                ca_pem: settings.ca_pem.clone(),
            };
            Ok(json_reply(StatusCode::OK, json!(bundle)))
        }
        "/api/logout" => {
            store.logout(token)?;
            Ok(with_cookie(no_content(), "", 0, secure))
        }
        "/api/device/key" => {
            let username = store.account(token, "Sign in to create a device key.")?;
            let (id, key) = store.issue_device_key(&username, None)?;
            Ok(json_reply(StatusCode::OK, json!({ "id": id, "key": key })))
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
