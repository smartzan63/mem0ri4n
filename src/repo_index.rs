//! Repo index: a read-only, derived index over a git repo's tracked
//! markdown, cut at headings, so an agent can search a repo by meaning and get
//! back a path and line range to open. The repo files stay the source of
//! truth; only `index_repo` (the `index-repo` subcommand) writes these rows,
//! and they live in `repo_sections`, never in `memories`. Cut, exclude and
//! lease rules: docs/DECISIONS.md and docs/indexing.md.

pub use crate::domain::IndexProgress;
use crate::embedding::Embedder;
use crate::storage::{FileMeta, LeaseOp, LeaseOutcome, RepoHash, RepoLease, RepoRow, Store};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Max chars of one embed input INCLUDING the provider's document prefix.
/// Measured limit on the test server: 2048 tokens (7352 chars of English
/// markdown fit, 7353 did not). 3000 leaves room for dense text.
pub const EMBED_BUDGET_CHARS: usize = 3000;
/// Sections whose body is shorter than this merge into a neighbour.
pub const MERGE_BELOW_CHARS: usize = 300;
/// Overlap carried from one split piece into the next.
pub const OVERLAP_CHARS: usize = 200;
/// Heading paths longer than this are cut (chars) in the embed prefix.
pub const HEADING_PREFIX_MAX: usize = 300;
/// Texts per embed request.
pub const EMBED_BATCH: usize = 32;
/// Pending texts that trigger an embed + write wave.
const WAVE_TEXTS: usize = 256;
/// How many times a too-large piece is halved before giving up.
pub const MAX_HALVINGS: u32 = 3;
/// Snippet length (chars) in search hits.
pub const SNIPPET_CHARS: usize = 200;

/// One row-to-be: a section piece or the file row.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub key: String,
    pub heading_path: String,
    pub kind: &'static str,
    pub start_line: u32,
    pub end_line: u32,
    /// Stored content: the section text without the heading-path prefix.
    pub text: String,
    /// Heading path as sent to the embedder (cut to `HEADING_PREFIX_MAX`).
    pub prefix: String,
}

impl Piece {
    /// What the embedder receives (the provider adds its doc prefix).
    pub fn embed_input(&self) -> String {
        join_input(&self.prefix, &self.text)
    }
}

fn join_input(prefix: &str, text: &str) -> String {
    format!("{prefix}\n\n{text}")
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

pub(crate) fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn tail_chars(s: &str, n: usize) -> String {
    let total = chars(s);
    s.chars().skip(total.saturating_sub(n)).collect()
}

pub(crate) fn fence_of(line: &str) -> Option<(char, usize)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let t = &line[indent..];
    let c = t.chars().next()?;
    if c != '`' && c != '~' {
        return None;
    }
    let run = t.chars().take_while(|&x| x == c).count();
    (run >= 3).then_some((c, run))
}

/// `Some((level, text))` for an ATX heading of level 1-3.
fn heading_of(line: &str) -> Option<(usize, String)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let t = &line[indent..];
    let level = t.chars().take_while(|&c| c == '#').count();
    if !(1..=3).contains(&level) {
        return None;
    }
    let rest = &t[level..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim().to_string();
    Some((level, text))
}

fn unquote(v: &str) -> String {
    let v = v.trim();
    let q = v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')));
    if q {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

struct RawSection {
    path: String,
    start_line: u32,
    /// (1-based line number, text): body lines, and the heading lines of
    /// sections merged into this one.
    lines: Vec<(u32, String)>,
}

impl RawSection {
    fn body_chars(&self) -> usize {
        self.lines.iter().map(|(_, l)| chars(l.trim())).sum()
    }
    fn end_line(&self) -> u32 {
        self.lines
            .iter()
            .rev()
            .find(|(_, l)| !l.trim().is_empty())
            .map_or(self.start_line, |(n, _)| *n)
            .max(self.start_line)
    }
}

/// Cut one markdown file into rows. `budget` = `EMBED_BUDGET_CHARS` minus the
/// provider's document prefix length (chars).
pub fn cut_markdown(path: &str, text: &str, budget: usize) -> Vec<Piece> {
    let lines: Vec<&str> = text.lines().collect();
    let (meta, first) = frontmatter(&lines);
    let description = Some(meta.description).filter(|d| !d.is_empty());

    // Pass 1: classify lines (heading or not), honouring fences.
    let mut fence: Option<(char, usize)> = None;
    let mut headings: Vec<Option<(usize, String)>> = vec![None; lines.len()];
    for (i, line) in lines.iter().enumerate().skip(first) {
        if let Some((c, n)) = fence {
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
            continue;
        }
        headings[i] = heading_of(line);
    }
    let stem = Path::new(path)
        .file_name()
        .map_or_else(|| path.to_string(), |f| f.to_string_lossy().to_string());
    let stem = stem.strip_suffix(".md").unwrap_or(&stem).to_string();
    let title = headings
        .iter()
        .flatten()
        .find(|(l, _)| *l == 1)
        .map(|(_, t)| t.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| stem.clone());

    // Pass 2: raw sections.
    let mut h = [title.clone(), String::new(), String::new()];
    let path_of = |h: &[String; 3]| {
        h.iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" > ")
    };
    let mut raws: Vec<RawSection> = vec![RawSection {
        path: title.clone(),
        start_line: line_no(first + 1),
        lines: Vec::new(),
    }];
    for (i, line) in lines.iter().enumerate().skip(first) {
        let n = line_no(i + 1);
        match &headings[i] {
            Some((level, text)) => {
                h[level - 1] = if *level == 1 && text.is_empty() {
                    title.clone()
                } else {
                    text.clone()
                };
                for slot in h.iter_mut().skip(*level) {
                    slot.clear();
                }
                raws.push(RawSection {
                    path: path_of(&h),
                    start_line: n,
                    lines: vec![(n, line.to_string())],
                });
            }
            None => {
                if let Some(last) = raws.last_mut() {
                    last.lines.push((n, line.to_string()));
                }
            }
        }
    }
    // The preamble only counts when it has text. Heading sections carry their
    // heading line at lines[0]; body size excludes it.
    if raws[0].body_chars() == 0 {
        raws.remove(0);
    }
    let body = |r: &RawSection, is_heading: bool| -> usize {
        if is_heading {
            r.lines.iter().skip(1).map(|(_, l)| chars(l.trim())).sum()
        } else {
            r.body_chars()
        }
    };

    // Pass 3: merge small sections.
    let mut merged: Vec<(RawSection, usize)> = Vec::new(); // (section, body chars)
    for r in raws {
        let is_heading = headings[(r.start_line - 1) as usize].is_some();
        let b = body(&r, is_heading);
        if let Some((last, last_b)) = merged.last_mut() {
            if b < MERGE_BELOW_CHARS || *last_b < MERGE_BELOW_CHARS {
                last.lines.extend(r.lines);
                *last_b += b;
                continue;
            }
        }
        merged.push((r, b));
    }

    // Pass 4: keys, split, pieces.
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for (r, _) in merged {
        let ord = seen.entry(r.path.clone()).or_insert(0);
        let base_key = format!("{}#{}", r.path, ord);
        *ord += 1;
        let is_heading = headings[(r.start_line - 1) as usize].is_some();
        let body_lines: Vec<(u32, String)> = r
            .lines
            .iter()
            .skip(usize::from(is_heading))
            .cloned()
            .collect();
        let prefix = take_chars(&r.path, HEADING_PREFIX_MAX);
        let avail = budget
            .saturating_sub(chars(&prefix) + 2)
            .max(OVERLAP_CHARS + 100);
        let end_line = r.end_line();
        for (k, (start, end, text)) in split_body(&body_lines, avail).into_iter().enumerate() {
            out.push(Piece {
                key: if k == 0 {
                    base_key.clone()
                } else {
                    format!("{base_key}~{k}")
                },
                heading_path: r.path.clone(),
                kind: "section",
                start_line: if k == 0 { r.start_line } else { start },
                end_line: if k == 0 && end == 0 {
                    end_line
                } else {
                    end.max(start)
                },
                text,
                prefix: prefix.clone(),
            });
        }
    }

    // The file row, only for a described file: without a
    // description its vector matched on the title alone and showed up as an
    // empty search hit next to the first section.
    if let Some(description) = description {
        let prefix = take_chars(&title, HEADING_PREFIX_MAX);
        let avail = budget.saturating_sub(chars(&prefix) + 2);
        out.push(Piece {
            key: "@file".to_string(),
            heading_path: title,
            kind: "file",
            start_line: 1,
            end_line: line_no(lines.len().max(1)),
            text: take_chars(&description, avail),
            prefix,
        });
    }
    out
}

/// The OKF frontmatter of a markdown file, empty when it has none.
pub fn file_meta(text: &str) -> FileMeta {
    let lines: Vec<&str> = text.lines().collect();
    frontmatter(&lines).0
}

/// YAML frontmatter: `---` on the first line up to the next `---` or `...`.
/// Returns the fields this index reads and the index of the first body line
/// (0 without frontmatter). Not a YAML parser: `key: value` lines, `tags` as
/// a flow list (`[a, b]`), a block list (`- a` lines) or one bare value.
pub(crate) fn frontmatter(lines: &[&str]) -> (FileMeta, usize) {
    let mut meta = FileMeta::default();
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return (meta, 0);
    }
    let Some(end) = lines[1..]
        .iter()
        .position(|l| matches!(l.trim_end(), "---" | "..."))
    else {
        return (meta, 0);
    };
    let close = end + 1;
    let mut in_tags = false;
    for l in &lines[1..close] {
        if in_tags {
            if let Some(item) = l.trim_start().strip_prefix("- ") {
                meta.tags.push(unquote(item));
                continue;
            }
            if l.starts_with([' ', '\t']) || l.trim().is_empty() {
                continue;
            }
            in_tags = false;
        }
        let Some((key, value)) = l.split_once(':') else {
            continue;
        };
        if key.starts_with([' ', '\t']) {
            continue;
        }
        let value = value.trim();
        match key.trim() {
            "description" => meta.description = unquote(value),
            "type" => meta.doc_type = unquote(value),
            "updated" => meta.updated = unquote(value),
            "status" => meta.status = unquote(value),
            "tags" => {
                if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
                    meta.tags = inner
                        .split(',')
                        .map(unquote)
                        .filter(|t| !t.is_empty())
                        .collect();
                } else if value.is_empty() {
                    in_tags = true;
                } else {
                    meta.tags = vec![unquote(value)];
                }
            }
            _ => {}
        }
    }
    (meta, close + 1)
}

