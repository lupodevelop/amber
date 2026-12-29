use std::process::{Command, Stdio};

#[test]
fn a_reader_that_left_does_not_crash_the_command() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let no_daemon = std::env::temp_dir().join(format!("amber-closed-stdout-{}", std::process::id()));
    let out = Command::new(env!("CARGO_BIN_EXE_amber"))
        .arg("down")
        .env("XDG_RUNTIME_DIR", &no_daemon)
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}
