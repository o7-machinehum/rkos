mod api;
mod controls;
mod http;
mod protocol;
mod status;
mod vision;

use socket2::{Domain, Socket, Type};
use status::Timings;
use std::io::{self, BufWriter, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

fn handle(stream: TcpStream, timings: &Mutex<Timings>) -> io::Result<()> {
    let start = Instant::now();
    let timeout = Some(Duration::from_secs(1));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let mut output = BufWriter::new(&stream);
    let request = match http::read_request(&stream) {
        Ok(request) => request,
        Err(error) => {
            error.response().write_to(&mut output)?;
            return output.flush();
        }
    };
    // Never hold the metrics lock during socket I/O.
    let metrics = *timings.lock().unwrap();
    let response = api::route(&request, metrics).unwrap_or_else(http::Error::response);
    response.write_to(&mut output)?;
    output.flush()?;
    if !request.post && response.status < 400 && request.path != "/" {
        timings
            .lock()
            .unwrap()
            .record(&request.path, start.elapsed());
    }
    Ok(())
}

fn worker(listener: &TcpListener, timings: &Mutex<Timings>) {
    for connection in listener.incoming() {
        match connection {
            Ok(stream) => {
                // Client disconnects are normal when switching dashboard tabs.
                let _ = handle(stream, timings);
            }
            Err(error) => {
                eprintln!("accept: {error}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn main() -> io::Result<()> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 80).into())?;
    socket.listen(8)?;
    let listener = TcpListener::from(socket);
    let timings = Mutex::new(Timings::default());
    // Serve status, preview and detection polls concurrently with bounded memory.
    thread::scope(|scope| {
        for _ in 0..2 {
            if let Err(error) = thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn_scoped(scope, || worker(&listener, &timings))
            {
                eprintln!("could not start additional HTTP worker: {error}");
                break;
            }
        }
        worker(&listener, &timings);
        Ok(())
    })
}
