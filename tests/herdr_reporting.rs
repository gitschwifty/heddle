#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn one_shot_never_reports_to_herdr() {
    let directory = tempfile::tempdir().unwrap();
    let called = directory.path().join("called");
    let executable = directory.path().join("fake-herdr");
    fs::write(
        &executable,
        format!("#!/bin/sh\ntouch '{}'\n", called.display()),
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_heddle"))
        .args(["-p", ""])
        .current_dir(directory.path())
        .env("HEDDLE_HOME", directory.path())
        .env("HEDDLE_BASE_URL", "http://127.0.0.1:1")
        .env("OPENROUTER_API_KEY", "test-key")
        .env("HERDR_ENV", "1")
        .env("HERDR_BIN_PATH", executable)
        .env("HERDR_PANE_ID", "w1:p1")
        .env("HERDR_SOCKET_PATH", directory.path().join("herdr.sock"))
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(!called.exists());
}
