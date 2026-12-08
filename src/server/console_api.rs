//! Console levels: the page asks for one small level at a time
//! instead of inlining the whole store. Page behaviour: docs/console.md.
//!
//! - A file counts once for tag co-occurrence, however many of its sections
//!   carry the pair, or one tagged file alone would join all its tags.
//! - A console search is a browse: it does not count as an access the way a
//!   tool search does.
//! - Tag counts read the `tags` column only, never `content`, so the parse
//!   stays small on a large store.

use super::{canonical_tag, console_key, unauthorized, AppState, QueryMap};
use crate::auth::Principal;
use crate::domain::Memory;
use crate::repo_index::{repo_search, take_chars, SNIPPET_CHARS};
use crate::search;
use crate::storage::{section_node, RepoRecord, Store};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

/// Tags drawn on the top level by default, and the most the page may ask for.
const TOP_DEFAULT: usize = 40;
const TOP_MAX: usize = 150;
/// Two top-level tags are joined when at least this many memories carry both.
/// One shared memory is noise at the top level: most tags meet once somewhere.
const PAIR_MIN: u32 = 2;
/// Newest memories of one tag drawn as its graph, by default and at most.
const TAG_GRAPH_DEFAULT: usize = 80;
const TAG_GRAPH_MAX: usize = 200;
/// Related tags drawn on the outer ring of a tag level.
const RELATED: usize = 8;
/// Side list page size on the tag level.
const PAGE: usize = 25;
/// Linked memories drawn around one memory.
const EGO_LINKS: u32 = 20;
/// Search hits drawn, by default and at most.
const SEARCH_DEFAULT: u32 = 40;
const SEARCH_MAX: u32 = 100;
/// Tag chips listed under a search.
const SEARCH_TAGS: usize = 12;
/// Store feed page size (the page's `PAGE_SIZE`), and the most one feed
/// request may ask for with `limit`.
const FEED_PAGE: usize = 50;
const FEED_MAX: usize = 200;
/// Sections the feed's "last indexed" list holds: the newest by
/// `indexed_at`. Sections carry no run id, and `indexed_at` moves only when
/// a section's text or model changed, so "the last run" cannot be told
/// apart exactly; the newest rows stand in for it.
const INDEXED_RECENT: usize = 200;
/// A title is the first line of the content, at most this many characters.
const TITLE_CHARS: usize = 160;
/// Sections of one file returned, in line order.
const FILE_SECTIONS_MAX: u32 = 500;

// ---------------------------------------------------------------------------
// Tag index: one parse of the `tags` column per scope set, cached.
// ---------------------------------------------------------------------------

struct IndexRow {
    id: String,
    created_at: String,
    /// Canonical tag ids, deduplicated, in the order written.
    tags: Vec<u32>,
}

/// Every live memory of one scope set by its tags. Holds ids, dates and tag
/// ids (plus each tag's dominant category), never content.
pub(super) struct TagIndex {
    /// Newest first, like the feed.
    rows: Vec<IndexRow>,
    names: Vec<String>,
    by_name: HashMap<String, u32>,
    /// Row positions per tag id, newest first.
    members: Vec<Vec<u32>>,
    /// Dominant category per tag id (ties go to the name that sorts first).
    cats: Vec<String>,
    /// The SQLite clock's UTC date, for "today".
    date: String,
    /// Non-dismissed links among these rows. Built here because it is the
    /// one stat that costs more than a few ms on a large store.
    links: u64,
    /// Shown repo sections, repo, path and line order.
    secs: Vec<SecRow>,
    /// Section positions per tag id, in `secs` order.
    sec_members: Vec<Vec<u32>>,
    /// Indexed repo names among `secs`, sorted (the repo filter).
    repos: Vec<String>,
}

struct SecRow {
    id: i64,
    repo: String,
    /// The section's file, numbered in `secs` order: a file's sections are
    /// next to each other and count once for tag co-occurrence.
    file: u32,
    tags: Vec<u32>,
}

/// Which items a level counts (`?src=`): `all` (memories and every
/// repo's sections, the default), `memories` (no sections), or `repo:<name>`
/// (memories and that repo's sections).
#[derive(Clone)]
enum Src {
    All,
    Memories,
    Repo(String),
}

impl Src {
    fn of(query: &HashMap<String, String>) -> Src {
        match query.get("src").map(|s| s.trim()) {
            Some("memories") => Src::Memories,
            Some(s) if s.starts_with("repo:") && s.len() > 5 => Src::Repo(s[5..].to_string()),
            _ => Src::All,
        }
    }

    fn takes(&self, s: &SecRow) -> bool {
        match self {
            Src::All => true,
            Src::Memories => false,
            Src::Repo(r) => s.repo == *r,
        }
    }

    fn label(&self) -> String {
        match self {
            Src::All => "all".into(),
            Src::Memories => "memories".into(),
            Src::Repo(r) => format!("repo:{r}"),
        }
    }
}

