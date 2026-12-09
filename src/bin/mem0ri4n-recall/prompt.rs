//! `mem0ri4n-recall prompt`: step 1 of `hooks/claude-code/capture-prompt.sh`
//! (the once-per-session recall claim, its log lines and the claim pruning)
//! with `recall.py` run in-process. `mem0ri4n-recall session-start`: the claim
//! release `session-start.sh` performs.
//!
//! Not ported: `lib.sh`'s away-mode probe, which runs whenever a shell hook
//! sources it. It only gates the capture step, which stays in shell.

use sha2::Digest as _;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Instant;

use crate::endpoints::{self, Answer, Endpoint, Settings};
use crate::http;
use crate::localtime;
use crate::pyjson::{dumps, float_repr, loads, num_or_zero, text_or_empty, Fault, Val, R};
use crate::recall::{
    classify_prompt, iter_py, partner_map, prep_query, rank, render, Hit, Kind, Labeled,
    MAX_INJECT, MIN_BEST, POOL,
};

pub struct Env {
    pub state_dir: OsString,
    pub log: OsString,
    /// Endpoints, mode and deadlines (see `crate::endpoints`).
    pub settings: Settings,
    /// The repo index status file; None: no line.
    pub index_status: Option<PathBuf>,
    /// Where the session-start index stamp lives.
    pub index_state_dir: Option<PathBuf>,
    /// `MEM0RI4N_INDEX_COMMAND`; None: no index run at session start.
    pub index_command: Option<OsString>,
    /// Add the repo's top-level index at session start
    /// (`MEM0RI4N_SESSION_INDEX=off` turns it off).
    pub session_index: bool,
}

fn concat(a: &OsStr, b: &str) -> PathBuf {
    let mut v = a.as_bytes().to_vec();
    v.extend_from_slice(b.as_bytes());
    PathBuf::from(OsString::from_vec(v))
}

/// `$(cat)`: bash drops NUL bytes and trailing newlines.
pub fn shell_input(raw: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = raw.iter().copied().filter(|&b| b != 0).collect();
    while v.last() == Some(&b'\n') {
        v.pop();
    }
    v
}

/// `python3 -c 'print(json.load(sys.stdin).get("session_id","") or "")'`
/// captured by `$(...)`. Containers would print a repr; they give "" here.
pub fn session_id(input: &[u8]) -> String {
    let Ok(text) = std::str::from_utf8(input) else {
        return String::new();
    };
    let Ok(Val::Obj(pairs)) = loads(text) else {
        return String::new();
    };
    let v = pairs
        .into_iter()
        .find(|(k, _)| k == "session_id")
        .map_or(Val::Null, |(_, v)| v);
    let s = match &v {
        v if !v.truthy() => String::new(),
        Val::Str(s) => s.clone(),
        Val::Bool(true) => "True".into(),
        Val::Int(i) => i.to_string(),
        Val::Float(f) if f.is_nan() => "nan".into(),
        Val::Float(f) if f.is_infinite() => (if *f > 0.0 { "inf" } else { "-inf" }).into(),
        Val::Float(f) => float_repr(*f),
        _ => String::new(),
    };
    s.replace('\0', "").trim_end_matches('\n').to_string()
}

/// The claim folder name for a session id. The id comes from hook input, so
/// anything outside `[A-Za-z0-9_-]{1,128}` (a `/`, `..`, a newline) is
/// replaced by a hash of it: the name can never leave the claim folder.
pub fn claim_name(session: &str) -> String {
    let safe = (1..=128).contains(&session.len())
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if safe {
        return session.to_string();
    }
    let digest = sha2::Sha256::digest(session.as_bytes());
    let hex = digest[..16].iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    format!("h-{hex}")
}

