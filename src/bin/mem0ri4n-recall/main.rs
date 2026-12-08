//! `mem0ri4n-recall`: the mem0ri4n Claude Code hook client, synchronous and small so
//! a hook call costs no interpreter start-up.
//!
//! ```text
//! mem0ri4n-recall tools          UserPromptSubmit, PostToolUse, PostToolUseFailure: repo pointers
//! mem0ri4n-recall prompt         UserPromptSubmit: once-per-session memory recall
//! mem0ri4n-recall session-start  SessionStart: re-arm the prompt recall,
//!                                start MEM0RI4N_INDEX_COMMAND (at most every
//!                                10 min), add the repo's top-level index and
//!                                report a lagging repo index
//! ```
//!
//! Hook JSON on stdin; stdout is the hook output or nothing. Every failure is
//! silent: no stdout, exit 0, never a panic message.

mod endpoints;
mod http;
mod indexing;
mod isodate;
mod localtime;
mod prompt;
mod pyjson;
mod pystr;
mod recall;
mod shlex;
mod tools;
mod unicode_tables;

use std::ffi::{CStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

const DEFAULT_URL: &str = "http://127.0.0.1:3000/mcp";

fn env_nonempty(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

fn env_string(name: &str) -> Option<String> {
    env_nonempty(name).map(|v| v.to_string_lossy().into_owned())
}

/// Python's `float(str)`: surrounding whitespace allowed, `_` only between
/// digits, `inf`/`nan` spellings in any case.
fn py_float(s: &str) -> Option<f64> {
    let t = pystr::strip(s);
    let b = t.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'_' {
            let ok =
                i > 0 && b[i - 1].is_ascii_digit() && b.get(i + 1).is_some_and(u8::is_ascii_digit);
            if !ok {
                return None;
            }
        }
    }
    t.replace('_', "").parse().ok()
}

/// `os.path.expanduser("~")`.
fn python_home() -> OsString {
    let raw: Vec<u8> = if let Some(h) = std::env::var_os("HOME") {
        h.into_vec()
    } else {
        // SAFETY: getpwuid returns a pointer into static storage or null.
        let pw = unsafe { libc::getpwuid(libc::getuid()) };
        if pw.is_null() {
            return OsString::from("~");
        }
        // SAFETY: pw is non-null (checked above) and pw_dir is a NUL-terminated
        // string in the same static storage.
        unsafe { CStr::from_ptr((*pw).pw_dir) }.to_bytes().to_vec()
    };
    let mut trimmed = raw.as_slice();
    while let Some(rest) = trimmed.strip_suffix(b"/") {
        trimmed = rest;
    }
    if trimmed.is_empty() {
        return OsString::from("/");
    }
    OsString::from_vec(trimmed.to_vec())
}

fn tools_config() -> Option<tools::Config> {
    let min_sem = match std::env::var("MEM0RI4N_TOOLS_MIN_SEM") {
        Ok(v) => py_float(&v)?,
        Err(std::env::VarError::NotPresent) => py_float(tools::DEFAULT_MIN_SEM)?,
        Err(_) => return None,
    };
    let state_dir = env_nonempty("MEM0RI4N_TOOLS_DIR").unwrap_or_else(|| {
        let mut p = PathBuf::from(python_home());
        p.push(".cache");
        p.push("mem0ri4n-recall");
        p.into_os_string()
    });
    Some(tools::Config {
        legacy: env_nonempty("MEM0RI4N_RECALL_LEGACY").is_some(),
        min_sem,
        root: env_nonempty("MEM0RI4N_ROOT").map(PathBuf::from),
        state_dir,
        key: env_string("MEM0RI4N_KEY"),
        url: std::env::var("MEM0RI4N_URL").unwrap_or_else(|_| DEFAULT_URL.to_string()),
        excludes: env_string("MEM0RI4N_TOOLS_EXCLUDE")
            .map(|v| tools::parse_excludes(&v))
            .unwrap_or_default(),
        repo: env_string("MEM0RI4N_TOOLS_REPO"),
        scopes: env_string("MEM0RI4N_TOOLS_SCOPES")
            .map(|v| tools::parse_scopes(&v))
            .unwrap_or_default(),
    })
}

fn endpoint_settings() -> endpoints::Settings {
    endpoints::Settings {
        mode: env_string("MEM0RI4N_MODE"),
        url: env_string("MEM0RI4N_URL"),
        key: env_string("MEM0RI4N_KEY"),
        team_url: env_string("MEM0RI4N_TEAM_URL"),
        team_key: env_string("MEM0RI4N_TEAM_KEY"),
        team_label: env_string("MEM0RI4N_TEAM_LABEL"),
        team_recall: env_string("MEM0RI4N_TEAM_RECALL"),
        deadline_ms: env_string("MEM0RI4N_DEADLINE_MS"),
        team_deadline_ms: env_string("MEM0RI4N_TEAM_DEADLINE_MS"),
        recall_scopes: env_string("MEM0RI4N_RECALL_SCOPES"),
    }
}

/// Team mode: repo pointers come from the team endpoint (read-only search),
/// never from the personal default URL; with no usable team endpoint the
/// tools hook does nothing. Other modes keep the personal endpoint.
///
/// On UserPromptSubmit in team mode the tools hook asks nothing: the prompt
/// hook's team search (`source: "all"`, same query) already returns the doc
/// sections, so a second search would only send the prompt twice.
fn tools_endpoint(cfg: &mut tools::Config, input: &[u8]) -> bool {
    let settings = endpoint_settings();
    if endpoints::Mode::parse(settings.mode.as_deref()).0 != endpoints::Mode::Team {
        return true;
    }
    let payload = std::str::from_utf8(input)
        .ok()
        .and_then(|t| pyjson::loads(t).ok());
    let event = payload
        .as_ref()
        .and_then(|v| v.get("hook_event_name").and_then(pyjson::Val::as_str));
    if event == Some("UserPromptSubmit") {
        return false;
    }
    let cwd = payload.as_ref().and_then(|v| {
        v.get("cwd")
            .and_then(pyjson::Val::as_str)
            .map(PathBuf::from)
    });
    let (eps, _) = endpoints::plan(&settings, cwd.as_deref());
    match eps.into_iter().find(|e| e.team) {
        Some(ep) => {
            cfg.url = ep.url;
            cfg.key = Some(ep.key);
            true
        }
        None => false,
    }
}

/// lib.sh's defaults. `None` when bash would die on `set -u` (HOME unset).
fn prompt_env() -> Option<prompt::Env> {
    let state_dir = if let Some(d) = env_nonempty("MEM0RI4N_STATE_DIR") {
        d
    } else {
        let mut v = std::env::var_os("HOME")?.into_vec();
        v.extend_from_slice(b"/.local/share/mem0ri4n");
        OsString::from_vec(v)
    };
    let log = env_nonempty("MEM0RI4N_LOG").unwrap_or_else(|| {
        let mut v = state_dir.as_bytes().to_vec();
        v.extend_from_slice(b"/capture.log");
        OsString::from_vec(v)
    });
    // The index client's state folder: ${XDG_STATE_HOME:-$HOME/.local/state}/mem0ri4n.
    let index_state_dir = env_nonempty("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env_nonempty("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|d| d.join("mem0ri4n"));
    let index_status = match env_nonempty("MEM0RI4N_INDEX_STATUS_FILE") {
        Some(v) if v == "off" => None,
        Some(v) => Some(PathBuf::from(v)),
        None => index_state_dir
            .as_ref()
            .map(|d| d.join("index-status.json")),
    };
    Some(prompt::Env {
        state_dir,
        log,
        settings: endpoint_settings(),
        index_status,
        index_state_dir,
        index_command: env_nonempty("MEM0RI4N_INDEX_COMMAND"),
        session_index: env_nonempty("MEM0RI4N_SESSION_INDEX").is_none_or(|v| v != "off"),
    })
}

fn stdin_bytes() -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    std::io::stdin().read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn run() -> Option<String> {
    let cmd = std::env::args().nth(1);
    match cmd.as_deref() {
        Some("tools") => {
            let mut cfg = tools_config()?;
            let input = stdin_bytes()?;
            if !tools_endpoint(&mut cfg, &input) {
                return None;
            }
            tools::run(&input, &cfg)
                .ok()
                .flatten()
                .map(|line| format!("{line}\n"))
        }
        Some("prompt") => {
            let env = prompt_env()?;
            let input = stdin_bytes()?;
            if env_nonempty("MEM0RI4N_RECALL_DISABLE").is_some() {
                return None;
            }
            prompt::run_prompt(&input, &env)
        }
        Some("session-start") => {
            let env = prompt_env()?;
            let input = stdin_bytes().unwrap_or_default();
            Some(prompt::run_session_start(&input, &env))
        }
        _ => {
            eprintln!("usage: mem0ri4n-recall tools|prompt|session-start  (hook JSON on stdin)");
            None
        }
    }
}

fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    if let Ok(Some(out)) = std::panic::catch_unwind(run) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
    std::process::exit(0);
}