/// Split body lines into pieces of at most `avail` chars each:
/// (`start_line`, `end_line`, text). One piece when it fits. `end_line` 0 means
/// "no body" (a heading-only section).
fn split_body(lines: &[(u32, String)], avail: usize) -> Vec<(u32, u32, String)> {
    // Paragraphs: runs of non-blank lines.
    let mut paras: Vec<(u32, u32, String)> = Vec::new();
    let mut cur: Option<(u32, u32, String)> = None;
    for (n, l) in lines {
        if l.trim().is_empty() {
            if let Some(p) = cur.take() {
                paras.push(p);
            }
        } else if let Some((_, e, t)) = cur.as_mut() {
            *e = *n;
            t.push('\n');
            t.push_str(l);
        } else {
            cur = Some((*n, *n, l.clone()));
        }
    }
    if let Some(p) = cur.take() {
        paras.push(p);
    }
    if paras.is_empty() {
        return vec![(0, 0, String::new())];
    }
    let whole = paras
        .iter()
        .map(|p| p.2.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    if chars(&whole) <= avail {
        return vec![(paras[0].0, paras[paras.len() - 1].1, whole)];
    }

    let fresh_max = avail - OVERLAP_CHARS - 2;
    // Units no longer than fresh_max (a huge paragraph is hard-split).
    let mut units: Vec<(u32, u32, String)> = Vec::new();
    for (s, e, t) in paras {
        if chars(&t) <= fresh_max {
            units.push((s, e, t));
        } else {
            let cs: Vec<char> = t.chars().collect();
            for c in cs.chunks(fresh_max) {
                units.push((s, e, c.iter().collect()));
            }
        }
    }
    let mut fresh: Vec<(u32, u32, String)> = Vec::new();
    for (s, e, t) in units {
        if let Some((_, pe, pt)) = fresh.last_mut() {
            if chars(pt) + 2 + chars(&t) <= fresh_max {
                pt.push_str("\n\n");
                pt.push_str(&t);
                *pe = e;
                continue;
            }
        }
        fresh.push((s, e, t));
    }
    let mut out = Vec::with_capacity(fresh.len());
    for i in 0..fresh.len() {
        let (s, e, t) = &fresh[i];
        if i == 0 {
            out.push((*s, *e, t.clone()));
        } else {
            let overlap = tail_chars(&fresh[i - 1].2, OVERLAP_CHARS);
            out.push((*s, *e, format!("{overlap}\n\n{t}")));
        }
    }
    out
}

fn sha256_hex(s: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(s.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// Line numbers are stored as u32; a file past 4 billion lines saturates.
fn line_no(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn is_too_large(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}").to_lowercase();
    ["too large", "too long", "context length", "maximum context"]
        .iter()
        .any(|p| m.contains(p))
}

/// Split at the paragraph break nearest the middle, else at the char middle.
fn halve(text: &str) -> Vec<String> {
    let cs: Vec<char> = text.chars().collect();
    if cs.len() < 2 {
        return vec![text.to_string()];
    }
    let mid = cs.len() / 2;
    let breaks: Vec<usize> = (1..cs.len())
        .filter(|&i| cs[i - 1] == '\n' && cs[i] == '\n')
        .collect();
    let cut = breaks
        .iter()
        .copied()
        .filter(|&i| i > cs.len() / 4 && i < cs.len() * 3 / 4)
        .min_by_key(|&i| i.abs_diff(mid))
        .unwrap_or(mid);
    let (a, b) = cs.split_at(cut);
    vec![
        a.iter().collect::<String>().trim().to_string(),
        b.iter().collect::<String>().trim().to_string(),
    ]
}

/// Embed one piece; on a too-large error halve every fragment (heading-path
/// prefix kept on each) and retry, up to `MAX_HALVINGS` times. The fragments'
/// vectors are averaged and normalized, so the piece stays ONE row with the
/// hash of its un-halved input and a rerun does not re-embed it.
pub async fn embed_one(
    embedder: &Embedder,
    prefix: &str,
    text: &str,
    calls: &mut usize,
) -> Result<Vec<f32>> {
    let mut frags = vec![text.to_string()];
    let mut attempt = 0;
    loop {
        let inputs: Vec<String> = frags.iter().map(|f| join_input(prefix, f)).collect();
        *calls += 1;
        match embedder.embed_pieces(&inputs).await {
            Ok(vs) => {
                let mut avg = vec![0.0f32; vs[0].len()];
                for v in &vs {
                    for (a, x) in avg.iter_mut().zip(v) {
                        *a += x;
                    }
                }
                crate::embedding::normalize(&mut avg);
                if attempt > 0 {
                    tracing::info!(halvings = attempt, fragments = frags.len(), %prefix, "embedded after halving");
                }
                return Ok(avg);
            }
            Err(e) if is_too_large(&e) && attempt < MAX_HALVINGS => {
                tracing::warn!(attempt, fragments = frags.len(), %prefix, error = %format!("{e:#}"), "embed input too large, halving");
                frags = frags.iter().flat_map(|f| halve(f)).collect();
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Embed (prefix, text) items in batches of `EMBED_BATCH`. A batch rejected as
/// too large falls back to one `embed_one` per item.
async fn embed_all(
    embedder: &Embedder,
    items: &[(String, String)],
    calls: &mut usize,
) -> Result<Vec<Vec<f32>>> {
    let mut out = Vec::with_capacity(items.len());
    for batch in items.chunks(EMBED_BATCH) {
        let inputs: Vec<String> = batch.iter().map(|(p, t)| join_input(p, t)).collect();
        *calls += 1;
        match embedder.embed_pieces(&inputs).await {
            Ok(vs) => out.extend(vs),
            Err(e) if is_too_large(&e) => {
                tracing::warn!(batch = batch.len(), "batch too large, embedding one by one");
                for (p, t) in batch {
                    out.push(embed_one(embedder, p, t, calls).await?);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct IndexConfig {
    pub repo_path: PathBuf,
    pub scope: String,
    pub name: String,
    /// Model label stored per row; a mismatch re-embeds like a hash change.
    pub model: String,
    /// Chars the provider prepends to every document (17 for ollama's
    /// `search_document: `), subtracted from `EMBED_BUDGET_CHARS`.
    pub doc_prefix_chars: usize,
    /// Glob patterns of repo-relative paths to leave out (see `glob_match`).
    pub excludes: Vec<String>,
    /// Allow a run whose clone is behind or lacks the store's commit
    /// (`MEM0RI4N_INDEX_ALLOW_REWIND=1`); otherwise such a run skips.
    pub allow_rewind: bool,
    /// How much this run may embed (`MEM0RI4N_INDEX_SELF`). Remote runs
    /// pass `All`: the policy governs a machine indexing its own db.
    pub policy: SelfPolicy,
    /// None: read the working tree (local mode, uncommitted edits count).
    /// Some(ref): read files from git at that ref only (remote mode), never
    /// from the working tree.
    pub git_ref: Option<String>,
    /// The provider's document prefix text: part of the config
    /// fingerprint, so a changed prefix is seen by `--check`.
    pub doc_prefix: String,
    /// Personal or team: a team source on a local ref never rewinds over a
    /// commit the store holds; on a remote-tracking ref it follows an
    /// upstream force push after a successful fetch.
    pub kind: RepoKind,
    /// `MEM0RI4N_INDEX_SELF_MAX_LOAD`: skip a local run while the 1-minute
    /// load average is above this. None: no gate (remote runs, webhook).
    pub max_load: Option<f64>,
}

/// What a repo list entry is (`repos.json` `kind`). Personal: one
/// owner's live notes, indexed from `HEAD` of the default branch, so it may
/// rewind over that owner's rewritten unpushed commits. Team: published
/// text, indexed from `origin/main` by one writer; it rewinds only to
/// follow a force push of the fetched upstream branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoKind {
    Personal,
    #[default]
    Team,
}

impl RepoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RepoKind::Personal => "personal",
            RepoKind::Team => "team",
        }
    }

    pub fn parse(s: &str) -> Option<RepoKind> {
        match s {
            "personal" => Some(RepoKind::Personal),
            "team" => Some(RepoKind::Team),
            _ => None,
        }
    }
}

/// Hash of the settings that change what a run writes without changing the
/// commit: the excludes (sorted), the model, the document prefix
/// and the kind. Stored next to the commit marker; a different value makes
/// `--check` report `stale` and the next run a full pass.
///
/// The leading version moves when what a run writes changes for unchanged
/// files, so every store reports `stale` once and takes one full pass.
pub fn config_fingerprint(cfg: &IndexConfig) -> String {
    let mut ex: Vec<&str> = cfg.excludes.iter().map(|e| e.trim()).collect();
    ex.sort_unstable();
    ex.dedup();
    let input = format!(
        "v2\0{}\0{}\0{}\0{}",
        ex.join("\n"),
        cfg.model,
        cfg.doc_prefix,
        cfg.kind.as_str()
    );
    sha256_hex(&input)[..16].to_string()
}

/// Self-indexing policy (`MEM0RI4N_INDEX_SELF`), applied to local runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfPolicy {
    /// No limit.
    All,
    /// Embed at most `max_texts` texts per run: the files with the fewest
    /// pending texts first, the rest deferred to the next run with the
    /// marker kept (mode `partial`). The first file with pending texts is
    /// processed even when it alone is over a nonzero budget, so every run
    /// makes progress.
    Small { max_texts: usize },
    /// Refuse every run: this machine does not index its own db.
    Off,
}

/// A pattern without `/` matches the file name in any directory; one with
/// `/` matches the whole path from the repo root. `**` spans zero or more
/// segments.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim().trim_start_matches("./");
    if pattern.is_empty() {
        return false;
    }
    if !pattern.contains('/') {
        let name = path.rsplit('/').next().unwrap_or(path);
        return seg_match(pattern.as_bytes(), name.as_bytes());
    }
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    segs_match(&pat, &segs)
}

fn segs_match(pat: &[&str], segs: &[&str]) -> bool {
    match pat.first() {
        None => segs.is_empty(),
        Some(&"**") => (0..=segs.len()).any(|i| segs_match(&pat[1..], &segs[i..])),
        Some(p) => {
            !segs.is_empty()
                && seg_match(p.as_bytes(), segs[0].as_bytes())
                && segs_match(&pat[1..], &segs[1..])
        }
    }
}

/// `*` matches any run of bytes within one segment (never `/`).
fn seg_match(p: &[u8], s: &[u8]) -> bool {
    match p.first() {
        None => s.is_empty(),
        Some(b'*') => (0..=s.len()).any(|i| seg_match(&p[1..], &s[i..])),
        Some(c) => s.first() == Some(c) && seg_match(&p[1..], &s[1..]),
    }
}

fn is_excluded(excludes: &[String], path: &str) -> bool {
    excludes.iter().any(|p| glob_match(p, path))
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct IndexReport {
    pub mode: String,
    pub base: Option<String>,
    pub head: String,
    /// "<status> <path>" per change considered, e.g. "M a.md", "R a.md -> b.md".
    pub changes: Vec<String>,
    pub files_processed: usize,
    pub files_deleted: usize,
    pub files_renamed: usize,
    pub kept: usize,
    pub embedded: usize,
    pub dropped: usize,
    pub embed_calls: usize,
    /// Stored paths dropped this run because they match an exclude.
    pub excluded_dropped: Vec<String>,
    /// Texts counted by the self-indexing policy pre-pass (None = no limit).
    pub pending_checked: Option<usize>,
    /// A `partial` run: texts still to embed after it, and the files it
    /// left for the next run. The marker stays at `base`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_after: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_deferred: Option<usize>,
    /// The 1-minute load average a local run read before the lease, when it
    /// has a limit (`MEM0RI4N_INDEX_SELF_MAX_LOAD`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load: Option<f64>,
    /// The slot's last recorded run (`--check`), see [`IndexProgress`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<IndexProgress>,
    /// Set when the run did nothing because another holder has the lease,
    /// e.g. "skipped: lease held by remote-1a2b (expires in 512s)".
    pub skipped: Option<String>,
    /// Why the run skipped: "lease-held" or "behind" (the store is
    /// at a commit this clone lacks or is behind). None when it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_kind: Option<String>,
    /// Set when the run moved the store off a commit that is not an
    /// ancestor of `head`: the fetched upstream branch was force-pushed, or
    /// it was this clone's own unpushed work (see [`base_verdict`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewound: Option<String>,
    /// The fetch of the source's upstream branch before the verdict (see
    /// [`fetch_upstream`]). None only when the run ended before it (a held
    /// lease).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch: Option<FetchReport>,
    /// Why the run went on, rewound or was blocked: the verdict on the
    /// stored commit, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    pub wall_ms: u128,
}

/// What the fetch before a run or a check did.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FetchReport {
    /// `ok`, `failed` (detail: git's error or the timeout) or `skipped`
    /// (detail: why this source is never fetched).
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The fetched ref, e.g. `origin/main`; None when skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    pub fetch_ms: u128,
    /// The source head before the fetch (None: the ref did not resolve).
    pub head_before: Option<String>,
    /// The head the run or check pinned after the fetch.
    pub head_after: Option<String>,
}

/// A separate type so `index-repos` reports `refused` rather than `failed`.
#[derive(Debug)]
pub struct PolicyRefused(pub String);

impl std::fmt::Display for PolicyRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PolicyRefused {}

// ---------------------------------------------------------------------------
// Store seam: the local db or the server's /repo-index/ API.
// ---------------------------------------------------------------------------

/// What a run needs to know about the stored repo before it starts.
#[derive(Debug, Clone, Default)]
pub struct IndexState {
    pub commit: Option<String>,
    pub dirty: Vec<String>,
    pub lease: Option<RepoLease>,
    /// The store's own embedding model, when it has one (the server).
    pub model: Option<String>,
    /// None from an older store or writer; nothing is compared then.
    pub fingerprint: Option<String>,
    /// The slot's last recorded run; None from an older server.
    pub progress: Option<IndexProgress>,
}

/// Where a run reads stored hashes from and writes rows to. Every write
/// requires the lease `holder()` took with `LeaseOp::Acquire`.
#[async_trait::async_trait]
pub trait IndexStore: Send + Sync {
    fn holder(&self) -> &str;
    /// For logs: "local" or the server base URL.
    fn describe(&self) -> String;
    async fn state(&self) -> Result<IndexState>;
    async fn hashes(&self) -> Result<Vec<RepoHash>>;
    async fn lease(&self, op: LeaseOp) -> Result<LeaseOutcome>;
    /// `meta`: the file's frontmatter, stored with its rows.
    async fn write_file(&self, path: &str, rows: &[RepoRow], meta: &FileMeta) -> Result<usize>;
    async fn delete_file(&self, path: &str) -> Result<usize>;
    async fn rename_file(&self, from: &str, to: &str) -> Result<usize>;
    /// `fingerprint` None clears the stored one (an older writer).
    async fn set_marker(
        &self,
        commit: &str,
        dirty: &[String],
        fingerprint: Option<&str>,
        bump: bool,
    ) -> Result<()>;
    /// Record what this run did (see [`IndexProgress`]). The server records
    /// a remote run itself when it sets the marker, so the default does
    /// nothing.
    async fn record_progress(&self, _p: IndexProgress) -> Result<()> {
        Ok(())
    }
}

/// The local db, written directly (client and server on one machine).
pub struct LocalStore<'a> {
    pub store: &'a Store,
    pub scope: String,
    pub repo: String,
    pub holder: String,
}

impl std::fmt::Debug for LocalStore<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalStore")
            .field("scope", &self.scope)
            .field("repo", &self.repo)
            .field("holder", &self.holder)
            .finish_non_exhaustive()
    }
}

impl<'a> LocalStore<'a> {
    pub fn new(store: &'a Store, scope: &str, repo: &str) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        LocalStore {
            store,
            scope: scope.to_string(),
            repo: repo.to_string(),
            holder: format!("local-{}", &id[..12]),
        }
    }
}

#[async_trait::async_trait]
impl IndexStore for LocalStore<'_> {
    fn holder(&self) -> &str {
        &self.holder
    }
    fn describe(&self) -> String {
        "local".to_string()
    }
    async fn state(&self) -> Result<IndexState> {
        let (commit, dirty, lease) = self.store.repo_state(&self.scope, &self.repo)?;
        Ok(IndexState {
            commit,
            dirty,
            lease,
            model: None,
            fingerprint: self.store.repo_fingerprint(&self.scope, &self.repo)?,
            progress: self.store.repo_progress(&self.scope, &self.repo)?,
        })
    }
    async fn hashes(&self) -> Result<Vec<RepoHash>> {
        self.store.repo_hashes(&self.scope, &self.repo)
    }
    async fn lease(&self, op: LeaseOp) -> Result<LeaseOutcome> {
        self.store
            .repo_lease(&self.scope, &self.repo, &self.holder, op)
    }
    async fn write_file(&self, path: &str, rows: &[RepoRow], meta: &FileMeta) -> Result<usize> {
        self.store.repo_write_file_meta(
            &self.scope,
            &self.repo,
            &self.holder,
            path,
            rows,
            Some(meta),
        )
    }
    async fn delete_file(&self, path: &str) -> Result<usize> {
        self.store
            .repo_write_file(&self.scope, &self.repo, &self.holder, path, &[])
    }
    async fn rename_file(&self, from: &str, to: &str) -> Result<usize> {
        self.store
            .repo_rename_file(&self.scope, &self.repo, &self.holder, from, to)
    }
    async fn set_marker(
        &self,
        commit: &str,
        dirty: &[String],
        fingerprint: Option<&str>,
        bump: bool,
    ) -> Result<()> {
        self.store.repo_set_marker(
            &self.scope,
            &self.repo,
            &self.holder,
            commit,
            dirty,
            fingerprint,
            bump,
        )?;
        // Derived tags are a convenience: a failure is logged, the run stands.
        if let Err(e) = crate::repo_tags::fill_derived_tags(self.store, &self.scope, &self.repo) {
            tracing::warn!(repo = %self.repo, error = %format!("{e:#}"), "deriving section tags failed");
        }
        Ok(())
    }
    async fn record_progress(&self, p: IndexProgress) -> Result<()> {
        let prev = self.store.repo_progress(&self.scope, &self.repo)?;
        let p = merge_progress(prev.as_ref(), p);
        tracing::info!(repo = %self.repo, scope = %self.scope, outcome = %p.outcome, reason = ?p.reason, marker = ?p.marker, target = ?p.target, done = p.done, pending = ?p.pending, "repo index progress recorded");
        self.store.set_repo_progress(&self.scope, &self.repo, &p)
    }
}

/// The record to store after a run, given the one stored before it. A run
/// that does not know the marker, target or pending count (a skip, a
/// refusal, an error) keeps the earlier values; `done` adds up over the
/// partial runs of one marker and starts again when the marker moves.
pub(crate) fn merge_progress(
    prev: Option<&IndexProgress>,
    mut next: IndexProgress,
) -> IndexProgress {
    let Some(prev) = prev else {
        return next;
    };
    if next.marker.is_none() {
        next.marker.clone_from(&prev.marker);
    }
    if next.target.is_none() {
        next.target.clone_from(&prev.target);
    }
    let same_marker = next.marker == prev.marker;
    match next.outcome.as_str() {
        "partial" if same_marker && prev.outcome == "partial" => next.done += prev.done,
        "skipped" | "refused" | "error" if same_marker => {
            next.done = prev.done;
            if next.pending.is_none() {
                next.pending = prev.pending;
            }
        }
        _ => {}
    }
    next
}

/// The 1-minute load average from `/proc/loadavg`; None where there is no
/// such file (macOS, Windows) or it cannot be read.
pub fn read_load_average() -> Option<f64> {
    std::fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Why a local run must skip under `MEM0RI4N_INDEX_SELF_MAX_LOAD`, or None.
/// No limit, or no reading on this platform: no gate.
pub fn load_gate(observed: Option<f64>, limit: Option<f64>) -> Option<String> {
    match (observed, limit) {
        (Some(load), Some(max)) if load > max => Some(format!(
            "skipped: 1-minute load average {load:.2} is above MEM0RI4N_INDEX_SELF_MAX_LOAD {max:.2}"
        )),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Content seam: the working tree (local) or a git ref (remote).
// ---------------------------------------------------------------------------

pub(crate) fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .with_context(|| format!("running git {args:?} in {}", repo.display()))?;
    if !out.status.success() {
        bail!(
            "git {args:?} in {} failed: {}",
            repo.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

pub(crate) fn z_split(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).to_string())
        .collect()
}

fn is_md(p: &str) -> bool {
    p.ends_with(".md")
}

/// True when the stored commit `b` is unpushed work of this clone: no
/// remote-tracking ref contains it. Only for a local source (the working
/// tree, `HEAD`, a local branch): a ref under `refs/remotes/` follows
/// upstream only after a successful fetch (see [`base_verdict`]), and a bare
/// commit id stays strict. `b` must exist in this clone (the caller
/// checked); a commit this clone lacks may be another machine's newer one.
fn own_unpushed(repo: &Path, git_ref: Option<&str>, b: &str) -> bool {
    if let Some(r) = git_ref {
        let full = match git(repo, &["rev-parse", "--symbolic-full-name", r]) {
            Ok(out) => String::from_utf8_lossy(&out).trim().to_string(),
            Err(_) => return false,
        };
        if full.is_empty() || full.starts_with("refs/remotes/") {
            return false;
        }
    }
    match git(
        repo,
        &[
            "for-each-ref",
            "--count=1",
            "--contains",
            b,
            "--format=%(refname)",
            "refs/remotes",
        ],
    ) {
        Ok(out) => String::from_utf8_lossy(&out).trim().is_empty(),
        Err(_) => false,
    }
}

/// How long the fetch before a run or a check may take. A hung remote then
/// costs one bounded wait, and the run goes on under the no-fetch rule.
const UPSTREAM_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(1);

/// Runs `git <args>` in `repo` with a wall timeout, no terminal prompt and
/// stdin closed. Err carries git's stderr, or says the timeout fired. Shared
/// by the fetch before an index run and the push webhook's fetch.
pub(crate) fn git_with_timeout(
    repo: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::result::Result<(), String> {
    use std::io::Read;
    let what = args.first().copied().unwrap_or("git");
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start git: {e}"))?;
    // Read stderr on a thread, so a chatty git cannot fill the pipe and hang.
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut err = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut err);
        }
        err
    });
    let t0 = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => return Ok(()),
            Ok(Some(st)) => {
                let err = reader.join().unwrap_or_default();
                return Err(format!("git {what} exited {st}: {}", err.trim()));
            }
            // The reader thread is left behind: a helper git started may
            // still hold the pipe open.
            Ok(None) if t0.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git {what} timed out after {timeout:?}"));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => return Err(format!("git {what} wait failed: {e}")),
        }
    }
}

/// The remote and branch a source ref tracks, when it resolves to
/// `refs/remotes/<remote>/<branch>`. Err says why the source is never
/// fetched: the working tree, `HEAD`, a local branch, a commit id, or a
/// remote ref that does not resolve here.
fn upstream_of(
    repo: &Path,
    git_ref: Option<&str>,
) -> std::result::Result<(String, String), String> {
    let Some(r) = git_ref else {
        return Err("the working tree is never fetched".into());
    };
    let full = git(repo, &["rev-parse", "--symbolic-full-name", r])
        .map(|o| String::from_utf8_lossy(&o).trim().to_string())
        .unwrap_or_default();
    let Some(rest) = full.strip_prefix("refs/remotes/") else {
        return Err(if full.is_empty() {
            format!("{r} is not a branch name (a commit id, or it does not resolve); never fetched")
        } else {
            format!("{r} is {full}, not a remote-tracking ref; never fetched")
        });
    };
    let remotes = git(repo, &["remote"])
        .map(|o| String::from_utf8_lossy(&o).to_string())
        .unwrap_or_default();
    // The longest matching remote name wins: a remote may contain a slash.
    let found = remotes
        .lines()
        .filter_map(|rm| {
            rest.strip_prefix(&format!("{rm}/"))
                .map(|b| (rm.to_string(), b.to_string()))
        })
        .max_by_key(|(rm, _)| rm.len());
    match found {
        Some((_, b)) if b == "HEAD" => Err(format!("{full} is a symbolic ref; never fetched")),
        Some(found) => Ok(found),
        None => Err(format!("{full} names no configured remote; never fetched")),
    }
}

