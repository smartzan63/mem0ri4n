//! `index-repos`: index every repo listed in one JSON config, one after the
//! other, each with its own lease. One failing repo does not stop the others.
//! Config format and the personal / team kinds: docs/indexing.md, "Many
//! repos" and "Keeping the index current".

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use crate::embedding::Embedder;
use crate::repo_index::{
    IndexConfig, IndexReport, IndexStore, PolicyRefused, RepoKind, SelfPolicy,
};

pub const DEFAULT_KEY_ENV: &str = "MEM0RI4N_INDEX_KEY";
/// Default ref of a team entry.
pub const DEFAULT_REF: &str = "origin/main";
/// Default ref of a personal entry.
pub const DEFAULT_PERSONAL_REF: &str = "HEAD";

/// What started a batch (`--trigger` or `MEM0RI4N_INDEX_TRIGGER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Trigger {
    Commit,
    Session,
    Idle,
    #[default]
    Manual,
}

impl Trigger {
    pub fn parse(s: &str) -> Option<Trigger> {
        match s {
            "commit" => Some(Trigger::Commit),
            "session" => Some(Trigger::Session),
            "idle" => Some(Trigger::Idle),
            "manual" => Some(Trigger::Manual),
            _ => None,
        }
    }

    /// A member machine's own activity: team entries are not its to write.
    fn is_member(self) -> bool {
        !matches!(self, Trigger::Manual)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoEntry {
    pub scope: String,
    pub name: String,
    pub path: PathBuf,
    /// `personal` or `team` (default); checked by `parse_config`.
    pub kind: Option<String>,
    /// The one machine that writes this team entry.
    #[serde(default)]
    pub writer: bool,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub key_env: Option<String>,
}

impl RepoEntry {
    /// `scope/name`, the form `--only` and the logs use.
    pub fn label(&self) -> String {
        format!("{}/{}", self.scope, self.name)
    }

    pub fn key_env(&self) -> &str {
        self.key_env.as_deref().unwrap_or(DEFAULT_KEY_ENV)
    }

    pub fn kind(&self) -> RepoKind {
        self.kind
            .as_deref()
            .and_then(RepoKind::parse)
            .unwrap_or_default()
    }

    pub fn remote_ref(&self) -> String {
        self.git_ref.clone().unwrap_or_else(|| {
            match self.kind() {
                RepoKind::Personal => DEFAULT_PERSONAL_REF,
                RepoKind::Team => DEFAULT_REF,
            }
            .to_string()
        })
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    repos: Vec<RepoEntry>,
}

fn is_shell_name(s: &str) -> bool {
    let mut b = s.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Parse and check a config. `file` names the source in every error: syntax
/// errors carry serde's line and column, entry errors the entry number
/// (from 1) and its name.
pub fn parse_config(file: &str, text: &str) -> Result<Vec<RepoEntry>> {
    let cfg: ConfigFile = serde_json::from_str(text).map_err(|e| anyhow::anyhow!("{file}: {e}"))?;
    if cfg.repos.is_empty() {
        bail!("{file}: \"repos\" lists no repo");
    }
    let mut seen: Vec<(String, String)> = Vec::new();
    for (i, e) in cfg.repos.iter().enumerate() {
        let at = format!("{file}: repos entry {} (name {:?})", i + 1, e.name);
        if !crate::domain::is_valid_scope(&e.scope) {
            bail!(
                "{at}: invalid scope {:?} (lowercase letters, digits, '-')",
                e.scope
            );
        }
        if !crate::repo_remote::valid_repo(&e.name) {
            bail!("{at}: invalid name (letters, digits, '.', '_', '-', at most 128)");
        }
        if !e.path.is_absolute() {
            bail!(
                "{at}: path '{}' must be absolute ('~' is not expanded)",
                e.path.display()
            );
        }
        if let Some(k) = &e.key_env {
            if !is_shell_name(k) {
                bail!("{at}: key_env {k:?} is not an env variable name");
            }
        }
        if let Some(k) = &e.kind {
            if RepoKind::parse(k).is_none() {
                bail!("{at}: kind {k:?} must be \"personal\" or \"team\"");
            }
        }
        if e.writer && e.kind() != RepoKind::Team {
            bail!("{at}: writer applies to team entries only");
        }
        if e.git_ref.as_deref().is_some_and(str::is_empty) {
            bail!("{at}: ref must not be empty");
        }
        if e.exclude.iter().any(|g| g.trim().is_empty()) {
            bail!("{at}: exclude holds an empty glob");
        }
        let id = (e.scope.clone(), e.name.clone());
        if seen.contains(&id) {
            bail!("{at}: name repeats in scope {:?}", e.scope);
        }
        seen.push(id);
    }
    Ok(cfg.repos)
}

pub fn load_config(path: &Path) -> Result<Vec<RepoEntry>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("cannot read config {}: {e}", path.display()))?;
    parse_config(&path.display().to_string(), &text)
}

/// The entries `--only` picks, in file order. A value is `name` or
/// `scope/name`; a bare name found in two scopes, or a value that matches
/// nothing, is an error. No values: every entry.
pub fn select(entries: &[RepoEntry], only: &[String]) -> Result<Vec<RepoEntry>> {
    if only.is_empty() {
        return Ok(entries.to_vec());
    }
    let mut keep = vec![false; entries.len()];
    for o in only {
        let hits: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| match o.split_once('/') {
                Some((s, n)) => e.scope == s && e.name == n,
                None => e.name == *o,
            })
            .map(|(i, _)| i)
            .collect();
        match hits.len() {
            0 => bail!("--only {o:?} matches no repo in the config"),
            1 => keep[hits[0]] = true,
            _ => {
                let names: Vec<String> = hits.iter().map(|&i| entries[i].label()).collect();
                bail!("--only {o:?} is ambiguous: {names:?}; use scope/name")
            }
        }
    }
    Ok(entries
        .iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(e, _)| e.clone())
        .collect())
}

