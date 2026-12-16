//! `okf-check`: typed glossary relations (W3C SKOS) written as markdown field
//! lists, checked against the SKOS integrity rules, with every relation's
//! evidence checked by fragment hash. Behaviour: docs/glossary.md.
//!
//! - Markdown is the only store. The check derives the graph on each run and
//!   writes nothing, except `--stamp`, which fills empty hash cells only.
//! - A changed source is never re-hashed silently: the relation turns stale
//!   until someone reviews it.
//! - No server, key, embedder or network.

use crate::okf_index::{kind, Kind};
use crate::repo_index::{fence_of, frontmatter, git};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

/// Exit code when the glossary or evidence breaks a rule.
pub const EXIT_ERRORS: i32 = 6;
/// Exit code when the rules hold but some relation's evidence went stale.
pub const EXIT_STALE: i32 = 7;
/// Hex characters kept from a SHA-256 digest.
const HASH_HEX: usize = 16;
const EVIDENCE_COLUMNS: [&str; 7] = [
    "subject",
    "predicate",
    "object",
    "source",
    "lines",
    "hash",
    "reviewed",
];
/// The frontmatter `type` an evidence file carries.
pub const EVIDENCE_TYPE: &str = "GlossaryEvidence";

/// A canonical relation. `narrower*` fields are stored as the inverse
/// `broader*` relation; `related` is stored with its ends sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Predicate {
    Broader,
    BroaderGeneric,
    BroaderPartitive,
    BroaderInstantial,
    Related,
}

impl Predicate {
    pub fn name(self) -> &'static str {
        match self {
            Self::Broader => "broader",
            Self::BroaderGeneric => "broaderGeneric",
            Self::BroaderPartitive => "broaderPartitive",
            Self::BroaderInstantial => "broaderInstantial",
            Self::Related => "related",
        }
    }

    fn hierarchical(self) -> bool {
        self != Self::Related
    }

    /// The predicate an authored field name means, and whether the field is
    /// the inverse (`narrower*`) form.
    fn parse(field: &str) -> Option<(Self, bool)> {
        Some(match field {
            "broader" => (Self::Broader, false),
            "narrower" => (Self::Broader, true),
            "broaderGeneric" => (Self::BroaderGeneric, false),
            "narrowerGeneric" => (Self::BroaderGeneric, true),
            "broaderPartitive" => (Self::BroaderPartitive, false),
            "narrowerPartitive" => (Self::BroaderPartitive, true),
            "broaderInstantial" => (Self::BroaderInstantial, false),
            "narrowerInstantial" => (Self::BroaderInstantial, true),
            "related" => (Self::Related, false),
            _ => return None,
        })
    }
}

const LABEL_FIELDS: [&str; 6] = [
    "id",
    "altLabel",
    "hiddenLabel",
    "scopeNote",
    "source",
    "avoid",
];
const RELATION_FIELDS: [&str; 9] = [
    "broader",
    "narrower",
    "broaderGeneric",
    "narrowerGeneric",
    "broaderPartitive",
    "narrowerPartitive",
    "broaderInstantial",
    "narrowerInstantial",
    "related",
];

#[derive(Debug, Default)]
pub struct Options {
    /// Repo-relative glossary files. Each one's evidence is the sibling
    /// `<stem>.evidence.md`.
    pub glossaries: Vec<String>,
    /// Read every file from this commit instead of the working tree.
    pub git_ref: Option<String>,
    /// Limit concepts and relations to these terms (id or label) and their
    /// neighbours up to `depth` hops.
    pub terms: Vec<String>,
    pub depth: usize,
    /// Fill empty hash cells of the evidence files (working tree only).
    pub stamp: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Text,
    Mermaid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: &'static str,
    pub file: String,
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Every local fragment is fresh and the review digest matches.
    Confirmed,
    /// Reviewed, but every fragment is a URL that cannot be hash-checked.
    External,
    /// Evidence is stamped but nobody recorded a review digest.
    Unreviewed,
    /// The relation, its endpoints' meaning or its evidence changed since
    /// the review.
    ReviewRequired,
    /// Some fragment has no hash yet (`--stamp` fills it).
    Unstamped,
    /// Some cited fragment changed, moved or disappeared.
    Stale,
    /// No evidence row at all.
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FragmentState {
    Fresh,
    /// The recorded hash matches exactly one other range of the same file.
    Moved,
    Stale,
    /// The file, or the cited range, is not there.
    Missing,
    Unstamped,
    /// A URL: not hash-checked.
    External,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConceptOut {
    pub id: String,
    pub pref_label: String,
    pub alt_labels: Vec<String>,
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FragmentOut {
    /// Evidence file and line of the row.
    pub file: String,
    pub line: usize,
    pub source: String,
    pub lines: String,
    pub state: FragmentState,
    /// Hash recorded in the row (empty when unstamped).
    pub hash: String,
    /// Hash of the cited range now, when it can be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_lines: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelationOut {
    pub subject: String,
    pub predicate: &'static str,
    pub object: String,
    /// Glossary file and line that state the relation.
    pub file: String,
    pub line: usize,
    pub status: Status,
    /// Digest to record in the `reviewed` cell after a review; absent until
    /// every local fragment carries a hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_digest: Option<String>,
    pub evidence: Vec<FragmentOut>,
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub concepts: usize,
    pub relations: usize,
    pub statuses: BTreeMap<String, usize>,
    pub errors: usize,
    pub warnings: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    /// `worktree`, or the ref and the commit it resolved to.
    pub snapshot: String,
    pub glossaries: Vec<String>,
    /// Concept ids the output was limited to (`--term`), empty for all.
    pub focus: Vec<String>,
    /// Counts over the whole glossary, whatever the focus.
    pub summary: Summary,
    pub concepts: Vec<ConceptOut>,
    pub relations: Vec<RelationOut>,
    pub diagnostics: Vec<Diagnostic>,
    /// `file:line` of every evidence row `--stamp` filled.
    pub stamped: Vec<String>,
}

impl Report {
    /// 0, `EXIT_ERRORS` or `EXIT_STALE`.
    pub fn exit_code(&self) -> i32 {
        if self.summary.errors > 0 {
            EXIT_ERRORS
        } else if self.summary.statuses.contains_key("stale") {
            EXIT_STALE
        } else {
            0
        }
    }
}

// ---------------------------------------------------------------- reading

#[derive(Debug, Clone)]
enum ReadError {
    Missing,
    Other(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("not found"),
            Self::Other(m) => f.write_str(m),
        }
    }
}

/// Where files are read from: the working tree, or one commit.
struct Files<'a> {
    repo: &'a Path,
    commit: Option<String>,
    cache: HashMap<String, std::result::Result<Doc, ReadError>>,
}

/// A text file split into lines, with the heading path in force at each
/// line as JSON `[[level, text], ...]`, so no heading text can imitate a
/// different structure.
#[derive(Debug, Clone)]
struct Doc {
    text: String,
    lines: Vec<String>,
    paths: Vec<String>,
}

impl Doc {
    fn new(text: String) -> Self {
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (_, first) = frontmatter(&refs);
        let scan = scan(&refs, first);
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut paths = Vec::with_capacity(lines.len());
        for h in &scan.heading {
            if let Some((level, t)) = h {
                while stack.last().is_some_and(|(l, _)| *l >= *level) {
                    stack.pop();
                }
                stack.push((*level, t.clone()));
            }
            paths.push(serde_json::to_string(&stack).unwrap_or_default());
        }
        Self { text, lines, paths }
    }

    /// Fragment hash of 1-based lines `start..=end`, or why there is none.
    fn hash(&self, start: usize, end: usize) -> std::result::Result<String, String> {
        if start == 0 || end < start || end > self.lines.len() {
            return Err(format!(
                "lines {start}-{end} are outside the file ({} lines)",
                self.lines.len()
            ));
        }
        let picked = &self.lines[start - 1..end];
        if picked.iter().all(|l| l.trim().is_empty()) {
            return Err("the cited lines are blank".to_string());
        }
        let mut input = format!("okf-ev2\n{}\n", self.paths[start - 1]);
        for l in picked {
            input.push_str(l.trim_end());
            input.push('\n');
        }
        Ok(short_sha(&input))
    }
}

impl<'a> Files<'a> {
    fn new(repo: &'a Path, git_ref: Option<&str>) -> Result<Self> {
        let commit = match git_ref {
            None => None,
            Some(r) => {
                let spec = format!("{r}^{{commit}}");
                let out = git(repo, &["rev-parse", "--verify", "--end-of-options", &spec])
                    .with_context(|| format!("resolving --ref {r}"))?;
                Some(String::from_utf8_lossy(&out).trim().to_string())
            }
        };
        Ok(Self {
            repo,
            commit,
            cache: HashMap::new(),
        })
    }

    fn get(&mut self, rel: &str) -> std::result::Result<&Doc, ReadError> {
        if !self.cache.contains_key(rel) {
            let res = self.read(rel).map(Doc::new);
            self.cache.insert(rel.to_string(), res);
        }
        match &self.cache[rel] {
            Ok(d) => Ok(d),
            Err(e) => Err(e.clone()),
        }
    }

    /// A cited source must be tracked by git, so an ignored file (a secret)
    /// is never hashed. A commit only holds tracked files.
    fn tracked(&self, rel: &str) -> std::result::Result<(), ReadError> {
        if self.commit.is_some() {
            return Ok(());
        }
        let out = git(
            self.repo,
            &["--literal-pathspecs", "ls-files", "-z", "--", rel],
        )
        .map_err(|e| ReadError::Other(format!("{e:#}")))?;
        if out.split(|&b| b == 0).any(|p| p == rel.as_bytes()) {
            Ok(())
        } else {
            Err(ReadError::Other("not tracked by git".to_string()))
        }
    }