/// Fetches exactly the branch the source tracks, so the verdict judges the
/// upstream tip and not whatever this clone last fetched. Only a ref that
/// resolves to `refs/remotes/<remote>/<branch>` is fetched; the working
/// tree, `HEAD` and local branches report `skipped`. `head_after` is left
/// for the caller, which pins the head it reads next.
fn fetch_upstream(src: &Source<'_>) -> FetchReport {
    let head_before = src.head().ok();
    let t0 = std::time::Instant::now();
    let (result, detail, upstream) = match upstream_of(src.repo, src.git_ref) {
        Err(why) => ("skipped", Some(why), None),
        Ok((remote, branch)) => {
            let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
            let upstream = Some(format!("{remote}/{branch}"));
            match git_with_timeout(
                src.repo,
                &["fetch", "--quiet", &remote, &refspec],
                UPSTREAM_FETCH_TIMEOUT,
            ) {
                Ok(()) => ("ok", None, upstream),
                Err(e) => ("failed", Some(e), upstream),
            }
        }
    };
    FetchReport {
        result: result.into(),
        detail,
        upstream,
        fetch_ms: t0.elapsed().as_millis(),
        head_before,
        head_after: None,
    }
}

/// What the run may do about the stored commit `base`: one rule
/// shared by the run and by `--check`, so a check never calls a repo stale
/// that the run would then skip. Every variant carries the reason in words.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BaseVerdict {
    /// Nothing stored, the same commit, an ancestor, or rewind allowed.
    Go(String),
    /// Not an ancestor, but the store may move there: the fetched upstream
    /// branch was force-pushed, or (personal sources) this clone's own
    /// unpushed commit was rewritten. The run goes on and says so.
    Rewind(String),
    /// The store is at a commit this clone lacks, or one it cannot move
    /// from: the run skips (`behind`), the check reports `blocked`.
    Blocked(String),
}

impl BaseVerdict {
    fn reason(&self) -> &str {
        match self {
            Self::Go(w) | Self::Rewind(w) | Self::Blocked(w) => w,
        }
    }
}

fn is_shallow(repo: &Path) -> bool {
    git(repo, &["rev-parse", "--is-shallow-repository"])
        .is_ok_and(|o| String::from_utf8_lossy(&o).trim() == "true")
}

/// After a successful fetch the fetched tip is authoritative: a stored
/// commit it does not contain was force-pushed away upstream, whatever other
/// branches, forks or stale refs still hold it. Without a successful fetch
/// the store never moves back (except a personal clone's own unpushed work),
/// because this clone may only be behind.
fn base_verdict(
    repo: &Path,
    cfg: &IndexConfig,
    base: Option<&str>,
    head: &str,
    fetch: &FetchReport,
) -> BaseVerdict {
    let Some(b) = base else {
        return BaseVerdict::Go("nothing stored yet".into());
    };
    if b == head {
        return BaseVerdict::Go(format!("store is at {head}, the source head"));
    }
    if cfg.allow_rewind {
        return BaseVerdict::Go(format!(
            "store is at {b}, source at {head}; MEM0RI4N_INDEX_ALLOW_REWIND=1 allows any move"
        ));
    }
    let upstream = fetch.upstream.as_deref().unwrap_or("the upstream branch");
    let fetched = fetch.result == "ok";
    let fetch_note = match (fetch.result.as_str(), &fetch.detail) {
        ("failed", Some(e)) => format!("; the fetch of {upstream} failed: {e}"),
        _ => String::new(),
    };
    let shallow_block = |what: &str| {
        BaseVerdict::Blocked(format!(
            "store is at {b}, {what}; this clone is shallow, so it cannot tell whether {upstream} at {head} was force-pushed or the history is only cut off; no rewind (unshallow the clone)"
        ))
    };
    if git(repo, &["cat-file", "-e", &format!("{b}^{{commit}}")]).is_err() {
        if fetched {
            if is_shallow(repo) {
                return shallow_block("which this clone does not have");
            }
            return BaseVerdict::Rewind(format!(
                "upstream force push: {upstream} moved from {b} to {head}, and {b} is not in this clone; full pass, unchanged rows kept by hash"
            ));
        }
        return BaseVerdict::Blocked(format!(
            "store is at {b}, which this clone does not have (fetch first){fetch_note}"
        ));
    }
    if git(repo, &["merge-base", "--is-ancestor", b, head]).is_ok() {
        return BaseVerdict::Go(format!("store at {b} is an ancestor of {head}"));
    }
    if fetched {
        if is_shallow(repo) {
            return shallow_block("which is not an ancestor of the source head here");
        }
        return BaseVerdict::Rewind(format!(
            "upstream force push: {upstream} moved from {b} to {head}, which does not contain {b}"
        ));
    }
    if cfg.kind == RepoKind::Personal && own_unpushed(repo, cfg.git_ref.as_deref(), b) {
        return BaseVerdict::Rewind(format!(
            "store was at {b}, an unpushed commit of this clone that was rewritten"
        ));
    }
    BaseVerdict::Blocked(format!(
        "store is at {b}, which is not an ancestor of {head} (this clone is behind or diverged){fetch_note}"
    ))
}

/// The branch a personal `HEAD` source follows: the one `origin/HEAD`
/// points at, else `main` or `master` when present, else (no remote at
/// all) the current branch.
fn default_branch(repo: &Path) -> Option<String> {
    let out = |args: &[&str]| {
        git(repo, args)
            .ok()
            .map(|o| String::from_utf8_lossy(&o).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    if let Some(r) = out(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]) {
        return r.strip_prefix("refs/remotes/origin/").map(str::to_string);
    }
    for b in ["main", "master"] {
        for full in [
            format!("refs/heads/{b}"),
            format!("refs/remotes/origin/{b}"),
        ] {
            if git(repo, &["rev-parse", "--verify", "--quiet", &full]).is_ok() {
                return Some(b.to_string());
            }
        }
    }
    if out(&["remote"]).is_none() {
        return out(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
    }
    None
}

/// Whether git can open `repo` at all. A path that is missing or not a repo
/// gets no branch gate, so the run reports the real git error as `failed`.
pub fn is_git_repo(repo: &Path) -> bool {
    git(repo, &["rev-parse", "--git-dir"]).is_ok()
}

/// Ok when `HEAD` of `repo` is on its default branch (personal
/// entries); Err names why not: another branch, a detached `HEAD`, or no
/// branch that counts as the default.
pub fn check_default_branch(repo: &Path) -> std::result::Result<(), String> {
    let current = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|o| String::from_utf8_lossy(&o).trim().to_string());
    let Some(current) = current.filter(|c| !c.is_empty()) else {
        return Err("HEAD is detached; a personal entry indexes the default branch only".into());
    };
    match default_branch(repo) {
        Some(d) if d == current => Ok(()),
        Some(d) => Err(format!(
            "HEAD is on branch {current}, not the default branch {d}"
        )),
        None => Err(format!(
            "HEAD is on branch {current}; no default branch found (no origin/HEAD, main or master)"
        )),
    }
}

struct Source<'a> {
    repo: &'a Path,
    git_ref: Option<&'a str>,
}

impl Source<'_> {
    fn head(&self) -> Result<String> {
        let spec = match self.git_ref {
            None => "HEAD".to_string(),
            Some(r) => format!("{r}^{{commit}}"),
        };
        Ok(
            String::from_utf8_lossy(&git(self.repo, &["rev-parse", "--verify", &spec])?)
                .trim()
                .to_string(),
        )
    }

    /// Tracked markdown paths -> blob id (git ref mode) or None (working tree).
    fn tracked(&self, head: &str) -> Result<HashMap<String, Option<String>>> {
        if self.git_ref.is_none() {
            Ok(z_split(&git(self.repo, &["ls-files", "-z", "--", "*.md"])?)
                .into_iter()
                .filter(|p| is_md(p))
                .map(|p| (p, None))
                .collect())
        } else {
            let mut out = HashMap::new();
            for entry in z_split(&git(
                self.repo,
                &["ls-tree", "-r", "-z", "--full-tree", head],
            )?) {
                // "<mode> <type> <oid>\t<path>"
                let Some((meta, path)) = entry.split_once('\t') else {
                    continue;
                };
                let mut f = meta.split(' ');
                let (_mode, kind, oid) = (f.next(), f.next(), f.next());
                if kind == Some("blob") && is_md(path) {
                    out.insert(path.to_string(), oid.map(str::to_string));
                }
            }
            Ok(out)
        }
    }

    /// `git diff --name-status -M -z <base>` against the working tree, or
    /// `<base> <head>` in git ref mode.
    fn diff(&self, base: &str, head: &str) -> Result<Vec<String>> {
        let mut args = vec!["diff", "--name-status", "-M", "-z", base];
        if self.git_ref.is_some() {
            args.push(head);
        }
        Ok(z_split(&git(self.repo, &args)?))
    }

    /// Markdown paths dirty against HEAD (working tree only; a git ref has
    /// no dirty state).
    fn dirty(&self) -> Result<Vec<String>> {
        match self.git_ref {
            None => Ok(z_split(&git(
                self.repo,
                &["diff", "--name-only", "-z", "HEAD"],
            )?)),
            Some(_) => Ok(Vec::new()),
        }
    }

    /// Content of every path in `want` that is tracked and readable. Git ref
    /// mode reads all blobs through one `git cat-file --batch`.
    fn read_all(
        &self,
        tracked: &HashMap<String, Option<String>>,
        want: &BTreeSet<String>,
    ) -> Result<HashMap<String, String>> {
        let mut out = HashMap::new();
        if self.git_ref.is_none() {
            for p in want {
                if tracked.contains_key(p) {
                    if let Ok(b) = std::fs::read(self.repo.join(p)) {
                        out.insert(p.clone(), String::from_utf8_lossy(&b).to_string());
                    }
                }
            }
        } else {
            let jobs: Vec<(String, String)> = want
                .iter()
                .filter_map(|p| {
                    tracked
                        .get(p)
                        .cloned()
                        .flatten()
                        .map(|oid| (p.clone(), oid))
                })
                .collect();
            if jobs.is_empty() {
                return Ok(out);
            }
            let blobs = cat_file_batch(
                self.repo,
                &jobs.iter().map(|(_, o)| o.as_str()).collect::<Vec<_>>(),
            )?;
            for ((p, _), b) in jobs.into_iter().zip(blobs) {
                out.insert(p, String::from_utf8_lossy(&b).to_string());
            }
        }
        Ok(out)
    }
}

/// Read blobs by id through one `git cat-file --batch` process, in order.
fn cat_file_batch(repo: &Path, oids: &[&str]) -> Result<Vec<Vec<u8>>> {
    use std::io::{BufRead, Read, Write};
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("running git cat-file --batch in {}", repo.display()))?;
    let input: String = oids.iter().flat_map(|o| [*o, "\n"]).collect();
    let mut stdin = child.stdin.take().context("git cat-file stdin not piped")?;
    // Feed from a thread so a large output cannot deadlock against the input.
    let feeder = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let mut reader = std::io::BufReader::new(
        child
            .stdout
            .take()
            .context("git cat-file stdout not piped")?,
    );
    let mut out = Vec::with_capacity(oids.len());
    for oid in oids {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() != 3 || parts[1] != "blob" {
            bail!(
                "git cat-file --batch: unexpected header {:?} for {oid}",
                header.trim()
            );
        }
        let size: usize = parts[2]
            .parse()
            .with_context(|| format!("blob size in {header:?}"))?;
        let mut buf = vec![0u8; size + 1]; // content + trailing LF
        reader.read_exact(&mut buf)?;
        buf.pop();
        out.push(buf);
    }
    feeder
        .join()
        .map_err(|_| anyhow::anyhow!("cat-file feeder panicked"))??;
    let status = child.wait()?;
    anyhow::ensure!(
        status.success(),
        "git cat-file --batch exited with {status}"
    );
    Ok(out)
}

// ---------------------------------------------------------------------------
// The run.
// ---------------------------------------------------------------------------

/// Stored (hash, model) per key, per path.
type StoredMap = HashMap<String, HashMap<String, (String, String)>>;

struct FilePlan {
    path: String,
    pieces: Vec<Piece>,
    /// Per piece: true = the stored vector is reused (sent without one).
    keep: Vec<bool>,
    kept: usize,
    meta: FileMeta,
}

/// Cut one file and mark every piece whose key, input hash and model match
/// a stored row. `lookup` is the path the rows are stored under now (the old
/// path of a rename not yet applied). The policy pre-pass and the real loop
/// share this, so their pending counts cannot drift apart.
fn plan_file(
    stored: &StoredMap,
    model: &str,
    path: &str,
    lookup: &str,
    content: &str,
    budget: usize,
) -> FilePlan {
    // A generated OKF catalog only repeats the frontmatter of the files it
    // lists, which are indexed themselves: no rows, so search is not
    // crowded with catalog tables.
    let pieces = if content.starts_with(crate::okf_index::MARKER) {
        Vec::new()
    } else {
        cut_markdown(path, content, budget)
    };
    let existing = stored.get(lookup);
    let keep: Vec<bool> = pieces
        .iter()
        .map(|p| {
            existing
                .and_then(|m| m.get(&p.key))
                .is_some_and(|(h, m)| *h == sha256_hex(&p.embed_input()) && m == model)
        })
        .collect();
    let kept = keep.iter().filter(|k| **k).count();
    FilePlan {
        path: path.to_string(),
        pieces,
        keep,
        kept,
        meta: file_meta(content),
    }
}

pub async fn index_repo(
    store: &Store,
    embedder: &Embedder,
    cfg: &IndexConfig,
) -> Result<IndexReport> {
    let local = LocalStore::new(store, &cfg.scope, &cfg.name);
    index_with(&local, embedder, cfg).await
}

/// Whether a run would have anything to do, without the lease and without
/// embedding (`index-repos --check`). `mode` is:
/// - `blocked` (reason in `skipped`): a run could not index, because
///   the store embeds with another model or holds a commit the run would
///   skip over (the same rule as the run, [`base_verdict`]);
/// - `current`: the store's commit equals the source head, the config
///   fingerprint matches (or one side has none) and, for a working-tree
///   source, neither side has dirty files;
/// - `stale` otherwise.
///
/// A schedule calls this first so an idle repo never pays for starting an
/// embedder, and a blocked one never starts it for nothing.
pub async fn check_with(st: &dyn IndexStore, cfg: &IndexConfig) -> Result<IndexReport> {
    let t0 = std::time::Instant::now();
    let src = Source {
        repo: cfg.repo_path.as_path(),
        git_ref: cfg.git_ref.as_deref(),
    };
    let mut fetch = fetch_upstream(&src);
    let state = st.state().await?;
    let head = src.head()?;
    fetch.head_after = Some(head.clone());
    let verdict = base_verdict(&cfg.repo_path, cfg, state.commit.as_deref(), &head, &fetch);
    let blocked = match &state.model {
        Some(m) if *m != cfg.model => Some(format!(
            "the store embeds with model '{m}' but this client's EMBEDDING_MODEL is '{}'",
            cfg.model
        )),
        _ => match &verdict {
            BaseVerdict::Blocked(why) => Some(why.clone()),
            BaseVerdict::Go(_) | BaseVerdict::Rewind(_) => None,
        },
    };
    let dirty_here: Vec<String> = src
        .dirty()?
        .into_iter()
        .filter(|p| is_md(p) && !is_excluded(&cfg.excludes, p))
        .collect();
    let fingerprint = config_fingerprint(cfg);
    let fp_changed = state
        .fingerprint
        .as_deref()
        .is_some_and(|f| f != fingerprint);
    let current = state.commit.as_deref() == Some(head.as_str())
        && dirty_here.is_empty()
        && state.dirty.is_empty()
        && !fp_changed;
    // A stale slot with texts pending at the marker it still holds is being
    // caught up by budgeted runs: it reads `catching-up`, also after a
    // skip or an error between two partial runs.
    let catching_up = state
        .progress
        .as_ref()
        .is_some_and(|p| p.marker == state.commit && p.pending.is_some_and(|n| n > 0));
    let mode = match (&blocked, current) {
        (Some(_), _) => "blocked",
        (None, true) => "current",
        (None, false) if catching_up => "catching-up",
        (None, false) => "stale",
    };
    tracing::info!(repo = %cfg.name, scope = %cfg.scope, store = %st.describe(), stored = ?state.commit, %head, dirty_here = ?dirty_here, stored_dirty = ?state.dirty, stored_fingerprint = ?state.fingerprint, %fingerprint, fetch_result = %fetch.result, fetch_detail = ?fetch.detail, upstream = ?fetch.upstream, fetch_ms = fetch.fetch_ms, head_before = ?fetch.head_before, head_after = ?fetch.head_after, verdict = %verdict.reason(), blocked = ?blocked, progress = ?state.progress, %mode, "repo index check");
    Ok(IndexReport {
        mode: mode.into(),
        skip_kind: blocked.is_some().then(|| "blocked".to_string()),
        skipped: blocked,
        base: state.commit,
        head,
        verdict: Some(verdict.reason().to_string()),
        fetch: Some(fetch),
        progress: state.progress,
        wall_ms: t0.elapsed().as_millis(),
        ..Default::default()
    })
}

