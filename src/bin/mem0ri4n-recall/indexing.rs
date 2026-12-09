//! Repo index upkeep at session start, both local and cheap:
//!
//! - [`status_line`]: one line for the agent when an entry of the index
//!   status file (written by `mem0ri4n index-repos`) has been blocked,
//!   behind or failing for more than [`STALE_AFTER_SECS`]. No network.
//! - [`trigger`]: start `MEM0RI4N_INDEX_COMMAND` detached (own session, null
//!   stdio, git's repo-local variables cleared, `MEM0RI4N_INDEX_TRIGGER` =
//!   session), at most once per [`TRIGGER_EVERY_SECS`] (stamp file mtime),
//!   and return at once. The index client's own lock covers two sessions
//!   that start together.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::pyjson::{loads, Val};

/// How long an entry stays bad before the agent is told.
pub const STALE_AFTER_SECS: u64 = 24 * 3600;
/// The least time between two session-start index runs.
pub const TRIGGER_EVERY_SECS: u64 = 600;
/// Longest reason quoted in the status line, in chars.
const REASON_CHARS: usize = 120;

/// git's repo-local variables (`git rev-parse --local-env-vars`, git 2.4x),
/// listed here so the hook does not pay for a git process.
const GIT_LOCAL_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

fn is_bad(status: &str) -> bool {
    matches!(status, "blocked" | "behind" | "failed" | "refused")
}

fn age(secs: u64) -> String {
    if secs >= 2 * 86400 {
        format!("{} days", secs / 86400)
    } else {
        format!("{} h", secs / 3600)
    }
}

fn int(v: Option<&Val>) -> Option<u64> {
    match v {
        Some(Val::Int(i)) => u64::try_from(*i).ok(),
        _ => None,
    }
}

/// The context line for the status file at `path`, or None (no file, an
/// unreadable one, or nothing bad for long enough).
pub fn status_line(path: &Path, now: u64) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let doc = loads(&text).ok()?;
    let Some(Val::List(repos)) = doc.get("repos") else {
        return None;
    };
    let mut parts = Vec::new();
    for r in repos {
        let (Some(label), Some(status)) = (
            r.get("label").and_then(Val::as_str),
            r.get("status").and_then(Val::as_str),
        ) else {
            continue;
        };
        let Some(since) = int(r.get("since")) else {
            continue;
        };
        let bad_for = now.saturating_sub(since);
        if !is_bad(status) || bad_for <= STALE_AFTER_SECS {
            continue;
        }
        let mut part = format!("{label} {status} for {}", age(bad_for));
        if let Some(reason) = r.get("reason").and_then(Val::as_str) {
            let short: String = reason.chars().take(REASON_CHARS).collect();
            let more = if reason.chars().count() > REASON_CHARS {
                "..."
            } else {
                ""
            };
            let _ = write!(part, " ({}{more})", short.trim());
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "mem0ri4n repo index is not keeping up: {}. Repo search may miss recent docs; \
         tell the user if it matters (details: {}).",
        parts.join("; "),
        path.display()
    ))
}

/// Start `cmd` detached when the stamp file in `state_dir` is older than
/// [`TRIGGER_EVERY_SECS`] or missing. Returns whether it started.
pub fn trigger(cmd: &OsStr, state_dir: &Path, now: SystemTime) -> bool {
    let stamp = state_dir.join("index-session.stamp");
    if let Ok(m) = fs::metadata(&stamp).and_then(|m| m.modified()) {
        let fresh = now
            .duration_since(m)
            .map_or(true, |d| d < Duration::from_secs(TRIGGER_EVERY_SECS));
        if fresh {
            return false;
        }
    }
    if fs::create_dir_all(state_dir).is_err() {
        return false;
    }
    // Writing the file sets its mtime: the stamp.
    if fs::write(&stamp, b"").is_err() {
        return false;
    }
    let mut c = Command::new("/bin/sh");
    c.arg("-c")
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("MEM0RI4N_INDEX_TRIGGER", "session");
    for v in GIT_LOCAL_ENV {
        c.env_remove(v);
    }
    // SAFETY: setsid is async-signal-safe; nothing else runs in the child
    // between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    // Not waited for: the session outlives this hook, and the child is
    // reparented once this process exits a moment later.
    c.spawn().is_ok()
}

/// Longest repo index added at session start, in bytes. Claude Code keeps
/// hook context over about 10,000 characters out of the context (a file
/// and a short preview instead), so this stays under it with room for the
/// header and the status line.
pub const REPO_INDEX_MAX_BYTES: usize = 9_000;
/// The top-level index names looked for, in this order.
const INDEX_NAMES: &[&str] = &["index.md", "INDEX.md"];

/// The nearest folder at or above `cwd` that holds a `.git` entry.
fn git_root(cwd: &Path) -> Option<&Path> {
    cwd.ancestors()
        .find(|d| fs::symlink_metadata(d.join(".git")).is_ok())
}