/// `mem0ri4n_log`: a timestamped line appended to `$MEM0RI4N_LOG`.
fn shell_log(env: &Env, msg: &str) {
    if fs::create_dir_all(&env.state_dir).is_err() {
        return;
    }
    let line = format!("{} {msg}\n", localtime::strftime("%Y-%m-%d %H:%M:%S"));
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&env.log)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// `find "$CLAIM_DIR" -mindepth 1 -maxdepth 1 -type d -mtime +7 -exec rmdir {} \;`
/// Both macOS and GNU find count whole days rounded down: +7 is 8 days or more.
fn prune(claim_dir: &std::path::Path) {
    let Ok(entries) = fs::read_dir(claim_dir) else {
        return;
    };
    let now = localtime::now_secs();
    for e in entries.flatten() {
        let Ok(md) = fs::symlink_metadata(e.path()) else {
            continue;
        };
        if !md.is_dir() {
            continue;
        }
        let age = now - md.mtime();
        let days = age.div_euclid(86400);
        if days > 7 {
            let _ = fs::remove_dir(e.path());
        }
    }
}

/// What recall.py's exit code tells the shell.
#[derive(Debug, PartialEq)]
pub enum Recall {
    /// Exit 0: evaluated, with the block or nothing.
    Done(Option<String>),
    /// Exit 2: could not evaluate; the claim is released.
    Unavailable,
}

fn obj(v: Val) -> R<Val> {
    match v {
        Val::Obj(_) => Ok(v),
        _ => Err(Fault),
    }
}