impl TagIndex {
    /// Canonical tag id of `t`, adding it when new.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "tag ids count the distinct tags of the selected scopes, far below u32::MAX"
    )]
    fn intern(
        names: &mut Vec<String>,
        by_name: &mut HashMap<String, u32>,
        members: &mut Vec<Vec<u32>>,
        cat_counts: &mut Vec<HashMap<String, u32>>,
        sec_members: &mut Vec<Vec<u32>>,
        t: &str,
    ) -> Option<u32> {
        let c = canonical_tag(t);
        if c.is_empty() {
            return None;
        }
        Some(*by_name.entry(c.clone()).or_insert_with(|| {
            names.push(c);
            members.push(Vec::new());
            cat_counts.push(HashMap::new());
            sec_members.push(Vec::new());
            (names.len() - 1) as u32
        }))
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "positions index the memories and sections of the selected scopes, far below u32::MAX"
    )]
    fn build(store: &Store, scopes: &[String]) -> anyhow::Result<TagIndex> {
        let date = store.current_date()?;
        let raw = store.tag_rows(scopes)?;
        let mut names: Vec<String> = Vec::new();
        let mut by_name: HashMap<String, u32> = HashMap::new();
        let mut members: Vec<Vec<u32>> = Vec::new();
        let mut cat_counts: Vec<HashMap<String, u32>> = Vec::new();
        let mut sec_members: Vec<Vec<u32>> = Vec::new();
        let mut rows = Vec::with_capacity(raw.len());
        for (pos, (id, tags, category, created_at)) in raw.into_iter().enumerate() {
            // A row whose tags do not parse is still a memory; it simply has
            // no tag to be found under.
            let written: Vec<String> = serde_json::from_str(&tags).unwrap_or_default();
            let mut ids: Vec<u32> = Vec::with_capacity(written.len());
            for t in written {
                let Some(tid) = Self::intern(
                    &mut names,
                    &mut by_name,
                    &mut members,
                    &mut cat_counts,
                    &mut sec_members,
                    &t,
                ) else {
                    continue;
                };
                if !ids.contains(&tid) {
                    ids.push(tid);
                    members[tid as usize].push(pos as u32);
                    *cat_counts[tid as usize]
                        .entry(category.clone())
                        .or_default() += 1;
                }
            }
            rows.push(IndexRow {
                id,
                created_at,
                tags: ids,
            });
        }
        let mut secs: Vec<SecRow> = Vec::new();
        let mut repos: Vec<String> = Vec::new();
        let (mut file, mut last) = (0u32, None::<(String, String, String)>);
        for s in store.repo_tag_rows(scopes)? {
            let here = (s.scope.clone(), s.repo.clone(), s.path.clone());
            if last.as_ref().is_some_and(|l| *l != here) {
                file += 1;
            }
            last = Some(here);
            let written: Vec<String> = s
                .tags
                .as_deref()
                .and_then(|t| serde_json::from_str(t).ok())
                .unwrap_or_default();
            let mut ids: Vec<u32> = Vec::with_capacity(written.len());
            for t in written {
                let Some(tid) = Self::intern(
                    &mut names,
                    &mut by_name,
                    &mut members,
                    &mut cat_counts,
                    &mut sec_members,
                    &t,
                ) else {
                    continue;
                };
                if !ids.contains(&tid) {
                    ids.push(tid);
                    sec_members[tid as usize].push(secs.len() as u32);
                }
            }
            if !repos.contains(&s.repo) {
                repos.push(s.repo.clone());
            }
            secs.push(SecRow {
                id: s.id,
                repo: s.repo,
                file,
                tags: ids,
            });
        }
        repos.sort();
        let cats = cat_counts
            .into_iter()
            .map(|m| {
                m.into_iter()
                    .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                    .map(|(c, _)| c)
                    .unwrap_or_default()
            })
            .collect();
        Ok(TagIndex {
            rows,
            names,
            by_name,
            members,
            cats,
            date,
            links: store.link_count(scopes)? + store.repo_link_count(scopes)?,
            secs,
            sec_members,
            repos,
        })
    }

    /// Items carrying tag `t` under `src`: (memories, sections).
    fn count(&self, t: usize, src: &Src) -> (usize, usize) {
        let secs = match src {
            Src::All => self.sec_members[t].len(),
            Src::Memories => 0,
            Src::Repo(_) => self.sec_members[t]
                .iter()
                .filter(|p| src.takes(&self.secs[**p as usize]))
                .count(),
        };
        (self.members[t].len(), secs)
    }

    fn is_today(&self, created_at: &str) -> bool {
        created_at.get(..10) == Some(self.date.as_str())
    }

    fn today(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| self.is_today(&r.created_at))
            .count()
    }
}

struct CachedIndex {
    key: String,
    at: Instant,
    index: Arc<TagIndex>,
}

static TAG_CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, CachedIndex>>> =
    std::sync::OnceLock::new();