/// Index one repo into any `IndexStore`. Takes the lease first: a lease held
/// by someone else ends the run at once with `skipped` set (Ok, exit 0); the
/// next trigger catches up. The lease is released on every exit path.
pub async fn index_with(
    st: &dyn IndexStore,
    embedder: &Embedder,
    cfg: &IndexConfig,
) -> Result<IndexReport> {
    let t0 = std::time::Instant::now();
    anyhow::ensure!(
        crate::domain::is_valid_scope(&cfg.scope),
        "invalid scope '{}'",
        cfg.scope
    );
    anyhow::ensure!(!cfg.name.is_empty(), "repo name must not be empty");
    let result = run_leased(st, embedder, cfg, t0).await;
    let progress = match &result {
        Ok(r) => IndexProgress {
            outcome: match r.mode.as_str() {
                "partial" | "skipped" => r.mode.clone(),
                _ => "current".into(),
            },
            reason: r.skipped.clone(),
            marker: match r.mode.as_str() {
                "partial" => r.base.clone(),
                "skipped" => None,
                _ => Some(r.head.clone()),
            },
            target: Some(r.head.clone()).filter(|h| !h.is_empty()),
            done: r.embedded,
            pending: match r.mode.as_str() {
                "partial" => r.pending_after,
                "skipped" => None,
                _ => Some(0),
            },
            ..Default::default()
        },
        Err(e) => IndexProgress {
            outcome: if e.downcast_ref::<PolicyRefused>().is_some() {
                "refused".into()
            } else {
                "error".into()
            },
            reason: Some(format!("{e:#}")),
            ..Default::default()
        },
    };
    let progress = IndexProgress {
        time_ms: crate::storage::now_ms(),
        by: "local".into(),
        ..progress
    };
    if let Err(e) = st.record_progress(progress).await {
        tracing::warn!(repo = %cfg.name, scope = %cfg.scope, error = %format!("{e:#}"), "recording the repo index progress failed");
    }
    result
}

/// The load gate, then the lease, then the run.
async fn run_leased(
    st: &dyn IndexStore,
    embedder: &Embedder,
    cfg: &IndexConfig,
    t0: std::time::Instant,
) -> Result<IndexReport> {
    if cfg.max_load.is_some() {
        let observed = read_load_average();
        tracing::info!(repo = %cfg.name, scope = %cfg.scope, load_1m = ?observed, max_load = ?cfg.max_load, "repo index load check");
        if observed.is_none() {
            tracing::warn!(repo = %cfg.name, max_load = ?cfg.max_load, "no /proc/loadavg on this platform: MEM0RI4N_INDEX_SELF_MAX_LOAD is not applied");
        }
        if let Some(msg) = load_gate(observed, cfg.max_load) {
            tracing::warn!(repo = %cfg.name, scope = %cfg.scope, load_1m = ?observed, max_load = ?cfg.max_load, "repo index run skipped: host load above the limit");
            return Ok(IndexReport {
                mode: "skipped".into(),
                skipped: Some(msg),
                skip_kind: Some("load".into()),
                load: observed,
                wall_ms: t0.elapsed().as_millis(),
                ..Default::default()
            });
        }
    }
    match st.lease(LeaseOp::Acquire).await? {
        LeaseOutcome::Busy(l) => {
            let left = l.expires_at_ms.saturating_sub(crate::storage::now_ms()) / 1000;
            let msg = format!("skipped: lease held by {} (expires in {left}s)", l.holder);
            tracing::warn!(repo = %cfg.name, scope = %cfg.scope, store = %st.describe(), holder = %l.holder, expires_in_s = left, "repo index run skipped: lease held");
            return Ok(IndexReport {
                mode: "skipped".into(),
                skipped: Some(msg),
                skip_kind: Some("lease-held".into()),
                wall_ms: t0.elapsed().as_millis(),
                ..Default::default()
            });
        }
        LeaseOutcome::Held(_) => {
            tracing::info!(repo = %cfg.name, scope = %cfg.scope, store = %st.describe(), holder = %st.holder(), "repo index lease taken");
        }
    }
    let result = run_locked(st, embedder, cfg, t0).await;
    if let Err(e) = st.lease(LeaseOp::Release).await {
        tracing::warn!(repo = %cfg.name, error = %format!("{e:#}"), "releasing the repo index lease failed; it expires on its own");
    }
    result
}

async fn run_locked(
    st: &dyn IndexStore,
    embedder: &Embedder,
    cfg: &IndexConfig,
    t0: std::time::Instant,
) -> Result<IndexReport> {
    let repo = cfg.repo_path.as_path();
    let budget = EMBED_BUDGET_CHARS.saturating_sub(cfg.doc_prefix_chars);
    let src = Source {
        repo,
        git_ref: cfg.git_ref.as_deref(),
    };

    // Under the lease and before the marker is read: the verdict below
    // judges the upstream tip, and the head read next is pinned for the run.
    let mut fetch = fetch_upstream(&src);
    let state = st.state().await?;
    if let Some(m) = &state.model {
        anyhow::ensure!(
            *m == cfg.model,
            "the store embeds with model '{m}' but this client's EMBEDDING_MODEL is '{}'; \
             vectors from different models must not be mixed. Nothing was written.",
            cfg.model
        );
    }
    let head = src.head()?;
    fetch.head_after = Some(head.clone());
    tracing::info!(repo = %cfg.name, scope = %cfg.scope, fetch_result = %fetch.result, fetch_detail = ?fetch.detail, upstream = ?fetch.upstream, fetch_ms = fetch.fetch_ms, head_before = ?fetch.head_before, head_after = ?fetch.head_after, "repo index fetch");
    let excluded = |p: &str| is_excluded(&cfg.excludes, p);
    let mut tracked = src.tracked(&head)?;
    tracked.retain(|p, _| !excluded(p));
    let mut stored: StoredMap = HashMap::new();
    for h in st.hashes().await? {
        stored
            .entry(h.path)
            .or_default()
            .insert(h.section_key, (h.content_hash, h.model));
    }
    let base = state.commit.clone();
    let base_ok = match &base {
        Some(b) => git(repo, &["cat-file", "-e", &format!("{b}^{{commit}}")]).is_ok(),
        None => false,
    };
    let fingerprint = config_fingerprint(cfg);
    // A changed config (an exclude removed, another kind) is applied by a
    // full pass: an incremental diff would never list the unchanged files
    // it now covers. Unchanged rows are kept by hash, so it embeds little.
    let fp_changed = state
        .fingerprint
        .as_deref()
        .is_some_and(|f| f != fingerprint);
    // Never move the store backwards on a guess. Without a successful
    // fetch, another machine may have indexed a newer commit than this clone
    // has: a full pass here would write older text over newer rows and
    // rewind the marker. Skip instead; the next trigger on an up-to-date
    // clone catches up. After a successful fetch the upstream tip decides,
    // so a force push is followed. MEM0RI4N_INDEX_ALLOW_REWIND=1 overrides,
    // for a deliberate history rewrite.
    let verdict = base_verdict(repo, cfg, base.as_deref(), &head, &fetch);
    let mut rewound: Option<String> = None;
    match &verdict {
        BaseVerdict::Go(_) => {}
        BaseVerdict::Rewind(why) => {
            // The fetched upstream was force-pushed, or this clone's own
            // unpushed commit was rewritten: the run goes on (an incremental
            // diff between the two commits, or a full pass when the stored
            // one is not here).
            tracing::info!(repo = %cfg.name, scope = %cfg.scope, base = ?base, %head, reason = %why, "repo index rewinds");
            rewound = Some(why.clone());
        }
        BaseVerdict::Blocked(why) => {
            let msg = format!("skipped: {why}; MEM0RI4N_INDEX_ALLOW_REWIND=1 overrides");
            tracing::warn!(repo = %cfg.name, scope = %cfg.scope, store = %st.describe(), base = ?base, %head, kind = cfg.kind.as_str(), reason = %why, fetch_result = %fetch.result, fetch_detail = ?fetch.detail, upstream = ?fetch.upstream, fetch_ms = fetch.fetch_ms, head_before = ?fetch.head_before, head_after = ?fetch.head_after, "repo index run skipped: the store cannot move to this head");
            return Ok(IndexReport {
                mode: "skipped".into(),
                skipped: Some(msg),
                skip_kind: Some("behind".into()),
                base: base.clone(),
                head: head.clone(),
                verdict: Some(why.clone()),
                fetch: Some(fetch),
                wall_ms: t0.elapsed().as_millis(),
                ..Default::default()
            });
        }
    }
    let mut report = IndexReport {
        base: base.clone(),
        head: head.clone(),
        rewound,
        verdict: Some(verdict.reason().to_string()),
        fetch: Some(fetch),
        ..Default::default()
    };

    let mut candidates: BTreeSet<String> = BTreeSet::new();
    let mut renames: Vec<(String, String)> = Vec::new();
    if let Some(b) = base.as_deref().filter(|_| base_ok && !fp_changed) {
        report.mode = "incremental".into();
        let toks = src.diff(b, &head)?;
        let mut i = 0;
        while i < toks.len() {
            let status = toks[i].clone();
            if status.starts_with('R') || status.starts_with('C') {
                let (old, new) = (toks[i + 1].clone(), toks[i + 2].clone());
                i += 3;
                report.changes.push(format!("{status} {old} -> {new}"));
                // A rename touching an excluded side is no move: the old path
                // is re-checked (and found gone), the new one indexed fresh
                // unless it is excluded too.
                if status.starts_with('R')
                    && is_md(&old)
                    && is_md(&new)
                    && !excluded(&old)
                    && !excluded(&new)
                {
                    renames.push((old, new.clone()));
                } else if status.starts_with('R') && is_md(&old) {
                    candidates.insert(old);
                }
                if is_md(&new) {
                    candidates.insert(new);
                }
            } else {
                let p = toks[i + 1].clone();
                i += 2;
                if is_md(&p) {
                    report.changes.push(format!("{status} {p}"));
                    candidates.insert(p);
                }
            }
        }
        for p in &state.dirty {
            if candidates.insert(p.clone()) {
                report.changes.push(format!("dirty-before {p}"));
            }
        }
    } else {
        report.mode = "full".into();
        if fp_changed {
            tracing::info!(repo = %cfg.name, stored = ?state.fingerprint, %fingerprint, "config fingerprint changed: full pass");
        }
        candidates.extend(tracked.keys().cloned());
        candidates.extend(stored.keys().cloned());
        report.changes = candidates.iter().map(|p| format!("full {p}")).collect();
    }
    // Excluded paths are never candidates. Stored rows of an excluded path
    // (indexed before the exclude existed) are found by scanning the stored
    // paths, in both modes: incremental diffs never list an unchanged file.
    candidates.retain(|p| !excluded(p));
    let mut excluded_stored: Vec<String> = stored.keys().filter(|p| excluded(p)).cloned().collect();
    excluded_stored.sort();
    tracing::info!(
        repo = %cfg.name, scope = %cfg.scope, path = %repo.display(), store = %st.describe(),
        source = %cfg.git_ref.as_deref().unwrap_or("working tree"), mode = %report.mode,
        base = ?report.base, %head, tracked = tracked.len(), stored_paths = stored.len(),
        changes = ?report.changes, excludes = ?cfg.excludes, excluded_stored = ?excluded_stored,
        policy = ?cfg.policy, fetch_result = %report.fetch.as_ref().map_or("", |f| f.result.as_str()),
        fetch_detail = ?report.fetch.as_ref().and_then(|f| f.detail.as_deref()),
        upstream = ?report.fetch.as_ref().and_then(|f| f.upstream.as_deref()),
        fetch_ms = report.fetch.as_ref().map_or(0, |f| f.fetch_ms),
        head_before = ?report.fetch.as_ref().and_then(|f| f.head_before.as_deref()),
        verdict = ?report.verdict, rewound = ?report.rewound, "repo index run start"
    );
    let contents = src.read_all(&tracked, &candidates)?;

    // A rename whose old path holds no rows was applied already: by an
    // earlier partial run that kept the marker, or by a run that saw the
    // move uncommitted. Applying it again would drop the rows written at
    // the new path; it is checked as a plain path instead.
    renames.retain(|(old, new)| {
        let applied = !stored.contains_key(old);
        if applied {
            tracing::info!(repo = %cfg.name, from = %old, to = %new, rows_at_new = stored.get(new).map_or(0, HashMap::len), "rename already applied: nothing stored at the old path");
        }
        !applied
    });

    // Policy pre-pass: count what this run would embed, before ANY write
    // (renames, drops, rows, meta). A rename target is compared against the
    // rows still stored under its old path, so a pure move counts zero.
    let mut deferred: BTreeSet<String> = BTreeSet::new();
    if cfg.policy != SelfPolicy::All {
        let old_of: HashMap<&str, &str> = renames
            .iter()
            .map(|(o, n)| (n.as_str(), o.as_str()))
            .collect();
        let mut per_file: Vec<(usize, &String)> = Vec::new();
        for path in &candidates {
            let Some(content) = contents.get(path) else {
                continue;
            };
            let lookup = old_of.get(path.as_str()).copied().unwrap_or(path);
            let n = plan_file(&stored, &cfg.model, path, lookup, content, budget)
                .keep
                .iter()
                .filter(|k| !**k)
                .count();
            per_file.push((n, path));
        }
        let pending: usize = per_file.iter().map(|(n, _)| n).sum();
        report.pending_checked = Some(pending);
        match cfg.policy {
            SelfPolicy::Off => {
                let hint = "MEM0RI4N_INDEX_SELF=off: this machine does not index its own db. Run \
                     `index-repo --remote` from a machine that can embed, or set MEM0RI4N_INDEX_SELF=small|all";
                tracing::error!(repo = %cfg.name, pending, limit = "off", hint, "refusing the repo index run");
                return Err(PolicyRefused(format!(
                    "refusing to index {pending} texts here (limit off). {hint}. Nothing was written."
                ))
                .into());
            }
            SelfPolicy::Small { max_texts } => {
                // Fewest pending texts first (ties by path): the budget
                // covers as many files as it can. Ascending, so the first
                // file that does not fit ends the selection.
                per_file.sort_unstable();
                let mut taken = 0usize;
                let mut over: Option<(usize, String)> = None;
                for (n, path) in &per_file {
                    if *n == 0 || (deferred.is_empty() && taken + n <= max_texts) {
                        taken += n;
                    } else if taken == 0 && max_texts > 0 && deferred.is_empty() {
                        // Alone over the budget: processed anyway, so the
                        // backlog shrinks every run. A zero budget (a batch
                        // that spent it) processes only free files.
                        taken += n;
                        over = Some((*n, (*path).clone()));
                    } else {
                        deferred.insert((*path).clone());
                    }
                }
                let pending_after = pending - taken;
                if let Some((n, path)) = &over {
                    tracing::warn!(repo = %cfg.name, %path, file_pending = n, max_texts, "one file is over the self-indexing budget on its own; processing it alone so the backlog shrinks");
                }
                tracing::info!(repo = %cfg.name, pending, max_texts, this_run = taken, pending_after, files = per_file.len(), files_deferred = deferred.len(), deferred = ?deferred, "self-indexing policy count");
                if !deferred.is_empty() {
                    report.pending_after = Some(pending_after);
                }
            }
            SelfPolicy::All => unreachable!("checked above"),
        }
    }

    for (old, new) in &renames {
        let moved = st.rename_file(old, new).await?;
        // Mirror the store exactly: rows at `new` are dropped, rows of `old`
        // (if any) move there.
        let rows = stored.remove(old);
        stored.remove(new);
        if let Some(rows) = rows {
            stored.insert(new.clone(), rows);
        }
        tracing::info!(repo = %cfg.name, from = %old, to = %new, rows_moved = moved, "repo file renamed");
        report.files_renamed += 1;
    }

    let mut changed_rows = false;
    for path in &excluded_stored {
        let gone = st.delete_file(path).await?;
        stored.remove(path);
        report.dropped += gone;
        changed_rows |= gone > 0;
        tracing::info!(repo = %cfg.name, %path, rows_deleted = gone, "excluded path dropped");
    }
    report.excluded_dropped = excluded_stored;
    if !cfg.excludes.is_empty() {
        tracing::info!(
            repo = %cfg.name, excludes = ?cfg.excludes, dropped_paths = report.excluded_dropped.len(),
            paths = ?report.excluded_dropped, "excludes applied"
        );
    }

    let mut wave: Vec<FilePlan> = Vec::new();
    let mut pending = 0usize;
    for path in candidates.iter().filter(|p| !deferred.contains(*p)) {
        let Some(content) = contents.get(path) else {
            let gone = st.delete_file(path).await?;
            if gone > 0 {
                report.files_deleted += 1;
                report.dropped += gone;
                changed_rows = true;
            }
            tracing::info!(repo = %cfg.name, %path, rows_deleted = gone, "repo file gone");
            continue;
        };
        let plan = plan_file(&stored, &cfg.model, path, path, content, budget);
        pending += plan.keep.iter().filter(|k| !**k).count();
        wave.push(plan);
        if pending >= WAVE_TEXTS {
            changed_rows |= flush(st, embedder, cfg, &mut wave, &mut report).await?;
            pending = 0;
        }
    }
    changed_rows |= flush(st, embedder, cfg, &mut wave, &mut report).await?;

    if !deferred.is_empty() {
        // Rows are written per file; the marker stays at `base`, so the
        // next run diffs from it again and finds the written files kept.
        report.mode = "partial".into();
        report.files_deferred = Some(deferred.len());
        report.wall_ms = t0.elapsed().as_millis();
        tracing::info!(
            repo = %cfg.name, scope = %cfg.scope, marker_kept = ?report.base, target = %report.head,
            embedded = report.embedded, pending_after = ?report.pending_after,
            files_done = report.files_processed, files_deferred = deferred.len(),
            deferred = ?deferred, generation_bumped = changed_rows,
            wall_ms = u64::try_from(report.wall_ms).unwrap_or(u64::MAX),
            "repo index run partial: marker kept, the rest waits for the next run"
        );
        return Ok(report);
    }

    let dirty: Vec<String> = src
        .dirty()?
        .into_iter()
        .filter(|p| is_md(p) && !excluded(p))
        .collect();
    st.set_marker(&head, &dirty, Some(&fingerprint), changed_rows)
        .await?;
    report.wall_ms = t0.elapsed().as_millis();
    tracing::info!(
        repo = %cfg.name, mode = %report.mode, base = ?report.base, head = %report.head,
        files_processed = report.files_processed, files_deleted = report.files_deleted,
        files_renamed = report.files_renamed, kept = report.kept, embedded = report.embedded,
        dropped = report.dropped, embed_calls = report.embed_calls, dirty = ?dirty,
        generation_bumped = changed_rows, wall_ms = u64::try_from(report.wall_ms).unwrap_or(u64::MAX),
        "repo index run done"
    );
    Ok(report)
}