    /// Replace a cached working-tree file after `--stamp` wrote it.
    fn put(&mut self, rel: &str, text: String) {
        self.cache.insert(rel.to_string(), Ok(Doc::new(text)));
    }

    fn read(&self, rel: &str) -> std::result::Result<String, ReadError> {
        check_rel(rel).map_err(ReadError::Other)?;
        let bytes = match &self.commit {
            None => match kind(self.repo, rel) {
                Ok(Kind::File) => std::fs::read(self.repo.join(rel))
                    .map_err(|e| ReadError::Other(e.to_string()))?,
                Ok(Kind::Missing) => return Err(ReadError::Missing),
                Ok(_) => {
                    return Err(ReadError::Other(
                        "not a regular file inside the repo (symlink or folder)".to_string(),
                    ))
                }
                Err(e) => return Err(ReadError::Other(e.to_string())),
            },
            Some(commit) => {
                let out = git(
                    self.repo,
                    &["--literal-pathspecs", "ls-tree", "-z", commit, "--", rel],
                )
                .map_err(|e| ReadError::Other(format!("{e:#}")))?;
                let entry = String::from_utf8_lossy(&out);
                let Some((meta, path)) = entry
                    .split('\0')
                    .find(|e| !e.is_empty())
                    .and_then(|e| e.split_once('\t'))
                else {
                    return Err(ReadError::Missing);
                };
                if path != rel {
                    return Err(ReadError::Missing);
                }
                let mut f = meta.split_whitespace();
                let (mode, typ, oid) = (f.next(), f.next(), f.next());
                if !matches!(mode, Some("100644" | "100755")) || typ != Some("blob") {
                    return Err(ReadError::Other(
                        "not a regular file in the commit".to_string(),
                    ));
                }
                let oid = oid.unwrap_or_default();
                git(self.repo, &["cat-file", "blob", oid])
                    .map_err(|e| ReadError::Other(format!("{e:#}")))?
            }
        };
        String::from_utf8(bytes).map_err(|_| ReadError::Other("not valid UTF-8".to_string()))
    }
}

/// A repo-relative path that cannot leave the repo.
fn check_rel(rel: &str) -> std::result::Result<(), String> {
    let bad = rel.is_empty()
        || rel.starts_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.contains("://")
        || rel
            .split('/')
            .any(|s| matches!(s, "" | "." | "..") || s.eq_ignore_ascii_case(".git"));
    if bad {
        Err(format!("{rel:?} is not a plain repo-relative path"))
    } else {
        Ok(())
    }
}

fn short_sha(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().take(HASH_HEX / 2).fold(
        String::with_capacity(HASH_HEX),
        |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        },
    )
}

// ---------------------------------------------------------------- markdown

struct Scan {
    /// ATX heading (level 1-6, text) per line, outside fences.
    heading: Vec<Option<(usize, String)>>,
    /// Inside a fence, on a fence line, or in the frontmatter.
    fenced: Vec<bool>,
}

fn scan(lines: &[&str], first: usize) -> Scan {
    let mut heading = vec![None; lines.len()];
    let mut fenced = vec![false; lines.len()];
    let mut fence: Option<(char, usize)> = None;
    for (i, line) in lines.iter().enumerate() {
        if i < first {
            fenced[i] = true;
            continue;
        }
        if let Some((c, n)) = fence {
            fenced[i] = true;
            if let Some((c2, n2)) = fence_of(line) {
                let after = line.trim_start().trim_start_matches(c2);
                if c2 == c && n2 >= n && after.trim().is_empty() {
                    fence = None;
                }
            }
            continue;
        }
        if let Some(f) = fence_of(line) {
            fence = Some(f);
            fenced[i] = true;
            continue;
        }
        heading[i] = atx(line);
        if heading[i].is_none() && i > first {
            if let Some(level) = setext(line) {
                let prev = lines[i - 1].trim();
                let paragraph = !fenced[i - 1]
                    && heading[i - 1].is_none()
                    && !prev.is_empty()
                    && setext(lines[i - 1]).is_none()
                    && !prev.starts_with(['-', '*', '+', '>', '|']);
                if paragraph {
                    heading[i - 1] = Some((level, prev.to_string()));
                    fenced[i] = true;
                }
            }
        }
    }
    Scan { heading, fenced }
}

/// The level a setext underline (`===` or `---`) gives the line above it.
fn setext(line: &str) -> Option<usize> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let t = line.trim();
    if indent > 3 || t.is_empty() {
        return None;
    }
    if t.chars().all(|c| c == '=') {
        Some(1)
    } else if t.chars().all(|c| c == '-') {
        Some(2)
    } else {
        None
    }
}

/// An ATX heading of any level. A closing `#` run is dropped only when a
/// space precedes it, so a label like `C#` stays whole.
fn atx(line: &str) -> Option<(usize, String)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let t = &line[indent..];
    let level = t.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &t[level..];
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let mut text = rest.trim();
    let stripped = text.trim_end_matches('#');
    if stripped.is_empty() {
        text = "";
    } else if stripped.ends_with([' ', '\t']) {
        text = stripped.trim_end();
    }
    Some((level, text.to_string()))
}

/// `- key: value` (or `* key: value`) with a one-word ASCII key.
fn field(line: &str) -> Option<(&str, &str)> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))?;
    let (k, v) = rest.split_once(':')?;
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some((k, v.trim()))
}

fn strip_ticks(v: &str) -> &str {
    let v = v.trim();
    v.strip_prefix('`')
        .and_then(|x| x.strip_suffix('`'))
        .unwrap_or(v)
}

fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

// ---------------------------------------------------------------- glossary

#[derive(Debug, Clone)]
struct Concept {
    id: String,
    pref: String,
    definition: String,
    /// Every prose line of the entry outside fences and fields: what a
    /// review of the term's meaning covers.
    body: String,
    alt: Vec<String>,
    hidden: Vec<String>,
    scope: Vec<String>,
    file: String,
    line: usize,
}

#[derive(Debug, Clone)]
struct Assertion {
    s: String,
    p: Predicate,
    o: String,
    file: String,
    line: usize,
}

impl Assertion {
    fn key(&self) -> (String, Predicate, String) {
        canonical(&self.s, self.p, &self.o)
    }
}

fn canonical(s: &str, p: Predicate, o: &str) -> (String, Predicate, String) {
    if p == Predicate::Related && o < s {
        (o.to_string(), p, s.to_string())
    } else {
        (s.to_string(), p, o.to_string())
    }
}

struct Diags(Vec<Diagnostic>);

impl Diags {
    fn push(
        &mut self,
        severity: Severity,
        code: &'static str,
        file: &str,
        line: usize,
        message: String,
    ) {
        self.0.push(Diagnostic {
            severity,
            code,
            file: file.to_string(),
            line,
            message,
        });
    }
    fn error(&mut self, code: &'static str, file: &str, line: usize, message: String) {
        self.push(Severity::Error, code, file, line, message);
    }
    fn warn(&mut self, code: &'static str, file: &str, line: usize, message: String) {
        self.push(Severity::Warning, code, file, line, message);
    }
}