/// The tag index of `scopes` (sorted and deduped by `select_reads`). Keyed
/// by the live count and the newest row, plus the
/// store's instance id so two stores never share an entry; a 5-minute
/// backstop catches a tag edit that moves neither.
fn tag_index(store: &Store, scopes: &[String]) -> anyhow::Result<Arc<TagIndex>> {
    let newest = store
        .list(scopes, None, None, 1, 0, false)?
        .first()
        .map(|m| m.updated_at.clone())
        .unwrap_or_default();
    // The repo marker moves with every indexing write and derived-tag fill.
    let key = format!(
        "{}|{}|{}|{}",
        store.instance_id()?,
        store.stats(scopes)?.total_memories,
        newest,
        store.repo_marker(scopes)?
    );
    let set = scopes.join(",");
    let cell = TAG_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Ok(guard) = cell.lock() {
        if let Some(c) = guard.get(&set) {
            if c.key == key && c.at.elapsed() < std::time::Duration::from_mins(5) {
                return Ok(Arc::clone(&c.index));
            }
        }
    }
    let index = Arc::new(TagIndex::build(store, scopes)?);
    if let Ok(mut guard) = cell.lock() {
        guard.insert(
            set,
            CachedIndex {
                key,
                at: Instant::now(),
                index: Arc::clone(&index),
            },
        );
    }
    Ok(index)
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Why a level could not be answered.
enum ApiError {
    NotFound(String),
    BadRequest(String),
    /// The embedding provider failed (search only).
    Upstream(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::Internal(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::Upstream(m) => (StatusCode::BAD_GATEWAY, m),
            ApiError::Internal(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        };
        (status, Json(json!({"error": msg}))).into_response()
    }
}

/// The scopes this request reads, or None when the key is missing or wrong
/// (the caller answers 401).
fn reader(
    state: &AppState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Option<Vec<String>> {
    let principal = console_key(headers).and_then(|k| state.keys.resolve(&k).cloned())?;
    Some(selected_scopes(&principal, query).0)
}

/// `?scopes=a,b` cut to the key's grants. Without `scopes` (absent or
/// empty) the console reads EVERY scope the key may read, and says
/// so with `true`: a key that writes one scope and reads another would
/// otherwise see only its (often empty) write scope. MCP `search` keeps the
/// write-scope default; this is the console only.
pub(super) fn selected_scopes(
    principal: &Principal,
    query: &HashMap<String, String>,
) -> (Vec<String>, bool) {
    let requested: Vec<&str> = query
        .get("scopes")
        .map(|s| s.split(',').filter(|x| !x.trim().is_empty()).collect())
        .unwrap_or_default();
    if requested.is_empty() {
        let mut all = principal.read_scopes.clone();
        all.sort();
        all.dedup();
        return (all, true);
    }
    (principal.select_reads(&requested), false)
}

/// A count parameter: the default when absent or unparsable, clamped to 1..=max.
fn count(query: &HashMap<String, String>, key: &str, default: usize, max: usize) -> usize {
    query
        .get(key)
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(1, max)
}

fn page_no(query: &HashMap<String, String>) -> usize {
    query
        .get("page")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

/// The first non-empty line of `content`, cut to `TITLE_CHARS` characters.
fn title(content: &str) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    match line.char_indices().nth(TITLE_CHARS) {
        Some((cut, _)) => format!("{}\u{2026}", &line[..cut]),
        None => line.to_string(),
    }
}

fn source(m: &Memory) -> Value {
    m.metadata.get("source").cloned().unwrap_or(Value::Null)
}

/// A memory as a node or list item: never its content.
fn node(m: &Memory) -> Value {
    json!({
        "id": m.id,
        "title": title(&m.content),
        "category": m.category,
        "created_at": m.created_at,
        "scope": m.scope,
    })
}

fn links_value(links: Vec<(String, String, f32)>) -> Vec<Value> {
    links
        .into_iter()
        .map(|(a, b, s)| json!({"a": a, "b": b, "s": s}))
        .collect()
}

/// Rows of `ids` (live, in `scopes`) keyed by id.
fn rows_by_id(
    store: &Store,
    scopes: &[String],
    ids: &[String],
) -> anyhow::Result<HashMap<String, Memory>> {
    Ok(store
        .live_by_ids(scopes, ids)?
        .into_iter()
        .map(|m| (m.id.clone(), m))
        .collect())
}

/// Run a level on the blocking pool: every level reads SQLite.
async fn blocking<F>(f: F) -> Result<Value, ApiError>
where
    F: FnOnce() -> Result<Value, ApiError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(anyhow::anyhow!("console level failed: {e}")))?
}

/// The JSON answer with its `Server-Timing` header.
fn respond(t0: Instant, out: Result<Value, ApiError>) -> Response {
    let mut resp = match out {
        Ok(v) => Json(v).into_response(),
        Err(e) => e.into_response(),
    };
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    if let Ok(v) = HeaderValue::from_str(&format!("app;dur={ms:.1}")) {
        resp.headers_mut().insert("server-timing", v);
    }
    resp
}

// ---------------------------------------------------------------------------
// Levels
// ---------------------------------------------------------------------------

/// The same answer for a scope outside the selection and for a repo or file
/// that does not exist, so the reply never tells which one it was.
fn no_repo() -> ApiError {
    ApiError::NotFound("no such indexed repo or file in the selected scopes".into())
}

/// `scope` and `repo` of a repo level, the scope checked against the
/// selection the request reads.
fn repo_target(
    scopes: &[String],
    query: &HashMap<String, String>,
) -> Result<(String, String), ApiError> {
    let get = |k: &str| {
        query
            .get(k)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::BadRequest(format!("'{k}' is required")))
    };
    let (scope, repo) = (get("scope")?, get("repo")?);
    if !scopes.contains(&scope) {
        return Err(no_repo());
    }
    Ok((scope, repo))
}

fn section_ref(repo: &str, path: &str, start: u32, end: u32) -> String {
    format!("{repo}:{path}:{start}-{end}")
}

fn tags_source(derived: i64) -> &'static str {
    match derived {
        crate::storage::TAGS_FROM_MEMORIES => "memories",
        crate::storage::TAGS_FROM_WORDS => "words",
        _ => "author",
    }
}

