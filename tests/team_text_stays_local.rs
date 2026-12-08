//! What reaches a team server, counted at a fake team server: the
//! per-project team switch must silence the team MCP bridge too, and one
//! prompt in team mode must cost one team search, not one per hook.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// Every JSON-RPC body the fake team server received.
type Seen = Arc<Mutex<Vec<serde_json::Value>>>;

fn fake_team() -> (String, Seen) {
    let listener = (41000..42000)
        .find_map(|p| TcpListener::bind(("127.0.0.1", p)).ok())
        .expect("a free port");
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let req: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let answer = serde_json::json!({"jsonrpc": "2.0", "id": req["id"], "result": {
                "tools": [{"name": "search"}],
                "content": [{"type": "text", "text": "{\"results\": [], \"links\": []}"}]
            }})
            .to_string();
            log.lock().unwrap().push(req);
            let mut s = stream;
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (url, seen)
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "mem0ri4n-teamtext-{}-{name}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn base_env(home: &Path, team_url: &str) -> Vec<(String, String)> {
    let p = |s: &str| home.join(s).to_string_lossy().into_owned();
    vec![
        ("HOME".into(), p("")),
        ("XDG_CONFIG_HOME".into(), p("config")),
        ("XDG_STATE_HOME".into(), p("state")),
        ("MEM0RI4N_STATE_DIR".into(), p("share")),
        ("MEM0RI4N_TOOLS_DIR".into(), p("tools")),
        ("MEM0RI4N_INDEX_STATUS_FILE".into(), "off".into()),
        ("MEM0RI4N_MODE".into(), "team".into()),
        ("MEM0RI4N_TEAM_URL".into(), team_url.into()),
        ("MEM0RI4N_TEAM_KEY".into(), "team-key".into()),
    ]
}

fn run(bin: &str, args: &[&str], cwd: &Path, env: &[(String, String)], stdin: &str) -> String {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // Coverage runs set this; without it the child's profile is lost.
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

const BRIDGE_SESSION: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    "\n",
    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search","arguments":{"query":"secret project text"}}}"#,
    "\n",
);

fn bridge(cwd: &Path, env: &[(String, String)]) -> Vec<serde_json::Value> {
    run(
        env!("CARGO_BIN_EXE_mem0ri4n-connect"),
        &["bridge", "team", "--harness", "claude"],
        cwd,
        env,
        BRIDGE_SESSION,
    )
    .lines()
    .map(|l| serde_json::from_str(l).unwrap())
    .collect()
}

#[test]
fn the_team_switch_also_silences_the_team_bridge() {
    let (url, seen) = fake_team();
    let home = tmp("bridge");
    let project = home.join("proj");
    let deep = project.join("src");
    std::fs::create_dir_all(&deep).unwrap();
    let env = base_env(&home, &url);

    // Control: switch on, the bridge forwards all three requests.
    let out = bridge(&deep, &env);
    assert_eq!(out[1]["result"]["tools"][0]["name"], "search", "{out:?}");
    assert_eq!(seen.lock().unwrap().len(), 3);

    for (what, file, extra) in [
        ("file", Some(r#"{"team": false}"#), None),
        ("env", None, Some(("MEM0RI4N_TEAM_RECALL", "off"))),
    ] {
        seen.lock().unwrap().clear();
        let _ = std::fs::remove_file(project.join(".mem0ri4n.json"));
        if let Some(f) = file {
            std::fs::write(project.join(".mem0ri4n.json"), f).unwrap();
        }
        let mut env = env.clone();
        env.extend(extra.map(|(k, v)| (k.to_string(), v.to_string())));
        let out = bridge(&deep, &env);
        assert_eq!(out.len(), 3, "{what}: {out:?}");
        assert_eq!(out[1]["result"]["tools"], serde_json::json!([]), "{what}");
        let refusal = out[2]["error"]["message"].as_str().unwrap_or("");
        assert!(
            refusal.contains("team is off for this project"),
            "{what}: {out:?}"
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "{what}: {:?}",
            seen.lock().unwrap()
        );
    }
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_team_mode_prompt_costs_one_team_search() {
    let (url, seen) = fake_team();
    let home = tmp("prompt");
    let project = home.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let env = base_env(&home, &url);
    let payload = serde_json::json!({
        "session_id": "s1",
        "hook_event_name": "UserPromptSubmit",
        "cwd": project,
        "prompt": "How does the zebra deploy pipeline handle a failed rollback in production?",
    })
    .to_string();
    // Claude Code and Codex run both hooks on UserPromptSubmit.
    let recall = env!("CARGO_BIN_EXE_mem0ri4n-recall");
    run(recall, &["prompt"], &project, &env, &payload);
    run(recall, &["tools"], &project, &env, &payload);
    let searches: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["params"]["name"] == "search")
        .cloned()
        .collect();
    assert_eq!(searches.len(), 1, "{searches:?}");
    assert_eq!(searches[0]["params"]["arguments"]["source"], "all");

    // A tool event in team mode still asks the team for repo pointers.
    seen.lock().unwrap().clear();
    let failed = serde_json::json!({
        "session_id": "s1",
        "hook_event_name": "PostToolUseFailure",
        "cwd": project,
        "tool_name": "Bash",
        "tool_input": {"command": "zebractl rollback --env production"},
        "error": "zebractl: rollback failed: lease held by another deploy",
    })
    .to_string();
    run(recall, &["tools"], &project, &env, &failed);
    let sources: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|r| r["params"]["arguments"]["source"].clone())
        .collect();
    assert_eq!(sources, [serde_json::json!("repo")]);
    let _ = std::fs::remove_dir_all(home);
}
