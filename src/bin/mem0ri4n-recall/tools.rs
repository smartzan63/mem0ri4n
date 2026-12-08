//! `mem0ri4n-recall tools`: activity-triggered repo pointers for the
//! UserPromptSubmit, PostToolUse and PostToolUseFailure hooks. A port of
//! `hooks/claude-code/recall_tools.py`: it shares that script's state directory, state
//! file format and JSONL log, so a session can switch between the two.
//!
//! Triggers: a failed Bash call (`error`), the first use of a program or the
//! first Read of a file this session (`first_contact`), and a specific user
//! prompt (`prompt`). Each searches the repo index and injects at most a few
//! short pointers that pass novelty, a semantic floor and one-per-file.
//!
//! Several repos (both modes, same in the Python script): a pointer
//! is keyed by (scope, repo, path). Hits in the local repo
//! (`MEM0RI4N_TOOLS_REPO`, `name` or `scope/name`; default the base name of
//! `MEM0RI4N_ROOT`, else of the cwd) show as `path:line`, others as
//! `scope/repo:path:line`. A Read credits local pointers only. A state entry
//! without `repo` is local. `MEM0RI4N_TOOLS_SCOPES` (comma list) is sent as
//! the search's `scopes`.
//!
//! `Config::legacy` reproduces the Python script exactly. Off (the default),
//! four differences apply:
//! 1. a Read of a file outside the repo root, or of an image, searches nothing;
//! 2. results under a path listed in `MEM0RI4N_TOOLS_EXCLUDE` are never shown
//!    (comma-separated, matched as whole path segments anywhere in the result
//!    path, e.g. `archive/,drafts/old.md`; unset or empty excludes nothing);
//! 3. a prompt trigger shows at most one pointer;
//! 4. the state file is read-modify-written under an exclusive lock, with the
//!    search outside the lock and selection against the state as it is after
//!    the search, so parallel hook calls cannot point at the same file twice
//!    or lose each other's updates; Read paths are made relative to the
//!    resolved repo root, the frame the index's result paths use.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use crate::http;
use crate::localtime;
use crate::pyjson::{
    dumps, hash_eq, loads, num, num_or_zero, py_str, round3, text_or_empty, Fault, Num, Val, R,
};
use crate::pystr::{is_decimal, is_space, join_ws, splitlines, strip, take};
use crate::recall::{classify_prompt, Kind};
use crate::shlex;

pub const MAX_POINTERS: usize = 2;
pub const PROMPT_POINTERS: usize = 1;
pub const POOL: i128 = 8;
pub const DEFAULT_MIN_SEM: &str = "0.75";
pub const HIT_WINDOW: i128 = 5;
pub const SNIPPET_CHARS: usize = 90;
pub const QUERY_CHARS: usize = 400;

/// Programs too generic to say anything about the task.
pub const TRIVIAL_PROGRAMS: &[&str] = &[
    "ls", "cat", "echo", "cd", "pwd", "head", "tail", "grep", "rg", "find", "sed", "awk", "wc",
    "sort", "uniq", "date", "true", "false", "test", "mkdir", "cp", "mv", "touch", "which", "env",
    "export", "sleep", "printf", "xargs", "tr", "cut", "diff", "less", "python3", "python", "bash",
    "sh", "git", "timeout", "sudo", "nohup", "tee", "jq", "file", "stat", "du", "df",
];
const SEPARATORS: &[&str] = &["|", "||", "&&", ";", "&", "(", ")", ";;", "|&"];
/// Shell words after which the next word is still a program.
const KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "!", "time", "{", "}",
    "esac",
];
const LIST_KEYWORDS: &[&str] = &["for", "case", "select"];
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "heic", "svg", "pdf"];

static EMPTY_OBJ: Val = Val::Obj(Vec::new());

pub struct Config {
    /// Exact Python behaviour, for parity checks.
    pub legacy: bool,
    pub min_sem: f64,
    /// `MEM0RI4N_ROOT`; the payload's cwd stands in when it is unset.
    pub root: Option<PathBuf>,
    pub state_dir: OsString,
    pub key: Option<String>,
    pub url: String,
    /// `MEM0RI4N_TOOLS_EXCLUDE`, parsed by `parse_excludes`; empty by default.
    pub excludes: Vec<String>,
    /// `MEM0RI4N_TOOLS_REPO`: the local repo, `name` or `scope/name`. Unset:
    /// the base name of `root`, else of the payload's cwd.
    pub repo: Option<String>,
    /// `MEM0RI4N_TOOLS_SCOPES`, comma list sent as `scopes` on the search.
    pub scopes: Vec<String>,
}

/// The repo the session works in. A pointer into it is keyed and
/// shown by path alone; a pointer into any other repo by (scope, repo,
/// path), shown as `scope/repo:path:line`. `repo: None` (unknown) makes
/// every hit local.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Local {
    pub scope: Option<String>,
    pub repo: Option<String>,
}

impl Local {
    /// `name` or `scope/name`.
    pub fn parse(raw: &str) -> Local {
        let raw = raw.trim();
        match raw.split_once('/') {
            Some((s, n)) => Local {
                scope: Some(s.to_string()).filter(|s| !s.is_empty()),
                repo: Some(n.to_string()).filter(|n| !n.is_empty()),
            },
            None => Local {
                scope: None,
                repo: Some(raw.to_string()).filter(|n| !n.is_empty()),
            },
        }
    }

    /// The base name of a directory (`os.path.basename` after stripping
    /// trailing slashes, as `recall_tools.py` does).
    pub fn from_dir(dir: &str) -> Local {
        let name = dir.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        Local {
            scope: None,
            repo: Some(name.to_string()).filter(|n| !n.is_empty()),
        }
    }

    /// Is this search hit in the local repo? A hit without `repo` (an older
    /// server) is local.
    pub fn owns(&self, hit: &Val) -> bool {
        let Some(mine) = &self.repo else {
            return true;
        };
        let repo = match hit.get("repo") {
            Some(Val::Str(r)) if !r.is_empty() => r,
            _ => return true,
        };
        if repo != mine {
            return false;
        }
        match (&self.scope, hit.get("scope")) {
            (Some(want), Some(Val::Str(s))) => s == want,
            _ => true,
        }
    }

    /// The novelty key of a hit: its path when local, else
    /// scope NUL repo NUL path (NUL never occurs in a path).
    fn key(&self, hit: &Val) -> Val {
        let path = match hit.get("path") {
            Some(v) if v.truthy() => v.clone(),
            _ => Val::str(""),
        };
        if self.owns(hit) {
            return path;
        }
        remote_key(hit.getv("scope"), hit.getv("repo"), &path)
    }
}

fn remote_key(scope: &Val, repo: &Val, path: &Val) -> Val {
    let s = |v: &Val| v.as_str().unwrap_or("").to_string();
    Val::str(format!("{}\0{}\0{}", s(scope), s(repo), s(path)))
}

