//! `mem0ri4n-connect`: the harness plugins' side of a mem0ri4n connection.
//!
//! ```text
//! mem0ri4n-connect connect [--harness H] [--file F] [--no-browser]
//!     local page: pick the mode, paste the keys, check them, save (mode 600)
//! mem0ri4n-connect bridge personal|team [--harness H] [--file F]
//!     stdio MCP server forwarding to one endpoint; the team side is read-only
//! mem0ri4n-connect run <hook> [--harness H] [--file F]
//!     resolve the endpoints into MEM0RI4N_* and exec `mem0ri4n-recall <hook>`
//! mem0ri4n-connect status [--harness H] [--file F]
//!     mode, endpoints and where each came from; never prints a key
//! ```
//!
//! `--harness` (claude, codex, opencode) only picks the default connect
//! file; see `config::file_path`.

mod bridge;
mod config;
mod rpc;
mod setup;

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use config::{Resolved, Side};

struct Args {
    cmd: String,
    arg: Option<String>,
    harness: String,
    file: Option<String>,
    no_browser: bool,
}

fn parse_args() -> Option<Args> {
    let mut it = std::env::args().skip(1);
    let cmd = it.next()?;
    let mut a = Args {
        cmd,
        arg: None,
        harness: std::env::var("MEM0RI4N_HARNESS").unwrap_or_else(|_| "claude".into()),
        file: None,
        no_browser: std::env::var("MEM0RI4N_CONNECT_NO_BROWSER").is_ok_and(|v| v == "1"),
    };
    while let Some(x) = it.next() {
        match x.as_str() {
            "--harness" => a.harness = it.next()?,
            "--file" => a.file = Some(it.next()?),
            "--no-browser" => a.no_browser = true,
            _ if a.arg.is_none() && !x.starts_with("--") => a.arg = Some(x),
            _ => return None,
        }
    }
    if !a
        .harness
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    Some(a)
}

fn lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn load(a: &Args) -> (Option<PathBuf>, Resolved) {
    let path = config::file_path(&lookup, a.file.as_deref(), &a.harness);
    let file = path.as_deref().map(config::read_file).unwrap_or_default();
    (path, config::resolve(&lookup, &file))
}

fn recall_binary() -> PathBuf {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join("mem0ri4n-recall");
            if p.is_file() {
                return p;
            }
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("mem0ri4n-recall")))
        .unwrap_or_else(|| PathBuf::from("mem0ri4n-recall"))
}

/// The contract variables `mem0ri4n-recall` reads, for this config. A side
/// the mode leaves out is removed, so a stale value cannot leak through.
pub fn recall_env(cfg: &Resolved) -> Vec<(&'static str, Option<String>)> {
    let side = |s: Side, which: fn(&config::Endpoint) -> String| {
        cfg.mode
            .includes(s)
            .then(|| cfg.endpoint(s).map(which))
            .flatten()
    };
    vec![
        ("MEM0RI4N_MODE", Some(cfg.mode.as_str().to_string())),
        ("MEM0RI4N_URL", side(Side::Personal, |e| e.url.clone())),
        ("MEM0RI4N_KEY", side(Side::Personal, |e| e.key.clone())),
        ("MEM0RI4N_TEAM_URL", side(Side::Team, |e| e.url.clone())),
        ("MEM0RI4N_TEAM_KEY", side(Side::Team, |e| e.key.clone())),
        (
            "MEM0RI4N_TEAM_LABEL",
            cfg.mode
                .includes(Side::Team)
                .then(|| cfg.team_label.clone()),
        ),
        ("MEM0RI4N_RECALL_SCOPES", cfg.recall_scopes.clone()),
        ("MEM0RI4N_TOOLS_SCOPES", cfg.tools_scopes.clone()),
    ]
}