/// A repo section as a graph node or list item: never its whole text.
fn section_item(r: &RepoRecord, tags: &[String], derived: i64) -> Value {
    let heading = r.heading_path.rsplit(" > ").next().unwrap_or("").trim();
    json!({
        "type": "section",
        "id": section_node(r.id),
        "scope": r.scope,
        "repo": r.repo,
        "path": r.path,
        "ref": section_ref(&r.repo, &r.path, r.start_line, r.end_line),
        "heading_path": r.heading_path,
        "title": if heading.is_empty() { r.path.as_str() } else { heading },
        "kind": r.kind,
        "start_line": r.start_line,
        "end_line": r.end_line,
        "tags": tags,
        "tags_source": tags_source(derived),
    })
}

/// Section items for `ids` (shown rows in `scopes`), in the order of `ids`.
fn sections_by_id(store: &Store, scopes: &[String], ids: &[i64]) -> anyhow::Result<Vec<Value>> {
    let mut by: HashMap<i64, Value> = store
        .repo_by_ids(scopes, ids)?
        .into_iter()
        .map(|(r, t, d)| (r.id, section_item(&r, &t, d)))
        .collect();
    Ok(ids.iter().filter_map(|i| by.remove(i)).collect())
}

/// One file's sections in line order. The whole-file row is not one of
/// them: its description, with the rest of the frontmatter, is
/// the file's `meta`.
fn file_value(store: &Store, scope: &str, repo: &str, path: &str) -> Result<Value, ApiError> {
    let (rows, total) = store.repo_file_sections(scope, repo, path, FILE_SECTIONS_MAX)?;
    let meta = store.file_meta(scope, repo, path)?;
    if total == 0 && meta.is_none() {
        return Err(no_repo());
    }
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let tags: HashMap<i64, (Vec<String>, i64)> = store
        .repo_by_ids(&[scope.to_string()], &ids)?
        .into_iter()
        .map(|(r, t, d)| (r.id, (t, d)))
        .collect();
    Ok(json!({
        "scope": scope,
        "repo": repo,
        "path": path,
        "meta": meta,
        "total": total,
        "shown": rows.len(),
        "sections": rows.iter().map(|r| {
            let (t, d) = tags.get(&r.id).cloned().unwrap_or_default();
            let mut v = section_item(r, &t, d);
            v["snippet"] = json!(take_chars(r.content.trim(), SNIPPET_CHARS));
            v
        }).collect::<Vec<_>>(),
    }))
}

/// The top level: one graph of tags. A tag counts memories and
/// sections (under `src`), drawn biggest first; two drawn tags are joined
/// when at least `PAIR_MIN` items carry both.
#[expect(
    clippy::cast_possible_truncation,
    reason = "tag ids index `idx.names`, which holds far fewer than u32::MAX tags"
)]
fn overview_value(idx: &TagIndex, n: usize, src: &Src) -> Value {
    let counts: Vec<(usize, usize)> = (0..idx.names.len()).map(|t| idx.count(t, src)).collect();
    let mut order: Vec<usize> = (0..idx.names.len())
        .filter(|&t| counts[t].0 + counts[t].1 > 0)
        .collect();
    let tags_total = order.len();
    order.sort_by(|&a, &b| {
        (counts[b].0 + counts[b].1)
            .cmp(&(counts[a].0 + counts[a].1))
            .then_with(|| idx.names[a].cmp(&idx.names[b]))
    });
    order.truncate(n);
    let pos: HashMap<u32, usize> = order
        .iter()
        .enumerate()
        .map(|(p, &t)| (t as u32, p))
        .collect();
    // Pairs only among the tags drawn: items x (top tags per item)^2. A
    // memory is one item; a file is one item however many sections carry
    // the pair, or one tagged file alone would join all its tags.
    let mut pairs: HashMap<(usize, usize), u32> = HashMap::new();
    let mut here: Vec<usize> = Vec::new();
    let mut file_pairs: std::collections::HashSet<(usize, usize)> =
        std::collections::HashSet::default();
    let mut add = |tags: &[u32], out: &mut dyn FnMut((usize, usize))| {
        here.clear();
        here.extend(tags.iter().filter_map(|t| pos.get(t).copied()));
        here.sort_unstable();
        for i in 0..here.len() {
            for j in i + 1..here.len() {
                out((here[i], here[j]));
            }
        }
    };
    for r in &idx.rows {
        add(&r.tags, &mut |p| *pairs.entry(p).or_default() += 1);
    }
    let shown: Vec<&SecRow> = idx.secs.iter().filter(|s| src.takes(s)).collect();
    for (k, s) in shown.iter().enumerate() {
        add(&s.tags, &mut |p| {
            file_pairs.insert(p);
        });
        if shown.get(k + 1).is_none_or(|n| n.file != s.file) {
            for p in file_pairs.drain() {
                *pairs.entry(p).or_default() += 1;
            }
        }
    }
    let mut edges: Vec<((usize, usize), u32)> =
        pairs.into_iter().filter(|(_, k)| *k >= PAIR_MIN).collect();
    edges.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    json!({
        "total": idx.rows.len(),
        "sections": idx.secs.iter().filter(|s| src.takes(s)).count(),
        "src": src.label(),
        "repos": idx.repos,
        "tags_total": tags_total,
        "tags": order.iter().map(|&t| json!({
            "tag": idx.names[t],
            "count": counts[t].0 + counts[t].1,
            "mem": counts[t].0,
            "sec": counts[t].1,
            "cat": idx.cats[t],
        })).collect::<Vec<_>>(),
        "edges": edges.iter().map(|((a, b), k)| json!({
            "a": idx.names[order[*a]],
            "b": idx.names[order[*b]],
            "n": k,
        })).collect::<Vec<_>>(),
    })
}

