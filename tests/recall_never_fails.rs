//! `mem0ri4n-recall` is what the Claude Code hooks run on every prompt and
//! tool call. Whatever the input or the server does, it must exit 0, print
//! nothing it was not meant to print, never show a panic, and never hold
//! the session longer than its own socket timeouts.
//!
//! Every run gets a cleared environment and a temp HOME, so a test can never
//! reach a real server or write into the real state folders.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Two calls at 5 s per socket operation each, plus process start-up.
const WALL_LIMIT: Duration = Duration::from_secs(25);

#[derive(Clone, Copy, Debug)]
enum Behaviour {
    /// Accept, read the request, never answer.
    Hang,
    /// A 500 with an HTML body.
    Error500,
    /// A 200 whose body is not JSON.
    Garbage,
    /// A 200 with a JSON-RPC body of the wrong shape.
    WrongShape,
}

/// A fake MCP endpoint on a port of the suite's range (3600-3619). Counts
/// the connections so a test can prove the binary actually reached it.
struct Fake {
    url: String,
    hits: Arc<AtomicUsize>,
}

fn fake(behaviour: Behaviour) -> Fake {
    let listener = (3600..=3619)
        .find_map(|p| TcpListener::bind(("127.0.0.1", p)).ok())
        .expect("no free port in 3600-3619");
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65536];
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = s.read(&mut buf);
                let body: &[u8] = match behaviour {
                    Behaviour::Hang => {
                        std::thread::sleep(Duration::from_secs(30));
                        return;
                    }
                    Behaviour::Error500 => b"<html>boom</html>",
                    Behaviour::Garbage => b"\xff\xfe not json {",
                    Behaviour::WrongShape => {
                        br#"{"jsonrpc":"2.0","id":1,"result":{"content":"x"}}"#
                    }
                };
                let status = match behaviour {
                    Behaviour::Error500 => "500 Internal Server Error",
                    _ => "200 OK",
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(body);
            });
        }
    });
    Fake { url, hits }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "mem0ri4n-recall-test-{}-{name}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    took: Duration,
}

/// Run the hook binary with only the variables given (plus PATH).
fn run(args: &[&str], stdin: &[u8], env: &[(&str, &str)]) -> Run {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mem0ri4n-recall"));
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // Coverage runs set this; without it the child's profile is lost.
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let t0 = Instant::now();
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin).ok();
    let out = child.wait_with_output().unwrap();
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        took: t0.elapsed(),
    }
}

/// A sandbox: temp HOME and every state folder inside it.
fn sandbox(home: &Path, url: &str) -> Vec<(String, String)> {
    let p = |s: &str| home.join(s).to_string_lossy().into_owned();
    vec![
        ("HOME".into(), p("")),
        ("XDG_STATE_HOME".into(), p("state")),
        ("MEM0RI4N_STATE_DIR".into(), p("share")),
        ("MEM0RI4N_TOOLS_DIR".into(), p("tools")),
        ("MEM0RI4N_INDEX_STATUS_FILE".into(), "off".into()),
        ("MEM0RI4N_URL".into(), url.into()),
        ("MEM0RI4N_KEY".into(), "test-key".into()),
    ]
}

fn as_refs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect()
}

fn prompt_input(session: &str, cwd: &Path) -> Vec<u8> {
    serde_json::json!({
        "session_id": session,
        "hook_event_name": "UserPromptSubmit",
        "cwd": cwd,
        "prompt": "How does the zebra deploy pipeline handle a failed rollback in production?",
    })
    .to_string()
    .into_bytes()
}

fn assert_silent_success(what: &str, r: &Run) {
    assert_eq!(r.code, Some(0), "{what}: exit code; stderr: {}", r.stderr);
    assert!(!r.stderr.contains("panicked"), "{what}: {}", r.stderr);
    assert!(r.took < WALL_LIMIT, "{what}: took {:?}", r.took);
}