/// The novelty key of a `pointed` state entry: one without `repo` is local
/// (entries from older state files have no `repo`).
fn pointed_key(p: &Val) -> R<Val> {
    let path = p.get("path").ok_or(Fault)?;
    match p.get("repo") {
        Some(r) if r.truthy() => Ok(remote_key(p.getv("scope"), r, path)),
        _ => Ok(path.clone()),
    }
}

/// `MEM0RI4N_TOOLS_SCOPES`: comma-separated, whitespace trimmed, empty
/// entries dropped.
pub fn parse_scopes(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// The local repo for one hook call.
pub fn local_of(cfg: &Config, payload: &Val) -> Local {
    if let Some(r) = &cfg.repo {
        return Local::parse(r);
    }
    match &cfg.root {
        Some(root) => Local::from_dir(&root.to_string_lossy()),
        None => Local::from_dir(payload.getv("cwd").as_str().unwrap_or("")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Prompt,
    Error,
    FirstContact,
}

impl Trigger {
    /// The name the JSONL log and the state file use.
    pub fn name(self) -> &'static str {
        match self {
            Trigger::Prompt => "prompt",
            Trigger::Error => "error",
            Trigger::FirstContact => "first_contact",
        }
    }
}

pub fn new_state() -> Val {
    Val::obj(vec![
        ("step", Val::Int(0)),
        ("read", Val::List(vec![])),
        ("programs", Val::List(vec![])),
        ("pointed", Val::List(vec![])),
    ])
}

// ------------------------------------------------------------ pure helpers

fn is_env_assign(t: &str) -> bool {
    let mut cs = t.chars();
    match cs.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    for c in cs {
        if c == '=' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
    }
    false
}

fn is_punct(t: &str) -> bool {
    !t.is_empty() && t.chars().all(|c| "();<>|&".contains(c))
}

fn basename(t: &str) -> &str {
    t.rsplit('/').next().unwrap_or(t)
}

/// Program names that start each simple command in a shell line.
/// Quote-aware via shlex; a redirection consumes its target; a heredoc body is
/// data; a line with unbalanced quotes yields only its first word.
pub fn programs_in(command: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    for line in splitlines(command) {
        if let Some((delim, strip_tabs)) = heredocs.first() {
            let candidate = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if candidate == delim {
                heredocs.remove(0);
            }
            continue;
        }
        let toks: Vec<String> = match shlex::tokens(line) {
            Ok(t) => t,
            Err(_) => line
                .split(is_space)
                .filter(|w| !w.is_empty())
                .take(1)
                .map(str::to_string)
                .collect(),
        };
        for i in 0..toks.len().saturating_sub(1) {
            let t = &toks[i];
            if t.ends_with("<<") && !t.ends_with("<<<") {
                let word = &toks[i + 1];
                match word.strip_prefix('-') {
                    Some(rest) => heredocs.push((rest.to_string(), true)),
                    None => heredocs.push((word.clone(), false)),
                }
            }
        }
        let (mut expect, mut skip) = (true, false);
        for t in &toks {
            let punct = is_punct(t);
            if SEPARATORS.contains(&t.as_str()) || (punct && !t.contains(['<', '>'])) {
                (expect, skip) = (true, false);
                continue;
            }
            if punct {
                skip = true;
                continue;
            }
            if skip {
                skip = false;
                continue;
            }
            if expect {
                if is_env_assign(t) || KEYWORDS.contains(&t.as_str()) {
                    continue;
                }
                if LIST_KEYWORDS.contains(&t.as_str()) {
                    expect = false;
                    continue;
                }
                let name = basename(t);
                if !name.is_empty() && !out.iter().any(|o| o == name) {
                    out.push(name.to_string());
                }
                expect = false;
            }
        }
    }
    out
}

/// `path` relative to `cwd` when it sits under it, else unchanged.
fn rel_path(path: Option<&Val>, cwd: Option<&Val>) -> R<String> {
    let path = text_or_empty(path)?;
    if path.is_empty() {
        return Ok(String::new());
    }
    let cwd = text_or_empty(cwd)?;
    if !cwd.is_empty() {
        let base = cwd.trim_end_matches('/');
        let prefix = format!("{base}/");
        if path.starts_with(&prefix) {
            return Ok(path[base.len() + 1..].to_string());
        }
    }
    Ok(path.to_string())
}

/// `^Exit code \d+\s*$`.
fn is_exit_line(l: &str) -> bool {
    let Some(rest) = l.strip_prefix("Exit code ") else {
        return false;
    };
    let digits = rest.chars().take_while(|&c| is_decimal(c)).count();
    digits > 0 && rest.chars().skip(digits).all(is_space)
}

/// The informative lines of a PostToolUseFailure `error`.
pub fn error_text(err: Option<&Val>) -> R<String> {
    let err = text_or_empty(err)?;
    let lines: Vec<&str> = splitlines(err)
        .into_iter()
        .filter(|l| !strip(l).is_empty() && !is_exit_line(l))
        .collect();
    Ok(join_ws(&lines[..lines.len().min(3)].join(" ")))
}

fn tool_input(payload: &Val) -> R<&Val> {
    match payload.get("tool_input") {
        Some(v) if v.truthy() => match v {
            Val::Obj(_) => Ok(v),
            _ => Err(Fault),
        },
        _ => Ok(&EMPTY_OBJ),
    }
}

fn state_list<'a>(state: &'a Val, key: &str) -> R<&'a Vec<Val>> {
    match state.get(key) {
        Some(Val::List(l)) => Ok(l),
        _ => Err(Fault),
    }
}

fn state_list_mut<'a>(state: &'a mut Val, key: &str) -> R<&'a mut Vec<Val>> {
    match state.get_mut(key) {
        Some(Val::List(l)) => Ok(l),
        _ => Err(Fault),
    }
}

fn contains_str(list: &[Val], s: &str) -> bool {
    list.iter().any(|v| v.as_str() == Some(s))
}

/// Python's `os.path.realpath` without `strict`: symlinks resolved as far as
/// the path exists, the rest normalised lexically.
fn realpath(p: &Path) -> PathBuf {
    let mut lexical = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other.as_os_str()),
        }
    }
    let mut existing = lexical.clone();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(resolved) = fs::canonicalize(&existing) {
            let mut out = resolved;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
        match (
            existing.file_name().map(OsStr::to_os_string),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent.to_path_buf();
            }
            _ => return lexical,
        }
    }
}