fn tag_value(
    store: &Store,
    scopes: &[String],
    idx: &TagIndex,
    tag: &str,
    page: usize,
    // How many items to draw; None lists one page only, without a graph.
    graph: Option<usize>,
    src: &Src,
) -> Result<Value, ApiError> {
    let t = canonical_tag(tag);
    let tid = idx.by_name.get(&t).copied();
    let (mem, secs): (Vec<u32>, Vec<u32>) = match tid {
        Some(tid) => (
            idx.members[tid as usize].clone(),
            idx.sec_members[tid as usize]
                .iter()
                .copied()
                .filter(|p| src.takes(&idx.secs[*p as usize]))
                .collect(),
        ),
        None => (Vec::new(), Vec::new()),
    };
    let (Some(tid), false) = (tid, mem.is_empty() && secs.is_empty()) else {
        return Err(ApiError::NotFound(format!(
            "no memory or section carries the tag '{t}'"
        )));
    };
    // One list: memories newest first, then sections in repo, path and line
    // order, one page at a time.
    let total = mem.len() + secs.len();
    let pages = total.div_ceil(PAGE).max(1);
    let page = page.min(pages - 1);
    let mem_id = |p: &u32| idx.rows[*p as usize].id.clone();
    let sec_id = |p: &u32| idx.secs[*p as usize].id;
    let (from, to) = (page * PAGE, (page * PAGE + PAGE).min(total));
    let list_mem: Vec<String> = mem.iter().take(to).skip(from).map(mem_id).collect();
    let list_sec: Vec<i64> = secs
        .iter()
        .take(to.saturating_sub(mem.len()))
        .skip(from.saturating_sub(mem.len()))
        .map(sec_id)
        .collect();
    let (graph_mem, graph_sec): (Vec<String>, Vec<i64>) = if let Some(n) = graph {
        (
            mem.iter().take(n).map(mem_id).collect(),
            secs.iter().take(n).map(sec_id).collect(),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let mut want = graph_mem.clone();
    want.extend(list_mem.iter().filter(|i| !graph_mem.contains(i)).cloned());
    let rows = rows_by_id(store, scopes, &want)?;
    let pick = |ids: &[String]| -> Vec<Value> {
        ids.iter()
            .filter_map(|i| rows.get(i))
            .map(|m| {
                let mut v = node(m);
                v["type"] = json!("memory");
                v
            })
            .collect()
    };
    let mut list = pick(&list_mem);
    list.extend(sections_by_id(store, scopes, &list_sec)?);
    let mut out = json!({
        "tag": t,
        "count": total,
        "mem": mem.len(),
        "sec": secs.len(),
        "cat": idx.cats[tid as usize],
        "src": src.label(),
        "list": {"page": page, "pages": pages, "per_page": PAGE, "items": list},
    });
    if graph.is_some() {
        // Related tags: co-occurrence counted over this tag's own items, so
        // the cost follows the tag's size, not the store's. A file counts
        // once, as on the top level.
        let mut co: HashMap<u32, u32> = HashMap::new();
        for p in &mem {
            for &o in &idx.rows[*p as usize].tags {
                if o != tid {
                    *co.entry(o).or_default() += 1;
                }
            }
        }
        let mut seen: std::collections::HashSet<(u32, u32)> = std::collections::HashSet::default();
        for p in &secs {
            let s = &idx.secs[*p as usize];
            for &o in &s.tags {
                if o != tid && seen.insert((s.file, o)) {
                    *co.entry(o).or_default() += 1;
                }
            }
        }
        let mut related: Vec<(u32, u32)> = co.into_iter().collect();
        related.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| idx.names[a.0 as usize].cmp(&idx.names[b.0 as usize]))
        });
        related.truncate(RELATED);
        let mut links = store.links_among_scored(scopes, &graph_mem)?;
        let mut nodes = graph_mem.clone();
        nodes.extend(graph_sec.iter().map(|i| section_node(*i)));
        links.extend(store.repo_links_among(scopes, &nodes)?);
        let mut drawn = pick(&graph_mem);
        drawn.extend(sections_by_id(store, scopes, &graph_sec)?);
        out["shown"] = json!(drawn.len());
        out["items"] = json!(drawn);
        out["links"] = json!(links_value(links));
        out["related"] = json!(related
            .iter()
            .map(|(o, k)| {
                let (m, s) = idx.count(*o as usize, src);
                json!({
                    "tag": idx.names[*o as usize],
                    "n": k,
                    "count": m + s,
                    "mem": m,
                    "sec": s,
                    "cat": idx.cats[*o as usize],
                })
            })
            .collect::<Vec<_>>());
    }
    Ok(out)
}

