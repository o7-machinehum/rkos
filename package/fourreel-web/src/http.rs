//! One HTTP/1.x request per connection. Bound memory and keep control requests unambiguous.
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::{self, Read, Write};

const HEADER_LIMIT: usize = 4096;
const BODY_LIMIT: usize = 2048;

pub struct Request {
    pub path: String,
    pub post: bool,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub struct Error {
    pub status: u16,
    message: String,
}

impl Error {
    pub fn new(status: u16, message: &str) -> Self {
        Self {
            status,
            message: message.to_owned(),
        }
    }

    pub fn response(self) -> Response {
        Response::json(self.status, json!({ "error": self.message }))
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Cow<'static, [u8]>,
}

impl Response {
    pub fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: value.to_string().into_bytes().into(),
        }
    }

    pub fn write_to(&self, mut stream: impl Write) -> io::Result<()> {
        write!(
            stream,
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\n",
            self.status,
            reason(self.status),
            self.content_type
        )?;
        if self.status != 204 {
            write!(stream, "Content-Length: {}\r\n", self.body.len())?;
        }
        stream.write_all(b"Cache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        stream.write_all(&self.body)
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn bad_request() -> Error {
    Error::new(400, "bad request")
}

fn too_large() -> Error {
    Error::new(413, "request too large")
}

fn content_length(value: &[u8]) -> Result<usize, Error> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return Err(bad_request());
    }
    let digits = std::str::from_utf8(value).map_err(|_| bad_request())?;
    digits
        .parse::<usize>()
        .ok()
        .filter(|n| *n <= BODY_LIMIT)
        .ok_or_else(too_large)
}

fn body_length(headers: &[httparse::Header], post: bool) -> Result<usize, Error> {
    let mut length = None;
    let mut control = false;
    for header in headers {
        if header.name.eq_ignore_ascii_case("Transfer-Encoding") {
            return Err(bad_request());
        }
        if header.name.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err(bad_request());
            }
            length = Some(content_length(header.value)?);
        }
        if header.name.eq_ignore_ascii_case("X-4reel-control") {
            if control || header.value != b"1" {
                return Err(bad_request());
            }
            control = true;
        }
    }
    if post && !control {
        return Err(Error::new(403, "dashboard control header required"));
    }
    Ok(length.unwrap_or(0))
}

pub fn read_request(mut stream: impl Read) -> Result<Request, Error> {
    let mut bytes = [0; HEADER_LIMIT];
    let mut used = 0;
    loop {
        if used == bytes.len() {
            return Err(too_large());
        }
        let count = stream.read(&mut bytes[used..]).map_err(|_| bad_request())?;
        if count == 0 {
            return Err(bad_request());
        }
        used += count;
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut parsed = httparse::Request::new(&mut headers);
        let end = match parsed.parse(&bytes[..used]).map_err(|_| bad_request())? {
            httparse::Status::Partial => continue,
            httparse::Status::Complete(end) => end,
        };
        let post = match parsed.method {
            Some("GET") => false,
            Some("POST") => true,
            _ => return Err(Error::new(405, "method not allowed")),
        };
        let path = parsed
            .path
            .filter(|p| p.starts_with('/'))
            .ok_or_else(bad_request)?;
        let path = path.split('?').next().unwrap_or_default();
        if path.len() >= 256 {
            return Err(too_large());
        }
        let length = body_length(parsed.headers, post)?;
        // The first socket read may have already consumed part of the body.
        let prefetched = length.min(used - end);
        let mut body = vec![0; length];
        body[..prefetched].copy_from_slice(&bytes[end..end + prefetched]);
        stream
            .read_exact(&mut body[prefetched..])
            .map_err(|_| bad_request())?;
        return Ok(Request {
            path: path.to_owned(),
            post,
            body,
        });
    }
}