/// Embed what the wave still needs (renewing the lease after every batch, so
/// a slow embedder cannot outlive it), then write each file in its own short
/// transaction (no transaction is ever open across an HTTP call).
async fn flush(
    st: &dyn IndexStore,
    embedder: &Embedder,
    cfg: &IndexConfig,
    wave: &mut Vec<FilePlan>,
    report: &mut IndexReport,
) -> Result<bool> {
    let items: Vec<(String, String)> = wave
        .iter()
        .flat_map(|f| {
            f.pieces
                .iter()
                .zip(&f.keep)
                .filter(|(_, k)| !**k)
                .map(|(p, _)| (p.prefix.clone(), p.text.clone()))
        })
        .collect();
    let mut vectors = Vec::with_capacity(items.len());
    for batch in items.chunks(EMBED_BATCH) {
        vectors.extend(embed_all(embedder, batch, &mut report.embed_calls).await?);
        if let LeaseOutcome::Busy(l) = st.lease(LeaseOp::Renew).await? {
            bail!("lost the repo index lease to {} while embedding", l.holder);
        }
    }
    let mut fresh = vectors.into_iter();
    let mut changed = !items.is_empty();
    for f in wave.drain(..) {
        let embedded = f.keep.iter().filter(|k| !**k).count();
        let rows: Vec<RepoRow> = f
            .pieces
            .iter()
            .zip(&f.keep)
            .map(|(p, keep)| -> Result<RepoRow> {
                Ok(RepoRow {
                    section_key: p.key.clone(),
                    heading_path: p.heading_path.clone(),
                    kind: p.kind.to_string(),
                    start_line: p.start_line,
                    end_line: p.end_line,
                    content: p.text.clone(),
                    content_hash: sha256_hex(&p.embed_input()),
                    embedding: if *keep {
                        None
                    } else {
                        Some(
                            fresh
                                .next()
                                .context("provider returned fewer vectors than texts")?,
                        )
                    },
                    model: cfg.model.clone(),
                })
            })
            .collect::<Result<_>>()?;
        let dropped = st.write_file(&f.path, &rows, &f.meta).await?;
        changed |= dropped > 0;
        tracing::info!(
            repo = %cfg.name, path = %f.path, sections = rows.len(), kept = f.kept, embedded, dropped,
            "repo file indexed"
        );
        report.files_processed += 1;
        report.kept += f.kept;
        report.embedded += embedded;
        report.dropped += dropped;
    }
    Ok(changed)
}

/// One repo search hit: a pointer to open, not content to trust.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RepoHit {
    /// The scope the section is stored in: with several repos and
    /// granted scopes, `(scope, repo, path)` names a file.
    pub scope: String,
    pub repo: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub heading_path: String,
    pub kind: String,
    pub snippet: String,
    pub score: f32,
    pub semantic_score: f32,
    pub keyword_score: f32,
}

