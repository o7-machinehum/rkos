//! One local connection per operation means a service restart needs no reconnect state.
use crate::protocol::*;
use bytemuck::{bytes_of, bytes_of_mut, Zeroable};
use socket2::{Domain, SockAddr, Socket, Type};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

pub struct Reply {
    pub result: u32,
    pub payload: Vec<u8>,
}

impl VisionRequest {
    pub fn new(operation: u32) -> Self {
        Self {
            version: VISION_VERSION,
            operation,
            ..Self::zeroed()
        }
    }

    pub fn send(&self) -> io::Result<Reply> {
        let mut stream = connect()?;
        stream.write_all(bytes_of(self))?;
        read_reply(stream)
    }
}

fn connect() -> io::Result<Socket> {
    // On Linux a full Unix listener queue can block connect before I/O timeouts apply.
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    let path = OsStr::from_bytes(VISION_SOCKET.to_bytes());
    socket.connect(&SockAddr::unix(path)?)?;
    socket.set_nonblocking(false)?;
    let timeout = Some(Duration::from_secs(3));
    socket.set_read_timeout(timeout)?;
    socket.set_write_timeout(timeout)?;
    Ok(socket)
}

fn read_reply(mut stream: impl Read) -> io::Result<Reply> {
    let mut header = VisionReply::zeroed();
    stream.read_exact(bytes_of_mut(&mut header))?;
    if header.version != VISION_VERSION || header.length > VISION_MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid vision reply",
        ));
    }
    let mut payload = vec![0; header.length as usize];
    stream.read_exact(&mut payload)?;
    Ok(Reply {
        result: header.result,
        payload,
    })
}