/// The context block for the top-level `index.md` or `INDEX.md` of the git
/// repo holding `cwd`, at most `max` bytes of it (cut at a line end), or
/// None: not in a repo, no index file, a symlink, or an empty file.
pub fn repo_index_block(cwd: &Path, max: usize) -> Option<String> {
    let root = git_root(cwd)?;
    let path = INDEX_NAMES
        .iter()
        .map(|n| root.join(n))
        .find(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()))?;
    let mut buf = Vec::new();
    fs::File::open(&path)
        .ok()?
        .take(u64::try_from(max).ok()?.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    let cut = buf.len() > max;
    if cut {
        buf.truncate(max);
        if let Some(i) = buf.iter().rposition(|&b| b == b'\n') {
            buf.truncate(i + 1);
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let body = text.trim_end();
    if body.trim().is_empty() {
        return None;
    }
    let mut out = format!(
        "Index of the repo at {}, added by mem0ri4n at session start. \
         Open the files it names when you need them.\n\n{body}",
        root.display()
    );
    if cut {
        let _ = write!(
            out,
            "\n\n[cut at {max} bytes; the full index is {}]",
            path.display()
        );
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mem0ri4n-recall-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    const NOW: u64 = 1_000_000;

    #[test]
    fn repo_index_comes_from_the_git_root_and_is_cut_at_a_line() {
        let d = tmp("repo-index");
        fs::create_dir_all(d.join(".git")).unwrap();
        fs::create_dir_all(d.join("docs/deep")).unwrap();
        assert_eq!(
            repo_index_block(&d.join("docs/deep"), 100),
            None,
            "no index"
        );
        fs::write(d.join("INDEX.md"), "# Index\n- a.md\n- b.md\n").unwrap();
        let full = repo_index_block(&d.join("docs/deep"), 100).unwrap();
        assert!(full.contains(&d.display().to_string()), "{full}");
        assert!(full.ends_with("# Index\n- a.md\n- b.md"), "{full}");
        let cut = repo_index_block(&d, 16).unwrap();
        assert!(cut.contains("# Index\n- a.md\n\n[cut at 16 bytes"), "{cut}");
        assert!(!cut.contains("b.md"), "{cut}");
        fs::write(d.join("index.md"), "lower\n").unwrap();
        assert!(repo_index_block(&d, 100).unwrap().ends_with("lower"));
        fs::write(d.join("index.md"), " \n\n").unwrap();
        assert_eq!(
            repo_index_block(&d, 100),
            None,
            "blank index.md wins and is empty"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn repo_index_skips_symlinks_and_folders_outside_a_repo() {
        let d = tmp("repo-index-link");
        fs::write(d.join("secret.md"), "secret\n").unwrap();
        fs::create_dir_all(d.join("repo/.git")).unwrap();
        std::os::unix::fs::symlink(d.join("secret.md"), d.join("repo/index.md")).unwrap();
        assert_eq!(repo_index_block(&d.join("repo"), 100), None);
        let _ = fs::remove_dir_all(&d);
        assert_eq!(repo_index_block(Path::new("/"), 100), None);
    }

    fn status_file(dir: &Path, rows: &str) -> std::path::PathBuf {
        let p = dir.join("index-status.json");
        fs::write(&p, format!("{{\"repos\": [{rows}]}}")).unwrap();
        p
    }

    #[test]
    fn a_long_failure_gives_one_line_and_short_or_good_ones_give_none() {
        let dir = tmp("status");
        assert_eq!(status_line(&dir.join("missing.json"), NOW), None);
        let long = NOW - STALE_AFTER_SECS - 3600;
        let p = status_file(
            &dir,
            &format!(
                r#"{{"label": "me/notes", "status": "failed", "time": {NOW}, "since": {long}, "reason": "connection refused"}},
                   {{"label": "me/new", "status": "failed", "time": {NOW}, "since": {}}},
                   {{"label": "me/ok", "status": "ok", "time": {NOW}, "since": 1}},
                   {{"label": "team/docs", "status": "blocked", "time": {NOW}, "since": 5, "reason": "{}"}}"#,
                NOW - 60,
                "x".repeat(300)
            ),
        );
        let line = status_line(&p, NOW).unwrap();
        assert!(
            line.contains("me/notes failed for 25 h (connection refused)"),
            "{line}"
        );
        assert!(line.contains("team/docs blocked for 11 days"), "{line}");
        assert!(
            !line.contains("me/new") && !line.contains("me/ok"),
            "{line}"
        );
        assert!(
            line.contains(&format!("({}...)", "x".repeat(REASON_CHARS))),
            "{line}"
        );
        assert!(!line.contains('\n'));

        let p = status_file(
            &dir,
            &format!(r#"{{"label": "me/a", "status": "stale", "time": {NOW}, "since": 1}}"#),
        );
        assert_eq!(status_line(&p, NOW), None);
        fs::write(&p, "{not json").unwrap();
        assert_eq!(status_line(&p, NOW), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn trigger_runs_detached_once_per_interval_with_git_env_cleared() {
        let dir = tmp("trigger");
        let out = dir.join("out");
        let cmd = format!(
            "echo \"trigger=$MEM0RI4N_INDEX_TRIGGER idx=${{GIT_INDEX_FILE-unset}} sid=$(python3 -c 'import os; print(os.getsid(0))') pid=$$\" >> {}",
            out.display()
        );
        std::env::set_var("GIT_INDEX_FILE", ".git/index");
        let now = SystemTime::now();
        assert!(trigger(OsStr::new(&cmd), &dir, now));
        std::env::remove_var("GIT_INDEX_FILE");
        // Within the interval: no second start.
        assert!(!trigger(
            OsStr::new(&cmd),
            &dir,
            now + Duration::from_mins(1)
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while fs::read_to_string(&out).map_or(true, |s| s.is_empty())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let got = fs::read_to_string(&out).unwrap();
        assert_eq!(got.lines().count(), 1, "{got}");
        assert!(got.starts_with("trigger=session idx=unset "), "{got}");
        // Its own session: the session id is its own pid.
        let sid = got.split("sid=").nth(1).unwrap().split(' ').next().unwrap();
        let pid = got.split("pid=").nth(1).unwrap().trim();
        assert_eq!(sid, pid, "{got}");
        // After the interval it starts again.
        assert!(trigger(
            OsStr::new("true"),
            &dir,
            now + Duration::from_secs(TRIGGER_EVERY_SECS + 1)
        ));
        let _ = fs::remove_dir_all(dir);
    }
}