/// Where a Read lands relative to the repo root: `Some(rel)` under the root,
/// `None` outside it.
fn root_relative(file: &str, cwd: &str, root: Option<&Path>) -> Option<String> {
    let cwd_path = Path::new(cwd);
    let file_path = Path::new(file);
    let abs = if file_path.is_absolute() {
        file_path.to_path_buf()
    } else {
        cwd_path.join(file_path)
    };
    let root = match root {
        Some(r) => r.to_path_buf(),
        None if !cwd.is_empty() => cwd_path.to_path_buf(),
        None => return None,
    };
    let (abs, root) = (realpath(&abs), realpath(&root));
    let rel = abs.strip_prefix(&root).ok()?;
    let rel = rel.to_str()?.to_string();
    if rel.is_empty() {
        return None;
    }
    Some(rel)
}

fn is_image(path: &str) -> bool {
    let name = basename(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
        }
        _ => false,
    }
}

/// The session-relative name of a Read. Legacy: relative to the payload cwd.
/// New: relative to the resolved repo root when under it, else legacy.
fn read_rel(payload: &Val, ti: &Val, cfg: &Config) -> R<String> {
    let legacy = rel_path(ti.get("file_path"), payload.get("cwd"))?;
    if cfg.legacy || legacy.is_empty() {
        return Ok(legacy);
    }
    let file = text_or_empty(ti.get("file_path"))?;
    let cwd = text_or_empty(payload.get("cwd"))?;
    Ok(root_relative(file, cwd, cfg.root.as_deref()).unwrap_or(legacy))
}

/// `re.sub(r"[/_.\-]+", " ", re.sub(r"\.md$", "", rel))`.
fn path_words(rel: &str) -> String {
    let stem = if let Some(s) = rel.strip_suffix(".md") {
        s.to_string()
    } else if let Some(s) = rel.strip_suffix(".md\n") {
        format!("{s}\n")
    } else {
        rel.to_string()
    };
    let mut out = String::new();
    let mut in_run = false;
    for c in stem.chars() {
        if matches!(c, '/' | '_' | '.' | '-') {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

/// -> (trigger, query) or None. Does not mutate state.
pub fn extract(payload: &Val, state: &Val, cfg: &Config) -> R<Option<(Trigger, String)>> {
    let event = payload.getv("hook_event_name").as_str();
    let tool = payload.getv("tool_name").as_str();
    match (event, tool) {
        (Some("UserPromptSubmit"), _) => {
            let prompt = text_or_empty(payload.get("prompt"))?;
            if classify_prompt(prompt) != Kind::Specific {
                return Ok(None);
            }
            Ok(Some((
                Trigger::Prompt,
                take(&join_ws(prompt), QUERY_CHARS).to_string(),
            )))
        }
        (Some("PostToolUseFailure"), Some("Bash")) => {
            if payload.getv("is_interrupt").truthy() {
                return Ok(None);
            }
            let err = error_text(payload.get("error"))?;
            let cmd = join_ws(text_or_empty(tool_input(payload)?.get("command"))?);
            if cmd.is_empty() && err.is_empty() {
                return Ok(None);
            }
            let q = format!("{cmd} {err}");
            Ok(Some((
                Trigger::Error,
                take(strip(&q), QUERY_CHARS).to_string(),
            )))
        }
        (Some("PostToolUse"), Some("Bash")) => {
            let command = text_or_empty(tool_input(payload)?.get("command"))?;
            let mut fresh = false;
            for p in programs_in(command) {
                if !TRIVIAL_PROGRAMS.contains(&p.as_str())
                    && !contains_str(state_list(state, "programs")?, &p)
                {
                    fresh = true;
                }
            }
            if !fresh {
                return Ok(None);
            }
            Ok(Some((
                Trigger::FirstContact,
                take(&join_ws(command), QUERY_CHARS).to_string(),
            )))
        }
        (Some("PostToolUse"), Some("Read")) => {
            let ti = tool_input(payload)?;
            let rel = read_rel(payload, ti, cfg)?;
            if rel.is_empty() || contains_str(state_list(state, "read")?, &rel) {
                return Ok(None);
            }
            if !cfg.legacy {
                let file = text_or_empty(ti.get("file_path"))?;
                let cwd = text_or_empty(payload.get("cwd"))?;
                if is_image(file) || root_relative(file, cwd, cfg.root.as_deref()).is_none() {
                    return Ok(None);
                }
            }
            let words = path_words(&rel);
            Ok(Some((
                Trigger::FirstContact,
                take(&format!("{rel} {words}"), QUERY_CHARS).to_string(),
            )))
        }
        _ => Ok(None),
    }
}

/// Advance state for one hook call; returns hit records.
pub fn observe(payload: &Val, state: &mut Val, cfg: &Config) -> R<Vec<Val>> {
    let mut hits = Vec::new();
    let event = payload.getv("hook_event_name").as_str();
    let tool = payload.getv("tool_name").as_str();
    if matches!(event, Some("PostToolUse" | "PostToolUseFailure")) {
        let step = num(state.get("step").ok_or(Fault)?).ok_or(Fault)?;
        state.set("step", step.add(Num::I(1)).val());
    }
    if event == Some("PostToolUse") && tool == Some("Read") {
        let rel = read_rel(payload, tool_input(payload)?, cfg)?;
        let step_val = state.get("step").ok_or(Fault)?.clone();
        let step = num(&step_val).ok_or(Fault)?;
        for p in state_list_mut(state, "pointed")?.iter_mut() {
            if !matches!(p, Val::Obj(_)) {
                return Err(Fault);
            }
            // A Read is of a local file: it credits local pointers only.
            if p.get("path").ok_or(Fault)?.as_str() != Some(rel.as_str())
                || p.getv("repo").truthy()
                || p.getv("hit").truthy()
            {
                continue;
            }
            let pointed_step = p.get("step").ok_or(Fault)?.clone();
            if !step
                .sub(num(&pointed_step).ok_or(Fault)?)
                .le(Num::I(HIT_WINDOW))
            {
                continue;
            }
            p.set("hit", Val::Bool(true));
            let kind = p.get("cue").ok_or(Fault)?.clone();
            hits.push(Val::obj(vec![
                ("path", Val::str(&rel)),
                ("cue", kind),
                ("pointed_step", pointed_step),
                ("step", step_val.clone()),
                ("score", p.getv("score").clone()),
            ]));
        }
        if !rel.is_empty() {
            let read = state_list_mut(state, "read")?;
            if !contains_str(read, &rel) {
                read.push(Val::str(rel));
            }
        }
    }
    if event == Some("PostToolUse") && tool == Some("Bash") {
        let command = text_or_empty(tool_input(payload)?.get("command"))?;
        let programs = state_list_mut(state, "programs")?;
        for p in programs_in(command) {
            if !contains_str(programs, &p) {
                programs.push(Val::str(p));
            }
        }
    }
    Ok(hits)
}

/// `MEM0RI4N_TOOLS_EXCLUDE`: comma-separated entries, surrounding whitespace
/// and slashes trimmed, empty entries dropped.
pub fn parse_excludes(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|e| e.trim().trim_matches('/'))
        .filter(|e| !e.is_empty())
        .map(str::to_string)
        .collect()
}

/// A result path the new mode never shows: one that contains an exclude
/// entry as whole path segments (`archive` matches `archive/a.md` and
/// `x/archive/a.md`, not `archives/a.md`).
pub fn is_excluded(path: &str, excludes: &[String]) -> bool {
    let wrapped = format!("/{path}/");
    excludes.iter().any(|e| wrapped.contains(&format!("/{e}/")))
}

fn in_set(set: &[Val], v: &Val) -> R<bool> {
    for x in set {
        if hash_eq(x, v)? {
            return Ok(true);
        }
    }
    if !v.is_hashable() {
        return Err(Fault);
    }
    Ok(false)
}

/// -> (picked, dropped) where dropped carries (path, reason, sem).
pub fn select<'a>(
    results: &'a [Val],
    state: &Val,
    min_sem: f64,
    limit: usize,
    excludes: &[String],
    local: &Local,
) -> R<(Vec<&'a Val>, Vec<Val>)> {
    let mut already: Vec<Val> = Vec::new();
    for v in state_list(state, "read")? {
        if !in_set(&already, v)? {
            already.push(v.clone());
        }
    }
    for p in state_list(state, "pointed")? {
        if !matches!(p, Val::Obj(_)) {
            return Err(Fault);
        }
        let key = pointed_key(p)?;
        if !in_set(&already, &key)? {
            already.push(key);
        }
    }
    let mut keyed: Vec<(f64, &Val)> = Vec::new();
    for r in results {
        if !matches!(r, Val::Obj(_)) {
            return Err(Fault);
        }
        keyed.push((num_or_zero(r.get("score"))?.f(), r));
    }
    keyed.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    let (mut picked, mut dropped, mut seen) = (Vec::new(), Vec::new(), Vec::<Val>::new());
    for (_, r) in keyed {
        let path = match r.get("path") {
            Some(v) if v.truthy() => v.clone(),
            _ => Val::str(""),
        };
        let sem = num_or_zero(r.get("semantic_score"))?;
        let key = local.key(r);
        let reason = if path.as_str().is_some_and(|p| is_excluded(p, excludes)) {
            "excluded"
        } else if sem.f() < min_sem {
            "below_threshold"
        } else if in_set(&already, &key)? {
            "novelty"
        } else if in_set(&seen, &key)? {
            "same_file"
        } else if picked.len() >= limit {
            "over_limit"
        } else {
            picked.push(r);
            seen.push(key);
            continue;
        };
        dropped.push(Val::obj(vec![
            ("path", path),
            ("reason", Val::str(reason)),
            ("sem", round3(sem).val()),
        ]));
    }
    Ok((picked, dropped))
}

pub fn render(picked: &[&Val], local: &Local) -> R<Option<String>> {
    if picked.is_empty() {
        return Ok(None);
    }
    let mut lines =
        vec!["mem0ri4n repo pointers (open the file if relevant; text may be stale):".to_string()];
    for r in picked {
        let heading = text_or_empty(r.get("heading_path"))?;
        let head = heading.split(" > ").skip(1).collect::<Vec<_>>().join(" > ");
        let snippet = join_ws(text_or_empty(r.get("snippet"))?);
        let snip = take(&snippet, SNIPPET_CHARS);
        let line_no = match r.get("start_line") {
            Some(v) if v.truthy() => py_str(v)?,
            _ => "1".to_string(),
        };
        let mut line = if local.owns(r) {
            format!("- {}:{}", py_str(r.getv("path"))?, line_no)
        } else {
            let scope = text_or_empty(r.get("scope"))?;
            let repo = text_or_empty(r.get("repo"))?;
            let at = if scope.is_empty() {
                repo.to_string()
            } else {
                format!("{scope}/{repo}")
            };
            format!("- {at}:{}:{}", py_str(r.getv("path"))?, line_no)
        };
        if !head.is_empty() {
            let _ = write!(line, " ({head})");
        }
        if !snip.is_empty() {
            let _ = write!(line, ": {snip}");
        }
        lines.push(line);
    }
    Ok(Some(lines.join("\n")))
}

pub fn remember(picked: &[&Val], state: &mut Val, trigger: Trigger, local: &Local) -> R<()> {
    if picked.is_empty() {
        return Ok(());
    }
    let step = state.get("step").ok_or(Fault)?.clone();
    let pointed = state_list_mut(state, "pointed")?;
    for r in picked {
        let score = round3(num_or_zero(r.get("semantic_score"))?);
        let mut entry = vec![("path", r.getv("path").clone())];
        // Only a pointer into another repo carries scope and repo; an entry
        // without them is local, as every older entry is.
        if !local.owns(r) {
            entry.push(("scope", Val::str(text_or_empty(r.get("scope"))?)));
            entry.push(("repo", r.getv("repo").clone()));
        }
        entry.extend([
            ("step", step.clone()),
            ("cue", Val::str(trigger.name())),
            ("score", score.val()),
        ]);
        pointed.push(Val::obj(entry));
    }
    Ok(())
}

// ------------------------------------------------------------ side effects

/// `os.path.join(a, b)` for a relative `b`.
fn join(a: &OsStr, b: &str) -> PathBuf {
    let mut bytes = a.as_bytes().to_vec();
    if !bytes.is_empty() && !bytes.ends_with(b"/") {
        bytes.push(b'/');
    }
    bytes.extend_from_slice(b.as_bytes());
    PathBuf::from(OsString::from_vec(bytes))
}

pub fn load_state(dir: &OsStr, session: &str) -> Val {
    let path = join(dir, &format!("{session}.json"));
    match fs::read(&path)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| loads(&s).ok())
    {
        Some(v) => v,
        None => new_state(),
    }
}