thread_local! {
    /// The last transport error of this endpoint thread, for its log line:
    /// a refused or timed-out server must not read like "nothing found".
    static LAST_ERROR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn call(ep: &Endpoint, limit: Instant, tool: &str, mut args: Val) -> R<Val> {
    if tool == "search" && !ep.scopes.is_empty() {
        args.set(
            "scopes",
            Val::List(ep.scopes.iter().map(Val::str).collect()),
        );
    }
    http::call_until(&ep.url, Some(&ep.key), tool, args, Some(limit))
        .map_err(|e| {
            LAST_ERROR.with(|l| *l.borrow_mut() = Some(e.to_string()));
            Fault
        })
        .and_then(obj)
}

/// `out.get("results", [])`.
fn results_field(out: &Val) -> Val {
    out.get("results").cloned().unwrap_or(Val::List(Vec::new()))
}

/// `out.get("links") or []`.
fn links_field(out: &Val) -> Val {
    match out.get("links") {
        Some(v) if v.truthy() => v.clone(),
        _ => Val::List(Vec::new()),
    }
}

fn memory_id(r: &Val) -> R<Val> {
    let Val::Obj(_) = r else { return Err(Fault) };
    let mem = match r.get("memory") {
        Some(m) if m.truthy() => obj(m.clone())?,
        _ => Val::Obj(Vec::new()),
    };
    let id = mem.getv("id").clone();
    if !id.is_hashable() {
        return Err(Fault);
    }
    Ok(id)
}

/// The personal endpoint: recall.py's selection, up to `MAX_INJECT` so
/// unused team slots can spill over.
fn personal_hits(ep: &Endpoint, limit: Instant, prompt: &str, now_us: i128) -> R<Vec<Hit>> {
    match classify_prompt(prompt) {
        Kind::Skip => Ok(Vec::new()),
        Kind::Vague => {
            let out = call(
                ep,
                limit,
                "memory",
                Val::obj(vec![
                    ("operation", Val::str("list")),
                    ("limit", Val::Int(MAX_INJECT as i128)),
                ]),
            )?;
            let mems = match out.get("memories") {
                Some(v) if v.truthy() => match v {
                    Val::List(items) => items.clone(),
                    _ => return Err(Fault),
                },
                _ => Vec::new(),
            };
            Ok(mems.into_iter().take(MAX_INJECT).map(Hit::Memory).collect())
        }
        Kind::Specific => {
            let (query, subject) = prep_query(prompt);
            let search = |q: &str, n: i128| {
                call(
                    ep,
                    limit,
                    "search",
                    Val::obj(vec![
                        ("query", Val::str(q)),
                        ("limit", Val::Int(n)),
                        ("min_similarity", Val::Int(0)),
                    ]),
                )
            };
            let out = search(&query, POOL)?;
            let mut results = results_field(&out);
            let mut links = links_field(&out);
            if let Some(subject) = subject {
                let mut seen = Vec::new();
                for r in iter_py(&results)? {
                    seen.push(memory_id(&r)?);
                }
                let more_out = search(&subject, POOL / 2)?;
                let more = results_field(&more_out);
                let more_links = links_field(&more_out);
                for r in iter_py(&more)? {
                    let id = memory_id(&r)?;
                    let mut known = false;
                    for s in &seen {
                        if crate::pyjson::hash_eq(s, &id)? {
                            known = true;
                        }
                    }
                    if !known {
                        match &mut results {
                            Val::List(items) => items.push(r),
                            _ => return Err(Fault),
                        }
                    }
                }
                let mut all = iter_py(&links)?;
                all.extend(iter_py(&more_links)?);
                links = Val::List(all);
            }
            let partners = partner_map(&iter_py(&links)?)?;
            let picked = rank(&iter_py(&results)?, prompt, now_us, MAX_INJECT, &partners)?;
            Ok(picked.into_iter().map(Hit::Memory).collect())
        }
    }
}

/// The team endpoint: read-only, one `source: "all"` search (a team server
/// holds indexed docs and maybe team memories). Memories go through the
/// same ranking as personal ones; doc sections need `MIN_BEST` and give one
/// hit per file. Vague prompts ask the team nothing: its newest rows are
/// not about this session.
fn team_hits(ep: &Endpoint, limit: Instant, prompt: &str, now_us: i128) -> R<Vec<Hit>> {
    if classify_prompt(prompt) != Kind::Specific {
        return Ok(Vec::new());
    }
    let (query, _) = prep_query(prompt);
    let out = call(
        ep,
        limit,
        "search",
        Val::obj(vec![
            ("query", Val::str(query)),
            ("source", Val::str("all")),
            ("limit", Val::Int(POOL)),
            ("min_similarity", Val::Int(0)),
        ]),
    )?;
    let mut mems = Vec::new();
    let mut docs: Vec<Val> = Vec::new();
    for r in iter_py(&results_field(&out))? {
        if r.getv("type").as_str() == Some("repo") {
            let sem = num_or_zero(r.get("semantic_score"))?.f();
            let place = |v: &Val| -> R<String> {
                Ok(format!(
                    "{}/{}:{}",
                    py_or_empty(v.get("scope"))?,
                    py_or_empty(v.get("repo"))?,
                    py_or_empty(v.get("path"))?
                ))
            };
            let here = place(&r)?;
            let mut seen = false;
            for d in &docs {
                if place(d)? == here {
                    seen = true;
                }
            }
            if sem >= MIN_BEST && !seen {
                docs.push(r);
            }
        } else {
            mems.push(r);
        }
    }
    let partners = partner_map(&iter_py(&links_field(&out))?)?;
    let picked = rank(&mems, prompt, now_us, MAX_INJECT, &partners)?;
    let mut hits: Vec<Hit> = picked.into_iter().map(Hit::Memory).collect();
    hits.extend(docs.into_iter().map(Hit::Doc));
    hits.truncate(MAX_INJECT);
    Ok(hits)
}

fn py_or_empty(v: Option<&Val>) -> R<String> {
    v.map_or(Ok(String::new()), crate::pyjson::py_str)
}

/// One prompt recall: its result for the shell, and one log line per
/// endpoint left out or asked.
pub struct Outcome {
    pub recall: Recall,
    pub notes: Vec<String>,
}

fn done(block: Option<String>) -> Outcome {
    Outcome {
        recall: Recall::Done(block),
        notes: Vec::new(),
    }
}

/// recall.py `main()` plus its exit-code mapping, over every endpoint.
/// Unavailable only when every endpoint asked failed or was late.
pub fn recall_main(input: &[u8], env: &Env) -> Outcome {
    let start = Instant::now();
    let Ok(text) = std::str::from_utf8(input) else {
        return done(None);
    };
    let Ok(hook) = loads(text) else {
        return done(None);
    };
    let Ok(hook) = obj(hook) else {
        return Outcome {
            recall: Recall::Unavailable,
            notes: Vec::new(),
        };
    };
    let prompt = match text_or_empty(hook.get("prompt")) {
        Ok(p) => p.to_string(),
        Err(_) => {
            return Outcome {
                recall: Recall::Unavailable,
                notes: Vec::new(),
            }
        }
    };
    let cwd = hook.get("cwd").and_then(Val::as_str).map(PathBuf::from);
    let (eps, mut notes) = endpoints::plan(&env.settings, cwd.as_deref());
    if eps.is_empty() || classify_prompt(&prompt) == Kind::Skip {
        return Outcome {
            recall: Recall::Done(None),
            notes,
        };
    }
    let now = localtime::now_micros();
    let answers = endpoints::fan_out(&eps, start, move |ep, limit| {
        let r = if ep.team {
            team_hits(&ep, limit, &prompt, now)
        } else {
            personal_hits(&ep, limit, &prompt, now)
        };
        r.map_err(|_| {
            let why = LAST_ERROR.with(|l| l.borrow_mut().take());
            format!(
                "unavailable ({})",
                why.unwrap_or_else(|| "bad answer".into())
            )
        })
    });
    let mut personal = Vec::new();
    let mut team = Vec::new();
    let mut any_ok = false;
    for (ep, a) in eps.iter().zip(answers) {
        match a {
            Answer::Done(hits, took) => {
                any_ok = true;
                notes.push(format!(
                    "recall {} ok in {} ms, {} candidates",
                    ep.label,
                    took.as_millis(),
                    hits.len()
                ));
                let labeled = hits.into_iter().map(|hit| Labeled {
                    label: ep.label.clone(),
                    hit,
                });
                if ep.team {
                    team.extend(labeled);
                } else {
                    personal.extend(labeled);
                }
            }
            Answer::Failed(why, took) => notes.push(format!(
                "recall {} {why} after {} ms, left out",
                ep.label,
                took.as_millis()
            )),
            Answer::Late => notes.push(format!(
                "recall {} no answer within its {} ms deadline, left out",
                ep.label,
                ep.deadline.as_millis()
            )),
        }
    }
    if !any_ok {
        return Outcome {
            recall: Recall::Unavailable,
            notes,
        };
    }
    let (p, t) = endpoints::slots(personal.len(), team.len());
    personal.truncate(p);
    personal.extend(team.into_iter().take(t));
    match render(&personal) {
        Ok(block) => Outcome {
            recall: Recall::Done(block),
            notes,
        },
        Err(_) => Outcome {
            recall: Recall::Unavailable,
            notes,
        },
    }
}

fn hook_output(block: &str) -> String {
    dumps(
        &Val::obj(vec![(
            "hookSpecificOutput",
            Val::obj(vec![
                ("hookEventName", Val::str("UserPromptSubmit")),
                ("additionalContext", Val::str(block)),
            ]),
        )]),
        true,
    )
}

/// capture-prompt.sh step 1. Returns stdout (with its newline) or nothing.
pub fn run_prompt(raw: &[u8], env: &Env) -> Option<String> {
    let input = shell_input(raw);
    let session = session_id(&input);
    if session.is_empty() {
        return None;
    }
    let session = claim_name(&session);
    let claim_dir = concat(&env.state_dir, "/recall");
    let _ = fs::create_dir_all(&claim_dir);
    let claim = concat(claim_dir.as_os_str(), &format!("/{session}"));
    let mut block = None;
    if fs::create_dir(&claim).is_ok() {
        let out = recall_main(&input, env);
        for note in &out.notes {
            shell_log(env, &format!("{note} (session {session})"));
        }
        match out.recall {
            Recall::Unavailable => {
                let _ = fs::remove_dir(&claim);
                shell_log(
                    env,
                    &format!("recall unavailable, claim released for session {session}"),
                );
            }
            Recall::Done(Some(b)) => {
                block = Some(hook_output(&b));
                shell_log(env, &format!("recall injected for session {session}"));
            }
            Recall::Done(None) => {
                shell_log(
                    env,
                    &format!("recall found nothing relevant for session {session}"),
                );
            }
        }
    }
    prune(&claim_dir);
    block.map(|b| format!("{b}\n"))
}

/// The hook's `cwd`, else this process's working folder.
fn hook_cwd(raw: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(raw)
        .ok()
        .and_then(|t| loads(t).ok())
        .and_then(|v| v.get("cwd").and_then(Val::as_str).map(PathBuf::from))
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::current_dir().ok())
}

