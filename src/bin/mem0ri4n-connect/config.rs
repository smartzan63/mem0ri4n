//! Where a harness plugin finds its endpoints. Every value has three
//! sources, read in this order:
//!
//! 1. the process environment (`MEM0RI4N_URL`, `MEM0RI4N_KEY`, ...),
//! 2. the Claude Code plugin options (`CLAUDE_PLUGIN_OPTION_*`),
//! 3. the connect file written by `mem0ri4n-connect connect` (mode 600).
//!
//! URL and key of one endpoint always come from the same source, so a lone
//! override never sends a stored key to another server.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const KEYS: [&str; 8] = [
    "MEM0RI4N_MODE",
    "MEM0RI4N_URL",
    "MEM0RI4N_KEY",
    "MEM0RI4N_TEAM_URL",
    "MEM0RI4N_TEAM_KEY",
    "MEM0RI4N_TEAM_LABEL",
    "MEM0RI4N_RECALL_SCOPES",
    "MEM0RI4N_TOOLS_SCOPES",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Personal,
    Both,
    Team,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "personal" => Some(Mode::Personal),
            "both" => Some(Mode::Both),
            "team" => Some(Mode::Team),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Personal => "personal",
            Mode::Both => "both",
            Mode::Team => "team",
        }
    }

    pub fn includes(self, side: Side) -> bool {
        matches!(
            (self, side),
            (Mode::Personal | Mode::Both, Side::Personal) | (Mode::Both | Mode::Team, Side::Team)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Personal,
    Team,
}

impl Side {
    pub fn parse(s: &str) -> Option<Side> {
        match s {
            "personal" => Some(Side::Personal),
            "team" => Some(Side::Team),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Side::Personal => "personal",
            Side::Team => "team",
        }
    }

    fn env_names(self) -> (&'static str, &'static str) {
        match self {
            Side::Personal => ("MEM0RI4N_URL", "MEM0RI4N_KEY"),
            Side::Team => ("MEM0RI4N_TEAM_URL", "MEM0RI4N_TEAM_KEY"),
        }
    }

    fn option_names(self) -> (&'static str, &'static str) {
        match self {
            Side::Personal => (
                "CLAUDE_PLUGIN_OPTION_SERVER_URL",
                "CLAUDE_PLUGIN_OPTION_API_KEY",
            ),
            Side::Team => (
                "CLAUDE_PLUGIN_OPTION_TEAM_URL",
                "CLAUDE_PLUGIN_OPTION_TEAM_KEY",
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub key: String,
    /// "env", "options" or "file": where the pair came from.
    pub source: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub mode: Mode,
    pub personal: Option<Endpoint>,
    pub team: Option<Endpoint>,
    pub team_label: String,
    /// `MEM0RI4N_RECALL_SCOPES` for prompt recall: env, then file.
    pub recall_scopes: Option<String>,
    /// `MEM0RI4N_TOOLS_SCOPES` for the tools hook: env, plugin option, file.
    pub tools_scopes: Option<String>,
}

impl Resolved {
    pub fn endpoint(&self, side: Side) -> Option<&Endpoint> {
        match side {
            Side::Personal => self.personal.as_ref(),
            Side::Team => self.team.as_ref(),
        }
    }
}

pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn nonempty(lookup: Lookup, name: &str) -> Option<String> {
    lookup(name).filter(|v| !v.trim().is_empty())
}

fn pair(lookup: Lookup, file: &BTreeMap<String, String>, side: Side) -> Option<Endpoint> {
    let (url_env, key_env) = side.env_names();
    if let (Some(url), Some(key)) = (nonempty(lookup, url_env), nonempty(lookup, key_env)) {
        return Some(Endpoint {
            url,
            key,
            source: "env",
        });
    }
    let (url_opt, key_opt) = side.option_names();
    if let (Some(url), Some(key)) = (nonempty(lookup, url_opt), nonempty(lookup, key_opt)) {
        return Some(Endpoint {
            url,
            key,
            source: "options",
        });
    }
    let from_file = |n: &str| file.get(n).filter(|v| !v.trim().is_empty()).cloned();
    if let (Some(url), Some(key)) = (from_file(url_env), from_file(key_env)) {
        return Some(Endpoint {
            url,
            key,
            source: "file",
        });
    }
    None
}

pub fn resolve(lookup: Lookup, file: &BTreeMap<String, String>) -> Resolved {
    // "auto" (the plugin option's default) or junk defers to the next source.
    let mode = nonempty(lookup, "MEM0RI4N_MODE")
        .and_then(|m| Mode::parse(&m))
        .or_else(|| nonempty(lookup, "CLAUDE_PLUGIN_OPTION_MODE").and_then(|m| Mode::parse(&m)))
        .or_else(|| file.get("MEM0RI4N_MODE").and_then(|m| Mode::parse(m)))
        .unwrap_or(Mode::Personal);
    let team_label = nonempty(lookup, "MEM0RI4N_TEAM_LABEL")
        .or_else(|| nonempty(lookup, "CLAUDE_PLUGIN_OPTION_TEAM_LABEL"))
        .or_else(|| file.get("MEM0RI4N_TEAM_LABEL").cloned())
        .filter(|l| !l.trim().is_empty())
        .unwrap_or_else(|| "team".to_string());
    let tools_scopes = nonempty(lookup, "MEM0RI4N_TOOLS_SCOPES")
        .or_else(|| nonempty(lookup, "CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES"))
        .or_else(|| file.get("MEM0RI4N_TOOLS_SCOPES").cloned())
        .filter(|s| !s.trim().is_empty());
    let recall_scopes = nonempty(lookup, "MEM0RI4N_RECALL_SCOPES")
        .or_else(|| file.get("MEM0RI4N_RECALL_SCOPES").cloned())
        .filter(|s| !s.trim().is_empty());
    Resolved {
        mode,
        personal: pair(lookup, file, Side::Personal),
        team: pair(lookup, file, Side::Team),
        team_label,
        recall_scopes,
        tools_scopes,
    }
}

/// The connect file: `MEM0RI4N_CONFIG_FILE`, else the explicit path, else
/// `${XDG_CONFIG_HOME:-~/.config}/mem0ri4n/<harness>.env`. Not the Claude
/// Code plugin data folder: removing the marketplace deletes that folder.
pub fn file_path(lookup: Lookup, explicit: Option<&str>, harness: &str) -> Option<PathBuf> {
    if let Some(p) = nonempty(lookup, "MEM0RI4N_CONFIG_FILE") {
        return Some(PathBuf::from(p));
    }
    if let Some(p) = explicit.filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let base = nonempty(lookup, "XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| nonempty(lookup, "HOME").map(|h| Path::new(&h).join(".config")))?;
    Some(base.join("mem0ri4n").join(format!("{harness}.env")))
}

/// `KEY=value` lines; only the known keys, no shell expansion, optional
/// matching quotes around the value.
pub fn parse_file(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if !KEYS.contains(&k) {
            continue;
        }
        let v = v.trim();
        let v = if v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')))
        {
            &v[1..v.len() - 1]
        } else {
            v
        };
        out.insert(k.to_string(), v.to_string());
    }
    out
}

pub fn read_file(path: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(path)
        .map(|t| parse_file(&t))
        .unwrap_or_default()
}

/// Writes the merged values with mode 600 (folder 700), through a temp file
/// and a rename so a reader never sees half a file.
pub fn write_file(path: &Path, values: &BTreeMap<String, String>) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let mut body = String::from("# mem0ri4n connect file. Holds API keys: keep it mode 600.\n");
    for k in KEYS {
        if let Some(v) = values.get(k) {
            let _ = writeln!(body, "{k}={v}");
        }
    }
    let tmp = dir.join(format!(
        ".{}.tmp{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("mem0ri4n.env"),
        std::process::id()
    ));
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }

    fn file(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn defaults_to_personal_with_no_endpoints() {
        let r = resolve(&env(&[]), &file(&[]));
        assert_eq!(r.mode, Mode::Personal);
        assert_eq!(r.personal, None);
        assert_eq!(r.team, None);
        assert_eq!(r.team_label, "team");
        assert_eq!(r.tools_scopes, None);
    }

    #[test]
    fn scopes_survive_the_connect_file() {
        let f = parse_file(
            "MEM0RI4N_URL=http://p/mcp\nMEM0RI4N_KEY=k\n\
             MEM0RI4N_RECALL_SCOPES=me,docs\nMEM0RI4N_TOOLS_SCOPES='me,notes'\n",
        );
        let r = resolve(&env(&[]), &f);
        assert_eq!(r.recall_scopes.as_deref(), Some("me,docs"));
        assert_eq!(r.tools_scopes.as_deref(), Some("me,notes"));
        let dir = std::env::temp_dir().join(format!("m4-scopes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.env");
        write_file(&path, &f).unwrap();
        let back = parse_file(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(
            back.get("MEM0RI4N_RECALL_SCOPES").map(String::as_str),
            Some("me,docs")
        );
        assert_eq!(
            back.get("MEM0RI4N_TOOLS_SCOPES").map(String::as_str),
            Some("me,notes")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tools_scopes_come_from_env_then_option_then_file() {
        let f = file(&[("MEM0RI4N_TOOLS_SCOPES", "me,docs")]);
        assert_eq!(
            resolve(&env(&[]), &f).tools_scopes.as_deref(),
            Some("me,docs")
        );
        let o = env(&[("CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES", "notes")]);
        assert_eq!(resolve(&o, &f).tools_scopes.as_deref(), Some("notes"));
        let e = env(&[
            ("MEM0RI4N_TOOLS_SCOPES", "me"),
            ("CLAUDE_PLUGIN_OPTION_TOOLS_SCOPES", "notes"),
        ]);
        assert_eq!(resolve(&e, &f).tools_scopes.as_deref(), Some("me"));
    }

    #[test]
    fn url_and_key_never_mix_sources() {
        let e = env(&[
            ("MEM0RI4N_URL", "http://env/mcp"),
            ("CLAUDE_PLUGIN_OPTION_SERVER_URL", "http://opt/mcp"),
            ("CLAUDE_PLUGIN_OPTION_API_KEY", "opt-key"),
        ]);
        let r = resolve(&e, &file(&[]));
        let p = r.personal.unwrap();
        assert_eq!(
            (p.url.as_str(), p.key.as_str(), p.source),
            ("http://opt/mcp", "opt-key", "options")
        );
    }

    #[test]
    fn file_fills_in_when_options_lack_a_key() {
        let e = env(&[
            ("CLAUDE_PLUGIN_OPTION_MODE", "both"),
            ("CLAUDE_PLUGIN_OPTION_SERVER_URL", "http://opt/mcp"),
        ]);
        let f = file(&[
            ("MEM0RI4N_URL", "http://file/mcp"),
            ("MEM0RI4N_KEY", "file-key"),
            ("MEM0RI4N_TEAM_URL", "http://team/mcp"),
            ("MEM0RI4N_TEAM_KEY", "team-key"),
            ("MEM0RI4N_TEAM_LABEL", "acme"),
        ]);
        let r = resolve(&e, &f);
        assert_eq!(r.mode, Mode::Both);
        assert_eq!(r.personal.unwrap().url, "http://file/mcp");
        assert_eq!(r.team.unwrap().source, "file");
        assert_eq!(r.team_label, "acme");
    }

    #[test]
    fn env_mode_wins_and_bad_mode_falls_back() {
        let r = resolve(
            &env(&[
                ("MEM0RI4N_MODE", "team"),
                ("CLAUDE_PLUGIN_OPTION_MODE", "both"),
            ]),
            &file(&[]),
        );
        assert_eq!(r.mode, Mode::Team);
        let r = resolve(&env(&[("MEM0RI4N_MODE", "everything")]), &file(&[]));
        assert_eq!(r.mode, Mode::Personal);
        let r = resolve(
            &env(&[("CLAUDE_PLUGIN_OPTION_MODE", "auto")]),
            &file(&[("MEM0RI4N_MODE", "team")]),
        );
        assert_eq!(r.mode, Mode::Team);
    }

    #[test]
    fn mode_sides() {
        assert!(Mode::Personal.includes(Side::Personal) && !Mode::Personal.includes(Side::Team));
        assert!(Mode::Both.includes(Side::Personal) && Mode::Both.includes(Side::Team));
        assert!(!Mode::Team.includes(Side::Personal) && Mode::Team.includes(Side::Team));
    }

    #[test]
    fn parse_file_keeps_known_keys_only() {
        let f = parse_file(
            "# c\nexport MEM0RI4N_KEY='a b'\nPATH=/x\nMEM0RI4N_URL = \"http://h/mcp\"\njunk\n",
        );
        assert_eq!(f.get("MEM0RI4N_KEY").unwrap(), "a b");
        assert_eq!(f.get("MEM0RI4N_URL").unwrap(), "http://h/mcp");
        assert!(!f.contains_key("PATH"));
    }

    #[test]
    fn file_path_order() {
        let p = file_path(
            &env(&[
                ("MEM0RI4N_CONFIG_FILE", "/a/f.env"),
                ("CLAUDE_PLUGIN_DATA", "/d"),
            ]),
            Some("/x"),
            "codex",
        );
        assert_eq!(p.unwrap(), PathBuf::from("/a/f.env"));
        let p = file_path(&env(&[("CLAUDE_PLUGIN_DATA", "/d")]), Some("/x"), "codex");
        assert_eq!(p.unwrap(), PathBuf::from("/x"));
        let p = file_path(
            &env(&[("CLAUDE_PLUGIN_DATA", "/d"), ("HOME", "/h")]),
            None,
            "claude",
        );
        assert_eq!(p.unwrap(), PathBuf::from("/h/.config/mem0ri4n/claude.env"));
        let p = file_path(
            &env(&[("CLAUDE_PLUGIN_DATA", "/d"), ("HOME", "/h")]),
            None,
            "codex",
        );
        assert_eq!(p.unwrap(), PathBuf::from("/h/.config/mem0ri4n/codex.env"));
    }

    #[test]
    fn write_file_is_private_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("m4n-connect-test-{}", std::process::id()));
        let path = dir.join("sub").join("codex.env");
        let vals = file(&[("MEM0RI4N_URL", "http://h/mcp"), ("MEM0RI4N_KEY", "k1")]);
        write_file(&path, &vals).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);
        assert_eq!(read_file(&path), vals);
        fs::remove_dir_all(&dir).unwrap();
    }
}