fn memory_value(store: &Store, scopes: &[String], id: &str) -> Result<Value, ApiError> {
    let Some(m) = store.live_by_ids(scopes, &[id.to_string()])?.pop() else {
        return Err(ApiError::NotFound(format!("no live memory '{id}'")));
    };
    let linked = store.links_of(scopes, id, EGO_LINKS)?;
    let others: Vec<String> = linked.iter().map(|(o, _)| o.clone()).collect();
    let rows = rows_by_id(store, scopes, &others)?;
    let mut ids = vec![m.id.clone()];
    ids.extend(others.iter().filter(|o| rows.contains_key(*o)).cloned());
    let mut edges = store.links_among_scored(scopes, &ids)?;
    // Sections the link pass joined to this memory, drawn and
    // listed like linked memories.
    let sec_links: Vec<(i64, f32)> = store
        .repo_links_of(scopes, id, EGO_LINKS)?
        .into_iter()
        .filter_map(|(o, s)| {
            o.strip_prefix("s:")
                .and_then(|n| n.parse().ok())
                .map(|n| (n, s))
        })
        .collect();
    let sec_ids: Vec<i64> = sec_links.iter().map(|(i, _)| *i).collect();
    let sections: Vec<Value> = sections_by_id(store, scopes, &sec_ids)?
        .into_iter()
        .map(|mut v| {
            let n: i64 = v["id"]
                .as_str()
                .and_then(|s| s[2..].parse().ok())
                .unwrap_or(-1);
            let s = sec_links.iter().find(|(i, _)| *i == n).map(|(_, s)| *s);
            v["similarity"] = json!(s);
            v
        })
        .collect();
    let mut nodes = ids.clone();
    nodes.extend(
        sections
            .iter()
            .filter_map(|v| v["id"].as_str().map(str::to_string)),
    );
    edges.extend(store.repo_links_among(scopes, &nodes)?);
    let mut tags: Vec<String> = m
        .tags
        .iter()
        .map(|t| canonical_tag(t))
        .filter(|t| !t.is_empty())
        .collect();
    tags.sort();
    tags.dedup();
    Ok(json!({
        "id": m.id,
        "content": m.content,
        "title": title(&m.content),
        "category": m.category,
        "tags": tags,
        "created_at": m.created_at,
        "scope": m.scope,
        "source": source(&m),
        "links": linked.iter().filter_map(|(o, s)| rows.get(o).map(|r| {
            let mut v = node(r);
            v["similarity"] = json!(s);
            v
        })).collect::<Vec<_>>(),
        "sections": sections,
        "edges": links_value(edges),
    }))
}

/// Which list the store feed shows (`?filter=`): memories written today,
/// every memory (the default), or the newest indexed file sections.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Feed {
    Today,
    All,
    Indexed,
}

impl Feed {
    fn of(query: &HashMap<String, String>) -> Feed {
        match query.get("filter").map(String::as_str) {
            Some("today") => Feed::Today,
            Some("indexed") => Feed::Indexed,
            _ => Feed::All,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Feed::Today => "today",
            Feed::All => "all",
            Feed::Indexed => "indexed",
        }
    }
}

/// One window of a list of `total` items, `limit` long: from `offset`, or
/// from page `page` when no offset is given. A start past the end moves to
/// the last page. Returns (start, page, pages).
fn window(total: usize, limit: usize, page: usize, offset: Option<usize>) -> (usize, usize, usize) {
    let limit = limit.max(1);
    let pages = total.div_ceil(limit).max(1);
    let from = offset.unwrap_or_else(|| page.saturating_mul(limit));
    let from = if from >= total {
        (pages - 1) * limit
    } else {
        from
    };
    (from, from / limit, pages)
}

fn feed_value(
    store: &Store,
    scopes: &[String],
    idx: &TagIndex,
    feed: Feed,
    limit: usize,
    page: usize,
    offset: Option<usize>,
) -> Result<Value, ApiError> {
    let today = idx.today();
    let (total, from, page, pages, items) = if feed == Feed::Indexed {
        let recent = store.repo_newest_shown(scopes, INDEXED_RECENT)?;
        let (from, page, pages) = window(recent.len(), limit, page, offset);
        let ids: Vec<i64> = recent.iter().skip(from).take(limit).copied().collect();
        let mut by: HashMap<i64, Value> = store
            .repo_by_ids(scopes, &ids)?
            .into_iter()
            .map(|(r, t, d)| {
                let mut v = section_item(&r, &t, d);
                v["indexed_at"] = json!(r.indexed_at);
                (r.id, v)
            })
            .collect();
        let items: Vec<Value> = ids.iter().filter_map(|i| by.remove(i)).collect();
        (recent.len(), from, page, pages, items)
    } else {
        let list: Vec<&IndexRow> = idx
            .rows
            .iter()
            .filter(|r| feed == Feed::All || idx.is_today(&r.created_at))
            .collect();
        let (from, page, pages) = window(list.len(), limit, page, offset);
        let ids: Vec<String> = list
            .iter()
            .skip(from)
            .take(limit)
            .map(|r| r.id.clone())
            .collect();
        let rows = rows_by_id(store, scopes, &ids)?;
        let items: Vec<Value> = ids
            .iter()
            .filter_map(|i| rows.get(i))
            .map(|m| {
                json!({
                    "id": m.id,
                    "content": m.content,
                    "category": m.category,
                    "tags": m.tags,
                    "created_at": m.created_at,
                    "scope": m.scope,
                    "source": source(m),
                    "today": idx.is_today(&m.created_at),
                })
            })
            .collect();
        (list.len(), from, page, pages, items)
    };
    Ok(json!({
        "filter": feed.name(),
        "total": total,
        "all": idx.rows.len(),
        "today": today,
        "page": page,
        "pages": pages,
        "offset": from,
        "limit": limit,
        "items": items,
    }))
}