fn save_state(dir: &OsStr, session: &str, state: &Val, unique_tmp: bool) -> R<()> {
    fs::create_dir_all(dir).map_err(|_| Fault)?;
    let tmp_name = if unique_tmp {
        format!("{session}.json.tmp.{}", std::process::id())
    } else {
        format!("{session}.json.tmp")
    };
    let tmp = join(dir, &tmp_name);
    fs::write(&tmp, dumps(state, true)).map_err(|_| Fault)?;
    fs::rename(&tmp, join(dir, &format!("{session}.json"))).map_err(|_| Fault)
}

fn log(dir: &OsStr, mut record: Val) -> R<()> {
    fs::create_dir_all(dir).map_err(|_| Fault)?;
    record.set("ts", Val::str(localtime::strftime("%Y-%m-%dT%H:%M:%S%z")));
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(join(dir, "tools.jsonl"))
        .map_err(|_| Fault)?;
    f.write_all(format!("{}\n", dumps(&record, false)).as_bytes())
        .map_err(|_| Fault)
}

/// An exclusive advisory lock on `<session>.lock`, released on drop.
struct SessionLock {
    _file: fs::File,
}

impl SessionLock {
    fn take(dir: &OsStr, session: &str) -> R<Self> {
        use std::os::fd::AsRawFd;
        fs::create_dir_all(dir).map_err(|_| Fault)?;
        let f = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(join(dir, &format!("{session}.lock")))
            .map_err(|_| Fault)?;
        // SAFETY: flock on a descriptor this File owns for its lifetime.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(Fault);
        }
        Ok(SessionLock { _file: f })
    }
}

