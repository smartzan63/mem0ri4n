//! Startup refuses a configuration that would send text somewhere nobody
//! chose, or that would silently lock keys out. Each case must exit non-zero
//! with a message naming the setting, before the server listens.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn start(env: &[(&str, &str)]) -> (bool, String) {
    let dir = std::env::temp_dir().join(format!(
        "mem0ri4n-startup-{}-{}",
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
        .env("MEM0RI4N_DB_PATH", dir.join("t.db"))
        .env("MEM0RI4N_PORT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let t0 = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if t0.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            let out = child.wait_with_output().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            return (true, String::from_utf8_lossy(&out.stderr).into_owned());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let text =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    (out.status.success(), text)
}

/// (what, environment, text the refusal must contain).
type Case<'a, V> = (&'a str, Vec<(&'a str, V)>, &'a str);

const OPENAI: (&str, &str) = ("EMBEDDING_PROVIDER", "openai-compatible");
const MODEL: (&str, &str) = ("EMBEDDING_MODEL", "nomic-embed-text");
const URL: (&str, &str) = ("OPENAI_BASE_URL", "http://127.0.0.1:9/v1");

#[test]
fn a_misconfigured_embedding_provider_refuses_to_start() {
    let cases: Vec<Case<&str>> = vec![
        ("no model", vec![OPENAI, URL], "requires EMBEDDING_MODEL"),
        (
            "empty model",
            vec![OPENAI, URL, ("EMBEDDING_MODEL", "")],
            "requires EMBEDDING_MODEL",
        ),
        (
            "blank base URL",
            vec![OPENAI, MODEL, ("OPENAI_BASE_URL", "   ")],
            "requires OPENAI_BASE_URL",
        ),
        (
            "no URL in the list",
            vec![OPENAI, MODEL, ("OPENAI_BASE_URL", " , ")],
            "holds no URL",
        ),
        (
            "a URL list for the server",
            vec![
                OPENAI,
                MODEL,
                (
                    "OPENAI_BASE_URL",
                    "http://127.0.0.1:9/v1,http://127.0.0.1:10/v1",
                ),
            ],
            "comma-separated",
        ),
        (
            "unknown provider",
            vec![("EMBEDDING_PROVIDER", "openai")],
            "unsupported EMBEDDING_PROVIDER",
        ),
    ];
    for (what, env, want) in cases {
        let (ok, text) = start(&env);
        assert!(!ok, "{what}: started anyway: {text}");
        assert!(text.contains(want), "{what}: {text}");
    }
}

#[test]
fn a_malformed_key_map_or_the_retired_single_key_refuses_to_start() {
    let digest = "0".repeat(64);
    let cases: Vec<Case<String>> = vec![
        (
            "bad key map",
            vec![("MEM0RI4N_KEYS", format!("{digest}:w=Bad Scope"))],
            "MEM0RI4N_KEYS",
        ),
        (
            "missing w=",
            vec![("MEM0RI4N_KEYS", digest.clone())],
            "MEM0RI4N_KEYS",
        ),
        (
            "retired API key",
            vec![("MEM0RI4N_API_KEY", "k".into())],
            "MEM0RI4N_API_KEY",
        ),
    ];
    for (what, env, want) in cases {
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let (ok, text) = start(&env);
        assert!(!ok, "{what}: started anyway: {text}");
        assert!(text.contains(want), "{what}: {text}");
    }
}

#[test]
fn an_unknown_subcommand_lists_every_subcommand() {
    let dir = std::env::temp_dir().join(format!("mem0ri4n-usage-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_mem0ri4n"))
        .arg("no-such-subcommand")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .env("HOME", &dir)
        .env("MEM0RI4N_DB_PATH", dir.join("t.db"))
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{text}");
    for sub in [
        "reembed",
        "index-repo ",
        "index-repos",
        "okf-index",
        "okf-check",
        "hash-key",
    ] {
        assert!(text.contains(sub), "usage lacks {sub}: {text}");
    }
}