fn status(path: Option<&PathBuf>, cfg: &Resolved) {
    println!("mode: {}", cfg.mode.as_str());
    println!(
        "connect file: {}",
        path.map_or_else(|| "(none)".into(), |p| p.display().to_string())
    );
    for side in [Side::Personal, Side::Team] {
        let used = if cfg.mode.includes(side) {
            "used"
        } else {
            "not used in this mode"
        };
        match cfg.endpoint(side) {
            Some(e) => println!(
                "{}: {} (key set, from {}), {used}",
                side.as_str(),
                e.url,
                e.source
            ),
            None => println!("{}: not configured, {used}", side.as_str()),
        }
    }
    if cfg.mode.includes(Side::Team) {
        println!("team label: {}", cfg.team_label);
    }
}

fn main() {
    let Some(a) = parse_args() else {
        eprintln!("usage: mem0ri4n-connect connect|bridge <personal|team>|run <hook>|status [--harness H] [--file F] [--no-browser]");
        std::process::exit(2);
    };
    let (path, cfg) = load(&a);
    match (a.cmd.as_str(), a.arg.as_deref()) {
        ("connect", None) => {
            let Some(path) = path else {
                eprintln!("mem0ri4n connect: no place for the connect file (set HOME or --file)");
                std::process::exit(1);
            };
            let secs = std::env::var("MEM0RI4N_CONNECT_TIMEOUT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(300);
            let out = setup::run(&path, a.no_browser, Duration::from_secs(secs));
            std::process::exit(i32::from(!out.saved));
        }
        ("bridge", Some(s)) => {
            let Some(side) = Side::parse(s) else {
                eprintln!("mem0ri4n-connect bridge: personal or team");
                std::process::exit(2);
            };
            std::process::exit(bridge::run(&cfg, side));
        }
        ("run", Some(hook)) => {
            let mut cmd = Command::new(recall_binary());
            cmd.arg(hook);
            for (k, v) in recall_env(&cfg) {
                match v {
                    Some(v) => cmd.env(k, v),
                    None => cmd.env_remove(k),
                };
            }
            let err = cmd.exec();
            // A hook never breaks a session: no binary means no output, exit 0.
            eprintln!("mem0ri4n-connect run: cannot start mem0ri4n-recall: {err}");
            std::process::exit(0);
        }
        ("status", None) => status(path.as_ref(), &cfg),
        _ => {
            eprintln!("mem0ri4n-connect: unknown command");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::{Endpoint, Mode};

    fn cfg(mode: Mode) -> Resolved {
        Resolved {
            mode,
            personal: Some(Endpoint {
                url: "http://p/mcp".into(),
                key: "pk".into(),
                source: "file",
            }),
            team: Some(Endpoint {
                url: "http://t/mcp".into(),
                key: "tk".into(),
                source: "file",
            }),
            team_label: "acme".into(),
            recall_scopes: None,
            tools_scopes: None,
        }
    }

    fn get(env: &[(&'static str, Option<String>)], k: &str) -> Option<String> {
        env.iter()
            .find(|(n, _)| *n == k)
            .and_then(|(_, v)| v.clone())
    }

    #[test]
    fn recall_env_follows_the_mode() {
        let e = recall_env(&cfg(Mode::Personal));
        assert_eq!(get(&e, "MEM0RI4N_KEY").as_deref(), Some("pk"));
        assert_eq!(get(&e, "MEM0RI4N_TEAM_KEY"), None);
        assert_eq!(get(&e, "MEM0RI4N_TEAM_LABEL"), None);
        let e = recall_env(&cfg(Mode::Team));
        assert_eq!(get(&e, "MEM0RI4N_MODE").as_deref(), Some("team"));
        assert_eq!(get(&e, "MEM0RI4N_URL"), None);
        assert_eq!(
            get(&e, "MEM0RI4N_TEAM_URL").as_deref(),
            Some("http://t/mcp")
        );
        assert_eq!(get(&e, "MEM0RI4N_TEAM_LABEL").as_deref(), Some("acme"));
        let e = recall_env(&cfg(Mode::Both));
        assert!(get(&e, "MEM0RI4N_KEY").is_some() && get(&e, "MEM0RI4N_TEAM_KEY").is_some());
    }
}