/// Key variables a remote run of `entries` needs, first appearance first.
pub fn key_envs(entries: &[RepoEntry]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in entries {
        if !out.iter().any(|k| k == e.key_env()) {
            out.push(e.key_env().to_string());
        }
    }
    out
}

/// What every entry of one batch shares.
#[derive(Debug)]
pub struct BatchOptions {
    pub model: String,
    pub doc_prefix_chars: usize,
    /// The provider's document prefix text (config fingerprint).
    pub doc_prefix: String,
    /// What started the batch: member triggers skip team entries.
    pub trigger: Trigger,
    pub allow_rewind: bool,
    /// Remote runs read git at the entry's ref; local runs the working tree.
    pub remote: bool,
    /// `--check`: report `current` or `stale` per entry; no lease, no embed.
    pub check_only: bool,
    /// `Small { max_texts }` is ONE budget for the whole batch.
    pub policy: SelfPolicy,
    /// `MEM0RI4N_INDEX_SELF_MAX_LOAD` of a local batch; None for remote.
    pub max_load: Option<f64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct EntryReport {
    pub scope: String,
    pub name: String,
    /// ok | partial | lease-held | load | behind | refused | failed |
    /// not-default-branch | team-skipped; with `--check`: current | stale |
    /// catching-up | blocked | failed | not-default-branch | team-skipped.
    /// `catching-up` is a stale slot whose last run was partial. Keep `scope`, `name`, `status`
    /// the first three fields: index-client.sh reads them from the JSON.
    pub status: String,
    /// Why an entry did not run: the blocked, skipped or not-default-branch
    /// reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub error: Option<String>,
    pub report: Option<IndexReport>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BatchReport {
    pub repos: Vec<EntryReport>,
    pub ok: usize,
    pub skipped: usize,
    /// Entries that did not index: `failed` plus `refused`.
    pub failed: usize,
}

impl BatchReport {
    /// 0: no entry failed. 1: every entry failed. 3: some failed, some not.
    pub fn exit_code(&self) -> i32 {
        match self.failed {
            0 => 0,
            n if n == self.repos.len() => 1,
            _ => 3,
        }
    }

    /// `--check`: 0 when some entry is stale (run it), else 4 when
    /// every entry is current, not on its default branch or team-skipped
    /// (nothing to do), else 5: something is blocked or failed and nothing
    /// is stale, so starting an embedder would only fail again.
    pub fn check_exit_code(&self) -> i32 {
        if self.repos.iter().any(|r| is_stale_status(&r.status)) {
            0
        } else if self.repos.iter().all(|r| is_idle_status(&r.status)) {
            4
        } else {
            5
        }
    }
}

/// `--check` statuses that mean "a run has work to do".
pub fn is_stale_status(s: &str) -> bool {
    matches!(s, "stale" | "catching-up")
}

/// Statuses that mean "nothing to do and nothing wrong".
fn is_idle_status(s: &str) -> bool {
    matches!(s, "current" | "not-default-branch" | "team-skipped")
}

/// Whether this entry runs under `trigger` at all, and if not, the status
/// and reason it reports instead.
fn gate(e: &RepoEntry, opts: &BatchOptions) -> Option<(&'static str, String)> {
    match e.kind() {
        RepoKind::Team if opts.trigger.is_member() && !e.writer => Some((
            "team-skipped",
            format!(
                "team entry on a {:?} trigger; only the writer machine or a manual run indexes it",
                opts.trigger
            )
            .to_lowercase(),
        )),
        RepoKind::Personal => {
            let reads_head = !opts.remote || e.remote_ref() == DEFAULT_PERSONAL_REF;
            if !reads_head || !crate::repo_index::is_git_repo(&e.path) {
                return None;
            }
            crate::repo_index::check_default_branch(&e.path)
                .err()
                .map(|why| ("not-default-branch", why))
        }
        RepoKind::Team => None,
    }
}

/// Index `entries` in order. `open` gives the store for one entry; an error
/// there (a missing key, say) fails that entry only.
pub async fn run_batch<'a>(
    entries: &[RepoEntry],
    embedder: &Embedder,
    opts: &BatchOptions,
    open: impl Fn(&RepoEntry) -> Result<Box<dyn IndexStore + 'a>>,
) -> BatchReport {
    let mut remaining = match opts.policy {
        SelfPolicy::Small { max_texts } => Some(max_texts),
        _ => None,
    };
    let mut repos = Vec::with_capacity(entries.len());
    for e in entries {
        if let Some((status, why)) = gate(e, opts) {
            tracing::info!(repo = %e.label(), kind = e.kind().as_str(), trigger = ?opts.trigger, writer = e.writer, %status, reason = %why, "batch entry not run");
            repos.push(EntryReport {
                scope: e.scope.clone(),
                name: e.name.clone(),
                status: status.to_string(),
                reason: Some(why),
                error: None,
                report: None,
            });
            continue;
        }
        let cfg = IndexConfig {
            repo_path: e.path.clone(),
            scope: e.scope.clone(),
            name: e.name.clone(),
            model: opts.model.clone(),
            doc_prefix_chars: opts.doc_prefix_chars,
            excludes: e.exclude.clone(),
            allow_rewind: opts.allow_rewind,
            policy: match remaining {
                Some(left) => SelfPolicy::Small { max_texts: left },
                None => opts.policy.clone(),
            },
            git_ref: opts.remote.then(|| e.remote_ref()),
            doc_prefix: opts.doc_prefix.clone(),
            kind: e.kind(),
            max_load: opts.max_load,
        };
        tracing::info!(repo = %e.label(), path = %e.path.display(), kind = e.kind().as_str(), trigger = ?opts.trigger, policy = ?cfg.policy, git_ref = ?cfg.git_ref, "batch entry start");
        let result = match open(e) {
            Ok(st) if opts.check_only => crate::repo_index::check_with(&*st, &cfg).await,
            Ok(st) => crate::repo_index::index_with(&*st, embedder, &cfg).await,
            Err(err) => Err(err),
        };
        let (status, error, report) = match result {
            Ok(r) => {
                if let Some(left) = remaining.as_mut() {
                    *left = left.saturating_sub(r.embedded);
                }
                let status = match (&r.skip_kind, opts.check_only) {
                    (Some(k), _) => k.clone(),
                    (None, true) => r.mode.clone(),
                    (None, false) if r.mode == "partial" => r.mode.clone(),
                    (None, false) => "ok".to_string(),
                };
                (status, None, Some(r))
            }
            Err(err) => {
                let status = if err.downcast_ref::<PolicyRefused>().is_some() {
                    "refused"
                } else {
                    "failed"
                };
                (status.to_string(), Some(format!("{err:#}")), None)
            }
        };
        if let Some(msg) = &error {
            tracing::error!(repo = %e.label(), %status, error = %msg, "batch entry did not index");
        } else {
            tracing::info!(repo = %e.label(), %status, remaining_budget = ?remaining, "batch entry done");
        }
        let reason = report.as_ref().and_then(|r| {
            r.skipped.clone().or_else(|| match r.mode.as_str() {
                "partial" => Some(format!(
                    "partial: {} texts embedded, {} pending, {} files deferred; marker kept at {}",
                    r.embedded,
                    r.pending_after.unwrap_or(0),
                    r.files_deferred.unwrap_or(0),
                    r.base.as_deref().unwrap_or("none")
                )),
                "catching-up" => r.progress.as_ref().map(|p| {
                    format!(
                        "catching-up {}/{}: texts embedded since the marker / still pending",
                        p.done,
                        p.pending.map_or_else(|| "?".to_string(), |n| n.to_string())
                    )
                }),
                _ => None,
            })
        });
        repos.push(EntryReport {
            scope: e.scope.clone(),
            name: e.name.clone(),
            status,
            reason,
            error,
            report,
        });
    }
    let count = |f: &dyn Fn(&str) -> bool| repos.iter().filter(|r| f(&r.status)).count();
    let ok = count(&|s| matches!(s, "ok" | "partial" | "current" | "stale" | "catching-up"));
    let skipped = count(&|s| {
        matches!(
            s,
            "lease-held" | "load" | "behind" | "blocked" | "not-default-branch" | "team-skipped"
        )
    });
    let failed = count(&|s| s == "failed" || s == "refused");
    tracing::info!(repos = ?repos.iter().map(|r| format!("{}/{}={}", r.scope, r.name, r.status)).collect::<Vec<_>>(), ok, skipped, failed, "batch done");
    BatchReport {
        repos,
        ok,
        skipped,
        failed,
    }
}

// The status file records what the last background run saw, per entry, so
// `mem0ri4n-recall session-start` can tell the agent without a network call.

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StatusEntry {
    pub label: String,
    pub status: String,
    #[serde(default)]
    pub head: Option<String>,
    /// The commit the store holds after this run, when known.
    #[serde(default)]
    pub stored: Option<String>,
    /// Unix seconds of this record.
    pub time: u64,
    /// Unix seconds the entry was last fine (ok, current, not-default-branch,
    /// team-skipped), or first recorded. The session-start line compares it.
    pub since: u64,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct StatusFile {
    pub repos: Vec<StatusEntry>,
}

/// Statuses the session-start line reports once they last long enough.
pub fn is_bad_status(s: &str) -> bool {
    matches!(s, "blocked" | "behind" | "failed" | "refused")
}

/// Merge one batch into the previous status file (`old`, possibly empty or
/// unreadable). Entries the batch did not touch stay. A good status resets
/// `since`; a `stale` from `--check` never replaces a bad status, so the
/// check before each run cannot hide a failure that keeps coming back.
pub fn merge_status(old: &str, report: &BatchReport, now: u64) -> StatusFile {
    let mut file: StatusFile = serde_json::from_str(old).unwrap_or_default();
    for r in &report.repos {
        let label = format!("{}/{}", r.scope, r.name);
        let head = r
            .report
            .as_ref()
            .map(|x| x.head.clone())
            .filter(|h| !h.is_empty());
        let stored = match r.status.as_str() {
            "ok" | "current" => head.clone(),
            _ => r.report.as_ref().and_then(|x| x.base.clone()),
        };
        let reason = r.error.clone().or_else(|| r.reason.clone());
        let good = is_idle_status(&r.status) || r.status == "ok";
        match file.repos.iter_mut().find(|e| e.label == label) {
            Some(prev) if is_stale_status(&r.status) && is_bad_status(&prev.status) => {
                prev.time = now;
            }
            Some(prev) => {
                prev.status.clone_from(&r.status);
                prev.head = head;
                prev.stored = stored;
                prev.time = now;
                prev.reason = reason;
                if good {
                    prev.since = now;
                }
            }
            None => file.repos.push(StatusEntry {
                label,
                status: r.status.clone(),
                head,
                stored,
                time: now,
                since: now,
                reason,
            }),
        }
    }
    file
}

/// Merge `report` into the status file at `path` (tmp file, then rename).
pub fn write_status(path: &Path, report: &BatchReport) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let file = merge_status(&old, report, now);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(&file)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_index::test_support::{git_repo, recording};
    use crate::repo_index::{LocalStore, EMBED_BUDGET_CHARS};
    use crate::storage::{LeaseOp, LeaseOutcome, Store};

    fn entry(scope: &str, name: &str, path: &Path) -> RepoEntry {
        RepoEntry {
            scope: scope.into(),
            name: name.into(),
            path: path.to_path_buf(),
            kind: None,
            writer: false,
            git_ref: None,
            exclude: Vec::new(),
            key_env: None,
        }
    }

    fn opts(policy: SelfPolicy) -> BatchOptions {
        BatchOptions {
            check_only: false,
            model: "test-model".into(),
            doc_prefix_chars: "search_document: ".len(),
            doc_prefix: "search_document: ".into(),
            trigger: Trigger::Manual,
            allow_rewind: false,
            remote: false,
            policy,
            max_load: None,
        }
    }

    fn body(word: &str) -> String {
        format!("# {word}\n\n{}\n", format!("{word} notes ").repeat(40))
    }

    #[test]
    fn parses_a_valid_config_with_defaults() {
        let text = r#"{ "repos": [
          { "scope": "team", "name": "handbook", "path": "/src/handbook",
            "ref": "origin/dev", "exclude": ["INDEX.md", "archive/**"] },
          { "scope": "me", "name": "notes", "path": "/src/notes",
            "key_env": "MEM0RI4N_INDEX_KEY_ME" } ] }"#;
        let e = parse_config("repos.json", text).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].git_ref.as_deref(), Some("origin/dev"));
        assert_eq!(e[0].exclude, ["INDEX.md", "archive/**"]);
        assert_eq!(e[0].key_env(), DEFAULT_KEY_ENV);
        assert_eq!(e[1].key_env(), "MEM0RI4N_INDEX_KEY_ME");
        assert_eq!(
            key_envs(&e),
            [DEFAULT_KEY_ENV, "MEM0RI4N_INDEX_KEY_ME"].map(String::from)
        );
    }

    #[test]
    fn config_errors_name_the_file_and_the_entry() {
        let err = |text: &str| format!("{:#}", parse_config("cfg/repos.json", text).unwrap_err());

        let e = err("{ \"repos\": [\n  { \"scope\": \"me\", }\n] }");
        assert!(
            e.starts_with("cfg/repos.json: ") && e.contains("line 2"),
            "{e}"
        );
        let e = err(r#"{"repos": [{"scope": "me", "path": "/a"}]}"#);
        assert!(e.contains("missing field `name`"), "{e}");
        let e = err(r#"{"repos": [{"scope": "me", "name": "a", "path": "/a", "tenant": "x"}]}"#);
        assert!(e.contains("unknown field `tenant`"), "{e}");
        let e = err(r#"{"repos": [], "prune": true}"#);
        assert!(e.contains("unknown field `prune`"), "{e}");
        let e = err(r#"{"repos": []}"#);
        assert!(e.contains("lists no repo"), "{e}");

        let entries = |rows: &str| format!(r#"{{"repos": [{rows}]}}"#);
        let e = err(&entries(
            r#"{"scope": "me", "name": "a", "path": "/a"}, {"scope": "me", "name": "a", "path": "/b"}"#,
        ));
        assert!(
            e.contains("repos entry 2 (name \"a\")") && e.contains("repeats in scope"),
            "{e}"
        );
        // The same name in two scopes is fine.
        parse_config(
            "f",
            &entries(
                r#"{"scope": "me", "name": "a", "path": "/a"}, {"scope": "team", "name": "a", "path": "/b"}"#,
            ),
        )
        .unwrap();
        let e = err(&entries(r#"{"scope": "Team", "name": "a", "path": "/a"}"#));
        assert!(e.contains("entry 1") && e.contains("invalid scope"), "{e}");
        let e = err(&entries(
            r#"{"scope": "me", "name": "my notes", "path": "/a"}"#,
        ));
        assert!(e.contains("invalid name"), "{e}");
        let e = err(&entries(r#"{"scope": "me", "name": "a", "path": "~/a"}"#));
        assert!(e.contains("must be absolute"), "{e}");
        let e = err(&entries(
            r#"{"scope": "me", "name": "a", "path": "/a", "key_env": "KEY-ME"}"#,
        ));
        assert!(e.contains("key_env"), "{e}");
    }

    #[test]
    fn only_picks_by_name_or_scope_and_name() {
        let p = Path::new("/r");
        let all = vec![
            entry("me", "a", p),
            entry("team", "a", p),
            entry("me", "b", p),
        ];
        let labels = |v: Vec<RepoEntry>| v.iter().map(RepoEntry::label).collect::<Vec<_>>();
        assert_eq!(labels(select(&all, &[]).unwrap()).len(), 3);
        assert_eq!(labels(select(&all, &["b".into()]).unwrap()), ["me/b"]);
        assert_eq!(
            labels(select(&all, &["b".into(), "team/a".into()]).unwrap()),
            ["team/a", "me/b"]
        );
        let e = select(&all, &["a".into()]).unwrap_err().to_string();
        assert!(e.contains("ambiguous"), "{e}");
        let e = select(&all, &["c".into()]).unwrap_err().to_string();
        assert!(e.contains("matches no repo"), "{e}");
    }

    #[tokio::test]
    async fn one_failing_repo_leaves_the_others_indexed() {
        let a = git_repo("batch-a", &[("a.md", &body("alpha"))]);
        let b = git_repo("batch-b", &[("b.md", &body("beta"))]);
        let missing = std::env::temp_dir().join(format!("mem0ri4n-none-{}", uuid::Uuid::new_v4()));
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        let entries = vec![
            entry("team", "alpha", &a),
            entry("team", "gone", &missing),
            entry("team", "beta", &b),
        ];
        let open = |e: &RepoEntry| -> Result<Box<dyn IndexStore + '_>> {
            Ok(Box::new(LocalStore::new(&store, &e.scope, &e.name)))
        };
        let r = run_batch(&entries, &embedder, &opts(SelfPolicy::All), open).await;
        let st: Vec<&str> = r.repos.iter().map(|x| x.status.as_str()).collect();
        assert_eq!(st, ["ok", "failed", "ok"], "{r:?}");
        assert!(
            r.repos[1].error.as_deref().unwrap().contains("git"),
            "{r:?}"
        );
        assert_eq!((r.ok, r.skipped, r.failed, r.exit_code()), (2, 0, 1, 3));
        let repos: Vec<String> = store
            .repo_all()
            .unwrap()
            .into_iter()
            .map(|row| format!("{}/{}", row.scope, row.repo))
            .collect();
        assert!(
            repos.contains(&"team/alpha".to_string()) && repos.contains(&"team/beta".to_string())
        );
        // The failed entry released its lease: a rerun can take it.
        assert!(matches!(
            store
                .repo_lease("team", "gone", "someone", LeaseOp::Acquire)
                .unwrap(),
            LeaseOutcome::Held(_)
        ));

        // A store that cannot be opened fails that entry only; all failed is 1.
        let r = run_batch(&entries[..1], &embedder, &opts(SelfPolicy::All), |_| {
            Err(anyhow::anyhow!(
                "--remote needs the key in env MEM0RI4N_INDEX_KEY"
            ))
        })
        .await;
        assert_eq!((r.repos[0].status.as_str(), r.exit_code()), ("failed", 1));
    }

    /// A run that fails after some file writes, before its marker: the rows
    /// it committed must reach vector search (the cache key moves with the
    /// write itself, not only with the end-of-run marker).
    #[test]
    fn committed_rows_reach_the_vector_cache_without_a_marker() {
        use crate::storage::RepoRow;
        let store = Store::open(":memory:").unwrap();
        let scopes = vec!["me".to_string()];
        assert!(store.repo_embeddings(&scopes).unwrap().is_empty());
        store.repo_lease("me", "r", "h", LeaseOp::Acquire).unwrap();
        let mut v = vec![0.0f32; crate::embedding::EMBEDDING_DIM];
        v[0] = 1.0;
        let row = RepoRow {
            section_key: "k".into(),
            heading_path: "A".into(),
            kind: "section".into(),
            start_line: 1,
            end_line: 2,
            content: "alpha".into(),
            content_hash: "h1".into(),
            embedding: Some(v),
            model: "test-model".into(),
        };
        store
            .repo_write_file("me", "r", "h", "a.md", &[row])
            .unwrap();
        assert_eq!(store.repo_embeddings(&scopes).unwrap().len(), 1);
        store.repo_write_file("me", "r", "h", "a.md", &[]).unwrap();
        assert!(store.repo_embeddings(&scopes).unwrap().is_empty());
    }

    #[tokio::test]
    async fn held_lease_is_reported_and_is_not_a_failure() {
        let a = git_repo("batch-lease", &[("a.md", &body("gamma"))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        store
            .repo_lease("me", "gamma", "remote-xyz", LeaseOp::Acquire)
            .unwrap();
        let entries = vec![entry("me", "gamma", &a)];
        let open = |e: &RepoEntry| -> Result<Box<dyn IndexStore + '_>> {
            Ok(Box::new(LocalStore::new(&store, &e.scope, &e.name)))
        };
        let r = run_batch(&entries, &embedder, &opts(SelfPolicy::All), open).await;
        assert_eq!(r.repos[0].status, "lease-held", "{r:?}");
        assert_eq!((r.ok, r.skipped, r.failed, r.exit_code()), (0, 1, 0, 0));
    }

    #[tokio::test]
    async fn check_reports_stale_then_current_and_embeds_nothing() {
        let a = git_repo("batch-check", &[("a.md", &body("delta"))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let entries = vec![entry("me", "delta", &a)];
        let open = |e: &RepoEntry| -> Result<Box<dyn IndexStore + '_>> {
            Ok(Box::new(LocalStore::new(&store, &e.scope, &e.name)))
        };
        let mut check = opts(SelfPolicy::All);
        check.check_only = true;
        let r = run_batch(&entries, &embedder, &check, open).await;
        assert_eq!(r.repos[0].status, "stale", "never indexed: {r:?}");
        assert!(texts.lock().unwrap().is_empty(), "a check embeds nothing");
        let got = store
            .repo_lease("me", "delta", "other", LeaseOp::Acquire)
            .unwrap();
        assert!(
            !matches!(got, LeaseOutcome::Busy(_)),
            "a check takes no lease: {got:?}"
        );
        store
            .repo_lease("me", "delta", "other", LeaseOp::Release)
            .unwrap();

        run_batch(&entries, &embedder, &opts(SelfPolicy::All), open).await;
        let r = run_batch(&entries, &embedder, &check, open).await;
        assert_eq!(r.repos[0].status, "current", "{r:?}");

        // A dirty markdown file makes a working-tree source stale again;
        // a dirty non-markdown file does not.
        std::fs::write(a.join("tool.sh"), "echo changed").unwrap();
        crate::repo_index::test_support::git_in(&a, &["add", "tool.sh"]);
        crate::repo_index::test_support::git_in(&a, &["commit", "-q", "-m", "tool"]);
        run_batch(&entries, &embedder, &opts(SelfPolicy::All), open).await;
        std::fs::write(a.join("tool.sh"), "echo dirty").unwrap();
        let r = run_batch(&entries, &embedder, &check, open).await;
        assert_eq!(r.repos[0].status, "current", "{r:?}");
        std::fs::write(a.join("a.md"), body("epsilon")).unwrap();
        let r = run_batch(&entries, &embedder, &check, open).await;
        assert_eq!(r.repos[0].status, "stale", "{r:?}");
    }

    #[test]
    fn kind_defaults_to_team_and_bad_values_name_the_entry() {
        let text = r#"{ "repos": [
          { "scope": "me", "name": "notes", "path": "/n", "kind": "personal" },
          { "scope": "team", "name": "docs", "path": "/d" },
          { "scope": "team", "name": "pub", "path": "/p", "kind": "team", "writer": true } ] }"#;
        let e = parse_config("repos.json", text).unwrap();
        assert_eq!(e[0].kind(), RepoKind::Personal);
        assert_eq!(e[0].remote_ref(), "HEAD");
        assert_eq!(e[1].kind(), RepoKind::Team);
        assert_eq!(e[1].remote_ref(), "origin/main");
        assert!(e[2].writer);
        let mut explicit = e[0].clone();
        explicit.git_ref = Some("origin/dev".into());
        assert_eq!(explicit.remote_ref(), "origin/dev", "an explicit ref wins");

        let err = |text: &str| format!("{:#}", parse_config("cfg/repos.json", text).unwrap_err());
        let e = err(r#"{"repos": [{"scope": "me", "name": "a", "path": "/a", "kind": "shared"}]}"#);
        assert!(
            e.starts_with("cfg/repos.json: repos entry 1 (name \"a\")") && e.contains("kind"),
            "{e}"
        );
        let e = err(
            r#"{"repos": [{"scope": "me", "name": "a", "path": "/a", "kind": "personal", "writer": true}]}"#,
        );
        assert!(e.contains("writer applies to team entries"), "{e}");
    }

    fn open_local<'s>(store: &'s Store) -> impl Fn(&RepoEntry) -> Result<Box<dyn IndexStore + 's>> {
        move |e: &RepoEntry| -> Result<Box<dyn IndexStore + 's>> {
            Ok(Box::new(LocalStore::new(store, &e.scope, &e.name)))
        }
    }

    #[tokio::test]
    async fn member_triggers_skip_team_entries_unless_this_machine_writes_them() {
        let a = git_repo("trig-a", &[("a.md", &body("theta"))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let team = entry("team", "docs", &a);
        let mut writer = entry("team", "pub", &a);
        writer.writer = true;
        let entries = vec![team, writer];
        for trigger in [Trigger::Commit, Trigger::Session, Trigger::Idle] {
            let mut o = opts(SelfPolicy::All);
            o.trigger = trigger;
            o.check_only = true;
            let r = run_batch(&entries, &embedder, &o, open_local(&store)).await;
            let st: Vec<&str> = r.repos.iter().map(|x| x.status.as_str()).collect();
            assert_eq!(st, ["team-skipped", "stale"], "{trigger:?}: {r:?}");
        }
        let mut o = opts(SelfPolicy::All);
        o.trigger = Trigger::Commit;
        let r = run_batch(&entries, &embedder, &o, open_local(&store)).await;
        let st: Vec<&str> = r.repos.iter().map(|x| x.status.as_str()).collect();
        assert_eq!(st, ["team-skipped", "ok"], "{r:?}");
        assert!(store.repo_hashes("team", "docs").unwrap().is_empty());
        assert_eq!((r.skipped, r.failed, r.exit_code()), (1, 0, 0));
        // A manual run indexes every entry.
        texts.lock().unwrap().clear();
        let r = run_batch(
            &entries,
            &embedder,
            &opts(SelfPolicy::All),
            open_local(&store),
        )
        .await;
        assert_eq!(r.repos[0].status, "ok", "{r:?}");
        assert!(!store.repo_hashes("team", "docs").unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_personal_entry_off_its_default_branch_does_nothing() {
        let a = git_repo("pers", &[("a.md", &body("iota"))]);
        crate::repo_index::test_support::git_in(&a, &["branch", "-M", "main"]);
        crate::repo_index::test_support::git_in(&a, &["checkout", "-q", "-b", "draft"]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut e = entry("me", "notes", &a);
        e.kind = Some("personal".into());
        let entries = vec![e];
        let mut check = opts(SelfPolicy::All);
        check.check_only = true;
        let r = run_batch(&entries, &embedder, &check, open_local(&store)).await;
        assert_eq!(r.repos[0].status, "not-default-branch", "{r:?}");
        assert!(
            r.repos[0].reason.as_deref().unwrap().contains("draft"),
            "{r:?}"
        );
        assert_eq!(r.check_exit_code(), 4, "nothing to do");
        let r = run_batch(
            &entries,
            &embedder,
            &opts(SelfPolicy::All),
            open_local(&store),
        )
        .await;
        assert_eq!(
            (r.repos[0].status.as_str(), r.exit_code()),
            ("not-default-branch", 0)
        );
        assert!(texts.lock().unwrap().is_empty());
        assert!(store.repo_hashes("me", "notes").unwrap().is_empty());
        // Back on the default branch it indexes, on a member trigger too.
        crate::repo_index::test_support::git_in(&a, &["checkout", "-q", "main"]);
        let mut o = opts(SelfPolicy::All);
        o.trigger = Trigger::Commit;
        let r = run_batch(&entries, &embedder, &o, open_local(&store)).await;
        assert_eq!(r.repos[0].status, "ok", "{r:?}");
    }

    #[tokio::test]
    async fn a_personal_entry_at_a_missing_path_fails_instead_of_idling() {
        let missing = std::env::temp_dir().join(format!("mem0ri4n-none-{}", uuid::Uuid::new_v4()));
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        let mut e = entry("me", "gone", &missing);
        e.kind = Some("personal".into());
        let mut check = opts(SelfPolicy::All);
        check.check_only = true;
        let r = run_batch(&[e], &embedder, &check, open_local(&store)).await;
        assert_eq!(r.repos[0].status, "failed", "{r:?}");
        assert_eq!(r.check_exit_code(), 5);
    }

    #[tokio::test]
    async fn check_exit_codes_tell_stale_from_nothing_to_do_from_blocked() {
        let a = git_repo("exit-a", &[("a.md", &body("kappa"))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        let good = entry("me", "a", &a);
        let missing = std::env::temp_dir().join(format!("mem0ri4n-none-{}", uuid::Uuid::new_v4()));
        let broken = entry("me", "gone", &missing);
        let mut check = opts(SelfPolicy::All);
        check.check_only = true;
        let one = |e: &RepoEntry| vec![e.clone()];

        let r = run_batch(&one(&good), &embedder, &check, open_local(&store)).await;
        assert_eq!(r.check_exit_code(), 0, "stale: {r:?}");
        let both = vec![good.clone(), broken.clone()];
        let r = run_batch(&both, &embedder, &check, open_local(&store)).await;
        assert_eq!(r.check_exit_code(), 0, "stale wins over failed: {r:?}");

        run_batch(
            &one(&good),
            &embedder,
            &opts(SelfPolicy::All),
            open_local(&store),
        )
        .await;
        let r = run_batch(&one(&good), &embedder, &check, open_local(&store)).await;
        assert_eq!(r.check_exit_code(), 4, "current: {r:?}");
        let r = run_batch(&both, &embedder, &check, open_local(&store)).await;
        assert_eq!(r.check_exit_code(), 5, "failed, nothing stale: {r:?}");
        // An unreachable store (here: one that cannot be opened) is 5 too.
        let r = run_batch(&one(&good), &embedder, &check, |_| {
            Err(anyhow::anyhow!("connection refused"))
        })
        .await;
        assert_eq!(
            (r.repos[0].status.as_str(), r.check_exit_code()),
            ("failed", 5)
        );

        // Blocked: the store holds a commit this clone does not have.
        let b = git_repo("exit-b", &[("b.md", &body("lambda"))]);
        let mut moved = good.clone();
        moved.path = b;
        let r = run_batch(&one(&moved), &embedder, &check, open_local(&store)).await;
        assert_eq!(r.repos[0].status, "blocked", "{r:?}");
        assert!(r.repos[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("does not have"));
        assert_eq!(r.check_exit_code(), 5);
    }

    fn entry_report(label: &str, status: &str, error: Option<&str>) -> EntryReport {
        let (scope, name) = label.split_once('/').unwrap();
        EntryReport {
            scope: scope.into(),
            name: name.into(),
            status: status.into(),
            reason: None,
            error: error.map(String::from),
            report: Some(IndexReport {
                head: "h2".into(),
                base: Some("h1".into()),
                ..Default::default()
            }),
        }
    }

    fn batch(rows: Vec<EntryReport>) -> BatchReport {
        BatchReport {
            repos: rows,
            ok: 0,
            skipped: 0,
            failed: 0,
        }
    }

    #[test]
    fn status_file_keeps_the_last_good_time_across_check_and_run() {
        let ok = batch(vec![entry_report("me/a", "ok", None)]);
        let f = merge_status("", &ok, 100);
        assert_eq!(f.repos[0].since, 100);
        assert_eq!(f.repos[0].stored.as_deref(), Some("h2"));
        let old = serde_json::to_string(&f).unwrap();
        let failed = batch(vec![entry_report(
            "me/a",
            "failed",
            Some("upload: connection refused"),
        )]);
        let f = merge_status(&old, &failed, 200);
        assert_eq!(
            (f.repos[0].status.as_str(), f.repos[0].since),
            ("failed", 100)
        );
        assert_eq!(
            f.repos[0].reason.as_deref(),
            Some("upload: connection refused")
        );
        assert_eq!(f.repos[0].stored.as_deref(), Some("h1"));
        // The next trigger's check says stale: the failure stays visible.
        let old = serde_json::to_string(&f).unwrap();
        let f = merge_status(&old, &batch(vec![entry_report("me/a", "stale", None)]), 300);
        assert_eq!(
            (
                f.repos[0].status.as_str(),
                f.repos[0].since,
                f.repos[0].time
            ),
            ("failed", 100, 300)
        );
        // Another entry is added; the first one stays as it was.
        let old = serde_json::to_string(&f).unwrap();
        let f = merge_status(
            &old,
            &batch(vec![entry_report("me/b", "blocked", None)]),
            400,
        );
        assert_eq!(f.repos.len(), 2);
        assert_eq!(
            (f.repos[1].status.as_str(), f.repos[1].since),
            ("blocked", 400)
        );
        // A good status resets the clock; an unreadable file starts fresh.
        let old = serde_json::to_string(&f).unwrap();
        let f = merge_status(
            &old,
            &batch(vec![entry_report("me/a", "current", None)]),
            500,
        );
        assert_eq!(
            (f.repos[0].status.as_str(), f.repos[0].since),
            ("current", 500)
        );
        assert_eq!(merge_status("{not json", &ok, 1).repos.len(), 1);
    }

    #[test]
    fn write_status_replaces_the_file_whole() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-status-{}", uuid::Uuid::new_v4()));
        let path = dir.join("state/index-status.json");
        write_status(&path, &batch(vec![entry_report("me/a", "ok", None)])).unwrap();
        write_status(
            &path,
            &batch(vec![entry_report("me/b", "failed", Some("x"))]),
        )
        .unwrap();
        let f: StatusFile = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let labels: Vec<&str> = f.repos.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["me/a", "me/b"]);
        let leftovers = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(leftovers, 1, "no tmp file left behind");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn small_budget_is_shared_by_the_whole_batch() {
        // Each repo needs 1 text (one section; no description, no file row).
        let a = git_repo("budget-a", &[("a.md", &body("delta"))]);
        let b = git_repo("budget-b", &[("b.md", &body("epsilon"))]);
        let c = git_repo("budget-c", &[("c.md", &body("zeta"))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let entries = vec![
            entry("me", "a", &a),
            entry("me", "b", &b),
            entry("me", "c", &c),
        ];
        let open = |e: &RepoEntry| -> Result<Box<dyn IndexStore + '_>> {
            Ok(Box::new(LocalStore::new(&store, &e.scope, &e.name)))
        };
        let small = opts(SelfPolicy::Small { max_texts: 2 });
        let r = run_batch(&entries, &embedder, &small, open).await;
        let st: Vec<&str> = r.repos.iter().map(|x| x.status.as_str()).collect();
        // The spent budget defers c: no text, no marker, not a failure.
        assert_eq!(st, ["ok", "ok", "partial"], "{r:?}");
        assert!(
            r.repos[2].reason.as_deref().unwrap().contains("1 pending"),
            "{r:?}"
        );
        assert_eq!(texts.lock().unwrap().len(), 2);
        assert!(store.repo_hashes("me", "c").unwrap().is_empty());
        assert!(store.repo_state("me", "c").unwrap().0.is_none());
        assert_eq!(r.exit_code(), 0);

        // The check reads c as catching-up, and that is stale work (exit 0).
        let mut check = opts(SelfPolicy::Small { max_texts: 2 });
        check.check_only = true;
        let r = run_batch(&entries, &embedder, &check, open).await;
        let st: Vec<&str> = r.repos.iter().map(|x| x.status.as_str()).collect();
        assert_eq!(st, ["current", "current", "catching-up"], "{r:?}");
        assert!(
            r.repos[2]
                .reason
                .as_deref()
                .unwrap()
                .contains("catching-up 0/1"),
            "{r:?}"
        );
        assert_eq!(r.check_exit_code(), 0);

        // The next batch: a and b embed nothing, so c gets the budget.
        let r = run_batch(&entries, &embedder, &small, open).await;
        let st: Vec<&str> = r.repos.iter().map(|x| x.status.as_str()).collect();
        assert_eq!(st, ["ok", "ok", "ok"], "{r:?}");
        assert_eq!(texts.lock().unwrap().len(), 3);
        let r = run_batch(&entries, &embedder, &check, open).await;
        assert_eq!(r.check_exit_code(), 4, "{r:?}");
    }
}