/// What the page inlines: the scope picker, the stats and the
/// date. No memory, no tag, no graph: each level is fetched on demand.
pub(super) fn page_value(
    store: &Store,
    principal: &Principal,
    scopes: &[String],
    defaulted: bool,
) -> anyhow::Result<Value> {
    let idx = tag_index(store, scopes)?;
    let stats = store.stats(scopes)?;
    // The sections the tag graph counts (shown rows), not every stored row.
    let files = idx.secs.len();
    let repos = store.repo_count(scopes)?;
    let newest = store.newest_created(scopes)?;
    let indexed = store.newest_indexed(scopes)?;
    Ok(json!({
        "date": idx.date,
        "scopes": {
            "write": principal.write_scope,
            "readable": principal.read_scopes,
            "selected": scopes,
            // No scope was asked for, so every readable scope is shown.
            "defaulted": defaulted,
        },
        "stats": {
            "memories": idx.rows.len(),
            "links": idx.links,
            "tags": idx.names.len(),
            "categories": stats.by_category.len(),
            "files": files,
            // How many sections the store's "last indexed" list holds.
            "recent_sections": files.min(INDEXED_RECENT),
            "repos": repos,
            "today": idx.today(),
            "newest": newest,
            "indexed": indexed,
        },
    }))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub(super) async fn overview(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let t0 = Instant::now();
    let Some(scopes) = reader(&state, &headers, &query) else {
        return unauthorized("sign in at /console");
    };
    let n = count(&query, "n", TOP_DEFAULT, TOP_MAX);
    let src = Src::of(&query);
    let out = blocking(move || {
        let idx = tag_index(&state.store, &scopes)?;
        Ok(overview_value(&idx, n, &src))
    })
    .await;
    respond(t0, out)
}

/// The tiles and the store list's counts for the selection, so a
/// page showing another server (the team view) can show that server's.
pub(super) async fn stats(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let t0 = Instant::now();
    let Some(principal) = console_key(&headers).and_then(|k| state.keys.resolve(&k).cloned())
    else {
        return unauthorized("sign in at /console");
    };
    let out = blocking(move || {
        let (scopes, defaulted) = selected_scopes(&principal, &query);
        Ok(page_value(&state.store, &principal, &scopes, defaulted)?)
    })
    .await;
    respond(t0, out)
}

pub(super) async fn tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let t0 = Instant::now();
    let Some(scopes) = reader(&state, &headers, &query) else {
        return unauthorized("sign in at /console");
    };
    let Some(t) = query.get("t").filter(|t| !t.trim().is_empty()).cloned() else {
        return respond(t0, Err(ApiError::BadRequest("'t' is required".into())));
    };
    let n = count(&query, "n", TAG_GRAPH_DEFAULT, TAG_GRAPH_MAX);
    let page = page_no(&query);
    let graph = (query.get("graph").map(String::as_str) != Some("0")).then_some(n);
    let src = Src::of(&query);
    let out = blocking(move || {
        let idx = tag_index(&state.store, &scopes)?;
        tag_value(&state.store, &scopes, &idx, &t, page, graph, &src)
    })
    .await;
    respond(t0, out)
}

pub(super) async fn memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let t0 = Instant::now();
    let Some(scopes) = reader(&state, &headers, &query) else {
        return unauthorized("sign in at /console");
    };
    let Some(id) = query.get("id").filter(|t| !t.trim().is_empty()).cloned() else {
        return respond(t0, Err(ApiError::BadRequest("'id' is required".into())));
    };
    let out = blocking(move || memory_value(&state.store, &scopes, id.trim())).await;
    respond(t0, out)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "n is clamped to SEARCH_MAX (100)"
)]
pub(super) async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let t0 = Instant::now();
    let Some(scopes) = reader(&state, &headers, &query) else {
        return unauthorized("sign in at /console");
    };
    let q = query
        .get("q")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if q.is_empty() {
        return respond(t0, Err(ApiError::BadRequest("'q' is required".into())));
    }
    let n = count(&query, "n", SEARCH_DEFAULT as usize, SEARCH_MAX as usize) as u32;
    // The same path as the MCP `search` tool: embed the query, then the
    // hybrid ranking over the selected scopes.
    let embedding = match state.embedder.embed_query(&q).await {
        Ok(e) => e,
        Err(e) => {
            return respond(
                t0,
                Err(ApiError::Upstream(format!(
                    "embedding provider error: {e:#}"
                ))),
            )
        }
    };
    let embed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let out = blocking(move || {
        let sections = repo_search(&state.store, &scopes, &embedding, &q, n)?;
        let params = search::SearchParams {
            query_embedding: embedding,
            query_text: q.clone(),
            category: None,
            tags: Vec::new(),
            limit: n,
            min_similarity: 0.0,
        };
        let mem_hits: Vec<_> = search::hybrid_search(&state.store, &scopes, &params)?
            .into_iter()
            .filter(|r| !r.memory.archived)
            .collect();
        // One list ranked by score the way the MCP `search` tool ranks
        // source=all; `n` caps the merged list.
        let mut ranked: Vec<(f64, Value)> = mem_hits
            .iter()
            .map(|r| {
                let mut v = node(&r.memory);
                v["type"] = json!("memory");
                v["score"] = json!(r.score);
                v["semantic"] = json!(r.semantic_score);
                v["keyword"] = json!(r.keyword_score);
                (f64::from(r.score), v)
            })
            .collect();
        ranked.extend(sections.iter().map(|h| {
            (
                f64::from(h.score),
                json!({
                    "type": "section",
                    "ref": section_ref(&h.repo, &h.path, h.start_line, h.end_line),
                    "scope": h.scope,
                    "repo": h.repo,
                    "path": h.path,
                    "start_line": h.start_line,
                    "end_line": h.end_line,
                    "heading_path": h.heading_path,
                    "kind": h.kind,
                    "snippet": h.snippet,
                    "score": h.score,
                    "semantic": h.semantic_score,
                    "keyword": h.keyword_score,
                }),
            )
        }));
        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(n as usize);
        let hits: Vec<_> = mem_hits
            .iter()
            .filter(|r| {
                ranked
                    .iter()
                    .any(|(_, v)| v["type"] == "memory" && v["id"] == r.memory.id.as_str())
            })
            .collect();
        let ids: Vec<String> = hits.iter().map(|r| r.memory.id.clone()).collect();
        let links = state.store.links_among_scored(&scopes, &ids)?;
        let mut tag_n: HashMap<String, u32> = HashMap::new();
        for r in &hits {
            let mut seen: Vec<String> = Vec::new();
            for t in &r.memory.tags {
                let c = canonical_tag(t);
                if !c.is_empty() && !seen.contains(&c) {
                    *tag_n.entry(c.clone()).or_default() += 1;
                    seen.push(c);
                }
            }
        }
        let mut tags: Vec<(String, u32)> = tag_n.into_iter().collect();
        tags.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        tags.truncate(SEARCH_TAGS);
        Ok(json!({
            "query": q,
            "embed_ms": (embed_ms * 10.0).round() / 10.0,
            "results": ranked.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
            "links": links_value(links),
            "tags": tags.iter().map(|(t, c)| json!({"tag": t, "count": c})).collect::<Vec<_>>(),
        }))
    })
    .await;
    respond(t0, out)
}

