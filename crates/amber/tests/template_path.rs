use amber_proto::{read_frame, socket_path, write_reply, Reply, Request};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;

/// The template that `amber <args>`, run from `dir`, asks the daemon for.
fn requested_template(dir: &Path, args: &[&str]) -> String {
    let socket = dir.join(socket_path().file_name().unwrap());
    let daemon = UnixListener::bind(&socket).unwrap();
    let (seen, request) = channel();
    std::thread::spawn(move || {
        let (mut conn, _) = daemon.accept().unwrap();
        seen.send(read_frame(&mut conn).unwrap().unwrap().1).unwrap();
        write_reply(&mut conn, &Reply::Error { message: "seen".into() }).unwrap();
    });
    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .args(args)
        .current_dir(dir)
        .env("XDG_RUNTIME_DIR", dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let request = request.try_recv().unwrap_or_else(|_| panic!("no request: {out:?}"));
    std::fs::remove_file(&socket).unwrap();
    match serde_json::from_slice(&request).unwrap() {
        Request::Exec { template, .. } | Request::Fork { template, .. } => template,
        other => panic!("unexpected request {other:?}"),
    }
}

#[test]
fn a_relative_template_is_looked_up_from_the_callers_directory() {
    let dir = Path::new("/tmp").join(format!("amber-template-path-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("box")).unwrap();
    let full = dir.join("box").canonicalize().unwrap();
    for args in [&["exec", "./box", "--", "true"][..], &["fork", "box"], &["fork", "-i", "box/"]] {
        assert_eq!(Path::new(&requested_template(&dir, args)), full, "{args:?}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