/// Concepts are level-3 headings with a field list; a level-3 heading
/// without one is reported as not migrated and skipped.
fn parse_glossary(
    file: &str,
    text: &str,
    concepts: &mut Vec<Concept>,
    asserts: &mut Vec<Assertion>,
    d: &mut Diags,
) {
    let lines: Vec<&str> = text.lines().collect();
    let (_, first) = frontmatter(&lines);
    let sc = scan(&lines, first);
    let starts: Vec<usize> = (0..lines.len())
        .filter(|&i| matches!(sc.heading[i], Some((3, _))))
        .collect();
    for &start in &starts {
        let end = (start + 1..lines.len())
            .find(|&j| matches!(sc.heading[j], Some((l, _)) if l <= 3))
            .unwrap_or(lines.len());
        let pref = sc.heading[start]
            .as_ref()
            .map(|(_, t)| t.clone())
            .unwrap_or_default();
        let at = start + 1;
        let body: Vec<usize> = (start + 1..end).filter(|&i| !sc.fenced[i]).collect();
        let fields: Vec<(usize, &str, &str)> = body
            .iter()
            .filter_map(|&i| field(lines[i]).map(|(k, v)| (i + 1, k, v)))
            .collect();
        let old_avoid = body
            .iter()
            .find(|&&i| lines[i].trim_start().starts_with("_Avoid_"))
            .map(|&i| i + 1);
        let is_known = |k: &str| LABEL_FIELDS.contains(&k) || RELATION_FIELDS.contains(&k);
        if !fields.iter().any(|(_, k, _)| is_known(k)) {
            d.warn(
                "unmigrated",
                file,
                at,
                format!("{pref:?} has no field list; it is not checked as a concept"),
            );
            continue;
        }
        if pref.is_empty() {
            d.error(
                "empty-label",
                file,
                at,
                "a term heading has no text".to_string(),
            );
        }
        if let Some(l) = old_avoid {
            d.warn(
                "avoid-field",
                file,
                l,
                "`_Avoid_` is not a SKOS field: a true synonym becomes `altLabel`, a warning becomes `scopeNote`".to_string(),
            );
        }
        // Definition: the first paragraph after the heading, before fields.
        let mut definition = Vec::new();
        for (raw, &fenced) in lines[start + 1..end].iter().zip(&sc.fenced[start + 1..end]) {
            let l = raw.trim();
            if fenced {
                break;
            }
            if l.is_empty() {
                if definition.is_empty() {
                    continue;
                }
                break;
            }
            if field(raw).is_some()
                || l.starts_with("- ")
                || l.starts_with("* ")
                || l.starts_with("_Avoid_")
                || l.starts_with('|')
                || l.starts_with('>')
            {
                break;
            }
            definition.push(l);
        }
        let mut c = Concept {
            id: String::new(),
            pref: pref.clone(),
            definition: definition.join(" "),
            body: body
                .iter()
                .filter(|&&i| {
                    sc.heading[i].is_none() && field(lines[i]).is_none_or(|(k, _)| !is_known(k))
                })
                .map(|&i| lines[i].trim())
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            alt: Vec::new(),
            hidden: Vec::new(),
            scope: Vec::new(),
            file: file.to_string(),
            line: at,
        };
        let mut ids = Vec::new();
        let mut targets = Vec::new();
        for &(n, k, v) in &fields {
            if !is_known(k) {
                let hint = LABEL_FIELDS
                    .iter()
                    .chain(RELATION_FIELDS.iter())
                    .find(|f| f.eq_ignore_ascii_case(k))
                    .map(|f| format!("; did you mean `{f}`?"))
                    .unwrap_or_default();
                d.warn(
                    "unknown-field",
                    file,
                    n,
                    format!("unknown field `{k}`{hint}"),
                );
                continue;
            }
            if v.is_empty() {
                d.error("empty-field", file, n, format!("field `{k}` has no value"));
                continue;
            }
            match k {
                "id" => ids.push((n, strip_ticks(v).to_string())),
                "altLabel" => c.alt.push(v.to_string()),
                "hiddenLabel" => c.hidden.push(v.to_string()),
                "scopeNote" => c.scope.push(v.to_string()),
                "source" => {}
                "avoid" => d.warn(
                    "avoid-field",
                    file,
                    n,
                    "`avoid` is not a SKOS field: a true synonym becomes `altLabel`, a warning becomes `scopeNote`".to_string(),
                ),
                rel => {
                    if let Some((p, inv)) = Predicate::parse(rel) {
                        targets.push((n, p, inv, strip_ticks(v).to_string()));
                    }
                }
            }
        }
        match ids.as_slice() {
            [] => {
                d.error(
                    "missing-id",
                    file,
                    at,
                    format!("{pref:?} has fields but no `id`"),
                );
                continue;
            }
            [(_, id)] => c.id.clone_from(id),
            [_, (n, _), ..] => {
                d.error(
                    "multiple-id",
                    file,
                    *n,
                    format!("{pref:?} has more than one `id`"),
                );
                continue;
            }
        }
        if !valid_id(&c.id) {
            d.error(
                "bad-id",
                file,
                ids[0].0,
                format!(
                    "id {:?} must match [a-z0-9][a-z0-9-]*, at most 64 chars",
                    c.id
                ),
            );
            continue;
        }
        if c.definition.is_empty() {
            d.error(
                "missing-definition",
                file,
                at,
                format!("{pref:?} has no definition paragraph under its heading"),
            );
        }
        for (n, p, inv, target) in targets {
            if target.contains(',') || target.contains(char::is_whitespace) {
                d.error(
                    "bad-target",
                    file,
                    n,
                    format!("{target:?}: one target id per line"),
                );
                continue;
            }
            let (s, o) = if inv {
                (target, c.id.clone())
            } else {
                (c.id.clone(), target)
            };
            asserts.push(Assertion {
                s,
                p,
                o,
                file: file.to_string(),
                line: n,
            });
        }
        concepts.push(c);
    }
}

/// Checks over every concept and assertion. Returns the canonical relations
/// that refer to known concepts, keyed for evidence lookup.
fn validate(
    concepts: &[Concept],
    asserts: &[Assertion],
    d: &mut Diags,
) -> BTreeMap<(String, Predicate, String), Assertion> {
    let mut by_id: BTreeMap<&str, &Concept> = BTreeMap::new();
    for c in concepts {
        if let Some(first) = by_id.get(c.id.as_str()) {
            d.error(
                "duplicate-id",
                &c.file,
                c.line,
                format!(
                    "id {:?} is already used at {}:{}",
                    c.id, first.file, first.line
                ),
            );
        } else {
            by_id.insert(&c.id, c);
        }
    }
    // SKOS S13 within a concept; shared labels across concepts.
    let mut labels: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for c in concepts {
        for a in &c.alt {
            if *a == c.pref {
                d.error(
                    "label-clash",
                    &c.file,
                    c.line,
                    format!("{a:?} is both prefLabel and altLabel"),
                );
            }
            if c.hidden.contains(a) {
                d.error(
                    "label-clash",
                    &c.file,
                    c.line,
                    format!("{a:?} is both altLabel and hiddenLabel"),
                );
            }
        }
        if c.hidden.contains(&c.pref) {
            d.error(
                "label-clash",
                &c.file,
                c.line,
                format!("{:?} is both prefLabel and hiddenLabel", c.pref),
            );
        }
        for l in std::iter::once(&c.pref).chain(c.alt.iter()) {
            labels.entry(l.to_lowercase()).or_default().insert(&c.id);
        }
    }
    for (label, ids) in &labels {
        if ids.len() > 1 {
            let list: Vec<&str> = ids.iter().copied().collect();
            if let Some(c) = list.get(1).and_then(|id| by_id.get(id)) {
                d.warn(
                    "shared-label",
                    &c.file,
                    c.line,
                    format!(
                        "label {label:?} names more than one concept: {}",
                        list.join(", ")
                    ),
                );
            }
        }
    }
    let mut relations: BTreeMap<(String, Predicate, String), Assertion> = BTreeMap::new();
    for a in asserts {
        let mut ok = true;
        for end in [&a.s, &a.o] {
            if !by_id.contains_key(end.as_str()) {
                d.error(
                    "unknown-target",
                    &a.file,
                    a.line,
                    format!("no concept has id {end:?}"),
                );
                ok = false;
            }
        }
        if a.s == a.o {
            d.error(
                "self-relation",
                &a.file,
                a.line,
                format!("{:?} relates to itself", a.s),
            );
            ok = false;
        }
        if !ok {
            continue;
        }
        let key = a.key();
        if let Some(first) = relations.get(&key) {
            d.warn(
                "duplicate-relation",
                &a.file,
                a.line,
                format!(
                    "{} {} {} is already stated at {}:{}",
                    key.0,
                    key.1.name(),
                    key.2,
                    first.file,
                    first.line
                ),
            );
        } else {
            relations.insert(key, a.clone());
        }
    }
    // Two hierarchy kinds on one pair need two pieces of evidence and
    // usually mean one of them is wrong.
    let mut kinds: BTreeMap<(&str, &str), Vec<&Assertion>> = BTreeMap::new();
    for ((s, p, o), a) in &relations {
        if p.hierarchical() {
            kinds.entry((s, o)).or_default().push(a);
        }
    }
    for ((s, o), list) in &kinds {
        if let [_, second, ..] = list.as_slice() {
            d.warn(
                "overlapping-hierarchy",
                &second.file,
                second.line,
                format!("{s} has more than one broader relation to {o}; keep the narrowest"),
            );
        }
    }
    // Hierarchy: child -> parents, every broader kind.
    let mut parents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (s, p, o) in relations.keys() {
        if p.hierarchical() {
            parents.entry(s).or_default().insert(o);
        }
    }
    let mut reported: BTreeSet<BTreeSet<String>> = BTreeSet::new();
    for start in by_id.keys() {
        if let Some(cycle) = cycle_from(start, &parents) {
            let members: BTreeSet<String> = cycle.iter().map(|s| (*s).to_string()).collect();
            if reported.insert(members) {
                let a = relations
                    .iter()
                    .find(|((s, p, o), _)| p.hierarchical() && *s == cycle[0] && *o == cycle[1])
                    .map(|(_, a)| a);
                let (file, line) = a.map_or(("", 0), |a| (a.file.as_str(), a.line));
                d.error(
                    "hierarchy-cycle",
                    file,
                    line,
                    format!("broader cycle: {}", cycle.join(" > ")),
                );
            }
        }
    }
    // SKOS S27: related is disjoint from broaderTransitive.
    for ((s, p, o), a) in &relations {
        if *p != Predicate::Related {
            continue;
        }
        if reaches(s, o, &parents) || reaches(o, s, &parents) {
            d.error(
                "related-hierarchy-clash",
                &a.file,
                a.line,
                format!("{s} related {o}, but one is broader than the other through the hierarchy"),
            );
        }
    }
    relations
}

/// A broader path from `start` back to itself, as ids with the start
/// repeated at the end.
fn cycle_from<'a>(
    start: &'a str,
    parents: &BTreeMap<&'a str, BTreeSet<&'a str>>,
) -> Option<Vec<&'a str>> {
    let mut prev: BTreeMap<&str, &str> = BTreeMap::new();
    let mut queue = VecDeque::from([start]);
    let mut seen = BTreeSet::from([start]);
    while let Some(n) = queue.pop_front() {
        for &p in parents.get(n).into_iter().flatten() {
            if p == start {
                let mut path = vec![n];
                let mut cur = n;
                while cur != start {
                    cur = prev[cur];
                    path.push(cur);
                }
                path.reverse();
                path.push(start);
                return Some(path);
            }
            if seen.insert(p) {
                prev.insert(p, n);
                queue.push_back(p);
            }
        }
    }
    None
}

