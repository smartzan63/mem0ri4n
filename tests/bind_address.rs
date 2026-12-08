//! The bare server listens on loopback unless `MEM0RI4N_BIND` says
//! otherwise, logs the address it bound, and refuses a value that is not an
//! IP address.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// The start log line naming the bound address, or the exit output.
fn start(bind: Option<&str>) -> Result<String, String> {
    let dir = std::env::temp_dir().join(format!(
        "mem0ri4n-bind-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mem0ri4n"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // Coverage runs set this; without it the child's profile is lost.
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .env("HOME", &dir)
        .env("NO_COLOR", "1")
        .env("MEM0RI4N_DB_PATH", dir.join("t.db"))
        .env("MEM0RI4N_PORT", "0")
        .envs(bind.map(|b| ("MEM0RI4N_BIND", b)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let (tx, rx) = mpsc::channel();
    for pipe in [
        Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read + Send>,
        Box::new(child.stderr.take().unwrap()),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
    }
    drop(tx);
    let mut seen = Vec::new();
    let out = loop {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(line) if line.contains("listening on") => break Ok(line),
            Ok(line) => seen.push(line),
            Err(_) => break Err(seen.join("\n")),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(dir);
    out
}

#[test]
fn the_default_bind_is_loopback_and_is_logged() {
    let line = start(None).expect("server did not start");
    assert!(line.contains("listening on 127.0.0.1:"), "{line}");
    let line = start(Some("0.0.0.0")).expect("server did not start");
    assert!(line.contains("listening on 0.0.0.0:"), "{line}");
}

#[test]
fn a_bind_value_that_is_not_an_ip_refuses_to_start() {
    let out = start(Some("all-interfaces")).expect_err("started anyway");
    assert!(out.contains("MEM0RI4N_BIND"), "{out}");
}
