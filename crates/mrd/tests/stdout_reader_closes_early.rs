//! A reader that closes stdout early ends the verb quietly with exit 141
//! (`docs/status.md` § When a call auto-spawns, "A reader that closes stdout early").

use std::process::{Command, Stdio};

#[test]
fn a_closed_stdout_is_exit_141_and_says_nothing() {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_mrd"))
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("mrd runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(141), "stderr: {said}");
    assert_eq!(said, "");
}