fn reaches(from: &str, to: &str, parents: &BTreeMap<&str, BTreeSet<&str>>) -> bool {
    let mut queue = VecDeque::from([from]);
    let mut seen = BTreeSet::from([from]);
    while let Some(n) = queue.pop_front() {
        for &p in parents.get(n).into_iter().flatten() {
            if p == to {
                return true;
            }
            if seen.insert(p) {
                queue.push_back(p);
            }
        }
    }
    false
}

// ---------------------------------------------------------------- evidence

#[derive(Debug, Clone)]
struct Row {
    /// 0-based line index in the evidence file.
    idx: usize,
    /// Cells as written, in `EVIDENCE_COLUMNS` order.
    raw: Vec<String>,
}

impl Row {
    fn cell(&self, i: usize) -> &str {
        strip_ticks(&self.raw[i])
    }
}

fn split_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = if t.ends_with('|') && !t.ends_with("\\|") {
        &t[..t.len() - 1]
    } else {
        t
    };
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            chars.next();
        } else if c == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn join_cells(cells: &[String]) -> String {
    let mut out = String::from("|");
    for c in cells {
        if c.is_empty() {
            out.push_str(" |");
        } else {
            let _ = write!(out, " {} |", c.replace('|', "\\|"));
        }
    }
    out
}

/// Rows of every table whose header is exactly `EVIDENCE_COLUMNS`.
fn evidence_rows(file: &str, text: &str, d: &mut Diags) -> Vec<Row> {
    let lines: Vec<&str> = text.lines().collect();
    let (meta, first) = frontmatter(&lines);
    if meta.doc_type.trim() != EVIDENCE_TYPE {
        d.warn(
            "evidence-type",
            file,
            1,
            format!("frontmatter `type` should be `{EVIDENCE_TYPE}`"),
        );
    }
    let sc = scan(&lines, first);
    let mut rows = Vec::new();
    let mut tables = 0;
    let mut i = first;
    while i < lines.len() {
        let cells: Vec<String> = if !sc.fenced[i] && lines[i].contains('|') {
            split_cells(lines[i])
                .iter()
                .map(|c| c.to_lowercase())
                .collect()
        } else {
            Vec::new()
        };
        i += 1;
        if cells.first().map(String::as_str) != Some(EVIDENCE_COLUMNS[0]) {
            continue;
        }
        if !cells.iter().eq(EVIDENCE_COLUMNS.iter()) {
            d.error(
                "evidence-table",
                file,
                i,
                format!(
                    "table header must be exactly: {}",
                    EVIDENCE_COLUMNS.join(" | ")
                ),
            );
            continue;
        }
        tables += 1;
        if i < lines.len()
            && split_cells(lines[i])
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|x| matches!(x, '-' | ':')))
        {
            i += 1;
        }
        // A table runs until a blank line or a line without a pipe.
        while i < lines.len() && !sc.fenced[i] && lines[i].contains('|') {
            let raw = split_cells(lines[i]);
            if raw.len() == EVIDENCE_COLUMNS.len() {
                rows.push(Row { idx: i, raw });
            } else {
                d.error(
                    "evidence-row",
                    file,
                    i + 1,
                    format!("{} cells, expected {}", raw.len(), EVIDENCE_COLUMNS.len()),
                );
            }
            i += 1;
        }
    }
    if tables == 0 {
        d.error(
            "evidence-table",
            file,
            1,
            format!(
                "no evidence table; its header must be exactly: {}",
                EVIDENCE_COLUMNS.join(" | ")
            ),
        );
    }
    rows
}

fn parse_lines(s: &str) -> Option<(usize, usize)> {
    let (a, b) = s.split_once('-').unwrap_or((s, s));
    let (a, b) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (a >= 1 && b >= a).then_some((a, b))
}

fn fmt_lines(a: usize, b: usize) -> String {
    if a == b {
        a.to_string()
    } else {
        format!("{a}-{b}")
    }
}

