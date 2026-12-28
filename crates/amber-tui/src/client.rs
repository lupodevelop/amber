//! Minimal amberd client: one request per connection, same framing as the CLI.
//!
//! The CLI's own client lives in the `ambervm` binary and is entangled with its
//! streaming paths; the TUI only needs request/reply, which is ~30 lines here.

use amber_proto::{
    read_frame, write_frame, write_request, Reply, Request, TAG_REPLY, TAG_STDERR, TAG_STDIN,
    TAG_STDOUT,
};
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

fn connect() -> io::Result<UnixStream> {
    let s = UnixStream::connect(amber_proto::socket_path())?;
    // A hung daemon must not freeze the UI thread: every call is bounded.
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    Ok(s)
}

pub fn request(req: &Request) -> io::Result<Reply> {
    let mut s = connect()?;
    write_request(&mut s, req)?;
    match read_frame(&mut s)? {
        Some((TAG_REPLY, payload)) => Ok(serde_json::from_slice(&payload)?),
        Some((tag, _)) => Err(io::Error::new(io::ErrorKind::InvalidData, format!("unexpected frame {tag}"))),
        None => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed")),
    }
}

pub fn running() -> bool {
    connect().is_ok()
}

/// Attach to a VM's console: backlog then live output, on a connection held
/// open. Returns the write half, so keystrokes can go back the other way.
///
/// This is not the request/reply path above: the reply never comes as a single
/// frame, so the connection has to be owned for as long as the attach lasts.
pub fn attach(id: &str, tx: mpsc::Sender<Vec<u8>>) -> io::Result<UnixStream> {
    let mut s = connect()?;
    // A read timeout would tear down a quiet console. Either side closing the
    // socket ends the read instead.
    s.set_read_timeout(None)?;
    write_request(&mut s, &Request::Attach { id: id.to_string() })?;
    let keys = s.try_clone()?;
    std::thread::spawn(move || pump(s, tx));
    Ok(keys)
}

/// Send one chunk of keystrokes to an attached console.
pub fn send_keys(s: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    write_frame(s, TAG_STDIN, bytes)
}

fn pump(mut s: UnixStream, tx: mpsc::Sender<Vec<u8>>) {
    // Raw bytes: the terminal parser on the other end needs the escape sequences
    // intact, so nothing is interpreted or split into lines here.
    loop {
        match read_frame(&mut s) {
            Ok(Some((TAG_STDOUT | TAG_STDERR, payload))) => {
                if tx.send(payload).is_err() {
                    return;
                }
            }
            Ok(Some((TAG_REPLY, payload))) => {
                if let Ok(Reply::Error { message }) = serde_json::from_slice(&payload) {
                    let _ = tx.send(message.into_bytes());
                }
                return;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return,
        }
    }
}