pub(super) async fn feed(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let t0 = Instant::now();
    let Some(scopes) = reader(&state, &headers, &query) else {
        return unauthorized("sign in at /console");
    };
    let feed = Feed::of(&query);
    let page = page_no(&query);
    // `limit` and `offset` window the list directly; without them `page`
    // counts pages of `FEED_PAGE`, as the console asks.
    let limit = count(&query, "limit", FEED_PAGE, FEED_MAX);
    let offset = query
        .get("offset")
        .and_then(|s| s.trim().parse::<usize>().ok());
    let out = blocking(move || {
        let idx = tag_index(&state.store, &scopes)?;
        feed_value(&state.store, &scopes, &idx, feed, limit, page, offset)
    })
    .await;
    respond(t0, out)
}

pub(super) async fn file(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let t0 = Instant::now();
    let Some(scopes) = reader(&state, &headers, &query) else {
        return unauthorized("sign in at /console");
    };
    let (scope, repo) = match repo_target(&scopes, &query) {
        Ok(t) => t,
        Err(e) => return respond(t0, Err(e)),
    };
    let Some(path) = query.get("path").filter(|p| !p.trim().is_empty()).cloned() else {
        return respond(t0, Err(ApiError::BadRequest("'path' is required".into())));
    };
    let out = blocking(move || file_value(&state.store, &scope, &repo, &path)).await;
    respond(t0, out)
}

/// CORS for the console API, so a console served by one server can read
/// another server's levels from the browser. Only origins listed in
/// `AppState::console_origins` get headers; with none listed every request
/// passes through untouched. The key travels in `x-api-key`, never a cookie,
/// so credentials are not allowed.
pub(super) async fn cors(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::http::header;
    let origin = req
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|o| state.console_origins.iter().any(|a| a == o))
        .and_then(|o| HeaderValue::from_str(o).ok());
    let Some(origin) = origin else {
        return next.run(req).await;
    };
    let mut resp = if req.method() == axum::http::Method::OPTIONS {
        let mut r = StatusCode::NO_CONTENT.into_response();
        let h = r.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("x-api-key"),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        r
    } else {
        let mut r = next.run(req).await;
        r.headers_mut().insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("server-timing"),
        );
        r
    };
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.append(header::VARY, HeaderValue::from_static("origin"));
    resp
}

#[cfg(test)]
mod tests {
    use super::{title, window};

    #[test]
    fn a_feed_window_pages_by_page_or_offset_and_clamps_to_the_last_page() {
        // 120 items, 50 a page: pages start at 0, 50 and 100.
        assert_eq!(window(120, 50, 0, None), (0, 0, 3));
        assert_eq!(window(120, 50, 2, None), (100, 2, 3));
        assert_eq!(window(120, 50, 9, None), (100, 2, 3), "past the end");
        assert_eq!(window(120, 50, 0, Some(100)), (100, 2, 3));
        assert_eq!(window(120, 50, 0, Some(70)), (70, 1, 3), "any offset");
        assert_eq!(window(120, 50, 0, Some(500)), (100, 2, 3));
        assert_eq!(window(0, 50, 3, None), (0, 0, 1), "empty list");
        assert_eq!(window(50, 50, 1, None), (0, 0, 1), "exactly one page");
    }

    #[test]
    fn a_title_is_the_first_line_cut_to_its_cap() {
        assert_eq!(title("\n  first line \nsecond"), "first line");
        let long = "x".repeat(200);
        let t = title(&long);
        assert_eq!(t.chars().count(), super::TITLE_CHARS + 1);
        assert!(t.ends_with('\u{2026}'));
        // Multi-byte text is cut on a character boundary.
        assert_eq!(title(&"\u{00e9}".repeat(161)).chars().count(), 161);
    }
}