/// Hybrid search over the repo index, same weights as memory search. Reads
/// only from the store, never touches access counts.
pub fn repo_search(
    store: &Store,
    scopes: &[String],
    query_embedding: &[f32],
    query_text: &str,
    limit: u32,
) -> Result<Vec<RepoHit>> {
    use crate::search::{cosine, KEYWORD_WEIGHT, SEMANTIC_WEIGHT};
    let mut semantic: HashMap<i64, f32> = HashMap::new();
    for (id, v) in store.repo_embeddings(scopes)? {
        let s = cosine(query_embedding, &v).clamp(0.0, 1.0);
        if s > 0.0 {
            semantic.insert(id, s);
        }
    }
    let kw_limit = limit.saturating_mul(10).clamp(50, 500);
    let ranked = store.repo_keyword_search(scopes, query_text, kw_limit)?;
    let mut keyword: HashMap<i64, f32> = HashMap::new();
    if let Some(&(_, best)) = ranked.first() {
        for (id, rank) in &ranked {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "a rank ratio in [0, 1] fits f32"
            )]
            let s = if best < 0.0 {
                ((rank / best) as f32).clamp(0.0, 1.0)
            } else {
                1.0
            };
            keyword.insert(*id, s);
        }
    }
    let ids: BTreeSet<i64> = semantic.keys().chain(keyword.keys()).copied().collect();
    let mut scored: Vec<(i64, f32, f32, f32)> = ids
        .into_iter()
        .map(|id| {
            let s = semantic.get(&id).copied().unwrap_or(0.0);
            let k = keyword.get(&id).copied().unwrap_or(0.0);
            (id, s, k, SEMANTIC_WEIGHT * s + KEYWORD_WEIGHT * k)
        })
        .collect();
    scored.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    let mut hits = Vec::new();
    for (id, s, k, score) in scored {
        if hits.len() >= limit as usize {
            break;
        }
        let Some(r) = store.repo_get(scopes, id)? else {
            continue;
        };
        hits.push(RepoHit {
            scope: r.scope,
            repo: r.repo,
            path: r.path,
            start_line: r.start_line,
            end_line: r.end_line,
            heading_path: r.heading_path,
            kind: r.kind,
            snippet: take_chars(r.content.trim(), SNIPPET_CHARS),
            score,
            semantic_score: s,
            keyword_score: k,
        });
    }
    Ok(hits)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::embedding::{EmbedKind, EmbeddingProvider, EMBEDDING_DIM};
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    /// Runs git in `dir` isolated from the user's global/system config.
    pub fn git_in(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", dir.join("no-such-gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A fresh git repo with `files` committed.
    pub fn git_repo(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mem0ri4n-repo-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        git_in(&dir, &["init", "-q"]);
        for (p, c) in files {
            write(&dir, p, c);
        }
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "init"]);
        dir
    }

    pub fn write(dir: &Path, p: &str, c: &str) {
        let f = dir.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, c).unwrap();
    }

    /// Records every text it embeds; vector derived from the text hash, or a
    /// fixed axis vector when `fixed` is set. Rejects any input longer than
    /// `max_chars` with the provider's real error wording.
    pub struct RecordingProvider {
        pub texts: Arc<Mutex<Vec<String>>>,
        pub max_chars: usize,
        pub fixed: Option<usize>,
    }

    #[async_trait]
    impl EmbeddingProvider for RecordingProvider {
        async fn embed(&self, texts: &[String], _kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
            let doc = |t: &String| format!("search_document: {t}");
            if let Some(t) = texts.iter().find(|t| chars(&doc(t)) > self.max_chars) {
                bail!(
                    "embeddings request failed with 500: input ({} tokens) is too large to process",
                    chars(t) / 3
                );
            }
            self.texts.lock().unwrap().extend(texts.iter().cloned());
            Ok(texts
                .iter()
                .map(|t| {
                    let mut v = vec![0.0f32; EMBEDDING_DIM];
                    if let Some(i) = self.fixed {
                        v[i] = 1.0;
                    } else {
                        let h = Sha256::digest(t.as_bytes());
                        v[h[0] as usize % EMBEDDING_DIM] = 1.0;
                        v[(h[1] as usize + 300) % EMBEDDING_DIM] += 0.5;
                    }
                    v
                })
                .collect())
        }
    }

    pub fn recording(
        max_chars: usize,
        fixed: Option<usize>,
    ) -> (Embedder, Arc<Mutex<Vec<String>>>) {
        let texts = Arc::new(Mutex::new(Vec::new()));
        let p = RecordingProvider {
            texts: Arc::clone(&texts),
            max_chars,
            fixed,
        };
        (Embedder::new(Box::new(p)), texts)
    }

    pub fn cfg(dir: &Path, scope: &str, name: &str) -> IndexConfig {
        IndexConfig {
            repo_path: dir.to_path_buf(),
            scope: scope.to_string(),
            name: name.to_string(),
            model: "test-model".to_string(),
            doc_prefix_chars: chars("search_document: "),
            excludes: Vec::new(),
            allow_rewind: false,
            policy: SelfPolicy::All,
            git_ref: None,
            doc_prefix: "search_document: ".to_string(),
            kind: RepoKind::Personal,
            max_load: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::storage::DEFAULT_SCOPE as H;
    use std::collections::HashSet;

    const DOC: &str = "search_document: ";

    fn para(word: &str, n: usize) -> String {
        std::iter::repeat_n(word, n).collect::<Vec<_>>().join(" ")
    }

    fn budget() -> usize {
        EMBED_BUDGET_CHARS - chars(DOC)
    }

    #[test]
    fn section_cut_with_heading_path_prefix() {
        let long = para("alpha", 70); // ~420 chars, above the merge floor
        let md = format!(
            "---\ntitle: x\ndescription: \"About the guide\"\nsecret: frontmatter-only\n---\n\
             # Guide\n\n{long}\n\n## Install\n\n{long}\n\n```sh\n# not a heading\n## nor this\n```\n\n\
             ### Linux\n\n{long}\n\n#### deep stays inside\n\n{long}\n"
        );
        let pieces = cut_markdown("docs/guide.md", &md, budget());
        let sections: Vec<&Piece> = pieces.iter().filter(|p| p.kind == "section").collect();
        let paths: Vec<&str> = sections.iter().map(|p| p.heading_path.as_str()).collect();
        assert_eq!(
            paths,
            ["Guide", "Guide > Install", "Guide > Install > Linux"]
        );
        // Real file line numbers, counted with the frontmatter (5 lines).
        let lines: Vec<&str> = md.lines().collect();
        for s in &sections {
            let heading = lines[(s.start_line - 1) as usize];
            assert!(
                heading.starts_with('#'),
                "start_line {} is {heading:?}",
                s.start_line
            );
        }
        assert_eq!(sections[0].start_line, 6);
        // The fenced `#` lines stay inside the Install section.
        assert!(sections[1].text.contains("# not a heading"));
        assert!(sections[1].text.contains("## nor this"));
        // h4 is not a cut.
        assert!(sections[2].text.contains("#### deep stays inside"));
        // Frontmatter stripped from every section, and the embed input carries
        // the heading-path prefix and a blank line.
        for s in &sections {
            assert!(!s.text.contains("frontmatter-only"));
            assert!(s
                .embed_input()
                .starts_with(&format!("{}\n\n", s.heading_path)));
        }
        assert_eq!(sections[2].end_line as usize, lines.len());
    }

    #[test]
    fn sections_under_300_chars_merge_into_previous() {
        let long = para("bravo", 70);
        let md = format!("# T\n\n{long}\n\n## Small\n\nshort text\n\n## Big\n\n{long}\n");
        let pieces = cut_markdown("t.md", &md, budget());
        let sections: Vec<&Piece> = pieces.iter().filter(|p| p.kind == "section").collect();
        let paths: Vec<&str> = sections.iter().map(|p| p.heading_path.as_str()).collect();
        assert_eq!(paths, ["T", "T > Big"]);
        assert!(sections[0].text.contains("## Small"));
        assert!(sections[0].text.contains("short text"));
        assert_eq!(sections[0].start_line, 1);
        assert_eq!(
            sections[0].end_line, 7,
            "merged range covers the small section"
        );

        // A small FIRST section absorbs the next, keeping its path and start.
        let md = format!("# T\n\nintro\n\n## Big\n\n{long}\n");
        let pieces = cut_markdown("t.md", &md, budget());
        let s: Vec<&Piece> = pieces.iter().filter(|p| p.kind == "section").collect();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].heading_path, "T");
        assert_eq!(s[0].start_line, 1);
        assert!(s[0].text.contains("intro") && s[0].text.contains("## Big"));
    }

    #[test]
    fn long_section_splits_under_budget_with_overlap() {
        let paras: Vec<String> = (0..30)
            .map(|i| format!("p{i} {}", para("charlie", 60)))
            .collect();
        let md = format!(
            "# Doc\n\n{}\n\n## Long one\n\n{}\n\n## Huge paragraph\n\n{}\n",
            para("intro", 70),
            paras.join("\n\n"),
            "x".repeat(9000)
        );
        let pieces = cut_markdown("d.md", &md, budget());
        let long: Vec<&Piece> = pieces
            .iter()
            .filter(|p| p.heading_path == "Doc > Long one")
            .collect();
        let huge: Vec<&Piece> = pieces
            .iter()
            .filter(|p| p.heading_path == "Doc > Huge paragraph")
            .collect();
        assert!(long.len() >= 4, "got {} pieces", long.len());
        assert!(huge.len() >= 3, "got {} pieces", huge.len());
        for p in &pieces {
            let full = format!("{DOC}{}", p.embed_input());
            assert!(
                chars(&full) <= EMBED_BUDGET_CHARS,
                "{} chars in {}",
                chars(&full),
                p.key
            );
        }
        for w in long.windows(2) {
            let tail = tail_chars(&w[0].text, OVERLAP_CHARS);
            assert!(
                w[1].text.starts_with(&tail),
                "piece {} does not overlap the previous",
                w[1].key
            );
            assert!(w[1].start_line >= w[0].start_line);
        }
        // Distinct keys within the file.
        let keys: HashSet<&str> = pieces.iter().map(|p| p.key.as_str()).collect();
        assert_eq!(keys.len(), pieces.len());
    }

    #[tokio::test]
    async fn too_large_piece_is_halved_and_stays_one_vector() {
        let (embedder, texts) = recording(1000, None);
        let text = (0..12)
            .map(|i| format!("q{i} {}", para("delta", 35)))
            .collect::<Vec<_>>()
            .join("\n\n");
        assert!(chars(&text) > 2000);
        let mut calls = 0;
        let v = embed_one(&embedder, "Doc > Sec", &text, &mut calls)
            .await
            .unwrap();
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4);
        assert!(
            calls >= 2 && calls <= MAX_HALVINGS as usize + 1,
            "calls {calls}"
        );
        let seen = texts.lock().unwrap().clone();
        assert!(seen.len() >= 2);
        for t in &seen {
            assert!(
                t.starts_with("Doc > Sec\n\n"),
                "prefix kept on every fragment"
            );
            assert!(chars(&format!("{DOC}{t}")) <= 1000);
        }
        // Bounded: a provider that rejects everything fails after MAX_HALVINGS.
        let (tiny, _) = recording(5, None);
        let mut calls = 0;
        assert!(embed_one(&tiny, "P", &text, &mut calls).await.is_err());
        assert_eq!(calls, MAX_HALVINGS as usize + 1);
    }

    #[test]
    fn a_file_row_only_for_a_described_file() {
        let md = "---\ndescription: Setup notes\n---\n# Real Title\n\nbody\n";
        let files: Vec<Piece> = cut_markdown("a/b.md", md, budget())
            .into_iter()
            .filter(|p| p.kind == "file")
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].heading_path, "Real Title");
        assert_eq!(files[0].text, "Setup notes");
        assert_eq!(files[0].start_line, 1);
        // No description: no file row, so no empty search hit.
        let pieces = cut_markdown("a/notes-file.md", "plain text only\n", budget());
        assert!(pieces.iter().all(|p| p.kind != "file"), "{pieces:?}");
        assert_eq!(pieces.len(), 1);
    }

    #[test]
    fn frontmatter_fields_are_read_in_every_list_form() {
        let flow = "---\ndescription: \"Setup notes\"\ntags: [alpha-one, Beta Two]\ntype: Tool\n\
                    updated: 2026-01-02\nstatus: stale\ntriggers: Read when x\n---\n# T\n\nbody\n";
        let m = file_meta(flow);
        assert_eq!(m.description, "Setup notes");
        assert_eq!(m.tags, ["alpha-one", "Beta Two"]);
        assert_eq!(
            (m.doc_type.as_str(), m.updated.as_str(), m.status.as_str()),
            ("Tool", "2026-01-02", "stale")
        );
        let block = "---\ntags:\n  - one\n  - 'two'\nstatus: active\n---\nbody\n";
        let m = file_meta(block);
        assert_eq!(m.tags, ["one", "two"]);
        assert_eq!(m.status, "active");
        assert_eq!(file_meta("---\ntags: single\n---\n").tags, ["single"]);
        assert_eq!(file_meta("# no frontmatter\n"), FileMeta::default());
        // Stored form: canonical, deduplicated; status lowercased.
        let n = FileMeta {
            tags: vec!["Beta Two".into(), "beta-two".into(), " ".into()],
            status: "Stale".into(),
            ..Default::default()
        }
        .normalized();
        assert_eq!(n.tags, ["beta-two"]);
        assert!(n.is_stale());
    }

    fn rows_of(store: &Store, path: &str) -> Vec<crate::storage::RepoRecord> {
        store
            .repo_all()
            .unwrap()
            .into_iter()
            .filter(|r| r.path == path)
            .collect()
    }

    /// A bare repo as `origin`, with the current HEAD pushed to `main`, so
    /// `refs/remotes/origin/main` exists.
    fn with_remote(dir: &Path) -> PathBuf {
        let bare = std::env::temp_dir().join(format!("mem0ri4n-bare-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&bare).unwrap();
        git_in(&bare, &["init", "-q", "--bare"]);
        git_in(dir, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git_in(dir, &["push", "-q", "origin", "HEAD:main"]);
        git_in(dir, &["fetch", "-q", "origin"]);
        bare
    }

    #[tokio::test]
    async fn an_amended_unpushed_commit_is_reindexed_not_skipped() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo("amend", &[("a.md", &format!("# A\n\n{}\n", s("base")))]);
        with_remote(&dir);
        let store = Store::open(":memory:").unwrap();
        let (embedder, _texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.git_ref = Some("HEAD".into());
        // Unpushed commit X is indexed...
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("first")));
        git_in(&dir, &["commit", "-q", "-am", "x"]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        // ...then amended to X', which does not descend from X.
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("amended")));
        git_in(&dir, &["commit", "-q", "--amend", "-am", "x2"]);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "incremental", "{r:?}");
        assert!(r.rewound.as_deref().unwrap().contains("unpushed"), "{r:?}");
        let rows = rows_of(&store, "a.md");
        assert!(
            rows.iter().any(|r| r.content.contains("amended-word")),
            "{rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.content.contains("first-word")),
            "{rows:?}"
        );
    }

    /// A second clone of `bare`, on `main`, as another machine would have:
    /// `--no-local` copies only reachable objects, so a commit force-pushed
    /// away before the clone is not in it.
    fn clone_of(bare: &Path, tag: &str) -> PathBuf {
        let dst =
            std::env::temp_dir().join(format!("mem0ri4n-clone-{tag}-{}", uuid::Uuid::new_v4()));
        git_in(
            bare,
            &[
                "clone",
                "-q",
                "--no-local",
                "-b",
                "main",
                bare.to_str().unwrap(),
                dst.to_str().unwrap(),
            ],
        );
        dst
    }

    /// `dir` with commit X (`a.md` = "pushed") on `origin/main`, indexed
    /// from `origin/main`; returns (bare, store, embedder, texts, cfg).
    fn indexed_remote_ref(
        tag: &str,
        extra: &[(&str, &str)],
    ) -> (
        PathBuf,
        PathBuf,
        Store,
        Embedder,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        IndexConfig,
    ) {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let mut files = vec![("a.md".to_string(), format!("# A\n\n{}\n", s("base")))];
        files.extend(
            extra
                .iter()
                .map(|(p, c)| ((*p).to_string(), (*c).to_string())),
        );
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let dir = git_repo(tag, &refs);
        let bare = with_remote(&dir);
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("pushed")));
        git_in(&dir, &["commit", "-q", "-am", "x"]);
        git_in(&dir, &["push", "-q", "origin", "HEAD:main"]);
        git_in(&dir, &["fetch", "-q", "origin"]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.git_ref = Some("origin/main".into());
        cfg.kind = RepoKind::Team;
        (dir, bare, store, embedder, texts, cfg)
    }

    /// Another machine amends the tip of `main` and force-pushes it.
    fn force_push_rewrite(bare: &Path, tag: &str, word: &str) -> PathBuf {
        let up = clone_of(bare, tag);
        write(
            &up,
            "a.md",
            &format!("# A\n\n{}\n", para(&format!("{word}-word"), 60)),
        );
        git_in(&up, &["commit", "-q", "--amend", "-am", "x2"]);
        git_in(&up, &["push", "-q", "-f", "origin", "HEAD:main"]);
        up
    }

    fn texts_of(store: &Store, path: &str) -> String {
        rows_of(store, path)
            .iter()
            .map(|r| r.content.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn a_remote_tracking_ref_follows_an_upstream_force_push() {
        let (dir, bare, store, embedder, _texts, mut cfg) = indexed_remote_ref("force", &[]);
        // Personal kind on a remote ref, as the test this one replaced: the
        // fetch rule applies to every kind; the other tests use team.
        cfg.kind = RepoKind::Personal;
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        let old = r.head.clone();
        // Another machine rewrites main; this clone has NOT fetched.
        force_push_rewrite(&bare, "force-up", "rewritten");
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        let f = r.fetch.clone().unwrap();
        assert_eq!(f.result, "ok", "{r:?}");
        assert_eq!(f.head_before.as_deref(), Some(old.as_str()), "{r:?}");
        assert_ne!(f.head_after.as_deref(), Some(old.as_str()), "{r:?}");
        assert_eq!(r.mode, "incremental", "{r:?}");
        let why = r.rewound.as_deref().unwrap();
        assert!(why.contains("force push"), "{r:?}");
        assert!(!why.contains("unpushed"), "{r:?}");
        assert!(why.contains(&old) && why.contains(&r.head), "{r:?}");
        let text = texts_of(&store, "a.md");
        assert!(text.contains("rewritten-word"), "{text}");
        assert!(!text.contains("pushed-word"), "{text}");
        // The marker now names the new tip, so the next run is a no-op.
        let local = LocalStore::new(&store, H, "fixture");
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "current");
        let _ = dir;
    }

    #[tokio::test]
    async fn a_stored_commit_this_clone_never_had_rewinds_with_a_full_pass() {
        let keep = format!("# B\n\n{}\n", para("keep-word", 60));
        let (_dir, bare, store, embedder, texts, cfg) =
            indexed_remote_ref("force-missing", &[("b.md", &keep)]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        force_push_rewrite(&bare, "force-missing-up", "rewritten");
        // A fresh clone of the rewritten origin: it never had the stored
        // commit.
        let fresh = clone_of(&bare, "force-missing-fresh");
        let mut cfg = cfg.clone();
        cfg.repo_path = fresh;
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "full", "{r:?}");
        let why = r.rewound.as_deref().unwrap();
        assert!(
            why.contains("force push") && why.contains("not in this clone"),
            "{r:?}"
        );
        let embedded = texts.lock().unwrap().clone();
        assert!(
            embedded.iter().any(|t| t.contains("rewritten-word")),
            "{embedded:?}"
        );
        assert!(
            !embedded.iter().any(|t| t.contains("keep-word")),
            "unchanged sections are kept by hash: {embedded:?}"
        );
        assert!(texts_of(&store, "a.md").contains("rewritten-word"));
        assert!(texts_of(&store, "b.md").contains("keep-word"));
    }

    #[tokio::test]
    async fn an_unreachable_origin_keeps_the_old_rule_and_says_why() {
        let (dir, bare, store, embedder, texts, cfg) = indexed_remote_ref("force-offline", &[]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        // Another machine force-pushes and indexes its rewritten tip.
        let up = force_push_rewrite(&bare, "force-offline-up", "rewritten");
        let mut up_cfg = cfg.clone();
        up_cfg.repo_path = up;
        index_repo(&store, &embedder, &up_cfg).await.unwrap();
        let before = texts_of(&store, "a.md");
        // This clone cannot reach origin any more.
        let gone = std::env::temp_dir().join(format!("mem0ri4n-gone-{}", uuid::Uuid::new_v4()));
        git_in(
            &dir,
            &["remote", "set-url", "origin", gone.to_str().unwrap()],
        );
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "skipped", "{r:?}");
        assert_eq!(r.skip_kind.as_deref(), Some("behind"), "{r:?}");
        assert_eq!(r.fetch.as_ref().unwrap().result, "failed", "{r:?}");
        let why = r.skipped.as_deref().unwrap();
        assert!(why.contains("fetch") && why.contains("failed"), "{r:?}");
        assert!(r.rewound.is_none(), "{r:?}");
        assert!(texts.lock().unwrap().is_empty(), "nothing embedded");
        assert_eq!(texts_of(&store, "a.md"), before, "store unchanged");
        let local = LocalStore::new(&store, H, "fixture");
        let c = check_with(&local, &cfg).await.unwrap();
        assert_eq!(c.mode, "blocked", "{c:?}");
        assert!(c.skipped.as_deref().unwrap().contains("fetch"), "{c:?}");
    }

    #[tokio::test]
    async fn a_fetched_rewrite_does_not_rewind_when_the_next_fetch_fails() {
        let (dir, bare, store, embedder, texts, cfg) = indexed_remote_ref("force-stale", &[]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        let before = texts_of(&store, "a.md");
        // This clone still has the indexed commit and has already fetched
        // the rewritten tip; only the failed fetch stands in the way.
        force_push_rewrite(&bare, "force-stale-up", "rewritten");
        git_in(&dir, &["fetch", "-q", "origin"]);
        let gone = std::env::temp_dir().join(format!("mem0ri4n-gone-{}", uuid::Uuid::new_v4()));
        git_in(
            &dir,
            &["remote", "set-url", "origin", gone.to_str().unwrap()],
        );
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.skip_kind.as_deref(), Some("behind"), "{r:?}");
        let why = r.skipped.as_deref().unwrap();
        assert!(why.contains("not an ancestor"), "{r:?}");
        assert!(why.contains("fetch") && why.contains("failed"), "{r:?}");
        assert!(r.rewound.is_none(), "{r:?}");
        assert!(texts.lock().unwrap().is_empty(), "nothing embedded");
        assert_eq!(texts_of(&store, "a.md"), before, "store unchanged");
        let local = LocalStore::new(&store, H, "fixture");
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "blocked");
    }

    #[tokio::test]
    async fn another_branch_holding_the_old_tip_does_not_stop_the_rewind() {
        let (dir, bare, store, embedder, _texts, cfg) = indexed_remote_ref("force-keep", &[]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        // The old tip stays on origin as another branch, fetched here.
        git_in(&dir, &["push", "-q", "origin", "HEAD:keep"]);
        git_in(&dir, &["fetch", "-q", "origin"]);
        force_push_rewrite(&bare, "force-keep-up", "rewritten");
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "incremental", "{r:?}");
        assert!(
            r.rewound.as_deref().unwrap().contains("force push"),
            "{r:?}"
        );
        assert!(texts_of(&store, "a.md").contains("rewritten-word"));
    }

    #[tokio::test]
    async fn an_upstream_reset_to_the_parent_drops_the_reverted_rows() {
        let (dir, bare, store, embedder, _texts, cfg) = indexed_remote_ref("force-reset", &[]);
        let c = format!("# C\n\n{}\n", para("dropped-word", 60));
        write(&dir, "c.md", &c);
        git_in(&dir, &["add", "c.md"]);
        git_in(&dir, &["commit", "-q", "-m", "add c"]);
        git_in(&dir, &["push", "-q", "origin", "HEAD:main"]);
        git_in(&dir, &["fetch", "-q", "origin"]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(!rows_of(&store, "c.md").is_empty());
        let up = clone_of(&bare, "force-reset-up");
        git_in(&up, &["reset", "-q", "--hard", "HEAD~1"]);
        git_in(&up, &["push", "-q", "-f", "origin", "HEAD:main"]);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(
            r.rewound.as_deref().unwrap().contains("force push"),
            "{r:?}"
        );
        assert!(rows_of(&store, "c.md").is_empty(), "{r:?}");
        assert!(texts_of(&store, "a.md").contains("pushed-word"));
    }

    #[tokio::test]
    async fn check_fetches_and_reports_stale_after_an_upstream_force_push() {
        let (_dir, bare, store, embedder, _texts, cfg) = indexed_remote_ref("force-check", &[]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        force_push_rewrite(&bare, "force-check-up", "rewritten");
        let local = LocalStore::new(&store, H, "fixture");
        let c = check_with(&local, &cfg).await.unwrap();
        assert_eq!(c.mode, "stale", "{c:?}");
        assert_eq!(c.fetch.as_ref().unwrap().result, "ok", "{c:?}");
        assert!(
            c.verdict.as_deref().unwrap().contains("force push"),
            "{c:?}"
        );
    }

    #[tokio::test]
    async fn a_shallow_clone_does_not_rewind_when_ancestry_is_unknown() {
        let (_dir, bare, store, embedder, texts, cfg) = indexed_remote_ref("force-shallow", &[]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        force_push_rewrite(&bare, "force-shallow-up", "rewritten");
        let shallow =
            std::env::temp_dir().join(format!("mem0ri4n-shallow-{}", uuid::Uuid::new_v4()));
        git_in(
            &bare,
            &[
                "clone",
                "-q",
                "--depth",
                "1",
                "-b",
                "main",
                &format!("file://{}", bare.display()),
                shallow.to_str().unwrap(),
            ],
        );
        let mut cfg = cfg.clone();
        cfg.repo_path = shallow;
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.skip_kind.as_deref(), Some("behind"), "{r:?}");
        assert!(r.skipped.as_deref().unwrap().contains("shallow"), "{r:?}");
        assert!(texts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_personal_head_entry_never_fetches() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo(
            "head-nofetch",
            &[("a.md", &format!("# A\n\n{}\n", s("base")))],
        );
        with_remote(&dir);
        let gone = std::env::temp_dir().join(format!("mem0ri4n-gone-{}", uuid::Uuid::new_v4()));
        git_in(
            &dir,
            &["remote", "set-url", "origin", gone.to_str().unwrap()],
        );
        let store = Store::open(":memory:").unwrap();
        let (embedder, _texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.git_ref = Some("HEAD".into());
        index_repo(&store, &embedder, &cfg).await.unwrap();
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("next")));
        git_in(&dir, &["commit", "-q", "-am", "next"]);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "incremental", "{r:?}");
        assert_eq!(r.fetch.as_ref().unwrap().result, "skipped", "{r:?}");
        assert!(texts_of(&store, "a.md").contains("next-word"));
        let local = LocalStore::new(&store, H, "fixture");
        let c = check_with(&local, &cfg).await.unwrap();
        assert_eq!(c.mode, "current", "{c:?}");
        assert_eq!(c.fetch.as_ref().unwrap().result, "skipped", "{c:?}");
    }

    #[tokio::test]
    async fn a_clone_behind_the_store_skips_instead_of_rewinding() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let old = format!("# A\n\n{}\n", s("old"));
        let dir = git_repo("behind", &[("a.md", &old)]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let cfg = cfg(&dir, H, "fixture");
        index_repo(&store, &embedder, &cfg).await.unwrap();
        // A newer commit is indexed (as another machine would)...
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("new")));
        git_in(&dir, &["commit", "-q", "-am", "newer"]);
        // Pushed: a remote-tracking ref contains it, so it is not this
        // clone's private work and the store must not rewind over it.
        with_remote(&dir);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        let newer = rows_of(&store, "a.md")
            .iter()
            .map(|r| r.content.clone())
            .collect::<Vec<_>>();
        // ...then this clone is one commit behind the store.
        git_in(&dir, &["reset", "-q", "--hard", "HEAD~1"]);
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "skipped", "{r:?}");
        assert!(
            r.skipped.as_deref().unwrap().contains("not an ancestor"),
            "{r:?}"
        );
        assert!(texts.lock().unwrap().is_empty(), "nothing embedded");
        let after = rows_of(&store, "a.md")
            .iter()
            .map(|r| r.content.clone())
            .collect::<Vec<_>>();
        assert_eq!(after, newer, "rows not rewound to the older text");
    }

    #[tokio::test]
    async fn check_reports_blocked_where_the_run_would_skip() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo("chk-behind", &[("a.md", &format!("# A\n\n{}\n", s("old")))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let cfg = cfg(&dir, H, "fixture");
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("new")));
        git_in(&dir, &["commit", "-q", "-am", "newer"]);
        with_remote(&dir);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        git_in(&dir, &["reset", "-q", "--hard", "HEAD~1"]);
        let local = LocalStore::new(&store, H, "fixture");
        let c = check_with(&local, &cfg).await.unwrap();
        assert_eq!(c.mode, "blocked", "{c:?}");
        assert!(
            c.skipped.as_deref().unwrap().contains("not an ancestor"),
            "{c:?}"
        );
        // The run agrees: it skips and embeds nothing.
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.skip_kind.as_deref(), Some("behind"), "{r:?}");
        assert!(texts.lock().unwrap().is_empty());

        // A store commit this clone does not have at all is blocked too.
        let other = git_repo("chk-missing", &[("a.md", "# A\n\nother\n")]);
        let c = check_with(&local, &super::test_support::cfg(&other, H, "fixture"))
            .await
            .unwrap();
        assert_eq!(c.mode, "blocked", "{c:?}");
        assert!(
            c.skipped.as_deref().unwrap().contains("does not have"),
            "{c:?}"
        );
    }

    /// A store that reports its own embedding model, as the server does.
    struct ModelStore<'a> {
        inner: LocalStore<'a>,
        model: String,
    }

    #[async_trait::async_trait]
    impl IndexStore for ModelStore<'_> {
        fn holder(&self) -> &str {
            self.inner.holder()
        }
        fn describe(&self) -> String {
            "model-store".into()
        }
        async fn state(&self) -> Result<IndexState> {
            let mut st = self.inner.state().await?;
            st.model = Some(self.model.clone());
            Ok(st)
        }
        async fn hashes(&self) -> Result<Vec<RepoHash>> {
            self.inner.hashes().await
        }
        async fn lease(&self, op: LeaseOp) -> Result<LeaseOutcome> {
            self.inner.lease(op).await
        }
        async fn write_file(&self, path: &str, rows: &[RepoRow], meta: &FileMeta) -> Result<usize> {
            self.inner.write_file(path, rows, meta).await
        }
        async fn delete_file(&self, path: &str) -> Result<usize> {
            self.inner.delete_file(path).await
        }
        async fn rename_file(&self, from: &str, to: &str) -> Result<usize> {
            self.inner.rename_file(from, to).await
        }
        async fn set_marker(
            &self,
            commit: &str,
            dirty: &[String],
            fingerprint: Option<&str>,
            bump: bool,
        ) -> Result<()> {
            self.inner
                .set_marker(commit, dirty, fingerprint, bump)
                .await
        }
    }

    #[tokio::test]
    async fn check_reports_blocked_on_a_store_model_mismatch() {
        let dir = git_repo("chk-model", &[("a.md", "# A\n\ntext\n")]);
        let store = Store::open(":memory:").unwrap();
        let st = ModelStore {
            inner: LocalStore::new(&store, H, "fixture"),
            model: "other-model".into(),
        };
        let c = check_with(&st, &cfg(&dir, H, "fixture")).await.unwrap();
        assert_eq!(c.mode, "blocked", "{c:?}");
        assert!(
            c.skipped.as_deref().unwrap().contains("other-model"),
            "{c:?}"
        );
        let same = ModelStore {
            inner: LocalStore::new(&store, H, "fixture"),
            model: "test-model".into(),
        };
        let c = check_with(&same, &cfg(&dir, H, "fixture")).await.unwrap();
        assert_eq!(c.mode, "stale", "never indexed: {c:?}");
    }

    #[tokio::test]
    async fn a_team_source_never_rewinds_over_an_amended_commit() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo(
            "team-amend",
            &[("a.md", &format!("# A\n\n{}\n", s("base")))],
        );
        with_remote(&dir);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.git_ref = Some("HEAD".into());
        cfg.kind = RepoKind::Team;
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("first")));
        git_in(&dir, &["commit", "-q", "-am", "x"]);
        index_repo(&store, &embedder, &cfg).await.unwrap();
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("amended")));
        git_in(&dir, &["commit", "-q", "--amend", "-am", "x2"]);
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.skip_kind.as_deref(), Some("behind"), "{r:?}");
        assert!(texts.lock().unwrap().is_empty());
        let local = LocalStore::new(&store, H, "fixture");
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "blocked");
    }

    #[tokio::test]
    async fn a_changed_config_is_stale_and_a_removed_exclude_gets_indexed() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo(
            "fp",
            &[
                ("a.md", &format!("# A\n\n{}\n", s("a"))),
                ("notes/b.md", &format!("# B\n\n{}\n", s("b"))),
            ],
        );
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        let local = LocalStore::new(&store, H, "fixture");
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.excludes = vec!["notes/**".into()];
        index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(rows_of(&store, "notes/b.md").is_empty());
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "current");
        // Same excludes in another order and spacing: same fingerprint.
        cfg.excludes = vec![" notes/** ".into(), "notes/**".into()];
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "current");

        // The exclude is removed with no new commit.
        cfg.excludes.clear();
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "stale");
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "full", "{r:?}");
        assert!(!rows_of(&store, "notes/b.md").is_empty(), "now indexed");
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "current");

        // Model, document prefix and kind are part of it too.
        for change in [
            |c: &mut IndexConfig| c.model = "m2".into(),
            |c: &mut IndexConfig| c.doc_prefix = String::new(),
            |c: &mut IndexConfig| c.kind = RepoKind::Team,
        ] {
            let mut c2 = super::test_support::cfg(&dir, H, "fixture");
            change(&mut c2);
            assert_ne!(config_fingerprint(&c2), config_fingerprint(&cfg));
        }
    }

    #[tokio::test]
    async fn a_marker_without_a_fingerprint_compares_nothing() {
        let dir = git_repo("fp-old", &[("a.md", "# A\n\ntext\n")]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        let cfg = cfg(&dir, H, "fixture");
        index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(store.repo_fingerprint(H, "fixture").unwrap().is_some());
        // An older writer sets the marker with no fingerprint: it is cleared.
        let head = String::from_utf8(git(&dir, &["rev-parse", "HEAD"]).unwrap()).unwrap();
        store
            .repo_lease(H, "fixture", "old", LeaseOp::Acquire)
            .unwrap();
        store
            .repo_set_marker(H, "fixture", "old", head.trim(), &[], None, false)
            .unwrap();
        store
            .repo_lease(H, "fixture", "old", LeaseOp::Release)
            .unwrap();
        assert_eq!(store.repo_fingerprint(H, "fixture").unwrap(), None);
        let mut other = super::test_support::cfg(&dir, H, "fixture");
        other.excludes = vec!["x.md".into()];
        let local = LocalStore::new(&store, H, "fixture");
        assert_eq!(check_with(&local, &other).await.unwrap().mode, "current");
    }

    #[test]
    fn default_branch_follows_origin_head_then_main_or_master() {
        // No remote: the current branch is the default.
        let dir = git_repo("db-none", &[("a.md", "a")]);
        git_in(&dir, &["branch", "-M", "trunk"]);
        assert_eq!(check_default_branch(&dir), Ok(()));

        // A remote without origin/HEAD: main is the default.
        let dir = git_repo("db-main", &[("a.md", "a")]);
        git_in(&dir, &["branch", "-M", "main"]);
        with_remote(&dir);
        assert_eq!(check_default_branch(&dir), Ok(()));
        git_in(&dir, &["checkout", "-q", "-b", "feature"]);
        let e = check_default_branch(&dir).unwrap_err();
        assert!(e.contains("feature") && e.contains("main"), "{e}");
        git_in(&dir, &["checkout", "-q", "--detach"]);
        assert!(check_default_branch(&dir).unwrap_err().contains("detached"));

        // origin/HEAD wins over main: here it names `develop`.
        git_in(&dir, &["checkout", "-q", "-B", "develop"]);
        git_in(&dir, &["push", "-q", "origin", "develop"]);
        git_in(&dir, &["fetch", "-q", "origin"]);
        git_in(
            &dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/develop",
            ],
        );
        assert_eq!(check_default_branch(&dir), Ok(()));
        git_in(&dir, &["checkout", "-q", "main"]);
        assert!(check_default_branch(&dir).unwrap_err().contains("develop"));

        // A remote with neither origin/HEAD nor main/master: no default.
        let dir = git_repo("db-unknown", &[("a.md", "a")]);
        git_in(&dir, &["branch", "-M", "trunk"]);
        let bare = std::env::temp_dir().join(format!("mem0ri4n-bare-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&bare).unwrap();
        git_in(&bare, &["init", "-q", "--bare"]);
        git_in(&dir, &["remote", "add", "origin", bare.to_str().unwrap()]);
        let e = check_default_branch(&dir).unwrap_err();
        assert!(e.contains("no default branch"), "{e}");
    }

    #[tokio::test]
    async fn incremental_reindex_from_git_diff() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let a = format!(
            "# A\n\n{}\n\n## One\n\n{}\n\n## Two\n\n{}\n",
            s("a0"),
            s("a1"),
            s("a2")
        );
        let b = format!("# B\n\n{}\n", s("b0"));
        let c = format!("# C\n\n{}\n\n## Cee\n\n{}\n", s("c0"), s("c1"));
        let dir = git_repo(
            "incr",
            &[
                ("a.md", &a),
                ("docs/b.md", &b),
                ("c.md", &c),
                ("x.txt", "not md"),
            ],
        );
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let cfg = cfg(&dir, H, "fixture");

        let r1 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r1.mode, "full");
        // a: 3 sections, b: 1, c: 2 (no descriptions, so no file rows).
        assert_eq!(r1.embedded, 6);
        assert_eq!(texts.lock().unwrap().len(), 6);
        let c_ids: Vec<i64> = rows_of(&store, "c.md").iter().map(|r| r.id).collect();
        assert_eq!(c_ids.len(), 2);

        // One section of a changes, b is deleted, c is renamed unchanged.
        let a2 = a.replace(&s("a1"), &s("changed"));
        write(&dir, "a.md", &a2);
        git_in(&dir, &["rm", "-q", "docs/b.md"]);
        git_in(&dir, &["mv", "c.md", "d.md"]);
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "change"]);
        texts.lock().unwrap().clear();
        let r2 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r2.mode, "incremental");
        assert_eq!(r2.embedded, 1, "only the changed section: {r2:?}");
        assert!(texts.lock().unwrap()[0].contains("changed"));
        assert_eq!(
            r2.kept,
            2 + 2,
            "a's other rows and every renamed row reused"
        );
        assert!(
            rows_of(&store, "docs/b.md").is_empty(),
            "deleted file rows gone"
        );
        assert!(rows_of(&store, "c.md").is_empty());
        let d_ids: Vec<i64> = rows_of(&store, "d.md").iter().map(|r| r.id).collect();
        assert_eq!(d_ids, c_ids, "renamed rows moved in place");
        assert_eq!(r2.files_renamed, 1);
        assert_eq!(r2.files_deleted, 1);

        // An uncommitted working-tree edit is picked up.
        let d_edit = c.replace(&s("c1"), &s("dirty"));
        write(&dir, "d.md", &d_edit);
        texts.lock().unwrap().clear();
        let r3 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r3.embedded, 1, "{r3:?}");
        assert!(rows_of(&store, "d.md")
            .iter()
            .any(|r| r.content.contains("dirty")));

        // No change: nothing embedded, no provider call.
        texts.lock().unwrap().clear();
        let r4 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r4.embedded, 0);
        assert_eq!(r4.embed_calls, 0);
        assert!(texts.lock().unwrap().is_empty());

        // Reverting the uncommitted edit (no commit) is seen too.
        write(&dir, "d.md", &c);
        let r5 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r5.embedded, 1, "{r5:?}");
        assert!(!rows_of(&store, "d.md")
            .iter()
            .any(|r| r.content.contains("dirty")));
        let r6 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r6.embedded, 0);
        assert!(store.repo_all().unwrap().iter().all(|r| r.path != "x.txt"));
    }

    #[test]
    fn glob_rule_name_patterns_anywhere_path_patterns_anchored() {
        // No `/`: the file name in any directory.
        assert!(glob_match("INDEX.md", "INDEX.md"));
        assert!(glob_match("INDEX.md", "x/INDEX.md"));
        assert!(glob_match("INDEX.md", "a/b/INDEX.md"));
        assert!(!glob_match("INDEX.md", "XINDEX.md"));
        assert!(!glob_match("INDEX.md", "INDEX.md.bak"));
        assert!(glob_match("*.draft.md", "notes/a.draft.md"));
        // With `/`: anchored at the repo root, `*` within one segment.
        assert!(glob_match("docs/*.md", "docs/a.md"));
        assert!(!glob_match("docs/*.md", "docs/sub/a.md"));
        assert!(!glob_match("docs/*.md", "other/docs/a.md"));
        // `**` spans zero or more segments.
        assert!(glob_match("**/README.md", "README.md"));
        assert!(glob_match("**/README.md", "a/b/README.md"));
        assert!(glob_match("tasks/Done/**", "tasks/Done/x/README.md"));
        assert!(!glob_match("tasks/Done/**", "tasks/DoneX/a.md"));
        assert!(glob_match("docs/**/a.md", "docs/a.md"));
        assert!(!glob_match("", "a.md"));
    }

    #[tokio::test]
    async fn excluded_path_rows_dropped_and_never_readded() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let a = format!("# A\n\n{}\n", s("a0"));
        let idx = format!("# Index\n\n{}\n", s("i0"));
        let dir = git_repo(
            "excl",
            &[("a.md", &a), ("INDEX.md", &idx), ("sub/INDEX.md", &idx)],
        );
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");

        let r1 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r1.mode, "full");
        assert!(!rows_of(&store, "INDEX.md").is_empty());
        assert!(!rows_of(&store, "sub/INDEX.md").is_empty());
        let gen1 = store.meta_get("repo_index_generation").unwrap();

        // A run with nothing changed in git: the stored rows of the
        // now-excluded paths are found and dropped anyway. The changed
        // excludes change the config fingerprint, so this is a full pass
        // that keeps every unchanged row.
        cfg.excludes = vec!["INDEX.md".to_string()];
        texts.lock().unwrap().clear();
        let r2 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r2.mode, "full");
        assert_eq!(r2.excluded_dropped, ["INDEX.md", "sub/INDEX.md"]);
        assert!(rows_of(&store, "INDEX.md").is_empty());
        assert!(rows_of(&store, "sub/INDEX.md").is_empty());
        assert!(!rows_of(&store, "a.md").is_empty(), "other files untouched");
        assert_eq!(r2.embedded, 0);
        assert_ne!(
            store.meta_get("repo_index_generation").unwrap(),
            gen1,
            "drop bumps the generation"
        );

        // Dropped once: the next run finds nothing to drop.
        let r3 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(r3.excluded_dropped.is_empty());

        // An excluded file edited (committed and dirty) is not re-added.
        write(&dir, "INDEX.md", &idx.replace(&s("i0"), &s("i1")));
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "edit index"]);
        write(&dir, "sub/INDEX.md", &idx.replace(&s("i0"), &s("dirty")));
        texts.lock().unwrap().clear();
        let r4 = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r4.embedded, 0, "{r4:?}");
        assert!(texts.lock().unwrap().is_empty());
        assert!(store
            .repo_all()
            .unwrap()
            .iter()
            .all(|r| !r.path.ends_with("INDEX.md")));

        // A full pass (no base) honours the excludes too.
        let store2 = Store::open(":memory:").unwrap();
        let r5 = index_repo(&store2, &embedder, &cfg).await.unwrap();
        assert_eq!(r5.mode, "full");
        assert!(store2.repo_all().unwrap().iter().all(|r| r.path == "a.md"));
    }

    #[tokio::test]
    async fn generated_okf_catalogs_get_no_rows() {
        let a = format!("# A\n\n{}\n", para("alpha-word", 60));
        let dir = git_repo("okf-skip", &[("a.md", &a), ("sub/b.md", &a)]);
        crate::okf_index::write_indexes(&dir, &[]).unwrap();
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "catalogs"]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        index_repo(&store, &embedder, &cfg(&dir, H, "fixture"))
            .await
            .unwrap();
        assert!(rows_of(&store, "index.md").is_empty());
        assert!(rows_of(&store, "sub/index.md").is_empty());
        assert!(!rows_of(&store, "a.md").is_empty());
        assert!(texts
            .lock()
            .unwrap()
            .iter()
            .all(|t| !t.contains("| File |")));
    }

    #[tokio::test]
    async fn full_mode_drops_stored_rows_of_excluded_path() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo(
            "exclfull",
            &[
                ("a.md", &format!("# A\n\n{}\n", s("a"))),
                ("gen/x.md", &format!("# X\n\n{}\n", s("x"))),
            ],
        );
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(!rows_of(&store, "gen/x.md").is_empty());
        // Forget the base commit so the next run is full.
        store
            .meta_set(
                &format!("repo_index:{H}:fixture:commit"),
                "0000000000000000000000000000000000000000",
            )
            .unwrap();
        cfg.allow_rewind = true;
        cfg.excludes = vec!["gen/**".to_string()];
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "full", "{r:?}");
        assert_eq!(r.excluded_dropped, ["gen/x.md"]);
        assert!(rows_of(&store, "gen/x.md").is_empty());
    }

    #[tokio::test]
    async fn self_policy_off_refuses_and_small_defers_instead_of_refusing() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let a = format!(
            "# A\n\n{}\n\n## One\n\n{}\n\n## Two\n\n{}\n",
            s("a0"),
            s("a1"),
            s("a2")
        );
        let dir = git_repo("policy", &[("a.md", &a)]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        let commit_key = format!("repo_index:{H}:fixture:commit");
        let lease_key = format!("repo_index:{H}:fixture:lease");

        // off: refused even though it is small, nothing written, lease freed.
        cfg.policy = SelfPolicy::Off;
        let err = index_repo(&store, &embedder, &cfg).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("MEM0RI4N_INDEX_SELF=off"),
            "{err:#}"
        );
        assert!(
            texts.lock().unwrap().is_empty(),
            "no text reached the provider"
        );
        assert!(store.repo_all().unwrap().is_empty());
        assert!(
            store.meta_get(&commit_key).unwrap().is_none(),
            "no commit marker"
        );
        assert!(
            store.meta_get(&lease_key).unwrap().is_none(),
            "lease released on refusal"
        );

        let p = store.repo_progress(H, "fixture").unwrap().unwrap();
        assert_eq!(p.outcome, "refused", "{p:?}");

        // small: the one file holds 3 texts, over the limit 2 on its own.
        // It is processed anyway (progress every run), and as nothing is
        // left the marker moves.
        cfg.policy = SelfPolicy::Small { max_texts: 2 };
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "full", "{r:?}");
        assert_eq!(r.pending_checked, Some(3));
        assert_eq!(r.embedded, 3);
        assert_eq!(
            store.meta_get(&commit_key).unwrap().as_deref(),
            Some(r.head.as_str())
        );
        let p = store.repo_progress(H, "fixture").unwrap().unwrap();
        assert_eq!(
            (p.outcome.as_str(), p.pending),
            ("current", Some(0)),
            "{p:?}"
        );

        // A pure move counts zero even under a zero limit.
        git_in(&dir, &["mv", "a.md", "moved.md"]);
        git_in(&dir, &["commit", "-q", "-m", "move"]);
        cfg.policy = SelfPolicy::Small { max_texts: 0 };
        texts.lock().unwrap().clear();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.pending_checked, Some(0), "{r:?}");
        assert_eq!(r.embedded, 0);
        assert_eq!(r.files_renamed, 1);

        // A zero budget defers the edited file: the move is applied, no text
        // is embedded, the marker stays.
        git_in(&dir, &["mv", "moved.md", "again.md"]);
        write(&dir, "again.md", &a.replace(&s("a1"), &s("new")));
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "move+edit"]);
        let before = store.meta_get(&commit_key).unwrap();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.mode, "partial", "{r:?}");
        assert_eq!(
            (r.pending_after, r.files_deferred),
            (Some(1), Some(1)),
            "{r:?}"
        );
        assert!(rows_of(&store, "moved.md").is_empty());
        assert!(!rows_of(&store, "again.md").is_empty());
        assert_eq!(store.meta_get(&commit_key).unwrap(), before);
        assert!(texts.lock().unwrap().is_empty());

        // all: no limit, no pre-pass.
        cfg.policy = SelfPolicy::All;
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.embedded, 1, "{r:?}");
        assert_eq!(r.pending_checked, None);
    }

    #[tokio::test]
    async fn rename_seen_twice_after_an_uncommitted_move_does_not_fail() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo("rename2", &[("a.md", &format!("# A\n\n{}\n", s("a")))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, _) = recording(EMBED_BUDGET_CHARS, None);
        let cfg = cfg(&dir, H, "fixture");
        index_repo(&store, &embedder, &cfg).await.unwrap();
        // Uncommitted move: the working-tree diff shows R, rows move.
        git_in(&dir, &["mv", "a.md", "b.md"]);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.files_renamed, 1, "{r:?}");
        // Committed later: the same R shows again with nothing stored at a.md.
        git_in(&dir, &["commit", "-q", "-m", "move"]);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(!rows_of(&store, "b.md").is_empty(), "{r:?}");
        assert!(rows_of(&store, "a.md").is_empty());
    }

    #[tokio::test]
    async fn local_run_skips_while_another_holder_has_the_lease_and_takes_an_expired_one() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo("lease", &[("a.md", &format!("# A\n\n{}\n", s("a")))]);
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let cfg = cfg(&dir, H, "fixture");
        // A remote client holds the lease.
        assert!(matches!(
            store
                .repo_lease(H, "fixture", "remote-abc", LeaseOp::Acquire)
                .unwrap(),
            LeaseOutcome::Held(Some(_))
        ));
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(
            r.skipped
                .as_deref()
                .unwrap()
                .contains("lease held by remote-abc"),
            "{r:?}"
        );
        assert!(texts.lock().unwrap().is_empty());
        assert!(store.repo_all().unwrap().is_empty());
        // The remote holder still holds it (a skip never releases another's lease).
        let (_, _, lease) = store.repo_state(H, "fixture").unwrap();
        assert_eq!(lease.unwrap().holder, "remote-abc");

        // Expired: the local run takes it over and indexes.
        let expired = RepoLease {
            holder: "remote-abc".into(),
            expires_at_ms: crate::storage::now_ms() - 1,
        };
        store
            .meta_set(
                &format!("repo_index:{H}:fixture:lease"),
                &serde_json::to_string(&expired).unwrap(),
            )
            .unwrap();
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert!(r.skipped.is_none(), "{r:?}");
        assert_eq!(r.embedded, 1);
        // A write without the lease is refused by the store itself.
        let err = store
            .repo_write_file(H, "fixture", "remote-abc", "a.md", &[])
            .unwrap_err();
        assert!(
            err.downcast_ref::<crate::storage::LeaseLost>().is_some(),
            "{err:#}"
        );
    }

    /// Four section files of distinct words, as (path, content).
    fn backlog(tag: &str, sizes: &[(&str, usize)]) -> Vec<(String, String)> {
        sizes
            .iter()
            .map(|(path, n)| {
                let mut c = format!("# {path}\n\n{}\n", para(&format!("{tag}{path}0-word"), 60));
                for i in 1..*n {
                    let words = para(&format!("{tag}{path}{i}-word"), 60);
                    c.push_str("\n## S");
                    c.push_str(&i.to_string());
                    c.push_str("\n\n");
                    c.push_str(&words);
                    c.push('\n');
                }
                ((*path).to_string(), c)
            })
            .collect()
    }

    /// (path, key, hash, model) of every stored row: what a run wrote.
    fn row_set(store: &Store) -> Vec<(String, String, String, String)> {
        let mut v: Vec<_> = store
            .repo_hashes(H, "fixture")
            .unwrap()
            .into_iter()
            .map(|h| (h.path, h.section_key, h.content_hash, h.model))
            .collect();
        v.sort();
        v
    }

    /// Run under `cfg` until a run is not partial; checks the marker stays at
    /// `marker` on every partial run and returns the runs.
    async fn run_until_current(
        store: &Store,
        embedder: &Embedder,
        cfg: &IndexConfig,
        marker: Option<&str>,
    ) -> Vec<IndexReport> {
        let commit_key = format!("repo_index:{H}:{}:commit", cfg.name);
        let mut runs = Vec::new();
        for _ in 0..20 {
            let r = index_repo(store, embedder, cfg).await.unwrap();
            let partial = r.mode == "partial";
            runs.push(r.clone());
            if !partial {
                return runs;
            }
            assert_eq!(
                store.meta_get(&commit_key).unwrap().as_deref(),
                marker,
                "{r:?}"
            );
            let local = LocalStore::new(store, H, &cfg.name);
            let c = check_with(&local, cfg).await.unwrap();
            assert_eq!(c.mode, "catching-up", "{c:?}");
            let p = c.progress.unwrap();
            assert_eq!(p.pending, r.pending_after, "{p:?}");
        }
        panic!("no convergence in 20 runs: {runs:?}");
    }

    #[tokio::test]
    async fn a_backlog_over_the_budget_converges_to_the_unbounded_rows() {
        let first = backlog(
            "v1",
            &[("a.md", 2), ("b.md", 1), ("big.md", 5), ("old.md", 2)],
        );
        let refs: Vec<(&str, &str)> = first
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let dir = git_repo("backlog", &refs);
        // The reference store sees the same two commits without a budget.
        let reference = Store::open(":memory:").unwrap();
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        index_repo(&reference, &embedder, &cfg).await.unwrap();
        cfg.policy = SelfPolicy::Small { max_texts: 3 };
        let runs = run_until_current(&store, &embedder, &cfg, None).await;
        assert!(runs.len() > 2, "{runs:?}");
        // Ascending order: b (1) and a (2) fill the first run's budget.
        assert_eq!(runs[0].embedded, 3, "{:?}", runs[0]);
        assert_eq!(runs[0].files_processed, 2, "{:?}", runs[0]);
        assert_eq!(row_set(&store), row_set(&reference));

        // Second commit: an edit, a new file, a delete and a moved file with
        // an edit. The incremental backlog converges too, rename included.
        let second = backlog("v2", &[("a.md", 3), ("c.md", 4)]);
        for (p, c) in &second {
            write(&dir, p, c);
        }
        git_in(&dir, &["rm", "-q", "b.md"]);
        git_in(&dir, &["mv", "old.md", "new.md"]);
        let moved = std::fs::read_to_string(dir.join("new.md")).unwrap();
        write(
            &dir,
            "new.md",
            &format!("{moved}\n## Added\n\n{}\n", para("added-word", 60)),
        );
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "second"]);
        let old_marker = store
            .meta_get(&format!("repo_index:{H}:fixture:commit"))
            .unwrap();
        let mut unbounded = cfg.clone();
        unbounded.policy = SelfPolicy::All;
        index_repo(&reference, &embedder, &unbounded).await.unwrap();
        texts.lock().unwrap().clear();
        let runs = run_until_current(&store, &embedder, &cfg, old_marker.as_deref()).await;
        assert!(runs.len() > 1, "{runs:?}");
        assert_eq!(runs[0].files_renamed, 1, "{:?}", runs[0]);
        assert!(runs[1..].iter().all(|r| r.files_renamed == 0), "{runs:?}");
        assert_eq!(row_set(&store), row_set(&reference));
        // Every text was embedded once: nothing written early was redone.
        let embedded: usize = runs.iter().map(|r| r.embedded).sum();
        assert_eq!(embedded, texts.lock().unwrap().len());
        let last = runs.last().unwrap();
        assert_eq!(
            store
                .meta_get(&format!("repo_index:{H}:fixture:commit"))
                .unwrap()
                .as_deref(),
            Some(last.head.as_str())
        );
        let local = LocalStore::new(&store, H, "fixture");
        assert_eq!(check_with(&local, &cfg).await.unwrap().mode, "current");
        let p = store.repo_progress(H, "fixture").unwrap().unwrap();
        assert_eq!(
            (p.outcome.as_str(), p.pending),
            ("current", Some(0)),
            "{p:?}"
        );
    }

    #[tokio::test]
    async fn a_partial_run_after_a_rewind_keeps_the_old_marker_and_converges() {
        let s = |w: &str| para(&format!("{w}-word"), 60);
        let dir = git_repo(
            "rewind-partial",
            &[("a.md", &format!("# A\n\n{}\n", s("base")))],
        );
        with_remote(&dir);
        let store = Store::open(":memory:").unwrap();
        let reference = Store::open(":memory:").unwrap();
        let (embedder, _texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.git_ref = Some("HEAD".into());
        // Unpushed commit X indexed, then amended to X' with a backlog.
        write(&dir, "a.md", &format!("# A\n\n{}\n", s("first")));
        git_in(&dir, &["commit", "-q", "-am", "x"]);
        let x = index_repo(&store, &embedder, &cfg).await.unwrap().head;
        for (p, c) in backlog("amend", &[("a.md", 2), ("b.md", 3), ("c.md", 3)]) {
            write(&dir, &p, &c);
        }
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "--amend", "-m", "x2"]);
        let mut unbounded = cfg.clone();
        unbounded.policy = SelfPolicy::All;
        index_repo(&reference, &embedder, &unbounded).await.unwrap();
        cfg.policy = SelfPolicy::Small { max_texts: 3 };
        let runs = run_until_current(&store, &embedder, &cfg, Some(x.as_str())).await;
        assert!(runs.len() > 1, "{runs:?}");
        assert!(runs.iter().all(|r| r.rewound.is_some()), "{runs:?}");
        assert_eq!(runs[0].mode, "partial");
        assert_eq!(row_set(&store), row_set(&reference));
        assert!(!texts_of(&store, "a.md").contains("first-word"));
    }

    #[tokio::test]
    async fn a_partial_run_after_an_upstream_force_push_keeps_the_old_marker_and_converges() {
        let (_dir, bare, store, embedder, _texts, cfg) = indexed_remote_ref("force-partial", &[]);
        let old = index_repo(&store, &embedder, &cfg).await.unwrap().head;
        // Upstream rewrites main with a backlog; a fresh clone never had
        // the stored commit, so every catch-up run is a full pass.
        let up = clone_of(&bare, "force-partial-up");
        for (p, c) in backlog("fp", &[("a.md", 2), ("b.md", 3), ("c.md", 3), ("d.md", 1)]) {
            write(&up, &p, &c);
        }
        git_in(&up, &["add", "-A"]);
        git_in(&up, &["commit", "-q", "--amend", "-m", "x2"]);
        git_in(&up, &["push", "-q", "-f", "origin", "HEAD:main"]);
        let fresh = clone_of(&bare, "force-partial-fresh");
        let mut cfg = cfg.clone();
        cfg.repo_path = fresh;
        let reference = Store::open(":memory:").unwrap();
        index_repo(&reference, &embedder, &cfg).await.unwrap();
        cfg.policy = SelfPolicy::Small { max_texts: 3 };
        let runs = run_until_current(&store, &embedder, &cfg, Some(old.as_str())).await;
        assert!(runs.len() > 1, "{runs:?}");
        for r in &runs {
            assert!(r.mode == "full" || r.mode == "partial", "{r:?}");
            assert!(
                r.rewound.as_deref().unwrap().contains("force push"),
                "{r:?}"
            );
            assert_eq!(r.fetch.as_ref().unwrap().result, "ok", "{r:?}");
        }
        assert_eq!(row_set(&store), row_set(&reference));
        assert_ne!(runs.last().unwrap().head, old);
    }

    #[test]
    fn load_gate_skips_only_above_a_set_limit_with_a_reading() {
        assert!(load_gate(Some(3.5), Some(2.0)).unwrap().contains("3.50"));
        assert!(load_gate(Some(3.5), Some(2.0)).unwrap().contains("2.00"));
        assert_eq!(load_gate(Some(2.0), Some(2.0)), None);
        assert_eq!(load_gate(Some(9.0), None), None);
        assert_eq!(load_gate(None, Some(0.0)), None, "no reading: no gate");
    }

    #[tokio::test]
    async fn a_run_over_the_load_limit_skips_and_writes_no_rows() {
        let dir = git_repo(
            "load",
            &[("a.md", &format!("# A\n\n{}\n", para("a-word", 60)))],
        );
        let store = Store::open(":memory:").unwrap();
        let (embedder, texts) = recording(EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        // Below any real reading, so the gate closes wherever there is one.
        cfg.max_load = Some(-1.0);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        if read_load_average().is_none() {
            // No /proc/loadavg (macOS): no gate, the run goes on.
            assert_eq!(r.embedded, 1, "{r:?}");
            return;
        }
        assert_eq!(r.skip_kind.as_deref(), Some("load"), "{r:?}");
        assert!(r.skipped.as_deref().unwrap().contains("-1.00"), "{r:?}");
        assert!(r.load.is_some(), "{r:?}");
        assert!(texts.lock().unwrap().is_empty());
        assert!(store.repo_all().unwrap().is_empty());
        let (commit, _, lease) = store.repo_state(H, "fixture").unwrap();
        assert!(commit.is_none() && lease.is_none());
        // Only the progress record names the skip.
        let p = store.repo_progress(H, "fixture").unwrap().unwrap();
        assert_eq!(p.outcome, "skipped", "{p:?}");
        assert!(p.reason.unwrap().contains("load average"));
        // A limit above the reading runs.
        cfg.max_load = Some(f64::MAX);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.embedded, 1, "{r:?}");

        // A skip between two partial runs keeps the slot catching-up.
        write(&dir, "b.md", &format!("# B\n\n{}\n", para("b-word", 60)));
        write(&dir, "c.md", &format!("# C\n\n{}\n", para("c-word", 60)));
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "two"]);
        cfg.policy = SelfPolicy::Small { max_texts: 1 };
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(
            (r.mode.as_str(), r.pending_after),
            ("partial", Some(1)),
            "{r:?}"
        );
        cfg.max_load = Some(-1.0);
        let r = index_repo(&store, &embedder, &cfg).await.unwrap();
        assert_eq!(r.skip_kind.as_deref(), Some("load"), "{r:?}");
        let local = LocalStore::new(&store, H, "fixture");
        let c = check_with(&local, &cfg).await.unwrap();
        assert_eq!(c.mode, "catching-up", "{c:?}");
        let p = c.progress.unwrap();
        assert_eq!(
            (p.outcome.as_str(), p.done, p.pending),
            ("skipped", 1, Some(1)),
            "{p:?}"
        );
    }

    #[test]
    fn progress_adds_up_partial_runs_of_one_marker_and_keeps_it_over_a_skip() {
        let rec = |outcome: &str, marker: Option<&str>, done: usize, pending: Option<usize>| {
            IndexProgress {
                outcome: outcome.into(),
                marker: marker.map(str::to_string),
                done,
                pending,
                ..Default::default()
            }
        };
        let p1 = merge_progress(None, rec("partial", Some("m"), 3, Some(7)));
        let p2 = merge_progress(Some(&p1), rec("partial", Some("m"), 3, Some(4)));
        assert_eq!((p2.done, p2.pending), (6, Some(4)));
        let skip = merge_progress(Some(&p2), rec("skipped", None, 0, None));
        assert_eq!(
            (skip.marker.as_deref(), skip.done, skip.pending),
            (Some("m"), 6, Some(4))
        );
        let done = merge_progress(Some(&skip), rec("current", Some("n"), 4, Some(0)));
        assert_eq!((done.done, done.pending), (4, Some(0)));
    }
}