/// session-start.sh: release this session's claim. Also start the index
/// command (detached, rate-limited) and, when the repo index has
/// been failing for a day, add one line of context for the agent; else `{}`.
pub fn run_session_start(raw: &[u8], env: &Env) -> String {
    let session = session_id(&shell_input(raw));
    if !session.is_empty() {
        let _ = fs::remove_dir(concat(
            &env.state_dir,
            &format!("/recall/{}", claim_name(&session)),
        ));
    }
    if let (Some(cmd), Some(dir)) = (&env.index_command, &env.index_state_dir) {
        crate::indexing::trigger(cmd, dir, std::time::SystemTime::now());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let index = if env.session_index {
        hook_cwd(raw).and_then(|cwd| {
            crate::indexing::repo_index_block(&cwd, crate::indexing::REPO_INDEX_MAX_BYTES)
        })
    } else {
        None
    };
    let status = env
        .index_status
        .as_deref()
        .and_then(|p| crate::indexing::status_line(p, now));
    let parts: Vec<String> = index.into_iter().chain(status).collect();
    match (!parts.is_empty()).then(|| parts.join("\n\n")) {
        Some(line) => format!(
            "{}\n",
            dumps(
                &Val::obj(vec![(
                    "hookSpecificOutput",
                    Val::obj(vec![
                        ("hookEventName", Val::str("SessionStart")),
                        ("additionalContext", Val::str(line)),
                    ]),
                )]),
                true,
            )
        ),
        None => "{}\n".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(dir: &std::path::Path) -> Env {
        Env {
            state_dir: dir.as_os_str().to_os_string(),
            log: dir.join("capture.log").into_os_string(),
            settings: Settings {
                url: Some("http://127.0.0.1:9/mcp".into()),
                ..Settings::default()
            },
            index_status: None,
            index_state_dir: None,
            index_command: None,
            session_index: false,
        }
    }

    #[test]
    fn session_id_follows_python_print() {
        assert_eq!(session_id(br#"{"session_id": "s-1\n\n"}"#), "s-1");
        assert_eq!(session_id(br#"{"session_id": 5}"#), "5");
        assert_eq!(session_id(br#"{"session_id": 1.5e20}"#), "1.5e+20");
        assert_eq!(session_id(br#"{"session_id": false}"#), "");
        assert_eq!(session_id(br#"["x"]"#), "");
        assert_eq!(session_id(b"not json"), "");
    }

    #[test]
    fn a_prompt_claim_stays_inside_the_claim_folder() {
        assert_eq!(claim_name("0f1e-2d_3c"), "0f1e-2d_3c");
        for bad in ["..", "../../victim", "a/b", "a\nb", &"x".repeat(129)] {
            let n = claim_name(bad);
            assert!(n.starts_with("h-") && n.len() == 34, "{bad:?} -> {n}");
        }
        let dir =
            std::env::temp_dir().join(format!("mem0ri4n-recall-escape-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("state")).unwrap();
        let e = env(&dir.join("state"));
        let hook = br#"{"prompt": "why does the csv parser crash", "session_id": "../escaped"}"#;
        run_prompt(hook, &e);
        assert!(!dir.join("escaped").exists());
        assert!(dir
            .join("state/recall")
            .join(claim_name("../escaped"))
            .is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_is_taken_once_and_released_by_session_start() {
        let dir =
            std::env::temp_dir().join(format!("mem0ri4n-recall-claim-{}", std::process::id()));
        let e = env(&dir);
        let hook =
            br#"{"prompt": "why does the csv parser crash on write", "session_id": "s-gate"}"#;
        // No key: recall evaluates to nothing and consumes the claim.
        assert_eq!(run_prompt(hook, &e), None);
        assert!(dir.join("recall/s-gate").is_dir());
        let log = fs::read_to_string(dir.join("capture.log")).unwrap();
        assert!(
            log.ends_with(" recall found nothing relevant for session s-gate\n"),
            "{log}"
        );
        assert_eq!(run_prompt(hook, &e), None);
        assert_eq!(
            fs::read_to_string(dir.join("capture.log"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(run_session_start(hook, &e), "{}\n");
        assert!(!dir.join("recall/s-gate").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn session_start_adds_the_index_line_only_when_the_index_lags() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-recall-ss-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut e = env(&dir);
        let status = dir.join("index-status.json");
        e.index_status = Some(status.clone());
        let hook = br#"{"session_id": "s-idx"}"#;
        assert_eq!(run_session_start(hook, &e), "{}\n", "no status file");
        fs::write(
            &status,
            r#"{"repos": [{"label": "me/notes", "status": "behind", "time": 9, "since": 1}]}"#,
        )
        .unwrap();
        let out = run_session_start(hook, &e);
        let v = loads(out.trim()).unwrap();
        let h = v.getv("hookSpecificOutput");
        assert_eq!(h.getv("hookEventName").as_str(), Some("SessionStart"));
        let ctx = h.getv("additionalContext").as_str().unwrap();
        assert!(ctx.contains("me/notes behind for"), "{ctx}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn session_start_adds_the_repo_index_unless_turned_off() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-recall-ri-{}", std::process::id()));
        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(repo.join("INDEX.md"), "# Workspace index\n").unwrap();
        let mut e = env(&dir);
        let hook = format!(
            r#"{{"session_id": "s-ri", "cwd": "{}"}}"#,
            repo.join("sub").display()
        );
        assert_eq!(run_session_start(hook.as_bytes(), &e), "{}\n", "off");
        e.session_index = true;
        let out = run_session_start(hook.as_bytes(), &e);
        let v = loads(out.trim()).unwrap();
        let ctx = v
            .getv("hookSpecificOutput")
            .getv("additionalContext")
            .as_str()
            .unwrap()
            .to_string();
        assert!(ctx.ends_with("# Workspace index"), "{ctx}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unreachable_server_releases_the_claim() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-recall-down-{}", std::process::id()));
        let mut e = env(&dir);
        e.settings.key = Some("test-key".into());
        let hook =
            br#"{"prompt": "why does the csv parser crash on write", "session_id": "s-down"}"#;
        assert_eq!(recall_main(hook, &e).recall, Recall::Unavailable);
        assert_eq!(run_prompt(hook, &e), None);
        assert!(!dir.join("recall/s-down").exists());
        let log = fs::read_to_string(dir.join("capture.log")).unwrap();
        assert!(log.contains("recall unavailable, claim released for session s-down"));
        // The errno differs per OS (111 on Linux, 61 on macOS); the text does not.
        assert!(
            log.contains("recall personal unavailable (URLError: <urlopen error [Errno ")
                && log.contains("Connection refused"),
            "{log}"
        );
        assert!(!log.contains("nothing relevant"), "{log}");
        let _ = fs::remove_dir_all(dir);
    }
}
