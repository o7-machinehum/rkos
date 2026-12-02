use crate::{
    AppError, AppResult,
    store::{SESSION_AGE, SharedStore, Store, with_store},
};
use anyhow::{Context, Result, bail};
use c2kit_common::parse_port;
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
use tokio::{fs, net::TcpListener, time::timeout};

const HTTP_LIMIT: usize = 8192;
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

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
    pub origin: String,
    pub root: PathBuf,
    pub store: SharedStore,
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
        if !matches!(parts.method, Method::GET | Method::POST) {
            return Err(AppError::Rejected(
                StatusCode::NOT_IMPLEMENTED,
                "Method not allowed.",
            ));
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
        let path = parts.uri.to_string();
        let token = session_token(&parts.headers).to_owned();
        if parts.method == Method::GET {
            match path.as_str() {
                "/" => return self.asset("index.html", "text/html; charset=utf-8").await,
                "/app.css" => return self.asset("app.css", "text/css; charset=utf-8").await,
                "/app.js" => return self.asset("app.js", "text/javascript; charset=utf-8").await,
                "/img/c2kit.png" => return self.asset("img/c2kit.png", "image/png").await,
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
        with_store(self.store.clone(), move |store| {
            post(store, &path, &data, &token, secure)
        })
        .await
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
        "/api/register" => {
            let username = field(data, "username").to_ascii_lowercase();
            store.register(&username, field(data, "password"))?;
            Ok(no_content())
        }
        "/api/login" => {
            let username = field(data, "username").to_ascii_lowercase();
            let replace = field(data, "replace_recovery_key") == "yes";
            let (token, key) = store.login(&username, field(data, "password"), token, replace)?;
            let reply = match key {
                Some(key) => json_reply(StatusCode::OK, json!({ "recoveryKey": key })),
                None => no_content(),
            };
            Ok(with_cookie(reply, &token, SESSION_AGE, secure))
        }
        "/api/recover" => {
            let username = field(data, "username").to_ascii_lowercase();
            let key = field(data, "recovery_key").to_ascii_lowercase();
            let key = store.recover(&username, &key, field(data, "password"))?;
            let reply = json_reply(StatusCode::OK, json!({ "recoveryKey": key }));
            Ok(with_cookie(reply, "", 0, secure))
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