fn with_prefix(prefix: Vec<(&str, Val)>, rest: &Val) -> Val {
    let mut v = Val::obj(prefix);
    if let Val::Obj(pairs) = rest {
        for (k, x) in pairs {
            v.set(k, x.clone());
        }
    }
    v
}

/// `out.get("results", [])` as the select step iterates it; `None` when the
/// server sent `"results": null`, which skips selection and its log line.
fn results_of(out: &Val) -> Result<Option<Vec<Val>>, http::PyErr> {
    if !matches!(out, Val::Obj(_)) {
        return Err(http::PyErr::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", out.type_name()),
        ));
    }
    Ok(match out.get("results") {
        None => Some(Vec::new()),
        Some(Val::Null) => None,
        Some(v) => Some(match v {
            Val::List(items) => items.clone(),
            Val::Str(s) if s.is_empty() => Vec::new(),
            Val::Obj(p) if p.is_empty() => Vec::new(),
            // Iterating anything else raises outside the try block.
            _ => vec![Val::Null],
        }),
    })
}

struct Search {
    results: Option<Vec<Val>>,
    ms: i128,
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the elapsed milliseconds of one search are far below i128::MAX, and a float-to-int `as` saturates anyway"
)]
fn search(cfg: &Config, session: &str, trigger: Trigger, query: &str) -> R<Search> {
    let t0 = Instant::now();
    let mut args = Val::obj(vec![
        ("query", Val::str(query)),
        ("source", Val::str("repo")),
        ("limit", Val::Int(POOL)),
        ("min_similarity", Val::Int(0)),
    ]);
    if !cfg.scopes.is_empty() {
        args.set(
            "scopes",
            Val::List(cfg.scopes.iter().map(Val::str).collect()),
        );
    }
    let outcome =
        http::call(&cfg.url, cfg.key.as_deref(), "search", args).and_then(|out| results_of(&out));
    let results = match outcome {
        Ok(r) => r,
        Err(e) => {
            log(
                &cfg.state_dir,
                Val::obj(vec![
                    ("event", Val::str("error")),
                    ("session", Val::str(session)),
                    ("cue", Val::str(trigger.name())),
                    ("error", Val::str(take(&e.to_string(), 200))),
                ]),
            )?;
            None
        }
    };
    Ok(Search {
        results,
        ms: (t0.elapsed().as_secs_f64() * 1000.0) as i128,
    })
}

/// Select, remember and log one finished search; returns the block.
#[allow(
    clippy::too_many_arguments,
    reason = "one call site passes the hook state through; a struct would only rename the arguments"
)]
fn conclude(
    cfg: &Config,
    session: &str,
    event: &Val,
    state: &mut Val,
    trigger: Trigger,
    query: &str,
    s: &Search,
    local: &Local,
) -> R<Option<String>> {
    let Some(results) = &s.results else {
        return Ok(None);
    };
    let limit = if !cfg.legacy && trigger == Trigger::Prompt {
        PROMPT_POINTERS
    } else {
        MAX_POINTERS
    };
    let excludes: &[String] = if cfg.legacy { &[] } else { &cfg.excludes };
    let (picked, dropped) = select(results, state, cfg.min_sem, limit, excludes, local)?;
    remember(&picked, state, trigger, local)?;
    let block = render(&picked, local)?;
    let mut shown = Vec::new();
    for r in &picked {
        shown.push(Val::obj(vec![
            ("path", r.getv("path").clone()),
            ("line", r.getv("start_line").clone()),
            ("sem", round3(num_or_zero(r.get("semantic_score"))?).val()),
        ]));
    }
    log(
        &cfg.state_dir,
        Val::obj(vec![
            ("event", Val::str("cue")),
            ("session", Val::str(session)),
            ("hook", event.clone()),
            ("cue", Val::str(trigger.name())),
            ("step", state.get("step").ok_or(Fault)?.clone()),
            ("query", Val::str(take(query, 200))),
            ("ms", Val::Int(s.ms)),
            ("shown", Val::List(shown)),
            ("dropped", Val::List(dropped)),
        ]),
    )?;
    Ok(block)
}

fn session_name(payload: &Val) -> R<String> {
    let raw = match payload.get("session_id") {
        Some(v) if v.truthy() => v.as_str().ok_or(Fault)?,
        _ => "nosession",
    };
    Ok(raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect())
}