fn is_hash(s: &str) -> bool {
    s.len() == HASH_HEX
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

/// Judge one row's fragment against the current source.
fn judge(files: &mut Files, file: &str, row: &Row) -> FragmentOut {
    let source = row.cell(3).to_string();
    let lines = row.cell(4).to_string();
    let hash = match row.cell(5) {
        "-" => String::new(),
        h => h.to_string(),
    };
    let mut out = FragmentOut {
        file: file.to_string(),
        line: row.idx + 1,
        source: source.clone(),
        lines: lines.clone(),
        state: FragmentState::Missing,
        hash: hash.clone(),
        actual: None,
        suggested_lines: None,
        reason: None,
    };
    if is_url(&source) {
        out.state = FragmentState::External;
        return out;
    }
    let Some((a, b)) = parse_lines(&lines) else {
        out.reason = Some(format!("lines {lines:?} is not N or N-M"));
        return out;
    };
    if let Err(e) = files.tracked(&source) {
        out.reason = Some(format!("{source}: {e}"));
        return out;
    }
    let doc = match files.get(&source) {
        Ok(doc) => doc,
        Err(e) => {
            out.reason = Some(format!("{source}: {e}"));
            return out;
        }
    };
    let actual = doc.hash(a, b);
    out.actual = actual.as_ref().ok().cloned();
    if actual.as_deref() == Ok(hash.as_str()) {
        out.state = FragmentState::Fresh;
        return out;
    }
    if hash.is_empty() {
        match actual {
            Ok(_) => out.state = FragmentState::Unstamped,
            Err(e) => out.reason = Some(e),
        }
        return out;
    }
    // The recorded text may sit elsewhere now, even if the old range is
    // blank or past the end of the file.
    let len = b - a;
    let found: Vec<usize> = (1..=doc.lines.len().saturating_sub(len))
        .filter(|&s| s != a && doc.hash(s, s + len).ok().as_deref() == Some(hash.as_str()))
        .collect();
    if let [s] = found.as_slice() {
        out.state = FragmentState::Moved;
        out.suggested_lines = Some(fmt_lines(*s, *s + len));
    } else if let Err(e) = actual {
        out.reason = Some(e);
    } else {
        out.state = FragmentState::Stale;
    }
    out
}

/// Digest a reviewer records after judging the relation. It changes when the
/// relation, either endpoint's prose or scope notes, or the cited evidence
/// changes. Labels are left out: a renamed heading needs no new review.
fn review_digest(
    key: &(String, Predicate, String),
    by_id: &BTreeMap<&str, &Concept>,
    frags: &[FragmentOut],
) -> Option<String> {
    if frags
        .iter()
        .any(|f| f.state != FragmentState::External && f.hash.is_empty())
    {
        return None;
    }
    let end = |id: &str| {
        by_id.get(id).map(|c| {
            let mut scope = c.scope.clone();
            scope.sort();
            (c.body.clone(), scope)
        })
    };
    // Lines are left out: a fragment that only moved keeps its review.
    let mut ev: Vec<(String, String)> = frags
        .iter()
        .map(|f| (f.source.clone(), f.hash.clone()))
        .collect();
    ev.sort();
    let input = serde_json::to_string(&(
        "okf-rv3",
        &key.0,
        key.1.name(),
        &key.2,
        end(&key.0),
        end(&key.2),
        ev,
    ))
    .ok()?;
    Some(short_sha(&input))
}

fn status_of(frags: &[FragmentOut], reviewed: Option<&str>, digest: Option<&str>) -> Status {
    use FragmentState as F;
    if frags.is_empty() {
        return Status::Unsupported;
    }
    if frags
        .iter()
        .any(|f| matches!(f.state, F::Stale | F::Missing))
    {
        return Status::Stale;
    }
    if frags.iter().any(|f| f.state == F::Unstamped) {
        return Status::Unstamped;
    }
    let Some(reviewed) = reviewed else {
        return Status::Unreviewed;
    };
    if Some(reviewed) != digest {
        return Status::ReviewRequired;
    }
    if frags.iter().all(|f| f.state == F::External) {
        Status::External
    } else {
        Status::Confirmed
    }
}

fn evidence_path(glossary: &str) -> String {
    let stem = glossary.strip_suffix(".md").unwrap_or(glossary);
    format!("{stem}.evidence.md")
}

/// `text` with the given 0-based lines replaced, every line ending kept.
fn replace_lines(text: &str, changes: &BTreeMap<usize, String>) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split_inclusive('\n').enumerate() {
        if let Some(new) = changes.get(&i) {
            out.push_str(new);
            if line.ends_with("\r\n") {
                out.push_str("\r\n");
            } else if line.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Write through a fresh sibling temp file; `create_new` refuses a planted
/// symlink.
fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut created = false;
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        created = true;
        f.write_all(content.as_bytes())?;
        drop(f);
        std::fs::set_permissions(&tmp, std::fs::metadata(path)?.permissions())?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() && created {
        let _ = std::fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

// ---------------------------------------------------------------- run

/// A canonical relation: subject, predicate, object.
type Key = (String, Predicate, String);
/// Evidence rows with their relation and whether the row passed every check.
type CheckedRows = Vec<(Row, Key, bool)>;

/// Check the glossaries of `repo` and their evidence.
pub fn check(repo: &Path, opts: &Options) -> Result<Report> {
    if opts.glossaries.is_empty() {
        bail!("at least one --glossary is required");
    }
    if opts.stamp && opts.git_ref.is_some() {
        bail!("--stamp writes the working tree; it cannot be used with --ref");
    }
    let mut files = Files::new(repo, opts.git_ref.as_deref())?;
    let mut diags = Diags(Vec::new());
    let mut concepts = Vec::new();
    let mut asserts = Vec::new();
    let mut glossaries: Vec<String> = Vec::new();
    for g in &opts.glossaries {
        if !glossaries.contains(g) {
            glossaries.push(g.clone());
        }
    }
    for g in &glossaries {
        check_rel(g).map_err(anyhow::Error::msg)?;
        let doc = files
            .get(g)
            .map_err(|e| anyhow::anyhow!("glossary {g}: {e}"))?;
        let text = doc.text.clone();
        parse_glossary(g, &text, &mut concepts, &mut asserts, &mut diags);
    }
    let relations = validate(&concepts, &asserts, &mut diags);
    let mut by_id: BTreeMap<&str, &Concept> = BTreeMap::new();
    for c in &concepts {
        by_id.entry(&c.id).or_insert(c);
    }

    // Evidence: check every row first, stamp the valid ones, then judge
    // all rows against the files as they are after every write.
    let mut stamped = Vec::new();
    let evidence_files: BTreeSet<String> = glossaries.iter().map(|g| evidence_path(g)).collect();
    // (evidence file, text, rows with their relation and whether the row
    // passed every check)
    let mut parsed: Vec<(String, String, CheckedRows)> = Vec::new();
    for ev in &evidence_files {
        let text = match files.get(ev) {
            Ok(doc) => doc.text.clone(),
            Err(ReadError::Missing) => continue,
            Err(e) => {
                diags.error("unreadable", ev, 0, format!("{ev}: {e}"));
                continue;
            }
        };
        let mut rows = Vec::new();
        for row in evidence_rows(ev, &text, &mut diags) {
            let at = row.idx + 1;
            let Some((pred, inv)) = Predicate::parse(row.cell(1)) else {
                diags.error(
                    "evidence-row",
                    ev,
                    at,
                    format!("unknown predicate {:?}", row.cell(1)),
                );
                continue;
            };
            let (subj, obj) = if inv {
                (row.cell(2), row.cell(0))
            } else {
                (row.cell(0), row.cell(2))
            };
            let key = canonical(subj, pred, obj);
            if !relations.contains_key(&key) {
                diags.error(
                    "evidence-orphan",
                    ev,
                    at,
                    format!(
                        "{} {} {} is not stated in the glossary",
                        key.0,
                        key.1.name(),
                        key.2
                    ),
                );
                continue;
            }
            let errors_before = diags.0.len();
            let source = row.cell(3);
            if !is_url(source) {
                if let Err(e) = check_rel(source) {
                    diags.error("evidence-row", ev, at, e);
                } else if glossaries.contains(&source.to_string())
                    || evidence_files.contains(source)
                {
                    diags.error(
                        "self-citation",
                        ev,
                        at,
                        format!("{source} is a glossary or evidence file; cite the source the term comes from"),
                    );
                }
                if parse_lines(row.cell(4)).is_none() {
                    diags.error(
                        "evidence-row",
                        ev,
                        at,
                        format!("lines {:?} is not N or N-M", row.cell(4)),
                    );
                }
                let hash = row.cell(5);
                if !matches!(hash, "" | "-") && !is_hash(hash) {
                    diags.error(
                        "evidence-row",
                        ev,
                        at,
                        format!("hash {hash:?} is not {HASH_HEX} lowercase hex chars"),
                    );
                }
            }
            let ok = diags.0.len() == errors_before;
            rows.push((row, key, ok));
        }
        parsed.push((ev.clone(), text, rows));
    }
    if opts.stamp {
        for (ev, text, rows) in &mut parsed {
            let mut changes: BTreeMap<usize, String> = BTreeMap::new();
            for (row, _, ok) in rows.iter_mut() {
                if !*ok || is_url(row.cell(3)) {
                    continue;
                }
                let frag = judge(&mut files, ev, row);
                match (frag.state, frag.actual, frag.suggested_lines) {
                    (FragmentState::Unstamped, Some(hash), _) => row.raw[5] = hash,
                    (FragmentState::Moved, _, Some(lines)) => row.raw[4] = lines,
                    _ => continue,
                }
                changes.insert(row.idx, join_cells(&row.raw));
                stamped.push(format!("{ev}:{}", row.idx + 1));
            }
            if !changes.is_empty() {
                let new = replace_lines(text, &changes);
                write_atomic(&repo.join(ev.as_str()), &new)?;
                files.put(ev, new.clone());
                *text = new;
            }
        }
    }
    let mut frags: BTreeMap<Key, Vec<FragmentOut>> = BTreeMap::new();
    let mut reviewed: BTreeMap<Key, String> = BTreeMap::new();
    let mut conflicts: BTreeSet<Key> = BTreeSet::new();
    for (ev, _, rows) in &parsed {
        for (row, key, _) in rows {
            let rev = row.cell(6);
            if !matches!(rev, "" | "-") {
                match reviewed.get(key) {
                    Some(prev) if prev != rev => {
                        diags.error(
                            "evidence-review-mismatch",
                            ev,
                            row.idx + 1,
                            "rows of one relation carry different `reviewed` digests".to_string(),
                        );
                        conflicts.insert(key.clone());
                    }
                    _ => {
                        reviewed.insert(key.clone(), rev.to_string());
                    }
                }
            }
            let frag = judge(&mut files, ev, row);
            frags.entry(key.clone()).or_default().push(frag);
        }
    }

    let mut out_relations = Vec::new();
    for (key, a) in &relations {
        let ev = frags.remove(key).unwrap_or_default();
        let digest = review_digest(key, &by_id, &ev);
        let mut status = status_of(
            &ev,
            reviewed.get(key).map(String::as_str),
            digest.as_deref(),
        );
        if conflicts.contains(key) && matches!(status, Status::Confirmed | Status::External) {
            status = Status::ReviewRequired;
        }
        out_relations.push(RelationOut {
            subject: key.0.clone(),
            predicate: key.1.name(),
            object: key.2.clone(),
            file: a.file.clone(),
            line: a.line,
            status,
            review_digest: digest,
            evidence: ev,
        });
    }
    let mut out_concepts: Vec<ConceptOut> = by_id
        .values()
        .map(|c| ConceptOut {
            id: c.id.clone(),
            pref_label: c.pref.clone(),
            alt_labels: c.alt.clone(),
            file: c.file.clone(),
            line: c.line,
        })
        .collect();

    let mut summary = Summary {
        concepts: out_concepts.len(),
        relations: out_relations.len(),
        ..Summary::default()
    };
    for r in &out_relations {
        let name = serde_json::to_value(r.status)?
            .as_str()
            .unwrap_or_default()
            .to_string();
        *summary.statuses.entry(name).or_default() += 1;
    }

    // Focus on terms and their neighbourhood.
    let mut focus = Vec::new();
    if !opts.terms.is_empty() {
        for t in &opts.terms {
            match resolve(t, &concepts) {
                Ok(id) => focus.push(id),
                Err((code, msg)) => diags.error(code, "", 0, msg),
            }
        }
        let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for r in &out_relations {
            adj.entry(&r.subject).or_default().insert(&r.object);
            adj.entry(&r.object).or_default().insert(&r.subject);
        }
        let mut reached: BTreeSet<String> = focus.iter().cloned().collect();
        let mut frontier: Vec<String> = focus.clone();
        for _ in 0..opts.depth {
            if frontier.is_empty() {
                break;
            }
            let mut next = Vec::new();
            for n in &frontier {
                for &m in adj.get(n.as_str()).into_iter().flatten() {
                    if reached.insert(m.to_string()) {
                        next.push(m.to_string());
                    }
                }
            }
            frontier = next;
        }
        out_concepts.retain(|c| reached.contains(&c.id));
        out_relations.retain(|r| reached.contains(&r.subject) && reached.contains(&r.object));
    }

    let mut diagnostics = diags.0;
    diagnostics.sort_by(|a, b| (&a.file, a.line, a.code).cmp(&(&b.file, b.line, b.code)));
    summary.errors = diagnostics
        .iter()
        .filter(|x| x.severity == Severity::Error)
        .count();
    summary.warnings = diagnostics.len() - summary.errors;
    let snapshot = match (&opts.git_ref, &files.commit) {
        (Some(r), Some(c)) => format!("{r} {c}"),
        _ => "worktree".to_string(),
    };
    Ok(Report {
        snapshot,
        glossaries,
        focus,
        summary,
        concepts: out_concepts,
        relations: out_relations,
        diagnostics,
        stamped,
    })
}

/// A term by exact id, else by a unique case-insensitive pref or alt label.
fn resolve(
    term: &str,
    concepts: &[Concept],
) -> std::result::Result<String, (&'static str, String)> {
    if let Some(c) = concepts.iter().find(|c| c.id == term) {
        return Ok(c.id.clone());
    }
    let t = term.to_lowercase();
    let hits: BTreeSet<&str> = concepts
        .iter()
        .filter(|c| c.pref.to_lowercase() == t || c.alt.iter().any(|a| a.to_lowercase() == t))
        .map(|c| c.id.as_str())
        .collect();
    match hits.len() {
        1 => Ok(hits
            .iter()
            .next()
            .map(|s| (*s).to_string())
            .unwrap_or_default()),
        0 => Err((
            "unknown-term",
            format!("no concept has id or label {term:?}"),
        )),
        _ => Err((
            "ambiguous-term",
            format!(
                "{term:?} names more than one concept: {}; use an id",
                hits.into_iter().collect::<Vec<_>>().join(", ")
            ),
        )),
    }
}

// ---------------------------------------------------------------- output

pub fn render(report: &Report, format: Format) -> Result<String> {
    Ok(match format {
        Format::Json => serde_json::to_string_pretty(report)?,
        Format::Text => printable(&render_text(report)),
        Format::Mermaid => printable(&render_mermaid(report)),
    })
}

/// Control characters from file text never reach a terminal.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() && c != '\n' { '?' } else { c })
        .collect()
}

fn status_name(s: Status) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn state_name(s: FragmentState) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn render_text(r: &Report) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "snapshot: {}", r.snapshot);
    let _ = writeln!(o, "glossaries: {}", r.glossaries.join(", "));
    if !r.focus.is_empty() {
        let _ = writeln!(o, "focus: {}", r.focus.join(", "));
    }
    let statuses: Vec<String> = r
        .summary
        .statuses
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect();
    let statuses = if statuses.is_empty() {
        String::new()
    } else {
        format!(" ({})", statuses.join(", "))
    };
    let _ = writeln!(
        o,
        "concepts: {}, relations: {}{statuses}",
        r.summary.concepts, r.summary.relations
    );
    let _ = writeln!(
        o,
        "errors: {}, warnings: {}",
        r.summary.errors, r.summary.warnings
    );
    for s in &r.stamped {
        let _ = writeln!(o, "stamped {s}");
    }
    if !r.diagnostics.is_empty() {
        o.push('\n');
    }
    for x in &r.diagnostics {
        let sev = match x.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let at = if x.file.is_empty() {
            String::new()
        } else {
            format!(" {}:{}", x.file, x.line)
        };
        let _ = writeln!(o, "{sev} {}{at}: {}", x.code, x.message);
    }
    if !r.relations.is_empty() {
        o.push_str("\nrelations:\n");
    }
    for rel in &r.relations {
        let _ = writeln!(
            o,
            "  {} {} {} {} ({}:{})",
            status_name(rel.status),
            rel.subject,
            rel.predicate,
            rel.object,
            rel.file,
            rel.line
        );
        for f in &rel.evidence {
            let mut extra = String::new();
            if let Some(s) = &f.suggested_lines {
                let _ = write!(extra, ", now at {s}?");
            }
            if let Some(reason) = &f.reason {
                let _ = write!(extra, ", {reason}");
            }
            let _ = writeln!(
                o,
                "    {} {}:{} (row {}:{}{extra})",
                state_name(f.state),
                f.source,
                f.lines,
                f.file,
                f.line
            );
        }
        if rel.status == Status::Unreviewed || rel.status == Status::ReviewRequired {
            if let Some(dg) = &rel.review_digest {
                let _ = writeln!(o, "    review digest {dg}");
            }
        }
    }
    o
}

fn node(id: &str) -> String {
    format!("n_{}", id.replace('-', "_"))
}

fn render_mermaid(r: &Report) -> String {
    let mut o = String::from("flowchart LR\n");
    for c in &r.concepts {
        let _ = writeln!(
            o,
            "  {}[\"{}\"]",
            node(&c.id),
            c.pref_label.replace('"', "#quot;")
        );
    }
    for rel in &r.relations {
        let mut label = rel.predicate.to_string();
        if rel.status != Status::Confirmed {
            let _ = write!(label, " ({})", status_name(rel.status));
        }
        let arrow = match (rel.predicate == "related", rel.status == Status::Confirmed) {
            (true, true) => "---",
            (true, false) => "-.-",
            (false, true) => "-->",
            (false, false) => "-.->",
        };
        let _ = writeln!(
            o,
            "  {} {arrow}|{label}| {}",
            node(&rel.subject),
            node(&rel.object)
        );
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_index::test_support::{git_in, git_repo, write};

    const GLOSSARY: &str = "---\ndescription: Synthetic glossary\ntype: Glossary\n---\n\
# Glossary\n\n## Entry format\n\n```md\n### Example\n\nNot a term.\n\n- id: example\n```\n\n\
## Vehicles\n\n\
### Vehicle\n\nA machine that carries people or goods.\n\n- id: vehicle\n\n\
### Bicycle\n\nA vehicle with two wheels driven by pedals.\n\n- id: bicycle\n- altLabel: Bike\n- broaderGeneric: vehicle\n- related: `pedal`\n\n\
### Pedal\n\nA lever pushed by the foot.\n\n- id: pedal\n- scopeNote: Not the brake pedal of a car.\n\n\
### Wheel\n\nA round part that turns on an axle.\n\n- id: wheel\n- broaderPartitive: bicycle\n\n\
### Tandem\n\nA bicycle for two riders seated in line.\n\n- id: tandem\n- broader: bicycle\n";

    const FACTS: &str = "# Facts\n\n## Bicycles\n\nA bicycle has two wheels.\nRiders push the pedals.\n\n## Tandems\n\nA tandem is a bicycle for two.\n";

    fn evidence(rows: &[&str]) -> String {
        let mut s = String::from(
            "---\ntype: GlossaryEvidence\n---\n# Evidence\n\n\
             | subject | predicate | object | source | lines | hash | reviewed |\n\
             |---|---|---|---|---|---|---|\n",
        );
        for r in rows {
            s.push_str(r);
            s.push('\n');
        }
        s
    }

    fn opts() -> Options {
        Options {
            glossaries: vec!["glossary.md".to_string()],
            depth: 1,
            ..Options::default()
        }
    }

    fn rel<'a>(r: &'a Report, s: &str, p: &str, o: &str) -> &'a RelationOut {
        r.relations
            .iter()
            .find(|x| x.subject == s && x.predicate == p && x.object == o)
            .unwrap_or_else(|| panic!("no {s} {p} {o} in {:#?}", r.relations))
    }

    fn codes(r: &Report) -> Vec<&'static str> {
        r.diagnostics.iter().map(|x| x.code).collect()
    }

    #[test]
    fn parses_concepts_and_canonical_relations_from_a_field_list() {
        let dir = git_repo("okfc-parse", &[("glossary.md", GLOSSARY)]);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(r.summary.errors, 0, "{:#?}", r.diagnostics);
        let ids: Vec<&str> = r.concepts.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["bicycle", "pedal", "tandem", "vehicle", "wheel"],
            "fenced example is not a term"
        );
        assert_eq!(r.relations.len(), 4);
        // related is stored with its ends sorted, narrower-free here.
        assert_eq!(
            rel(&r, "bicycle", "related", "pedal").status,
            Status::Unsupported
        );
        rel(&r, "wheel", "broaderPartitive", "bicycle");
        rel(&r, "tandem", "broader", "bicycle");
        assert_eq!(r.exit_code(), 0);
    }

    #[test]
    fn narrower_is_stored_as_broader_and_a_restatement_is_a_warning() {
        let g = GLOSSARY.replace(
            "- id: vehicle\n",
            "- id: vehicle\n- narrowerGeneric: bicycle\n",
        );
        let dir = git_repo("okfc-inverse", &[("glossary.md", &g)]);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(r.relations.len(), 4, "{:#?}", r.relations);
        assert_eq!(codes(&r), ["duplicate-relation"]);
        assert_eq!(r.exit_code(), 0);
    }

    #[test]
    fn integrity_errors_fail_with_exit_six() {
        let g = GLOSSARY
            .replace("- id: vehicle\n", "- id: vehicle\n- broader: tandem\n")
            .replace(
                "- id: pedal\n",
                "- id: pedal\n- related: ghost\n- broader: pedal\n",
            )
            .replace("- id: wheel\n", "- id: Wheel!\n");
        let dir = git_repo("okfc-errors", &[("glossary.md", &g)]);
        let r = check(&dir, &opts()).unwrap();
        let c = codes(&r);
        for want in [
            "hierarchy-cycle",
            "unknown-target",
            "self-relation",
            "bad-id",
        ] {
            assert!(c.contains(&want), "{want} missing in {:#?}", r.diagnostics);
        }
        let cycle = r
            .diagnostics
            .iter()
            .find(|x| x.code == "hierarchy-cycle")
            .unwrap();
        assert!(
            cycle
                .message
                .contains("tandem > bicycle > vehicle > tandem")
                || cycle
                    .message
                    .contains("bicycle > vehicle > tandem > bicycle")
                || cycle
                    .message
                    .contains("vehicle > tandem > bicycle > vehicle"),
            "{}",
            cycle.message
        );
        assert_eq!(r.exit_code(), EXIT_ERRORS);
    }

    #[test]
    fn related_along_a_transitive_hierarchy_breaks_s27() {
        // tandem broader bicycle broaderGeneric vehicle: tandem related
        // vehicle has no direct broader edge but still clashes.
        let g = GLOSSARY.replace("- id: tandem\n", "- id: tandem\n- related: vehicle\n");
        let dir = git_repo("okfc-s27", &[("glossary.md", &g)]);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(codes(&r), ["related-hierarchy-clash"]);
    }

    #[test]
    fn label_rules_and_unmigrated_entries() {
        let g = format!(
            "{GLOSSARY}\n### Cycle\n\nShort for bicycle.\n\n- id: cycle\n- altLabel: Cycle\n- hiddenLabel: bike\n\n\
             ### Studio\n\nAn old entry.\n_Avoid_: \"Studio\" alone\n\n### Gear\n\n- id: gear\n- colour: red\n"
        );
        let dir = git_repo("okfc-labels", &[("glossary.md", &g)]);
        let r = check(&dir, &opts()).unwrap();
        let c = codes(&r);
        assert!(c.contains(&"label-clash"), "{c:?}");
        assert!(c.contains(&"unmigrated"), "{c:?}");
        assert!(c.contains(&"missing-definition"), "{c:?}");
        assert!(c.contains(&"unknown-field"), "{c:?}");
        // "bike" is Bicycle's altLabel and Cycle's hiddenLabel: hidden labels
        // are not compared across concepts, so no shared-label for it.
        assert!(!c.contains(&"shared-label"), "{c:?}");
    }

    #[test]
    fn stamp_fills_hashes_then_review_confirms_and_an_edit_goes_stale() {
        let ev = evidence(&[
            "| bicycle | broaderGeneric | vehicle | facts.md | 5 | | |",
            "| tandem | broader | bicycle | facts.md | 10 | - | |",
        ]);
        let dir = git_repo(
            "okfc-stamp",
            &[
                ("glossary.md", GLOSSARY),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&r, "bicycle", "broaderGeneric", "vehicle").status,
            Status::Unstamped
        );
        assert!(r.stamped.is_empty());

        let mut o = opts();
        o.stamp = true;
        let r = check(&dir, &o).unwrap();
        assert_eq!(r.stamped.len(), 2, "{r:#?}");
        let b = rel(&r, "bicycle", "broaderGeneric", "vehicle");
        assert_eq!(b.status, Status::Unreviewed);
        let digest = b.review_digest.clone().unwrap();
        // A second stamp changes nothing.
        let again = check(&dir, &o).unwrap();
        assert!(again.stamped.is_empty());

        // Record the review of one relation.
        let text = std::fs::read_to_string(dir.join("glossary.evidence.md")).unwrap();
        let line = text
            .lines()
            .find(|l| l.contains("| bicycle |"))
            .unwrap()
            .to_string();
        let reviewed = line.strip_suffix("| |").unwrap().to_string() + &format!("| {digest} |");
        let text = text.replace(&line, &reviewed);
        write(&dir, "glossary.evidence.md", &text);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(r.summary.errors, 0, "{:#?}", r.diagnostics);
        assert_eq!(
            rel(&r, "bicycle", "broaderGeneric", "vehicle").status,
            Status::Confirmed
        );

        // Change the cited line: stale, exit 7.
        write(
            &dir,
            "facts.md",
            &FACTS.replace("two wheels", "three wheels"),
        );
        let r = check(&dir, &opts()).unwrap();
        let b = rel(&r, "bicycle", "broaderGeneric", "vehicle");
        assert_eq!(b.status, Status::Stale);
        assert_eq!(b.evidence[0].state, FragmentState::Stale);
        assert_eq!(r.exit_code(), EXIT_STALE);

        // Restore the line but change the definition: review required.
        write(&dir, "facts.md", FACTS);
        write(
            &dir,
            "glossary.md",
            &GLOSSARY.replace("driven by pedals", "driven by a motor"),
        );
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&r, "bicycle", "broaderGeneric", "vehicle").status,
            Status::ReviewRequired
        );
    }

    #[test]
    fn a_shifted_line_is_moved_and_a_line_under_another_heading_does_not_match() {
        let ev = evidence(&["| tandem | broader | bicycle | facts.md | 10 | | |"]);
        let dir = git_repo(
            "okfc-moved",
            &[
                ("glossary.md", GLOSSARY),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        stamp_all(&dir);
        review_all(&dir);
        write(
            &dir,
            "facts.md",
            &FACTS.replace("# Facts\n", "# Facts\n\nIntro line.\n"),
        );
        let r = check(&dir, &opts()).unwrap();
        let t = rel(&r, "tandem", "broader", "bicycle");
        assert_eq!(t.evidence[0].state, FragmentState::Moved);
        assert_eq!(t.evidence[0].suggested_lines.as_deref(), Some("12"));
        assert_eq!(t.status, Status::Confirmed, "a move keeps the review");
        assert_eq!(r.exit_code(), 0);
        // --stamp writes the new line number; the review still holds.
        let r = stamp_all(&dir);
        assert_eq!(r.stamped.len(), 1);
        let t = rel(&r, "tandem", "broader", "bicycle");
        assert_eq!(
            (t.evidence[0].state, t.evidence[0].lines.as_str()),
            (FragmentState::Fresh, "12")
        );
        assert_eq!(t.status, Status::Confirmed);
        // Moving back puts the recorded range on a blank line: still found.
        write(&dir, "facts.md", FACTS);
        let r = stamp_all(&dir);
        let t = rel(&r, "tandem", "broader", "bicycle");
        assert_eq!(
            (t.evidence[0].state, t.evidence[0].lines.as_str()),
            (FragmentState::Fresh, "10")
        );
        assert_eq!(t.status, Status::Confirmed);
        write(
            &dir,
            "facts.md",
            &FACTS.replace("# Facts\n", "# Facts\n\nIntro line.\n"),
        );
        stamp_all(&dir);
        // Same words under a different heading: not the same fragment.
        let other = FACTS
            .replace("# Facts\n", "# Facts\n\nIntro line.\n")
            .replace("## Tandems", "## Other");
        write(&dir, "facts.md", &other);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&r, "tandem", "broader", "bicycle").evidence[0].state,
            FragmentState::Stale
        );
    }

    #[test]
    fn every_fragment_must_be_fresh_and_bad_rows_are_errors() {
        let ev = evidence(&[
            "| bicycle | related | pedal | facts.md | 6 | | |",
            "| pedal | related | bicycle | facts.md | 99 | | |",
            "| bicycle | related | wheel | facts.md | 5 | | |",
            "| bicycle | sibling | pedal | facts.md | 5 | | |",
            "| tandem | broader | bicycle | ../outside.md | 1 | | |",
            "| tandem | broader | bicycle | https://example.org/tandem | | | |",
        ]);
        let dir = git_repo(
            "okfc-rows",
            &[
                ("glossary.md", GLOSSARY),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        let r = check(&dir, &opts()).unwrap();
        let c = codes(&r);
        assert!(c.contains(&"evidence-orphan"), "{c:?}");
        assert!(
            c.iter().filter(|x| **x == "evidence-row").count() == 2,
            "{:#?}",
            r.diagnostics
        );
        let p = rel(&r, "bicycle", "related", "pedal");
        assert_eq!(p.evidence.len(), 2, "both directions feed one relation");
        assert_eq!(p.status, Status::Stale, "one missing fragment is enough");
        // A row with a bad path still counts, as a missing fragment.
        let t = rel(&r, "tandem", "broader", "bicycle");
        assert_eq!(t.evidence.len(), 2);
        assert_eq!(t.evidence[0].state, FragmentState::Missing);
        assert_eq!(t.evidence[1].state, FragmentState::External);
        assert_eq!(t.status, Status::Stale);
    }

    #[test]
    fn ref_mode_reads_the_commit_not_the_working_tree() {
        let ev = evidence(&["| tandem | broader | bicycle | facts.md | 10 | | |"]);
        let dir = git_repo(
            "okfc-ref",
            &[
                ("glossary.md", GLOSSARY),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        let mut o = opts();
        o.stamp = true;
        check(&dir, &o).unwrap();
        git_in(&dir, &["commit", "-qam", "stamp"]);
        write(&dir, "facts.md", "# Facts\n\nAll gone.\n");
        let mut o = opts();
        o.git_ref = Some("HEAD".to_string());
        let r = check(&dir, &o).unwrap();
        assert!(r.snapshot.starts_with("HEAD "), "{}", r.snapshot);
        assert_eq!(
            rel(&r, "tandem", "broader", "bicycle").evidence[0].state,
            FragmentState::Fresh
        );
        let wt = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&wt, "tandem", "broader", "bicycle").status,
            Status::Stale
        );
        o.stamp = true;
        assert!(check(&dir, &o).is_err(), "--stamp with --ref is refused");
    }

    #[test]
    fn a_symlinked_source_is_never_read() {
        let outside = std::env::temp_dir().join(format!("okfc-out-{}.md", uuid::Uuid::new_v4()));
        std::fs::write(&outside, "secret\n").unwrap();
        let ev = evidence(&["| tandem | broader | bicycle | link.md | 1 | | |"]);
        let dir = git_repo(
            "okfc-link",
            &[("glossary.md", GLOSSARY), ("glossary.evidence.md", &ev)],
        );
        std::os::unix::fs::symlink(&outside, dir.join("link.md")).unwrap();
        let r = check(&dir, &opts()).unwrap();
        let f = &rel(&r, "tandem", "broader", "bicycle").evidence[0];
        assert_eq!(f.state, FragmentState::Missing);
        assert!(f.actual.is_none());
    }

    #[test]
    fn term_focus_limits_output_and_mermaid_marks_unconfirmed_edges() {
        let dir = git_repo("okfc-focus", &[("glossary.md", GLOSSARY)]);
        let mut o = opts();
        o.terms = vec!["Bike".to_string()];
        let r = check(&dir, &o).unwrap();
        assert_eq!(r.focus, ["bicycle"]);
        let ids: Vec<&str> = r.concepts.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["bicycle", "pedal", "tandem", "vehicle", "wheel"]);
        o.terms = vec!["pedal".to_string()];
        o.depth = 1;
        let r = check(&dir, &o).unwrap();
        let ids: Vec<&str> = r.concepts.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["bicycle", "pedal"]);
        let m = render(&r, Format::Mermaid).unwrap();
        assert!(
            m.contains("n_bicycle -.-|related (unsupported)| n_pedal"),
            "{m}"
        );
        o.terms = vec!["nothing".to_string()];
        let r = check(&dir, &o).unwrap();
        assert_eq!(codes(&r), ["unknown-term"]);
    }

    fn stamp_all(dir: &Path) -> Report {
        let mut o = opts();
        o.stamp = true;
        check(dir, &o).unwrap()
    }

    /// Put each relation's current review digest into its rows.
    fn review_all(dir: &Path) {
        let r = check(dir, &opts()).unwrap();
        let mut text = std::fs::read_to_string(dir.join("glossary.evidence.md")).unwrap();
        for rel in &r.relations {
            let Some(dg) = &rel.review_digest else {
                continue;
            };
            for f in &rel.evidence {
                let line = text.lines().nth(f.line - 1).unwrap().to_string();
                let new = line
                    .strip_suffix("| |")
                    .map_or(line.clone(), |l| format!("{l}| {dg} |"));
                text = text.replacen(&line, &new, 1);
            }
        }
        write(dir, "glossary.evidence.md", &text);
    }

    #[test]
    fn stamp_never_overwrites_a_mismatch_and_keeps_line_endings_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let ev = evidence(&[
            "| bicycle | broaderGeneric | vehicle | facts.md | 5 | 0000000000000000 | |",
            "| tandem | broader | bicycle | facts.md | 10 | | |",
        ])
        .replace('\n', "\r\n");
        let dir = git_repo(
            "okfc-crlf",
            &[
                ("glossary.md", GLOSSARY),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        let path = dir.join("glossary.evidence.md");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let r = stamp_all(&dir);
        assert_eq!(r.stamped.len(), 1, "{:?}", r.stamped);
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("| 0000000000000000 |"), "{after}");
        assert_eq!(after.matches("\r\n").count(), ev.matches("\r\n").count());
        assert_eq!(
            after.len(),
            ev.len() + HASH_HEX + 1,
            "only the hash cell changed"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            rel(&r, "bicycle", "broaderGeneric", "vehicle").status,
            Status::Stale
        );
        assert_eq!(r.exit_code(), EXIT_STALE);
    }

    #[test]
    fn a_rename_keeps_the_review_but_any_prose_change_needs_a_new_one() {
        let g = GLOSSARY.replace(
            "driven by pedals.\n",
            "driven by pedals.\n\nIt never has a motor.\n",
        );
        let ev = evidence(&["| tandem | broader | bicycle | facts.md | 10 | | |"]);
        let dir = git_repo(
            "okfc-rename",
            &[
                ("glossary.md", &g),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        stamp_all(&dir);
        review_all(&dir);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&r, "tandem", "broader", "bicycle").status,
            Status::Confirmed
        );
        write(
            &dir,
            "glossary.md",
            &g.replace("### Bicycle", "### Push bike"),
        );
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&r, "tandem", "broader", "bicycle").status,
            Status::Confirmed
        );
        write(
            &dir,
            "glossary.md",
            &g.replace("never has a motor", "always has a motor"),
        );
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&r, "tandem", "broader", "bicycle").status,
            Status::ReviewRequired
        );
    }

    #[test]
    fn heading_text_cannot_imitate_heading_structure_and_setext_counts() {
        let nested = Doc::new("# A\n## B\nA is a B.\n".to_string());
        let flat = Doc::new("# A > B\n\nA is a B.\n".to_string());
        assert_ne!(nested.hash(3, 3), flat.hash(3, 3));
        let setext = Doc::new("Title\n=====\n\nBody.\n".to_string());
        assert!(setext.paths[3].contains("Title"), "{:?}", setext.paths);
        let plain = Doc::new("Body.\n".to_string());
        assert_ne!(setext.hash(4, 4), plain.hash(1, 1));
    }

    #[test]
    fn evidence_table_problems_are_errors_and_pipeless_rows_count() {
        let ev = evidence(&[
            "| tandem | broader | bicycle | facts.md | 10 | | |",
            "tandem | broader | bicycle | facts.md | 99 | | |",
        ]);
        let dir = git_repo(
            "okfc-table",
            &[
                ("glossary.md", GLOSSARY),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        let r = check(&dir, &opts()).unwrap();
        let t = rel(&r, "tandem", "broader", "bicycle");
        assert_eq!(t.evidence.len(), 2, "a row without outer pipes is read");
        assert_eq!(t.status, Status::Stale);
        write(
            &dir,
            "glossary.evidence.md",
            &ev.replace("| reviewed |", "| review |"),
        );
        let r = check(&dir, &opts()).unwrap();
        assert!(
            codes(&r).contains(&"evidence-table"),
            "{:#?}",
            r.diagnostics
        );
        write(
            &dir,
            "glossary.evidence.md",
            "---\ntype: GlossaryEvidence\n---\n# Evidence\n",
        );
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(codes(&r), ["evidence-table"]);
    }

    #[test]
    fn orphan_rows_are_not_stamped_and_conflicting_reviews_never_confirm() {
        let ev = evidence(&[
            "| bicycle | related | wheel | facts.md | 5 | | |",
            "| tandem | broader | bicycle | facts.md | 10 | | |",
            "| bicycle | narrower | tandem | facts.md | 5 | | |",
        ]);
        let dir = git_repo(
            "okfc-conflict",
            &[
                ("glossary.md", GLOSSARY),
                ("facts.md", FACTS),
                ("glossary.evidence.md", &ev),
            ],
        );
        let r = stamp_all(&dir);
        assert_eq!(r.stamped.len(), 2, "the orphan row stays unstamped");
        review_all(&dir);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(
            rel(&r, "tandem", "broader", "bicycle").status,
            Status::Confirmed
        );
        let text = std::fs::read_to_string(dir.join("glossary.evidence.md")).unwrap();
        let dg = rel(&r, "tandem", "broader", "bicycle")
            .review_digest
            .clone()
            .unwrap();
        for wrong in [1, 2] {
            let mut n = 0;
            let changed: Vec<String> = text
                .lines()
                .map(|l| {
                    if l.contains(&dg) {
                        n += 1;
                        if n == wrong {
                            return l.replace(&dg, "ffffffffffffffff");
                        }
                    }
                    l.to_string()
                })
                .collect();
            write(&dir, "glossary.evidence.md", &(changed.join("\n") + "\n"));
            let r = check(&dir, &opts()).unwrap();
            assert_eq!(
                rel(&r, "tandem", "broader", "bicycle").status,
                Status::ReviewRequired,
                "wrong digest in row {wrong}"
            );
            assert!(codes(&r).contains(&"evidence-review-mismatch"));
        }
    }

    #[test]
    fn legacy_entries_with_prose_bullets_stay_unmigrated() {
        let g = format!(
            "{GLOSSARY}\n### Legacy\n\nOld entry.\n\n- https://example.org/legacy\n- Note: kept as prose\n"
        );
        let dir = git_repo("okfc-legacy", &[("glossary.md", &g)]);
        let r = check(&dir, &opts()).unwrap();
        assert_eq!(codes(&r), ["unmigrated"], "{:#?}", r.diagnostics);
        assert_eq!(r.exit_code(), 0);
    }

    #[test]
    fn sources_must_be_tracked_outside_git_and_not_the_glossary() {
        let ev = evidence(&[
            "| tandem | broader | bicycle | .git/config | 1 | | |",
            "| tandem | broader | bicycle | secret.md | 1 | | |",
            "| tandem | broader | bicycle | glossary.md | 30 | | |",
        ]);
        let dir = git_repo(
            "okfc-tracked",
            &[("glossary.md", GLOSSARY), ("glossary.evidence.md", &ev)],
        );
        write(&dir, "secret.md", "token\n");
        let r = stamp_all(&dir);
        assert!(
            r.stamped.is_empty(),
            "rows with errors are never stamped: {:?}",
            r.stamped
        );
        let c = codes(&r);
        assert!(
            c.contains(&"evidence-row") && c.contains(&"self-citation"),
            "{c:?}"
        );
        let t = rel(&r, "tandem", "broader", "bicycle");
        assert_eq!(t.evidence[0].state, FragmentState::Missing);
        assert_eq!(t.evidence[1].state, FragmentState::Missing);
        assert!(t.evidence[1]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("not tracked"));
        assert!(t.evidence[1].actual.is_none());
    }

    #[test]
    fn ref_mode_paths_are_literal_and_stay_in_the_repo_folder() {
        let dir = git_repo(
            "okfc-literal",
            &[("glossary.md", GLOSSARY), ("docs/readme.md", "# Docs\n")],
        );
        let mut o = opts();
        o.git_ref = Some("HEAD".to_string());
        o.glossaries = vec![":(top)glossary.md".to_string()];
        assert!(check(&dir.join("docs"), &o).is_err());
        o.glossaries = vec!["glossary.md".to_string()];
        assert!(check(&dir, &o).is_ok());
    }

    #[test]
    fn huge_depth_ends_and_repeated_glossaries_count_once() {
        let mut g = GLOSSARY.replace(
            "- broaderGeneric: vehicle\n",
            "- broaderGeneric: vehicle\n- broader: vehicle\n",
        );
        g.push('\n');
        let dir = git_repo("okfc-depth", &[("glossary.md", &g)]);
        let mut o = opts();
        o.terms = vec!["pedal".to_string()];
        o.depth = usize::MAX;
        o.glossaries = vec!["glossary.md".to_string(), "glossary.md".to_string()];
        let r = check(&dir, &o).unwrap();
        assert_eq!(r.concepts.len(), 5);
        assert_eq!(codes(&r), ["overlapping-hierarchy"], "{:#?}", r.diagnostics);
    }

    #[test]
    fn heading_text_keeps_a_literal_hash() {
        assert_eq!(atx("### C#"), Some((3, "C#".to_string())));
        assert_eq!(atx("### Title ##"), Some((3, "Title".to_string())));
        assert_eq!(atx("####### seven"), None);
    }
}
