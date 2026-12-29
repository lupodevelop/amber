//! amber's in-guest exec agent.
//!
//! Baked into a template's initramfs and run as its command. On boot it prints
//! the readiness marker (so amber snapshots the template right here, *before* any
//! host connection exists — vsock state can't be snapshotted), then blocks. When
//! the template is restored for an `exec`, it dials the host over AF_VSOCK, reads
//! one command, runs it under `sh -c`, and streams the result back framed:
//!
//!   host -> agent:  [len: u32-le][command bytes], then the command's stdin:
//!                   [len: u32-le][bytes] in one piece, or len = u32::MAX and
//!                   [len: u32-le][bytes] chunks up to an empty one
//!   agent -> host:  [tag: u8][len: u32-le][payload]   repeated
//!                   tag 0 = this agent takes chunks (empty, sent first),
//!                   1 = stdout, 2 = stderr, 3 = exit (payload = rc i32-le)
//!
//! stdout and stderr are distinct streams and the exit code is a structured
//! frame — no in-band marker to misparse, and binary output passes through clean.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const AF_VSOCK: libc::c_int = 40;
const HOST_CID: libc::c_uint = 2; // VMADDR_CID_HOST
const EXEC_PORT: libc::c_uint = 1;
const READY: &[u8] = b"__AMBER_READY__\n";

/// Dial the host's exec port over AF_VSOCK. Retries: the virtio-vsock device is
/// probed asynchronously, so an early connect can see ENODEV; and on a restored
/// fork the host listener may attach a beat after the guest resumes. Give it a
/// few seconds before giving up.
fn dial_host() -> File {
    let mut last = String::new();
    for _ in 0..100 {
        let fd = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            last = std::io::Error::last_os_error().to_string();
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        }
        let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        addr.svm_family = AF_VSOCK as libc::sa_family_t;
        addr.svm_port = EXEC_PORT;
        addr.svm_cid = HOST_CID;
        let rc = unsafe {
            libc::connect(
                fd,
                &addr as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            return unsafe { File::from_raw_fd(fd) };
        }
        last = std::io::Error::last_os_error().to_string();
        unsafe { libc::close(fd) };
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    eprintln!("amber-agent: vsock connect (cid={HOST_CID} port={EXEC_PORT}) failed: {last}");
    std::process::exit(1);
}

fn write_frame(sock: &Mutex<File>, tag: u8, payload: &[u8]) {
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    let mut g = sock.lock().unwrap();
    let _ = g.write_all(&hdr);
    let _ = g.write_all(payload);
    let _ = g.flush();
}

/// Read exactly `n` bytes, or fewer on EOF.
fn read_n(r: &mut impl Read, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let mut off = 0;
    while off < n {
        match r.read(&mut buf[off..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => off += k,
        }
    }
    buf.truncate(off);
    buf
}

/// Read a u32-le length; 0 on EOF.
fn read_len(r: &mut impl Read) -> u32 {
    read_n(r, 4).try_into().map_or(0, u32::from_le_bytes)
}

/// Copy `tag`-framed chunks from a child pipe to the host until EOF.
fn pump(mut pipe: impl Read, sock: Arc<Mutex<File>>, tag: u8) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => write_frame(&sock, tag, &buf[..n]),
        }
    }
}

fn main() {
    // Snapshot point: announce readiness on the console, then dial. amber captures
    // the template here, so the restored fork resumes exactly at the dial.
    let _ = std::io::stdout().write_all(READY);
    let _ = std::io::stdout().flush();

    // Normally dial the host over vsock. AMBER_AGENT_FD=<fd> instead adopts an
    // already-connected fd — used by the protocol test, which has no vsock.
    let conn = match std::env::var("AMBER_AGENT_FD").ok().and_then(|s| s.parse::<i32>().ok()) {
        Some(fd) => unsafe { File::from_raw_fd(fd) },
        None => dial_host(),
    };
    let mut host = conn.try_clone().expect("clone the host connection");
    let sock = Arc::new(Mutex::new(conn));
    write_frame(&sock, 0, b"");

    let clen = read_len(&mut host);
    let cmd = read_n(&mut host, clen as usize);
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(std::ffi::OsStr::from_bytes(&cmd))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            write_frame(&sock, 3, &127i32.to_le_bytes()); // shell not found
            return;
        }
    };

    // The input arrives while the command runs, and may outlast it: this thread is
    // not joined. What the command does not read is dropped.
    let mut sin = child.stdin.take().unwrap();
    std::thread::spawn(move || {
        let len = read_len(&mut host);
        if len != u32::MAX {
            let _ = sin.write_all(&read_n(&mut host, len as usize));
            return;
        }
        loop {
            let chunk = match read_len(&mut host) {
                0 => break,
                len => read_n(&mut host, len as usize),
            };
            let _ = sin.write_all(&chunk);
        }
    });

    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let so = sock.clone();
    let se = sock.clone();
    let h_out = std::thread::spawn(move || pump(out, so, 1));
    let h_err = std::thread::spawn(move || pump(err, se, 2));
    let _ = h_out.join();
    let _ = h_err.join();

    // A command killed by a signal reports 128 plus its number, as a shell does.
    let rc = child.wait().map_or(-1, |s| s.code().unwrap_or(128 + s.signal().unwrap_or(0)));
    write_frame(&sock, 3, &rc.to_le_bytes());
}