/// One hook call. `Ok(Some(line))` is the stdout line, without its newline.
pub fn run(input: &[u8], cfg: &Config) -> R<Option<String>> {
    let text = std::str::from_utf8(input).map_err(|_| Fault)?;
    let payload = loads(text).map_err(|_| Fault)?;
    if !matches!(payload, Val::Obj(_)) {
        return Err(Fault);
    }
    let session = session_name(&payload)?;
    let event = payload.getv("hook_event_name").clone();
    let dir = cfg.state_dir.as_os_str();
    let local = local_of(cfg, &payload);

    let block = if cfg.legacy {
        let mut state = load_state(dir, &session);
        let trig = extract(&payload, &state, cfg)?;
        for h in observe(&payload, &mut state, cfg)? {
            log(
                dir,
                with_prefix(
                    vec![("event", Val::str("hit")), ("session", Val::str(&session))],
                    &h,
                ),
            )?;
        }
        let mut block = None;
        if let (Some((trigger, query)), Some(_)) = (&trig, &cfg.key) {
            let s = search(cfg, &session, *trigger, query)?;
            block = conclude(
                cfg, &session, &event, &mut state, *trigger, query, &s, &local,
            )?;
        }
        save_state(dir, &session, &state, false)?;
        block
    } else {
        let trig = {
            let _lock = SessionLock::take(dir, &session)?;
            let mut state = load_state(dir, &session);
            let trig = extract(&payload, &state, cfg)?;
            for h in observe(&payload, &mut state, cfg)? {
                log(
                    dir,
                    with_prefix(
                        vec![("event", Val::str("hit")), ("session", Val::str(&session))],
                        &h,
                    ),
                )?;
            }
            save_state(dir, &session, &state, true)?;
            trig
        };
        match (&trig, &cfg.key) {
            (Some((trigger, query)), Some(_)) => {
                let s = search(cfg, &session, *trigger, query)?;
                let _lock = SessionLock::take(dir, &session)?;
                let mut state = load_state(dir, &session);
                let block = conclude(
                    cfg, &session, &event, &mut state, *trigger, query, &s, &local,
                )?;
                save_state(dir, &session, &state, true)?;
                block
            }
            _ => None,
        }
    };
    Ok(block.map(|b| {
        let out = Val::obj(vec![(
            "hookSpecificOutput",
            Val::obj(vec![
                ("hookEventName", event),
                ("additionalContext", Val::str(b)),
            ]),
        )]);
        dumps(&out, true)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let p = format!(
            "{}/hooks/claude-code/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        fs::read_to_string(p).unwrap()
    }

    fn payloads() -> Vec<Val> {
        fixture("tools-payloads.jsonl")
            .lines()
            .map(|l| loads(l).unwrap())
            .collect()
    }

    fn first(event: &str, tool: Option<&str>, pred: impl Fn(&Val) -> bool) -> Val {
        payloads()
            .into_iter()
            .find(|p| {
                p.getv("hook_event_name").as_str() == Some(event)
                    && tool.is_none_or(|t| p.getv("tool_name").as_str() == Some(t))
                    && pred(p)
            })
            .unwrap()
    }

    fn command_of(p: &Val) -> String {
        p.getv("tool_input")
            .getv("command")
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    fn search_results() -> Vec<Val> {
        match loads(&fixture("tools-search-repo.json"))
            .unwrap()
            .getv("results")
        {
            Val::List(l) => l.clone(),
            _ => panic!("fixture results"),
        }
    }

    fn cfg(legacy: bool) -> Config {
        Config {
            legacy,
            min_sem: 0.75,
            root: None,
            state_dir: OsString::from("/nonexistent"),
            key: None,
            url: String::new(),
            excludes: Vec::new(),
            repo: None,
            scopes: Vec::new(),
        }
    }

    /// Unknown local repo: every hit is local.
    fn lo() -> Local {
        Local::default()
    }

    fn with_prompt(p: &Val, prompt: &str) -> Val {
        let mut p = p.clone();
        p.set("prompt", Val::str(prompt));
        p
    }

    fn as_bash(ls: &Val, command: &str) -> Val {
        let mut p = ls.clone();
        let mut ti = p.getv("tool_input").clone();
        ti.set("command", Val::str(command));
        p.set("tool_input", ti);
        p
    }

    fn commands() -> Vec<Val> {
        match loads(&fixture("tools-bash-commands.json")).unwrap() {
            Val::List(l) => l,
            _ => panic!("fixture commands"),
        }
    }

    fn ls_payload() -> Val {
        first("PostToolUse", Some("Bash"), |p| {
            command_of(p).starts_with("ls")
        })
    }

    #[test]
    fn extraction_from_real_payloads() {
        let c = cfg(true);
        let mut st = new_state();
        let prompt = first("UserPromptSubmit", None, |_| true);
        assert_eq!(
            extract(&prompt, &st, &c).unwrap().unwrap().0,
            Trigger::Prompt
        );
        assert!(extract(&with_prompt(&prompt, "go on"), &st, &c)
            .unwrap()
            .is_none());
        let synthetic = "This session is being continued from a previous conversation that ran out of context. ".repeat(3);
        assert!(extract(&with_prompt(&prompt, &synthetic), &st, &c)
            .unwrap()
            .is_none());

        let cargo = first("PostToolUseFailure", Some("Bash"), |p| {
            command_of(p).contains("cargo")
        });
        let (t, q) = extract(&cargo, &st, &c).unwrap().unwrap();
        assert_eq!(t, Trigger::Error);
        assert!(q.contains("cargo build") && q.contains("manifest path"));
        assert!(!q.contains("Exit code"));

        let mut gradle = first("PostToolUseFailure", Some("Bash"), |p| {
            command_of(p).contains("gradle")
        });
        assert!(extract(&gradle, &st, &c)
            .unwrap()
            .unwrap()
            .1
            .contains("command not found"));
        gradle.set("is_interrupt", Val::Bool(true));
        assert!(extract(&gradle, &st, &c).unwrap().is_none());

        let read = first("PostToolUse", Some("Read"), |_| true);
        let (t, q) = extract(&read, &st, &c).unwrap().unwrap();
        assert!(t == Trigger::FirstContact && q.starts_with("docs/notes.md"));
        observe(&read, &mut st, &c).unwrap();
        assert!(extract(&read, &st, &c).unwrap().is_none());

        assert!(extract(&ls_payload(), &st, &c).unwrap().is_none());
        for (i, o) in commands().iter().enumerate() {
            let want: Vec<String> = match o.getv("expected_programs") {
                Val::List(l) => l.iter().map(|v| v.as_str().unwrap().to_string()).collect(),
                _ => panic!(),
            };
            assert_eq!(
                programs_in(o.getv("command").as_str().unwrap()),
                want,
                "command {i}"
            );
        }
        for i in 0..3 {
            let cmd = commands()[i].getv("command").as_str().unwrap().to_string();
            assert!(
                extract(&as_bash(&ls_payload(), &cmd), &new_state(), &c)
                    .unwrap()
                    .is_none(),
                "grep pipeline {i}"
            );
        }
        let tool_cmd = as_bash(
            &ls_payload(),
            commands()[3].getv("command").as_str().unwrap(),
        );
        assert_eq!(
            extract(&tool_cmd, &st, &c).unwrap().unwrap().0,
            Trigger::FirstContact
        );
        observe(&tool_cmd, &mut st, &c).unwrap();
        assert!(extract(&tool_cmd, &st, &c).unwrap().is_none());
        let hook_cmd = as_bash(
            &ls_payload(),
            commands()[4].getv("command").as_str().unwrap(),
        );
        observe(&hook_cmd, &mut st, &c).unwrap();
        let programs = state_list(&st, "programs").unwrap();
        assert!(contains_str(programs, "session-start.sh"));
        assert!(!programs.iter().any(|p| p.as_str().unwrap().contains('=')));

        assert!(
            extract(&first("PostToolUse", Some("Grep"), |_| true), &st, &c)
                .unwrap()
                .is_none()
        );
        assert!(extract(&first("PreToolUse", None, |_| true), &st, &c)
            .unwrap()
            .is_none());
        assert!(extract(&first("SessionStart", None, |_| true), &st, &c)
            .unwrap()
            .is_none());
    }

    #[test]
    fn selection() {
        let res = search_results();
        assert!(
            res.len() >= 3
                && res
                    .iter()
                    .all(|r| r.get("path").is_some() && r.get("start_line").is_some())
        );
        let st = new_state();
        let (picked, _) = select(&res, &st, 0.0, MAX_POINTERS, &[], &lo()).unwrap();
        assert!(picked.len() <= MAX_POINTERS);
        let mut paths: Vec<&str> = picked
            .iter()
            .map(|r| r.getv("path").as_str().unwrap())
            .collect();
        paths.dedup();
        assert_eq!(paths.len(), picked.len());
        let mut st2 = new_state();
        state_list_mut(&mut st2, "read")
            .unwrap()
            .push(picked[0].getv("path").clone());
        let (picked2, dropped2) = select(&res, &st2, 0.0, MAX_POINTERS, &[], &lo()).unwrap();
        assert!(picked2
            .iter()
            .all(|r| r.getv("path").as_str() != picked[0].getv("path").as_str()));
        assert!(dropped2
            .iter()
            .any(|d| d.getv("reason").as_str() == Some("novelty")));
        let (picked3, dropped3) =
            select(&res, &new_state(), 1.01, MAX_POINTERS, &[], &lo()).unwrap();
        assert!(picked3.is_empty());
        assert!(dropped3
            .iter()
            .all(|d| d.getv("reason").as_str() == Some("below_threshold")));
    }

    #[test]
    fn rendering() {
        let res = search_results();
        let (picked, _) = select(&res, &new_state(), 0.0, MAX_POINTERS, &[], &lo()).unwrap();
        assert_eq!(render(&[], &lo()).unwrap(), None);
        let block = render(&picked, &lo()).unwrap().unwrap();
        assert!(block.lines().skip(1).all(|l| l.chars().count() <= 220));
        let want = format!(
            "{}:{}",
            picked[0].getv("path").as_str().unwrap(),
            py_str(picked[0].getv("start_line")).unwrap()
        );
        assert!(block.contains(&want));
    }

    #[test]
    fn hit_logging() {
        let c = cfg(true);
        let res = search_results();
        let (picked, _) = select(&res, &new_state(), 0.0, MAX_POINTERS, &[], &lo()).unwrap();
        let target = picked[0].getv("path").as_str().unwrap().to_string();
        let read = first("PostToolUse", Some("Read"), |_| true);
        let mut hit_read = read.clone();
        let mut ti = hit_read.getv("tool_input").clone();
        ti.set(
            "file_path",
            Val::str(format!("{}/{target}", read.getv("cwd").as_str().unwrap())),
        );
        hit_read.set("tool_input", ti);

        let mut st = new_state();
        remember(&picked[..1], &mut st, Trigger::Error, &lo()).unwrap();
        let hits = observe(&hit_read, &mut st, &c).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].getv("path").as_str(), Some(target.as_str()));
        assert_eq!(hits[0].getv("cue").as_str(), Some("error"));
        assert!(observe(&hit_read, &mut st, &c).unwrap().is_empty());

        let mut st = new_state();
        remember(&picked[..1], &mut st, Trigger::Prompt, &lo()).unwrap();
        for _ in 0..=HIT_WINDOW {
            observe(&ls_payload(), &mut st, &c).unwrap();
        }
        assert!(observe(&hit_read, &mut st, &c).unwrap().is_empty());
    }

    /// The fixture's top hit, copied into a second repo and scope: the
    /// same path in two repos. Built here, the fixture stays unchanged.
    fn two_repo_results() -> (Vec<Val>, String) {
        let res = search_results();
        let mut local = res[0].clone();
        local.set("scope", Val::str("me"));
        let mut team = local.clone();
        team.set("scope", Val::str("team"));
        team.set("repo", Val::str("handbook"));
        team.set("score", Val::Float(0.1));
        let path = local.getv("path").as_str().unwrap().to_string();
        (vec![local, team], path)
    }

    #[test]
    fn same_path_in_two_repos_gives_two_pointers() {
        let (res, path) = two_repo_results();
        let here = Local::parse("demo-docs");
        assert_eq!(
            Local::parse("me/demo-docs"),
            Local {
                scope: Some("me".into()),
                repo: Some("demo-docs".into())
            }
        );
        assert!(here.owns(&res[0]) && !here.owns(&res[1]));
        assert!(!Local::parse("team/demo-docs").owns(&res[0]));
        assert_eq!(Local::from_dir("/work/demo-docs/").repo, here.repo);

        let (picked, dropped) = select(&res, &new_state(), 0.0, MAX_POINTERS, &[], &here).unwrap();
        assert_eq!(picked.len(), 2, "{dropped:?}");
        let block = render(&picked, &here).unwrap().unwrap();
        let line = |r: &Val| py_str(r.getv("start_line")).unwrap();
        assert!(
            block.contains(&format!("\n- {path}:{}", line(&res[0]))),
            "{block}"
        );
        assert!(
            block.contains(&format!("\n- team/handbook:{path}:{}", line(&res[1]))),
            "{block}"
        );
        // Unknown local repo: one file, one pointer.
        let (old, _) = select(&res, &new_state(), 0.0, MAX_POINTERS, &[], &lo()).unwrap();
        assert_eq!(old.len(), 1);

        // Both remembered; the remote entry carries scope and repo.
        let mut st = new_state();
        remember(&picked, &mut st, Trigger::Error, &here).unwrap();
        let pointed = state_list(&st, "pointed").unwrap();
        assert!(pointed[0].get("repo").is_none());
        assert_eq!(pointed[1].getv("repo").as_str(), Some("handbook"));
        assert_eq!(pointed[1].getv("scope").as_str(), Some("team"));
        let (again, _) = select(&res, &st, 0.0, MAX_POINTERS, &[], &here).unwrap();
        assert!(again.is_empty());

        // A local Read credits the local pointer only, and hides only the
        // local hit from the next selection.
        let c = cfg(true);
        let read = first("PostToolUse", Some("Read"), |_| true);
        let mut hit_read = read.clone();
        let mut ti = hit_read.getv("tool_input").clone();
        ti.set(
            "file_path",
            Val::str(format!("{}/{path}", read.getv("cwd").as_str().unwrap())),
        );
        hit_read.set("tool_input", ti);
        let mut st = new_state();
        remember(&picked[1..], &mut st, Trigger::Error, &here).unwrap();
        assert!(observe(&hit_read, &mut st, &c).unwrap().is_empty());
        let (after, _) = select(&res, &st, 0.0, MAX_POINTERS, &[], &here).unwrap();
        assert!(
            after.is_empty(),
            "read hides the local hit, pointed the remote one"
        );
        let mut st = new_state();
        observe(&hit_read, &mut st, &c).unwrap();
        let (after, _) = select(&res, &st, 0.0, MAX_POINTERS, &[], &here).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].getv("repo").as_str(), Some("handbook"));

        // An older state file (path-only entries) is local.
        let old_state = loads(&format!(
            r#"{{"step": 3, "read": [], "programs": [], "pointed": [{{"path": "{path}", "step": 1, "cue": "error", "score": 0.8}}]}}"#
        ))
        .unwrap();
        let (left, _) = select(&res, &old_state, 0.0, MAX_POINTERS, &[], &here).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].getv("repo").as_str(), Some("handbook"));
    }

    #[test]
    fn scopes_parse_like_excludes() {
        assert_eq!(parse_scopes(" me, team ,,"), ["me", "team"]);
        assert!(parse_scopes("").is_empty());
    }

    #[test]
    fn run_without_key_persists_state() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-recall-test-{}", std::process::id()));
        let mut c = cfg(true);
        c.state_dir = dir.clone().into_os_string();
        let read = first("PostToolUse", Some("Read"), |_| true);
        let out = run(dumps(&read, true).as_bytes(), &c).unwrap();
        assert_eq!(out, None);
        let s = load_state(dir.as_os_str(), "00000000-0000-4000-8000-000000000001");
        assert!(contains_str(
            state_list(&s, "read").unwrap(),
            "docs/notes.md"
        ));
        let _ = fs::remove_dir_all(dir);
    }

    // ---- the four approved changes (non-legacy mode)

    #[test]
    fn change1_read_outside_root_or_image_does_not_search() {
        let base =
            std::env::temp_dir().join(format!("mem0ri4n-recall-root-{}", std::process::id()));
        let root = base.join("repo");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/a.md"), "x").unwrap();
        fs::write(root.join("docs/shot.PNG"), "x").unwrap();
        fs::write(base.join("outside.md"), "x").unwrap();
        let mut c = cfg(false);
        c.root = Some(root.clone());
        let read = |path: &Path| {
            let mut p = first("PostToolUse", Some("Read"), |_| true);
            p.set("cwd", Val::str(root.to_str().unwrap()));
            let mut ti = p.getv("tool_input").clone();
            ti.set("file_path", Val::str(path.to_str().unwrap()));
            p.set("tool_input", ti);
            p
        };
        let st = new_state();
        assert!(extract(&read(&root.join("docs/a.md")), &st, &c)
            .unwrap()
            .is_some());
        assert!(extract(&read(&base.join("outside.md")), &st, &c)
            .unwrap()
            .is_none());
        assert!(extract(&read(&root.join("docs/shot.PNG")), &st, &c)
            .unwrap()
            .is_none());
        assert!(extract(&read(&root.join("docs/../../outside.md")), &st, &c)
            .unwrap()
            .is_none());
        // Legacy searches all of them.
        assert!(extract(&read(&base.join("outside.md")), &st, &cfg(true))
            .unwrap()
            .is_some());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn change2_configured_excludes_are_not_shown() {
        let res = loads(
            r#"[{"path": "notes/archive/X/README.md", "score": 0.9, "semantic_score": 0.9},
                {"path": "notes/active/Y/scratch/state.md", "score": 0.8, "semantic_score": 0.9},
                {"path": "docs/a.md", "score": 0.7, "semantic_score": 0.9}]"#,
        )
        .unwrap();
        let Val::List(res) = res else { panic!() };
        let excludes = parse_excludes(" notes/archive/ ,, scratch ");
        assert_eq!(excludes, vec!["notes/archive", "scratch"]);
        let (picked, dropped) =
            select(&res, &new_state(), 0.75, MAX_POINTERS, &excludes, &lo()).unwrap();
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].getv("path").as_str(), Some("docs/a.md"));
        assert_eq!(
            dropped
                .iter()
                .filter(|d| d.getv("reason").as_str() == Some("excluded"))
                .count(),
            2
        );
        // The default (unset or empty; also what legacy mode passes) excludes nothing.
        assert!(parse_excludes("").is_empty());
        let (default_picked, _) =
            select(&res, &new_state(), 0.75, MAX_POINTERS, &[], &lo()).unwrap();
        assert_eq!(default_picked.len(), 2);
        assert!(!is_excluded("notes/archiveX/a.md", &excludes));
        assert!(!is_excluded("docs/scratchx/a.md", &excludes));
        assert!(is_excluded("x/notes/archive/a.md", &excludes));
    }

    #[test]
    fn change3_prompt_trigger_shows_one_pointer() {
        let mut state = new_state();
        let mut c = cfg(false);
        c.min_sem = 0.0;
        let s = Search {
            results: Some(search_results()),
            ms: 0,
        };
        let dir = std::env::temp_dir().join(format!("mem0ri4n-recall-c3-{}", std::process::id()));
        c.state_dir = dir.clone().into_os_string();
        let block = conclude(
            &c,
            "s",
            &Val::str("UserPromptSubmit"),
            &mut state,
            Trigger::Prompt,
            "q",
            &s,
            &lo(),
        )
        .unwrap();
        assert_eq!(block.unwrap().lines().count(), 2);
        let mut state = new_state();
        let block = conclude(
            &c,
            "s",
            &Val::str("PostToolUse"),
            &mut state,
            Trigger::Error,
            "q",
            &s,
            &lo(),
        )
        .unwrap();
        assert_eq!(block.unwrap().lines().count(), 3);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn change4_parallel_calls_never_repeat_a_pointer() {
        // Two calls that searched in parallel conclude one after the other:
        // the second must see the first's pointers (the Python script selects
        // against the state it loaded before its search, so both show them).
        let dir = std::env::temp_dir().join(format!("mem0ri4n-recall-c4-{}", std::process::id()));
        let mut c = cfg(false);
        c.min_sem = 0.0;
        c.state_dir = dir.clone().into_os_string();
        let s = Search {
            results: Some(search_results()),
            ms: 0,
        };
        let mut shown = Vec::new();
        for _ in 0..2 {
            let _lock = SessionLock::take(c.state_dir.as_os_str(), "s").unwrap();
            let mut st = load_state(c.state_dir.as_os_str(), "s");
            let b = conclude(
                &c,
                "s",
                &Val::str("PostToolUse"),
                &mut st,
                Trigger::Error,
                "q",
                &s,
                &lo(),
            )
            .unwrap();
            save_state(c.state_dir.as_os_str(), "s", &st, true).unwrap();
            shown.extend(
                b.unwrap_or_default()
                    .lines()
                    .skip(1)
                    .map(|l| l.split(':').next().unwrap().to_string()),
            );
        }
        let mut uniq = shown.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), shown.len(), "{shown:?}");
        assert_eq!(shown.len(), 4);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn change4_read_paths_are_root_relative() {
        let base = std::env::temp_dir().join(format!("mem0ri4n-recall-rel-{}", std::process::id()));
        let sub = base.join("notes/active/x");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("README.md"), "x").unwrap();
        let mut p = first("PostToolUse", Some("Read"), |_| true);
        p.set("cwd", Val::str(sub.to_str().unwrap()));
        let mut ti = p.getv("tool_input").clone();
        ti.set(
            "file_path",
            Val::str(sub.join("README.md").to_str().unwrap()),
        );
        p.set("tool_input", ti);
        let mut c = cfg(false);
        c.root = Some(base.clone());
        let (_, q) = extract(&p, &new_state(), &c).unwrap().unwrap();
        assert!(q.starts_with("notes/active/x/README.md "), "{q}");
        let (_, q) = extract(&p, &new_state(), &cfg(true)).unwrap().unwrap();
        assert!(q.starts_with("README.md "), "{q}");
        let _ = fs::remove_dir_all(base);
    }
}
