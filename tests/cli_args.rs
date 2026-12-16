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

/// A git repo in a temp dir with the given files committed.
fn okf_repo(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mem0ri4n-okfcheck-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (p, c) in files {
        std::fs::write(dir.join(p), c).unwrap();
    }
    for args in [
        &["init", "-q"][..],
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "init",
        ][..],
    ] {
        let ok = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", dir.join("no-such-gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }
    dir
}

#[test]
fn okf_check_exits_six_on_rule_errors_and_seven_on_stale_evidence() {
    let glossary =
        "# G\n\n### Wheel\n\nA round part.\n\n- id: wheel\n- broaderPartitive: bicycle\n\n\
                    ### Bicycle\n\nA vehicle with two wheels.\n\n- id: bicycle\n";
    let evidence = "---\ntype: GlossaryEvidence\n---\n\
                    | subject | predicate | object | source | lines | hash | reviewed |\n\
                    |---|---|---|---|---|---|---|\n\
                    | wheel | broaderPartitive | bicycle | facts.md | 1 | 0000000000000000 | |\n";
    let dir = okf_repo(
        "stale",
        &[
            ("glossary.md", glossary),
            ("glossary.evidence.md", evidence),
            ("facts.md", "A bicycle has two wheels.\n"),
        ],
    );
    let run = |g: &str| {
        let (out, _) = run_in_empty_dir(
            "okf-check",
            &[
                "okf-check",
                "--repo",
                dir.to_str().unwrap(),
                "--glossary",
                g,
                "--format",
                "text",
            ],
        );
        out
    };
    let out = run("glossary.md");
    assert_eq!(out.status.code(), Some(7), "{}", text(&out));
    assert!(
        text(&out).contains("stale wheel broaderPartitive bicycle"),
        "{}",
        text(&out)
    );
    std::fs::write(
        dir.join("glossary.md"),
        glossary.replace("- broaderPartitive: bicycle", "- broaderPartitive: frame"),
    )
    .unwrap();
    let out = run("glossary.md");
    assert_eq!(out.status.code(), Some(6), "{}", text(&out));
    assert!(text(&out).contains("unknown-target"), "{}", text(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn okf_check_unknown_argument_fails_before_any_read() {
    let (out, dir) = run_in_empty_dir(
        "okf-check-unknown",
        &[
            "okf-check",
            "--repo",
            ".",
            "--glossary",
            "g.md",
            "--bogus",
            "x",
        ],
    );
    assert!(!out.status.success());
    assert!(
        text(&out).contains("usage: mem0ri4n okf-check"),
        "{}",
        text(&out)
    );
    assert!(!dir.join("mem0ri4n.db").exists());
}
