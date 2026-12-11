//! Arguments are checked before the server touches anything: a wrong argument
//! must not create a database or start a server.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

use std::process::Command;

fn run_in_empty_dir(name: &str, args: &[&str]) -> (std::process::Output, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("mem0ri4n-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_mem0ri4n"))
        .args(args)
        .current_dir(&dir)
        .env_remove("MEM0RI4N_DB_PATH")
        .env_remove("MEM0RI4N_KEYS")
        .env("MEM0RI4N_PORT", "0")
        .output()
        .unwrap();
    (out, dir)
}

fn text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr)
}

#[test]
fn unknown_argument_fails_without_creating_a_database() {
    let (out, dir) = run_in_empty_dir("unknown", &["--bogus"]);
    assert!(!out.status.success(), "accepted --bogus: {}", text(&out));
    assert!(
        text(&out).contains("unknown subcommand '--bogus'"),
        "{}",
        text(&out)
    );
    assert!(
        !dir.join("mem0ri4n.db").exists(),
        "created a database for --bogus"
    );
}

#[test]
fn version_prints_the_version_without_creating_a_database() {
    let (out, dir) = run_in_empty_dir("version", &["--version"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        format!("mem0ri4n {}", env!("CARGO_PKG_VERSION"))
    );
    assert!(
        !dir.join("mem0ri4n.db").exists(),
        "created a database for --version"
    );
}

#[test]
fn index_repo_unknown_argument_fails_before_any_run() {
    let (out, dir) = run_in_empty_dir(
        "index-repo-unknown",
        &["index-repo", "--repo", ".", "--scope", "s", "--check"],
    );
    assert!(!out.status.success(), "accepted --check: {}", text(&out));
    assert!(
        text(&out).contains("unknown argument \"--check\""),
        "{}",
        text(&out)
    );
    assert!(
        text(&out).contains("usage: mem0ri4n index-repo"),
        "{}",
        text(&out)
    );
    assert!(
        !dir.join("mem0ri4n.db").exists(),
        "created a database for an unknown index-repo argument"
    );
}
