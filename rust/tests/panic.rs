//! An error in XG's own code ends the program, so that Docker starts it again.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn a_panic_is_logged_and_ends_xg() {
    let home = std::env::temp_dir().join(format!("xg-panic-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&home).unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut xg = Command::new(env!("CARGO_BIN_EXE_xg-lab"))
        .args(["127.0.0.1", "1", "#lab", "0b1f5e2a-6c3d-4e7f-9a8b-1c2d3e4f5a6b"])
        .arg(port.to_string())
        .env("HOME", &home)
        .env_remove("XDG_CONFIG_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = xg.stdin.take().unwrap();
    let mut lines = BufReader::new(xg.stdout.take().unwrap()).lines().map(Result::unwrap);
    assert!(lines.any(|line| line == "LAB started"));
    input.write_all(b"panic\n").unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = xg.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > end {
            xg.kill().unwrap();
            panic!("XG runs on");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    let is_it = |line: &str| {
        ["FATAL", "src/lab.rs:", "the lab asked for it"]
            .iter()
            .all(|part| line.contains(part))
    };
    assert!(lines.any(|line| is_it(&line)));
    fs::remove_dir_all(&home).unwrap();
}