#[test]
fn a_broken_server_never_fails_the_prompt_hook_and_releases_the_claim() {
    for b in [
        Behaviour::Error500,
        Behaviour::Garbage,
        Behaviour::WrongShape,
        Behaviour::Hang,
    ] {
        let srv = fake(b);
        let home = tmp("prompt");
        let env = sandbox(&home, &srv.url);
        let r = run(&["prompt"], &prompt_input("s-1", &home), &as_refs(&env));
        assert_silent_success(&format!("{b:?}"), &r);
        assert_eq!(r.stdout, "", "{b:?}: nothing to inject");
        assert!(
            srv.hits.load(Ordering::SeqCst) >= 1,
            "{b:?}: the server was never called"
        );
        // The claim is released so the next prompt retries.
        assert!(!home.join("share/recall/s-1").exists(), "{b:?}: claim kept");
        let log = std::fs::read_to_string(home.join("share/capture.log")).unwrap_or_default();
        assert!(log.contains("recall unavailable"), "{b:?}: log: {log}");

        // The repo-pointer hook asks the same server on the same prompt.
        let before = srv.hits.load(Ordering::SeqCst);
        let r = run(&["tools"], &prompt_input("s-1", &home), &as_refs(&env));
        assert_silent_success(&format!("tools {b:?}"), &r);
        assert_eq!(r.stdout, "", "tools {b:?}");
        assert!(
            srv.hits.load(Ordering::SeqCst) > before,
            "tools {b:?}: server never called"
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[test]
fn a_hanging_server_costs_at_most_the_personal_deadline() {
    let srv = fake(Behaviour::Hang);
    let home = tmp("hang");
    let env = sandbox(&home, &srv.url);
    let r = run(&["prompt"], &prompt_input("s-2", &home), &as_refs(&env));
    assert_silent_success("hang", &r);
    // The personal endpoint's wall deadline (default 1500 ms) ends the wait.
    assert!(
        r.took >= Duration::from_millis(1400) && r.took < Duration::from_secs(4),
        "waited {:?}, expected about the 1500 ms deadline",
        r.took
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn bad_input_or_environment_is_a_silent_no_op() {
    let srv = fake(Behaviour::Error500);
    let home = tmp("input");
    let env = sandbox(&home, &srv.url);
    let big = vec![b'{'; 100_000];
    let inputs: [&[u8]; 6] = [
        b"",
        b"\xff\xfe\x00 not json",
        b"[1,2,3]",
        b"{\"session_id\": 5, \"prompt\": []}",
        b"{\"session_id\": \"../../escape\", \"prompt\": \"How does the zebra deploy work in prod?\"}",
        &big,
    ];
    for cmd in ["prompt", "tools"] {
        for input in inputs {
            let r = run(&[cmd], input, &as_refs(&env));
            assert_silent_success(cmd, &r);
            assert_eq!(
                r.stdout,
                "",
                "{cmd} {:?}",
                String::from_utf8_lossy(&input[..input.len().min(40)])
            );
        }
    }

    for args in [&[][..], &["nope"][..], &["prompt", "extra"][..]] {
        let r = run(args, b"{}", &as_refs(&env));
        assert_silent_success(&format!("{args:?}"), &r);
        assert_eq!(r.stdout, "", "{args:?}");
    }

    // No HOME. `tools` would fall back to the passwd home, so it keeps its
    // own state folder inside the sandbox.
    let tools_dir = home.join("tools").to_string_lossy().into_owned();
    for cmd in ["prompt", "tools", "session-start"] {
        let r = run(
            &[cmd],
            &prompt_input("s-3", &home),
            &[("MEM0RI4N_TOOLS_DIR", tools_dir.as_str())],
        );
        assert_silent_success(&format!("{cmd} without HOME"), &r);
        assert_eq!(r.stdout, "", "{cmd} without HOME");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn session_start_prints_an_empty_object_and_never_calls_the_server() {
    let srv = fake(Behaviour::Hang);
    let home = tmp("start");
    let env = sandbox(&home, &srv.url);
    std::fs::create_dir_all(home.join("share/recall/s-4")).unwrap();
    for input in [&b""[..], b"garbage", br#"{"session_id":"s-4"}"#] {
        let r = run(&["session-start"], input, &as_refs(&env));
        assert_silent_success("session-start", &r);
        assert_eq!(r.stdout, "{}\n");
    }
    // The session's recall claim is re-armed.
    assert!(!home.join("share/recall/s-4").exists());
    assert_eq!(srv.hits.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_session_id_never_names_a_path_outside_the_claim_folder() {
    let home = tmp("traversal");
    let env = sandbox(&home, "http://127.0.0.1:9/mcp");
    std::fs::create_dir_all(home.join("share/recall")).unwrap();
    std::fs::create_dir_all(home.join("victim")).unwrap();
    let r = run(
        &["session-start"],
        br#"{"session_id":"../../victim"}"#,
        &as_refs(&env),
    );
    assert_silent_success("session-start", &r);
    assert!(
        home.join("victim").exists(),
        "removed a folder outside the claim folder"
    );
    let _ = std::fs::remove_dir_all(&home);
}
