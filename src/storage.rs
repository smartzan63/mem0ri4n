//! SQLite storage layer. The schema lives only in this file and every
//! migration runs inside `Store::open()`, so code and schema cannot drift
//! apart. One `Mutex<Connection>`, no pool: personal scale.

use crate::domain::{is_valid_category, is_valid_scope, IndexProgress, Memory, MemoryLink, Stats};
use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OptionalExtension, ToSql};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use uuid::Uuid;

const SCHEMA_V1: &str = "
BEGIN;
CREATE TABLE memories (
  id         TEXT PRIMARY KEY,
  content    TEXT NOT NULL,
  category   TEXT NOT NULL,
  tags       TEXT NOT NULL DEFAULT '[]',
  metadata   TEXT NOT NULL DEFAULT '{}',
  embedding  BLOB,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE VIRTUAL TABLE memories_fts USING fts5(
  content,
  content='memories',
  content_rowid='rowid'
);
CREATE TRIGGER memories_ai AFTER INSERT ON memories BEGIN
  INSERT INTO memories_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER memories_ad AFTER DELETE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, content) VALUES ('delete', old.rowid, old.content);
END;
CREATE TRIGGER memories_au AFTER UPDATE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, content) VALUES ('delete', old.rowid, old.content);
  INSERT INTO memories_fts(rowid, content) VALUES (new.rowid, new.content);
END;
PRAGMA user_version = 1;
COMMIT;
";

const SCHEMA_V2: &str = "
BEGIN;
ALTER TABLE memories ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
PRAGMA user_version = 2;
COMMIT;
";

const SCHEMA_V3: &str = "
BEGIN;
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
PRAGMA user_version = 3;
COMMIT;
";

const SCHEMA_V4: &str = "
BEGIN;
CREATE TABLE memory_links (
  a_id       TEXT NOT NULL,
  b_id       TEXT NOT NULL,
  similarity REAL NOT NULL,
  model      TEXT NOT NULL,
  status     TEXT NOT NULL DEFAULT 'open',
  created_at TEXT NOT NULL,
  PRIMARY KEY (a_id, b_id)
);
CREATE INDEX memory_links_status ON memory_links(status);
CREATE TRIGGER memory_links_gc AFTER DELETE ON memories BEGIN
  DELETE FROM memory_links WHERE a_id = old.id OR b_id = old.id;
END;
PRAGMA user_version = 4;
COMMIT;
";

/// The scope every row from before scopes existed lands in, and the column
/// default. The ONE place this name is spelled.
pub const DEFAULT_SCOPE: &str = "home";

/// The `user_version` `Store::open` migrates to.
pub const SCHEMA_VERSION: i64 = 7;

/// Schema v7: per-scope isolation. Every existing row is tagged with
/// `DEFAULT_SCOPE`. Built at runtime so the scope name lives in one constant.
fn schema_v7() -> String {
    format!(
        "
BEGIN;
ALTER TABLE memories ADD COLUMN scope TEXT NOT NULL DEFAULT '{DEFAULT_SCOPE}';
CREATE INDEX memories_scope ON memories(scope, archived);
PRAGMA user_version = 7;
COMMIT;
"
    )
}

/// `?,?,?` for an IN list of `n` bound values.
fn holes(n: usize) -> String {
    std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",")
}

const NOW_SQL: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now')";

fn encode_embedding(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

fn decode_embedding(bytes: &[u8]) -> Result<Vec<f32>> {
    if !bytes.len().is_multiple_of(4) {
        bail!(
            "embedding blob length {} is not a multiple of 4",
            bytes.len()
        );
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect())
}

/// English stopwords dropped from keyword queries before the OR-join: an
/// OR-joined stopword matches nearly every memory, and the relative bm25
/// normalization then compresses real differences. Must stay sorted
/// (`binary_search`).
const STOPWORDS: &[&str] = &[
    "a", "about", "after", "all", "also", "an", "and", "any", "are", "as", "at", "be", "because",
    "been", "before", "being", "but", "by", "can", "could", "did", "do", "does", "for", "from",
    "had", "has", "have", "how", "i", "if", "in", "into", "is", "it", "its", "just", "me", "my",
    "no", "not", "of", "on", "or", "our", "out", "over", "should", "so", "some", "than", "that",
    "the", "their", "them", "then", "there", "these", "they", "this", "to", "under", "up", "was",
    "we", "were", "what", "when", "where", "which", "who", "why", "will", "with", "would", "you",
    "your",
];

fn is_stopword(token: &str) -> bool {
    STOPWORDS
        .binary_search(&token.to_lowercase().as_str())
        .is_ok()
}

/// Escape a user query for FTS5: each whitespace-separated token becomes a
/// double-quoted string (internal quotes doubled), joined with OR. Stopword
/// tokens are dropped first; if every token is a stopword, all tokens are
/// kept so degenerate queries degrade to the old behavior instead of
/// matching nothing. Returns None for an empty/whitespace-only query.
fn fts_escape(query: &str) -> Option<String> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let content: Vec<&str> = tokens.iter().copied().filter(|t| !is_stopword(t)).collect();
    let chosen = if content.is_empty() {
        &tokens
    } else {
        &content
    };
    Some(
        chosen
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

type RawRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
);

fn raw_to_memory(raw: RawRow) -> Result<Memory> {
    let (id, content, category, tags, metadata, created_at, updated_at, archived, scope) = raw;
    Ok(Memory {
        id,
        scope,
        content,
        category,
        tags: serde_json::from_str(&tags)?,
        metadata: serde_json::from_str(&metadata)?,
        created_at,
        updated_at,
        archived: archived != 0,
    })
}

/// Schema v5: the usage signal. Age alone is a bad eviction criterion and
/// reference count is the right one. This schema only RECORDS usage;
/// retention acts on it.
///
/// The trigger swap matters as much as the columns. `memories_au` fired on
/// ANY update, so it rebuilt the FTS row for its memory. A search that touches
/// fifty rows would have rewritten fifty FTS entries for nothing. FTS mirrors
/// `content` and only `content`, so the trigger is narrowed to that column.
const SCHEMA_V5: &str = "
BEGIN;
ALTER TABLE memories ADD COLUMN last_accessed TEXT;
ALTER TABLE memories ADD COLUMN access_count INTEGER NOT NULL DEFAULT 0;
DROP TRIGGER memories_au;
CREATE TRIGGER memories_au AFTER UPDATE OF content ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, content) VALUES ('delete', old.rowid, old.content);
  INSERT INTO memories_fts(rowid, content) VALUES (new.rowid, new.content);
END;
PRAGMA user_version = 5;
COMMIT;
";

/// Schema v6: the dirty queue. The write path runs its bands after the row
/// is stored, so a band pass that fails leaves a row stored and unjudged.
/// Such a row is parked here so the next slice retries it, instead of
/// waiting a full cursor pass, and the write is reported as successful.
///
/// The primary key does the deduplication: queueing the same id twice is one
/// row, so a retry storm cannot grow the table.
const SCHEMA_V6: &str = "
BEGIN;
CREATE TABLE maintenance_queue (
  id        TEXT PRIMARY KEY,
  queued_at TEXT NOT NULL
);
CREATE TRIGGER maintenance_queue_gc AFTER DELETE ON memories BEGIN
  DELETE FROM maintenance_queue WHERE id = old.id;
END;
PRAGMA user_version = 6;
COMMIT;
";

const MEMORY_COLS: &str =
    "id, content, category, tags, metadata, created_at, updated_at, archived, scope";

fn read_raw(r: &rusqlite::Row) -> rusqlite::Result<RawRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
    ))
}

/// One live embedded row, as the bands and the maintenance worker see it.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbRow {
    pub rowid: i64,
    pub id: String,
    pub scope: String,
    pub created_at: String,
    /// Shared with the vector cache: cloning a row never copies the vector.
    pub embedding: Arc<[f32]>,
}

type RawEmb = (i64, String, String, String, Vec<u8>);

fn raw_to_emb(raw: RawEmb) -> Result<EmbRow> {
    let (rowid, id, scope, created_at, blob) = raw;
    Ok(EmbRow {
        rowid,
        id,
        scope,
        created_at,
        embedding: decode_embedding(&blob)?.into(),
    })
}

fn read_emb(r: &rusqlite::Row) -> rusqlite::Result<RawEmb> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

/// The one definition of a row the vector readers can see: embedded and not
/// archived. The cache holds exactly these rows; the disk readers filter on it.
const LIVE_EMB: &str = "embedding IS NOT NULL AND archived = 0";

/// Decoded f32 vectors of every live embedded row, at full precision, keyed by
/// rowid so the worker's `rowid > cursor ORDER BY rowid` walk is a range scan.
///
/// Coherence: it lives inside the same mutex as the connection, and every
/// writer that can change a row's embedding, archived flag or existence
/// re-reads that row from disk under the same lock hold (`Inner::sync`).
/// Scope and `created_at` never change after insert (every UPDATE pins
/// `scope = ?`), so they are cached as written. A writer in ANOTHER process
/// is invisible to it: see docs/DECISIONS.md.
#[derive(Default)]
struct VectorCache {
    by_rowid: BTreeMap<i64, EmbRow>,
    rowid_of: HashMap<String, i64>,
}

impl VectorCache {
    fn insert(&mut self, row: EmbRow) {
        self.rowid_of.insert(row.id.clone(), row.rowid);
        self.by_rowid.insert(row.rowid, row);
    }

    fn remove(&mut self, id: &str) {
        if let Some(rowid) = self.rowid_of.remove(id) {
            self.by_rowid.remove(&rowid);
        }
    }
}

/// What the store's mutex guards. Derefs to the connection so the plain
/// SQL methods read as if on the connection.
struct Inner {
    conn: Connection,
    /// `None` until first use (or after `exec_raw`); built from disk then.
    vectors: Option<VectorCache>,
}

impl std::ops::Deref for Inner {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl Inner {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the elapsed milliseconds of one load fit u64 by many orders of magnitude"
    )]
    #[expect(
        clippy::expect_used,
        reason = "the cache is filled just above when it is empty"
    )]
    fn vectors(&mut self) -> Result<&VectorCache> {
        if self.vectors.is_none() {
            let started = std::time::Instant::now();
            let mut cache = VectorCache::default();
            let mut stmt = self.conn.prepare(&format!(
                "SELECT rowid, id, scope, created_at, embedding FROM memories WHERE {LIVE_EMB}"
            ))?;
            let raws: Vec<RawEmb> = stmt
                .query_map([], read_emb)?
                .collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            let mut floats = 0usize;
            for raw in raws {
                let row = raw_to_emb(raw)?;
                floats += row.embedding.len();
                cache.insert(row);
            }
            tracing::info!(
                rows = cache.by_rowid.len(),
                mib = (floats * 4) as f64 / (1024.0 * 1024.0),
                ms = started.elapsed().as_millis() as u64,
                "vector cache built"
            );
            self.vectors = Some(cache);
        }
        Ok(self.vectors.as_ref().expect("just built"))
    }

    /// Bring one id's cache entry in line with disk after a write: removed,
    /// then re-read if the row still exists, is embedded and is live. Called
    /// under the same lock hold as the write. If the re-read fails, the whole
    /// cache is dropped and rebuilt on next use: the write itself has already
    /// committed, so it must not be reported as failed, and a stale entry
    /// must never be served.
    fn sync(&mut self, id: &str) {
        let Some(cache) = self.vectors.as_mut() else {
            return; // not built yet: the build will read the new state
        };
        cache.remove(id);
        let fresh = self
            .conn
            .query_row(
                &format!(
                    "SELECT rowid, id, scope, created_at, embedding FROM memories
                     WHERE id = ?1 AND {LIVE_EMB}"
                ),
                [id],
                read_emb,
            )
            .optional()
            .map_err(anyhow::Error::from)
            .and_then(|raw| raw.map(raw_to_emb).transpose());
        match fresh {
            Ok(Some(row)) => cache.insert(row),
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, %id, "vector cache resync failed; dropping the cache");
                self.vectors = None;
            }
        }
    }
}

/// What `Store::archive_if_covered` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveOutcome {
    /// The loser was archived with `superseded_by`.
    Archived,
    /// The loser holds these tokens the winner lacks, so it stays live.
    Kept(Vec<String>),
    /// One of the rows no longer exists, or the loser was already archived.
    Gone,
    /// The winner or the loser is a shared copy (`memory_shares`): a
    /// share never archives a team row, and a later team row never archives
    /// a share. Both rows stay live; callers treat it like `Kept` and record
    /// an open link.
    Refused,
}

/// What `Store::share` did.
#[derive(Debug, Clone, PartialEq)]
pub enum ShareOutcome {
    /// A new copy was written into the destination scope.
    Created(Memory, ShareRecord),
    /// This source was shared into the destination before and that copy
    /// still exists (live or archived): nothing was written.
    Existing(Memory, ShareRecord),
    /// No live memory with this id in the source scope.
    SourceMissing,
    /// The source has no embedding (a legacy row): embed `content` and call
    /// again with it.
    NeedsEmbedding { content: String },
}

/// Server-owned provenance of one shared copy. Kept out of the copy's
/// editable metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ShareRecord {
    pub copy_id: String,
    pub dest_scope: String,
    pub source_scope: String,
    pub source_id: String,
    pub shared_at: String,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

pub struct Store {
    conn: Mutex<Inner>,
    /// Repo index vectors, deliberately NOT in `VectorCache`: the
    /// write bands and the maintenance worker read that cache, and repo rows
    /// must never reach them. Tagged with the `meta` generation it was read
    /// at; a search reloads it when the indexer has bumped the counter.
    repo_vectors: Mutex<Option<RepoVectors>>,
}

/// Share provenance. Idempotent, run on every open, outside
/// `user_version`, like the repo index. One row per shared copy; the unique
/// `(dest_scope, source_id)` makes a re-share of the same source a no-op.
/// The GC trigger fires on the COPY only: hard-deleting the copy allows a new
/// share, while deleting the personal source keeps the copy's provenance.
const SHARE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_shares (
  copy_id      TEXT PRIMARY KEY,
  dest_scope   TEXT NOT NULL,
  source_scope TEXT NOT NULL,
  source_id    TEXT NOT NULL,
  shared_at    TEXT NOT NULL,
  UNIQUE (dest_scope, source_id)
);
CREATE TRIGGER IF NOT EXISTS memory_shares_gc AFTER DELETE ON memories BEGIN
  DELETE FROM memory_shares WHERE copy_id = old.id;
END;
";

/// Repo index schema. Idempotent, run on every open, outside
/// `user_version`. `section_key` is unique per file: heading path, an
/// ordinal for duplicate headings and a part number for split sections.
const REPO_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS repo_sections (
  id           INTEGER PRIMARY KEY,
  scope        TEXT NOT NULL,
  repo         TEXT NOT NULL,
  path         TEXT NOT NULL,
  section_key  TEXT NOT NULL,
  heading_path TEXT NOT NULL,
  kind         TEXT NOT NULL,
  start_line   INTEGER NOT NULL,
  end_line     INTEGER NOT NULL,
  content      TEXT NOT NULL,
  content_hash TEXT NOT NULL,
  embedding    BLOB NOT NULL,
  model        TEXT NOT NULL,
  indexed_at   TEXT NOT NULL,
  UNIQUE (scope, repo, path, section_key)
);
CREATE VIRTUAL TABLE IF NOT EXISTS repo_sections_fts USING fts5(
  heading_path,
  content,
  content='repo_sections',
  content_rowid='id'
);
CREATE TRIGGER IF NOT EXISTS repo_sections_ai AFTER INSERT ON repo_sections BEGIN
  INSERT INTO repo_sections_fts(rowid, heading_path, content) VALUES (new.id, new.heading_path, new.content);
END;
CREATE TRIGGER IF NOT EXISTS repo_sections_ad AFTER DELETE ON repo_sections BEGIN
  INSERT INTO repo_sections_fts(repo_sections_fts, rowid, heading_path, content) VALUES ('delete', old.id, old.heading_path, old.content);
END;
CREATE TRIGGER IF NOT EXISTS repo_sections_au AFTER UPDATE OF heading_path, content ON repo_sections BEGIN
  INSERT INTO repo_sections_fts(repo_sections_fts, rowid, heading_path, content) VALUES ('delete', old.id, old.heading_path, old.content);
  INSERT INTO repo_sections_fts(rowid, heading_path, content) VALUES (new.id, new.heading_path, new.content);
END;
";

/// Idempotent like `REPO_SCHEMA`: the OKF frontmatter of each indexed
/// file, and the similarity links of the maintenance pass that have a repo
/// section on at least one end. A link end is a memory id or `s:<section id>`
/// (`section_node`). Links of a section go when the section is deleted or its
/// vector changes; links of a memory go when the memory is deleted. The new
/// `repo_sections` columns `tags` and `tags_derived` are added by
/// `add_column_once`, because SQLite has no `ADD COLUMN IF NOT EXISTS`.
const REPO_META_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS repo_files (
  scope       TEXT NOT NULL,
  repo        TEXT NOT NULL,
  path        TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  tags        TEXT NOT NULL DEFAULT '[]',
  doc_type    TEXT NOT NULL DEFAULT '',
  updated     TEXT NOT NULL DEFAULT '',
  status      TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (scope, repo, path)
);
CREATE TABLE IF NOT EXISTS repo_links (
  a          TEXT NOT NULL,
  b          TEXT NOT NULL,
  scope      TEXT NOT NULL,
  similarity REAL NOT NULL,
  model      TEXT NOT NULL,
  PRIMARY KEY (a, b)
);
CREATE INDEX IF NOT EXISTS repo_links_b ON repo_links(b);
CREATE TRIGGER IF NOT EXISTS repo_links_gc_section AFTER DELETE ON repo_sections BEGIN
  DELETE FROM repo_links WHERE a = 's:' || old.id OR b = 's:' || old.id;
END;
CREATE TRIGGER IF NOT EXISTS repo_links_gc_reembed AFTER UPDATE OF embedding ON repo_sections
  WHEN old.embedding IS NOT new.embedding BEGIN
  DELETE FROM repo_links WHERE a = 's:' || old.id OR b = 's:' || old.id;
END;
CREATE TRIGGER IF NOT EXISTS repo_links_gc_memory AFTER DELETE ON memories BEGIN
  DELETE FROM repo_links WHERE a = old.id OR b = old.id;
END;
";

/// `tags_derived` values: who wrote a section's `tags`. Author tags come
/// from the file's frontmatter; the two derived kinds are recomputed when
/// the section changes (`tags` is NULL until then).
pub const TAGS_AUTHOR: i64 = 0;
pub const TAGS_FROM_MEMORIES: i64 = 1;
pub const TAGS_FROM_WORDS: i64 = 2;

/// The link-end id of a repo section (`repo_links`, console graph nodes).
pub fn section_node(id: i64) -> String {
    format!("s:{id}")
}

/// Rows a search or a graph never shows: sections of a file marked
/// `status: stale`, and a whole-file row without a description (no
/// longer written, but rows from older runs stay until the next full pass).
/// Expects `repo_sections s` and the `repo_files f` LEFT JOIN of `FILE_JOIN`.
const SHOWN_SQL: &str =
    "coalesce(f.status, '') != 'stale' AND NOT (s.kind = 'file' AND s.content = '')";
const FILE_JOIN: &str =
    "LEFT JOIN repo_files f ON f.scope = s.scope AND f.repo = s.repo AND f.path = s.path";

/// Caps on frontmatter as stored (the upload API takes it from other
/// machines, so the server applies them too).
const META_TAGS_MAX: usize = 32;
const META_TAG_CHARS: usize = 64;
const META_DESCRIPTION_CHARS: usize = 1000;
const META_FIELD_CHARS: usize = 64;

/// A file's OKF frontmatter: `description`, `tags`, `type`,
/// `updated`, `status`. Unknown keys are not kept. On the wire it is the
/// optional `meta` of a file upload.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FileMeta {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, rename = "type")]
    pub doc_type: String,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub status: String,
}

impl FileMeta {
    /// The stored form: tags canonical (`crate::server::canonical_tag`),
    /// deduplicated and capped, status lowercased, every field cut to its cap.
    #[must_use]
    pub fn normalized(&self) -> FileMeta {
        let cut = |s: &str, n: usize| -> String { s.trim().chars().take(n).collect() };
        let mut tags: Vec<String> = Vec::new();
        for t in &self.tags {
            let c = crate::server::canonical_tag(t);
            let ok = !c.is_empty()
                && c.chars().count() <= META_TAG_CHARS
                && !c.chars().any(|ch| ch.is_control() || ch == ',');
            if ok && !tags.contains(&c) && tags.len() < META_TAGS_MAX {
                tags.push(c);
            }
        }
        FileMeta {
            description: cut(&self.description, META_DESCRIPTION_CHARS),
            tags,
            doc_type: cut(&self.doc_type, META_FIELD_CHARS),
            updated: cut(&self.updated, META_FIELD_CHARS),
            status: cut(&self.status, META_FIELD_CHARS).to_lowercase(),
        }
    }

    pub fn is_stale(&self) -> bool {
        self.status == "stale"
    }
}

/// Add a column unless it exists (an idempotent migration outside
/// `user_version`, like the repo tables).
fn add_column_once(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |r| r.get(0),
    )?;
    if n == 0 {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))?;
    }
    Ok(())
}

/// `meta` key of the repo index generation counter, bumped by the indexer at
/// the end of a run that changed anything.
pub const REPO_GENERATION_KEY: &str = "repo_index_generation";

struct RepoVectors {
    generation: String,
    rows: Arc<Vec<RepoVec>>,
}

impl std::fmt::Debug for RepoVec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoVec").finish_non_exhaustive()
    }
}

/// One shown repo row's vector (stale files and empty file rows are left
/// out), as the search, the tag derivation and the link pass read it.
#[derive(Clone)]
pub struct RepoVec {
    pub id: i64,
    pub scope: String,
    pub repo: String,
    /// `path#key` without the `~k` part number: the split pieces of one
    /// section share it (and 200 chars of overlap), so the link pass skips
    /// pairs within one piece group.
    pub piece_group: String,
    pub vector: Arc<[f32]>,
}

/// One repo index row as the indexer writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoRow {
    pub section_key: String,
    pub heading_path: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
    pub content: String,
    pub content_hash: String,
    /// None = keep the stored vector. The write then requires a
    /// stored row with the same key, `content_hash` and model, or it fails.
    pub embedding: Option<Vec<f32>>,
    pub model: String,
}

/// What the indexer needs to know about a stored row to reuse it (no
/// vector; an unchanged row is written back as "keep").
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RepoHash {
    pub path: String,
    pub section_key: String,
    pub content_hash: String,
    pub model: String,
}

/// The per-repo write lease, kept in `meta` as JSON.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RepoLease {
    pub holder: String,
    /// Unix ms by the clock of the machine that holds the db.
    pub expires_at_ms: u64,
}

/// Lease operations on `Store::repo_lease`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseOp {
    Acquire,
    Renew,
    Release,
}

/// Outcome of a lease operation.
#[derive(Debug, Clone, PartialEq)]
pub enum LeaseOutcome {
    /// The caller holds the lease until `expires_at_ms` (None after release).
    Held(Option<RepoLease>),
    /// Someone else holds a live lease.
    Busy(RepoLease),
}

/// Error raised by a repo write whose caller does not hold a live lease.
/// The HTTP layer maps it to 409.
#[derive(Debug)]
pub struct LeaseLost(pub String);

impl std::fmt::Display for LeaseLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lease not held: {}", self.0)
    }
}

impl std::error::Error for LeaseLost {}

/// Error raised when a row sent without a vector ("keep") matches no stored
/// row: the stored rows changed since the caller read them. HTTP 409.
#[derive(Debug)]
pub struct StaleKeep(pub String);

impl std::fmt::Display for StaleKeep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for StaleKeep {}

/// Lease lifetime; each write renews it.
pub const REPO_LEASE_TTL_MS: u64 = 10 * 60 * 1000;

#[expect(
    clippy::cast_possible_truncation,
    reason = "milliseconds since the epoch fit u64 for hundreds of millions of years"
)]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `repo_meta_key` suffix: when the repo's last indexing run finished.
const FINISHED_AT: &str = "finished_at";
/// `repo_meta_key` suffix: the last run's [`IndexProgress`] (JSON).
const PROGRESS: &str = "progress";

pub(crate) fn repo_meta_key(scope: &str, repo: &str, what: &str) -> String {
    format!("repo_index:{scope}:{repo}:{what}")
}

/// Move the repo generation, so every process reloads its repo vectors.
fn bump_repo_generation(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)",
        [REPO_GENERATION_KEY],
    )?;
    Ok(())
}

/// Check that `holder` holds a live lease and push its expiry out. Runs
/// inside the caller's write transaction.
fn renew_lease_tx(
    tx: &rusqlite::Transaction<'_>,
    scope: &str,
    repo: &str,
    holder: &str,
) -> Result<()> {
    let key = repo_meta_key(scope, repo, "lease");
    let cur: Option<String> = tx
        .query_row("SELECT value FROM meta WHERE key = ?1", [&key], |r| {
            r.get(0)
        })
        .optional()?;
    let cur: Option<RepoLease> = cur.and_then(|v| serde_json::from_str(&v).ok());
    let now = now_ms();
    match cur {
        Some(l) if l.holder == holder && l.expires_at_ms > now => {}
        Some(l) if l.expires_at_ms > now => {
            return Err(LeaseLost(format!(
                "held by {} for {} more ms",
                l.holder,
                l.expires_at_ms - now
            ))
            .into())
        }
        Some(l) => return Err(LeaseLost(format!("lease of {} expired", l.holder)).into()),
        None => return Err(LeaseLost("no lease taken".to_string()).into()),
    }
    let next = RepoLease {
        holder: holder.to_string(),
        expires_at_ms: now + REPO_LEASE_TTL_MS,
    };
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, serde_json::to_string(&next)?],
    )?;
    Ok(())
}

/// The stored frontmatter of one file, if the writer stored any.
fn file_meta_tx(
    conn: &Connection,
    scope: &str,
    repo: &str,
    path: &str,
) -> Result<Option<FileMeta>> {
    let row: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT description, tags, doc_type, updated, status FROM repo_files
             WHERE scope = ?1 AND repo = ?2 AND path = ?3",
            params![scope, repo, path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    Ok(
        row.map(|(description, tags, doc_type, updated, status)| FileMeta {
            description,
            tags: serde_json::from_str(&tags).unwrap_or_default(),
            doc_type,
            updated,
            status,
        }),
    )
}

/// Filters of `Store::repo_catalog`; None matches everything. `tag` matches
/// the file's frontmatter tags in canonical form, `doc_type` its `type`
/// ignoring ASCII case.
#[derive(Debug, Clone, Default)]
pub struct CatalogFilter {
    pub repo: Option<String>,
    pub path_prefix: Option<String>,
    pub tag: Option<String>,
    pub doc_type: Option<String>,
}

/// One file of the repo catalog. Empty fields are left out on the wire,
/// because agents pay for every token of a catalog page.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CatalogEntry {
    pub scope: String,
    pub repo: String,
    pub path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(rename = "type", skip_serializing_if = "String::is_empty")]
    pub doc_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub updated: String,
}

/// A stored repo row as search returns it (no vector).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RepoRecord {
    pub id: i64,
    pub scope: String,
    pub repo: String,
    pub path: String,
    pub heading_path: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
    pub content: String,
    pub content_hash: String,
    pub model: String,
    pub indexed_at: String,
}

/// Input of derived tagging: the text of every shown section of a repo,
/// and `(id, text)` of the sections still waiting for tags.
pub type TagInput = (Vec<(String, String)>, Vec<(i64, String)>);

impl std::fmt::Debug for SectionLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SectionLinks").finish_non_exhaustive()
    }
}

/// The links the maintenance pass computed for one section (`id`, graph
/// node `node`), strongest first.
pub struct SectionLinks {
    pub id: i64,
    pub node: String,
    pub scope: String,
    pub links: Vec<(String, f32)>,
}

/// One shown section's tags as the console's tag graph reads them.
#[derive(Debug, Clone, PartialEq)]
pub struct SectionTags {
    pub id: i64,
    pub scope: String,
    pub repo: String,
    pub path: String,
    /// JSON list; None while derived tags are pending.
    pub tags: Option<String>,
}

impl Store {
    /// Open (or create) the database at `path` and run migrations.
    /// `":memory:"` is valid and used by tests.
    pub fn open(path: &str) -> Result<Self> {
        let conn = Connection::open(path)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        if version < 2 {
            conn.execute_batch(SCHEMA_V2)?;
        }
        if version < 3 {
            conn.execute_batch(SCHEMA_V3)?;
        }
        if version < 4 {
            conn.execute_batch(SCHEMA_V4)?;
        }
        if version < 5 {
            conn.execute_batch(SCHEMA_V5)?;
        }
        if version < 6 {
            conn.execute_batch(SCHEMA_V6)?;
        }
        if version < 7 {
            conn.execute_batch(&schema_v7())?;
        }
        // The links GC trigger deletes `WHERE a_id = ? OR b_id = ?`;
        // the primary key covers a_id only, so without this every memory delete
        // scanned the whole links table. Idempotent and outside user_version;
        // an existing database gets it on next open.
        conn.execute_batch("CREATE INDEX IF NOT EXISTS memory_links_b ON memory_links(b_id);")?;
        // The repo index. Same reasoning as memory_links_b: outside
        // user_version, so SCHEMA_VERSION stays 7.
        conn.execute_batch(REPO_SCHEMA)?;
        // Frontmatter, section tags, section links. Same reasoning.
        conn.execute_batch(REPO_META_SCHEMA)?;
        add_column_once(&conn, "repo_sections", "tags", "TEXT")?;
        add_column_once(
            &conn,
            "repo_sections",
            "tags_derived",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        // Sections whose links are still to be computed by the maintenance
        // pass: new rows, rows whose vector changed, and on upgrade every
        // existing row, so links written under the old uncapped rule are
        // redone under `SECTION_LINKS_MAX`.
        add_column_once(
            &conn,
            "repo_sections",
            "links_pending",
            "INTEGER NOT NULL DEFAULT 1",
        )?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS repo_sections_links_pending ON repo_sections(id) WHERE links_pending = 1;
             CREATE TRIGGER IF NOT EXISTS repo_sections_links_pending AFTER UPDATE OF embedding ON repo_sections
               WHEN old.embedding IS NOT new.embedding BEGIN
               UPDATE repo_sections SET links_pending = 1 WHERE id = new.id;
             END;",
        )?;
        // Share provenance, outside user_version for the same reason.
        conn.execute_batch(SHARE_SCHEMA)?;
        // The indexer is a second process writing the same file while the
        // server runs (rollback journal, not WAL): wait for the lock instead
        // of failing with SQLITE_BUSY.
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        // Identity of THIS store, generated once and never rewritten. /health
        // publishes it so a client can pin the server it trusts instead of
        // trusting whatever device currently answers on the configured IP.
        conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('instance_id', ?1)",
            [Uuid::new_v4().to_string()],
        )?;
        Ok(Self {
            conn: Mutex::new(Inner {
                conn,
                vectors: None,
            }),
            repo_vectors: Mutex::new(None),
        })
    }

    /// Build the vector cache now instead of on the first search, so the
    /// first request after a restart does not pay for it. Logs one line.
    pub fn warm_vectors(&self) -> Result<()> {
        self.lock()?.vectors().map(|_| ())
    }

    /// The stable id of this store, created on first open.
    pub fn instance_id(&self) -> Result<String> {
        Ok(self.lock()?.query_row(
            "SELECT value FROM meta WHERE key = 'instance_id'",
            [],
            |r| r.get(0),
        )?)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Inner>> {
        self.conn
            .lock()
            .map_err(|e| anyhow!("connection mutex poisoned: {e}"))
    }

    /// The one by-id fetch. A row outside `scopes` is indistinguishable from
    /// a missing row: that is the whole cross-scope contract for ids.
    fn get_with<S: AsRef<str>>(
        conn: &Connection,
        scopes: &[S],
        id: &str,
    ) -> Result<Option<Memory>> {
        if scopes.is_empty() {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {MEMORY_COLS} FROM memories WHERE id = ? AND scope IN ({})",
            holes(scopes.len())
        );
        let mut bound: Vec<&dyn ToSql> = vec![&id];
        let strs: Vec<&str> = scopes.iter().map(std::convert::AsRef::as_ref).collect();
        bound.extend(strs.iter().map(|s| s as &dyn ToSql));
        let raw: Option<RawRow> = conn
            .query_row(&sql, bound.as_slice(), read_raw)
            .optional()?;
        raw.map(raw_to_memory).transpose()
    }

    /// Returns an error if `category` is not in `domain::CATEGORIES` or
    /// `metadata` is not a JSON object.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the public store API takes the caller's metadata as an owned value"
    )]
    pub fn create(
        &self,
        scope: &str,
        content: &str,
        category: &str,
        tags: &[String],
        metadata: serde_json::Value,
        embedding: Option<&[f32]>,
    ) -> Result<Memory> {
        if !is_valid_category(category) {
            bail!("invalid category: {category}");
        }
        if !metadata.is_object() {
            bail!("metadata must be a JSON object");
        }
        if !is_valid_scope(scope) {
            bail!("invalid scope: {scope:?}");
        }
        let id = Uuid::new_v4().to_string();
        let tags_json = serde_json::to_string(tags)?;
        let metadata_json = serde_json::to_string(&metadata)?;
        let blob = embedding.map(encode_embedding);
        let mut conn = self.lock()?;
        conn.execute(
            &format!(
                "INSERT INTO memories (id, content, category, tags, metadata, embedding, created_at, updated_at, scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, {NOW_SQL}, {NOW_SQL}, ?7)"
            ),
            params![id, content, category, tags_json, metadata_json, blob, scope],
        )?;
        conn.sync(&id);
        Self::get_with(&conn, &[scope], &id)?.ok_or_else(|| anyhow!("row vanished after insert"))
    }

    /// Copy the live memory `source_id` of `source_scope` into `dest_scope`
    /// (a share), in one IMMEDIATE transaction that re-checks the source and
    /// the existing share. The copy carries content, category, tags and the
    /// embedding; its metadata starts empty and provenance goes to
    /// `memory_shares`. No write bands, no links: the caller must not judge
    /// the copy. `embedded` is `(content, vector)` for a legacy source
    /// without an embedding; it is used only while the source content still
    /// equals the embedded text.
    pub fn share(
        &self,
        source_scope: &str,
        dest_scope: &str,
        source_id: &str,
        embedded: Option<(&str, &[f32])>,
    ) -> Result<ShareOutcome> {
        type Source = (String, String, String, Option<Vec<u8>>);
        if !is_valid_scope(dest_scope) || dest_scope == source_scope {
            bail!("invalid share scope: {dest_scope:?}");
        }
        let mut guard = self.lock()?;
        let tx = guard_tx(&mut guard)?;
        let source: Option<Source> = tx
            .query_row(
                "SELECT content, category, tags, embedding FROM memories
                 WHERE id = ?1 AND scope = ?2 AND archived = 0",
                params![source_id, source_scope],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((content, category, tags_json, blob)) = source else {
            return Ok(ShareOutcome::SourceMissing);
        };
        let existing: Option<ShareRecord> = tx
            .query_row(
                "SELECT copy_id, dest_scope, source_scope, source_id, shared_at
                 FROM memory_shares WHERE dest_scope = ?1 AND source_id = ?2",
                params![dest_scope, source_id],
                |r| {
                    Ok(ShareRecord {
                        copy_id: r.get(0)?,
                        dest_scope: r.get(1)?,
                        source_scope: r.get(2)?,
                        source_id: r.get(3)?,
                        shared_at: r.get(4)?,
                    })
                },
            )
            .optional()?;
        if let Some(record) = existing {
            let copy = Self::get_with(&tx, &[dest_scope], &record.copy_id)?
                .ok_or_else(|| anyhow!("share row without its copy {}", record.copy_id))?;
            return Ok(ShareOutcome::Existing(copy, record));
        }
        let blob = match (blob, embedded) {
            (Some(b), _) => b,
            (None, Some((text, v))) if text == content => encode_embedding(v),
            (None, _) => return Ok(ShareOutcome::NeedsEmbedding { content }),
        };
        let copy_id = Uuid::new_v4().to_string();
        tx.execute(
            &format!(
                "INSERT INTO memories (id, content, category, tags, metadata, embedding, created_at, updated_at, scope)
                 VALUES (?1, ?2, ?3, ?4, '{{}}', ?5, {NOW_SQL}, {NOW_SQL}, ?6)"
            ),
            params![copy_id, content, category, tags_json, blob, dest_scope],
        )?;
        tx.execute(
            &format!(
                "INSERT INTO memory_shares (copy_id, dest_scope, source_scope, source_id, shared_at)
                 VALUES (?1, ?2, ?3, ?4, {NOW_SQL})"
            ),
            params![copy_id, dest_scope, source_scope, source_id],
        )?;
        let record = tx.query_row(
            "SELECT shared_at FROM memory_shares WHERE copy_id = ?1",
            [&copy_id],
            |r| {
                Ok(ShareRecord {
                    copy_id: copy_id.clone(),
                    dest_scope: dest_scope.to_string(),
                    source_scope: source_scope.to_string(),
                    source_id: source_id.to_string(),
                    shared_at: r.get(0)?,
                })
            },
        )?;
        let copy = Self::get_with(&tx, &[dest_scope], &copy_id)?
            .ok_or_else(|| anyhow!("row vanished after insert"))?;
        tx.commit()?;
        guard.sync(&copy_id);
        Ok(ShareOutcome::Created(copy, record))
    }

    /// By id, but only inside `scopes`: another scope's id reads as missing.
    pub fn get(&self, scopes: &[String], id: &str) -> Result<Option<Memory>> {
        let conn = self.lock()?;
        Self::get_with(&conn, scopes, id)
    }

    /// Every scope that holds at least one row. For the keyless walkers only
    /// (reembed); request paths take their scopes from the key.
    pub fn scopes(&self) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT DISTINCT scope FROM memories ORDER BY scope")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Newest-first (`created_at` DESC). `tag` filters memories whose tags array
    /// contains the exact string. Archived rows are excluded unless
    /// `include_archived` is set.
    pub fn list(
        &self,
        scopes: &[String],
        category: Option<&str>,
        tag: Option<&str>,
        limit: u32,
        offset: u32,
        include_archived: bool,
    ) -> Result<Vec<Memory>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql = format!("SELECT {MEMORY_COLS} FROM memories");
        let scope_clause = format!("scope IN ({})", holes(scopes.len()));
        let mut clauses: Vec<&str> = vec![&scope_clause];
        let mut args: Vec<Box<dyn ToSql>> = scopes
            .iter()
            .map(|s| Box::new(s.clone()) as Box<dyn ToSql>)
            .collect();
        if !include_archived {
            clauses.push("archived = 0");
        }
        if let Some(c) = category {
            clauses.push("category = ?");
            args.push(Box::new(c.to_string()));
        }
        if let Some(t) = tag {
            clauses
                .push("EXISTS (SELECT 1 FROM json_each(memories.tags) WHERE json_each.value = ?)");
            args.push(Box::new(t.to_string()));
        }
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
        sql.push_str(" ORDER BY created_at DESC, rowid DESC LIMIT ? OFFSET ?");
        args.push(Box::new(limit));
        args.push(Box::new(offset));

        let conn = self.lock()?;
        let mut stmt = conn.prepare(&sql)?;
        let raws: Vec<RawRow> = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter().map(std::convert::AsRef::as_ref)),
                read_raw,
            )?
            .collect::<rusqlite::Result<_>>()?;
        raws.into_iter().map(raw_to_memory).collect()
    }

    /// Partial update; `None` keeps the current value. Refreshes `updated_at`.
    /// Validates category if provided. Returns Ok(None) for an unknown id.
    /// `archived` toggles the soft-archive flag (reversible).
    #[allow(
        clippy::too_many_arguments,
        reason = "one flat insert per table row; a params struct would only rename the columns"
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "the public store API takes the caller's metadata as an owned value"
    )]
    pub fn update(
        &self,
        scope: &str,
        id: &str,
        content: Option<&str>,
        category: Option<&str>,
        tags: Option<&[String]>,
        metadata: Option<serde_json::Value>,
        embedding: Option<&[f32]>,
        archived: Option<bool>,
    ) -> Result<Option<Memory>> {
        if let Some(c) = category {
            if !is_valid_category(c) {
                bail!("invalid category: {c}");
            }
        }
        if let Some(m) = &metadata {
            if !m.is_object() {
                bail!("metadata must be a JSON object");
            }
        }
        let tags_json = tags.map(serde_json::to_string).transpose()?;
        let metadata_json = metadata.as_ref().map(serde_json::to_string).transpose()?;
        let blob = embedding.map(encode_embedding);
        let archived_int = archived.map(i64::from);
        let mut conn = self.lock()?;
        let changed = conn.execute(
            &format!(
                "UPDATE memories SET
                   content    = COALESCE(?2, content),
                   category   = COALESCE(?3, category),
                   tags       = COALESCE(?4, tags),
                   metadata   = COALESCE(?5, metadata),
                   embedding  = COALESCE(?6, embedding),
                   archived   = COALESCE(?7, archived),
                   updated_at = {NOW_SQL}
                 WHERE id = ?1 AND scope = ?8"
            ),
            params![
                id,
                content,
                category,
                tags_json,
                metadata_json,
                blob,
                archived_int,
                scope
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        // Even a metadata-only update resyncs: cheap, and it covers unarchive,
        // which keeps the stored blob (COALESCE) that the cache had dropped.
        conn.sync(id);
        Self::get_with(&conn, &[scope], id)
    }

    /// Overwrite only the embedding blob. Leaves `updated_at` untouched: the
    /// content did not change, only its vector representation (used by
    /// reembedding after an embedding-provider switch). Returns true if the
    /// row exists.
    pub fn set_embedding(&self, scope: &str, id: &str, embedding: &[f32]) -> Result<bool> {
        let blob = encode_embedding(embedding);
        let mut conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE memories SET embedding = ?2 WHERE id = ?1 AND scope = ?3",
            params![id, blob, scope],
        )?;
        conn.sync(id);
        Ok(changed > 0)
    }

    /// Returns true if a row was deleted.
    /// Only inside `scope`: another scope's id deletes nothing, like a missing id.
    pub fn delete(&self, scope: &str, id: &str) -> Result<bool> {
        let mut conn = self.lock()?;
        let changed = conn.execute(
            "DELETE FROM memories WHERE id = ?1 AND scope = ?2",
            params![id, scope],
        )?;
        conn.sync(id);
        Ok(changed > 0)
    }

    /// Current UTC date "YYYY-MM-DD" from the SQLite clock (the same source
    /// as the row timestamps, so "today" comparisons stay consistent).
    pub fn current_date(&self) -> Result<String> {
        let conn = self.lock()?;
        Ok(conn.query_row("SELECT date('now')", [], |r| r.get(0))?)
    }

    /// Counts over `scopes` only. `db_size_bytes` is the whole file: SQLite
    /// has no per-scope size.
    pub fn stats(&self, scopes: &[String]) -> Result<Stats> {
        let conn = self.lock()?;
        let inn = format!("scope IN ({})", holes(scopes.len().max(1)));
        // An empty scope set binds one impossible value rather than `IN ()`.
        let none = [String::new()];
        let bind: &[String] = if scopes.is_empty() { &none } else { scopes };
        let p = rusqlite::params_from_iter(bind.iter());
        let total: u64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM memories WHERE archived = 0 AND {inn}"),
            p,
            |r| r.get::<_, i64>(0).map(i64::cast_unsigned),
        )?;
        let archived: u64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM memories WHERE archived != 0 AND {inn}"),
            rusqlite::params_from_iter(bind.iter()),
            |r| r.get::<_, i64>(0).map(i64::cast_unsigned),
        )?;
        let mut by_category = BTreeMap::new();
        let mut stmt = conn.prepare(&format!(
            "SELECT category, COUNT(*) FROM memories WHERE archived = 0 AND {inn} GROUP BY category"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (cat, n) = row?;
            by_category.insert(cat, n.cast_unsigned());
        }
        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let mut index_slots = BTreeMap::new();
        let mut stmt = conn.prepare(
            "SELECT key, value FROM meta
             WHERE substr(key, 1, length(?1)) = ?1 AND key LIKE ?2",
        )?;
        for scope in scopes {
            let prefix = format!("repo_index:{scope}:");
            let rows = stmt.query_map(params![prefix, format!("%:{PROGRESS}")], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (key, value) = row?;
                let repo = key[prefix.len()..key.len() - PROGRESS.len() - 1].to_string();
                if let Ok(p) = serde_json::from_str::<IndexProgress>(&value) {
                    index_slots.insert(format!("{scope}/{repo}"), p);
                }
            }
        }
        Ok(Stats {
            scopes: scopes.to_vec(),
            total_memories: total,
            archived_memories: archived,
            by_category,
            db_size_bytes: (page_count * page_size).cast_unsigned(),
            index_slots,
        })
    }

    /// All (id, embedding) pairs for ACTIVE (non-archived) rows that have an
    /// embedding, in rowid order. Used by brute-force semantic search and the
    /// console; archived rows must not surface in either. Served from the
    /// vector cache. (Reembedding does not use this: it iterates
    /// `list(.., include_archived=true)`.)
    pub fn all_embeddings(&self, scopes: &[String]) -> Result<Vec<(String, Arc<[f32]>)>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.lock()?;
        let cache = conn.vectors()?;
        Ok(cache
            .by_rowid
            .values()
            .filter(|r| scopes.contains(&r.scope))
            .map(|r| (r.id.clone(), Arc::clone(&r.embedding)))
            .collect())
    }

    /// Every non-archived row with an embedding, in rowid order starting
    /// after `after_rowid`. The maintenance worker walks the store with this
    /// so one slice is a bounded, resumable window rather than a full sweep.
    ///
    /// Spans EVERY scope: the worker has no key. Each row carries its scope,
    /// and the worker judges it only against rows of that same scope.
    pub fn embeddings_after(&self, after_rowid: i64, limit: u32) -> Result<Vec<EmbRow>> {
        let mut conn = self.lock()?;
        let cache = conn.vectors()?;
        Ok(cache
            .by_rowid
            .range(after_rowid.saturating_add(1)..)
            .take(limit as usize)
            .map(|(_, r)| r.clone())
            .collect())
    }

    /// Every live embedded row of ONE scope, in rowid order. The write bands'
    /// neighbourhood: a write is never compared with another scope's rows.
    pub fn embeddings_in(&self, scope: &str) -> Result<Vec<EmbRow>> {
        let mut conn = self.lock()?;
        let cache = conn.vectors()?;
        Ok(cache
            .by_rowid
            .values()
            .filter(|r| r.scope == scope)
            .cloned()
            .collect())
    }

    /// Read a `meta` value. Used for the worker cursor and its model stamp.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock()?;
        Ok(conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Record (or refresh) a near-duplicate pair. Ids are canonicalised so
    /// re-detection from the other side hits the same row instead of adding a
    /// mirror. Idempotent: the score and model are refreshed, but an existing
    /// `status` is preserved so a dismissed pair stays dismissed forever.
    ///
    /// Both ends must be in `scope`, or nothing is written: a link never
    /// crosses scopes, whoever asks. Returns whether a row was written.
    pub fn record_link(
        &self,
        scope: &str,
        x: &str,
        y: &str,
        similarity: f32,
        model: &str,
    ) -> Result<bool> {
        let (a, b) = if x <= y { (x, y) } else { (y, x) };
        let conn = self.lock()?;
        // `WHERE true` is the SQLite upsert-after-SELECT disambiguation rule.
        let changed = conn.execute(
            &format!(
                "INSERT INTO memory_links (a_id, b_id, similarity, model, status, created_at)
                 SELECT ?1, ?2, ?3, ?4, 'open', {NOW_SQL}
                 WHERE (SELECT COUNT(*) FROM memories WHERE id IN (?1, ?2) AND scope = ?5) = 2
                 ON CONFLICT(a_id, b_id) DO UPDATE SET
                   similarity = excluded.similarity,
                   model      = excluded.model"
            ),
            params![a, b, similarity, model, scope],
        )?;
        Ok(changed > 0)
    }

    pub fn set_link_status(&self, scope: &str, x: &str, y: &str, status: &str) -> Result<bool> {
        let (a, b) = if x <= y { (x, y) } else { (y, x) };
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE memory_links SET status = ?3 WHERE a_id = ?1 AND b_id = ?2
             AND (SELECT COUNT(*) FROM memories WHERE id IN (?1, ?2) AND scope = ?4) = 2",
            params![a, b, status, scope],
        )?;
        Ok(changed > 0)
    }

    /// Links whose BOTH ends are in `scopes`, strongest first. `status`
    /// filters when given.
    pub fn links(
        &self,
        scopes: &[String],
        status: Option<&str>,
        limit: u32,
    ) -> Result<Vec<MemoryLink>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let h = holes(scopes.len());
        let mut sql = format!(
            "SELECT a_id, b_id, similarity, model, status, created_at FROM memory_links
             WHERE a_id IN (SELECT id FROM memories WHERE scope IN ({h}))
               AND b_id IN (SELECT id FROM memories WHERE scope IN ({h}))"
        );
        let mut args: Vec<Box<dyn ToSql>> = Vec::new();
        for s in scopes.iter().chain(scopes.iter()) {
            args.push(Box::new(s.clone()));
        }
        if let Some(st) = status {
            sql.push_str(" AND status = ?");
            args.push(Box::new(st.to_string()));
        }
        sql.push_str(" ORDER BY similarity DESC LIMIT ?");
        args.push(Box::new(limit));
        let mut stmt = conn.prepare(&sql)?;
        let map = |r: &rusqlite::Row| -> rusqlite::Result<MemoryLink> {
            Ok(MemoryLink {
                a_id: r.get(0)?,
                b_id: r.get(1)?,
                similarity: r.get(2)?,
                model: r.get(3)?,
                status: r.get(4)?,
                created_at: r.get(5)?,
            })
        };
        let rows: Vec<MemoryLink> = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter().map(std::convert::AsRef::as_ref)),
                map,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Test-only escape hatch for breaking the schema on purpose, so a
    /// failure path can be exercised without a fake Store implementation.
    #[cfg(test)]
    pub(crate) fn exec_raw(&self, sql: &str) -> Result<()> {
        let mut conn = self.lock()?;
        conn.execute_batch(sql)?;
        // Raw SQL can change anything; rebuild from disk on next use.
        conn.vectors = None;
        Ok(())
    }

    /// Park a memory for the maintenance worker to re-judge.
    ///
    /// Idempotent by primary key: queueing the same id repeatedly is one row.
    /// Only a row of `scope` can be queued; the worker later judges it
    /// against its own scope only.
    pub fn enqueue_dirty(&self, scope: &str, id: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO maintenance_queue (id, queued_at)
             SELECT id, strftime('%Y-%m-%dT%H:%M:%fZ','now') FROM memories
             WHERE id = ?1 AND scope = ?2
             ON CONFLICT(id) DO NOTHING",
            params![id, scope],
        )?;
        Ok(())
    }

    /// Oldest queued ids first, capped at `limit`. Only ids that still refer
    /// to a live, embedded row: a queued row that was archived or stripped of
    /// its embedding in the meantime has nothing left to judge.
    pub fn dirty_batch(&self, limit: u32) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT q.id FROM maintenance_queue q
             JOIN memories m ON m.id = q.id
             WHERE m.archived = 0 AND m.embedding IS NOT NULL
             ORDER BY q.queued_at LIMIT ?1",
        )?;
        let rows: Vec<String> = stmt
            .query_map([limit], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Drop ids from the queue, whether they were judged or found stale.
    pub fn dequeue_dirty(&self, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let conn = self.lock()?;
        let holes = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let bound: Vec<&dyn ToSql> = ids.iter().map(|s| s as &dyn ToSql).collect();
        Ok(conn.execute(
            &format!("DELETE FROM maintenance_queue WHERE id IN ({holes})"),
            bound.as_slice(),
        )?)
    }

    /// How many rows are waiting. Cheap; used by tests and the slice report.
    pub fn dirty_count(&self) -> Result<i64> {
        let conn = self.lock()?;
        Ok(conn.query_row("SELECT count(*) FROM maintenance_queue", [], |r| r.get(0))?)
    }

    /// Embeddings for specific ids, live rows only, in the shape the
    /// maintenance worker's judging loop already consumes. Ordered by id,
    /// duplicates collapsed, so the drain order is stable.
    pub fn embeddings_for(&self, ids: &[String]) -> Result<Vec<EmbRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.lock()?;
        let cache = conn.vectors()?;
        let wanted: BTreeSet<&String> = ids.iter().collect();
        Ok(wanted
            .into_iter()
            .filter_map(|id| cache.rowid_of.get(id))
            .filter_map(|rowid| cache.by_rowid.get(rowid))
            .cloned()
            .collect())
    }

    /// The pre-cache SQL readers, kept as the test oracle: every cached
    /// reader must return exactly what these return.
    #[cfg(test)]
    pub(crate) fn disk_all_embeddings(
        &self,
        scopes: &[String],
    ) -> Result<Vec<(String, Arc<[f32]>)>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT id, embedding FROM memories
             WHERE {LIVE_EMB} AND scope IN ({})",
            holes(scopes.len())
        ))?;
        let rows: Vec<(String, Vec<u8>)> = stmt
            .query_map(rusqlite::params_from_iter(scopes.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter()
            .map(|(id, blob)| Ok((id, decode_embedding(&blob)?.into())))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn disk_embeddings_after(
        &self,
        after_rowid: i64,
        limit: u32,
    ) -> Result<Vec<EmbRow>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT rowid, id, scope, created_at, embedding FROM memories
             WHERE {LIVE_EMB} AND rowid > ?1
             ORDER BY rowid LIMIT ?2"
        ))?;
        let rows: Vec<RawEmb> = stmt
            .query_map(params![after_rowid, limit], read_emb)?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(raw_to_emb).collect()
    }

    #[cfg(test)]
    pub(crate) fn disk_embeddings_in(&self, scope: &str) -> Result<Vec<EmbRow>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT rowid, id, scope, created_at, embedding FROM memories
             WHERE {LIVE_EMB} AND scope = ?1
             ORDER BY rowid"
        ))?;
        let rows: Vec<RawEmb> = stmt
            .query_map([scope], read_emb)?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(raw_to_emb).collect()
    }

    #[cfg(test)]
    pub(crate) fn disk_embeddings_for(&self, ids: &[String]) -> Result<Vec<EmbRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT rowid, id, scope, created_at, embedding FROM memories
             WHERE {LIVE_EMB} AND id IN ({})",
            holes(ids.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows: Vec<RawEmb> = stmt
            .query_map(rusqlite::params_from_iter(ids.iter()), read_emb)?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter().map(raw_to_emb).collect()
    }

    /// Record that these memories were RETURNED to a caller.
    ///
    /// Called by `search` and `get`, never by `list`. A bulk listing is a
    /// browse, not a use, and counting it would flatten the signal into noise
    /// exactly where it needs to discriminate.
    ///
    /// `updated_at` is deliberately not touched. A read must never look like
    /// an edit: rewriting `updated_at` on reads would flatten the column, and
    /// recall freshness reads `created_at` for that reason.
    ///
    /// Returns the number of rows touched. Failure is the CALLER's to swallow:
    /// see `Store::note_access`, which is what the server actually uses.
    pub fn record_access(&self, scopes: &[String], ids: &[String]) -> Result<usize> {
        if ids.is_empty() || scopes.is_empty() {
            return Ok(0);
        }
        let conn = self.lock()?;
        let sql = format!(
            "UPDATE memories
             SET access_count = access_count + 1,
                 last_accessed = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE id IN ({}) AND scope IN ({})",
            holes(ids.len()),
            holes(scopes.len())
        );
        Ok(conn.execute(
            &sql,
            rusqlite::params_from_iter(ids.iter().chain(scopes.iter())),
        )?)
    }

    /// `record_access` that can never break a read.
    ///
    /// The usage signal makes the read path a writer. This does NOT cover a
    /// read-only database
    /// file never reaches here, because `Store::open` writes during open
    /// (migrations plus the instance-id insert) and fails first. What this
    /// covers is a write that fails on an already-open store, such as a
    /// locked database or a full disk. Either way a usage counter is not
    /// worth failing a search over, so this degrades to a no-op and says so
    /// once at debug level.
    pub fn note_access(&self, scopes: &[String], ids: &[String]) {
        if let Err(e) = self.record_access(scopes, ids) {
            tracing::debug!(error = %e, count = ids.len(), "usage signal not recorded");
        }
    }

    /// `(last_accessed, access_count)` for one memory. The signal is not on
    /// `Memory` on purpose: this layer records it, retention consumes it, and widening the
    /// public shape before there is a consumer would be speculative.
    pub fn usage(&self, scope: &str, id: &str) -> Result<Option<(Option<String>, i64)>> {
        let conn = self.lock()?;
        Ok(conn
            .query_row(
                "SELECT last_accessed, access_count FROM memories WHERE id = ?1 AND scope = ?2",
                params![id, scope],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Non-dismissed links whose BOTH ends are in `ids`.
    ///
    /// This is the diversity filter's input: recall must not inject
    /// two memories the store already knows are near-duplicates of each other.
    /// Only pairs fully inside the candidate set matter, so the caller gets
    /// one query instead of a lookup per result.
    ///
    /// `dismissed` is excluded on purpose. That status means a human looked at
    /// the pair and judged both sides worth keeping, which is exactly the case
    /// where injecting both is correct.
    pub fn links_among(&self, scopes: &[String], ids: &[String]) -> Result<Vec<(String, String)>> {
        if ids.len() < 2 || scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let h = holes(ids.len());
        let sh = holes(scopes.len());
        let sql = format!(
            "SELECT a_id, b_id FROM memory_links
             WHERE status != 'dismissed' AND a_id IN ({h}) AND b_id IN ({h})
               AND a_id IN (SELECT id FROM memories WHERE scope IN ({sh}))
               AND b_id IN (SELECT id FROM memories WHERE scope IN ({sh}))"
        );
        let mut stmt = conn.prepare(&sql)?;
        let bound = ids
            .iter()
            .chain(ids.iter())
            .chain(scopes.iter())
            .chain(scopes.iter());
        let rows: Vec<(String, String)> = stmt
            .query_map(rusqlite::params_from_iter(bound), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// `(id, tags JSON, category, created_at)` of every live memory in
    /// `scopes`, newest first. The console's tag levels count and
    /// pair tags from this; it never reads `content`, so the whole read stays
    /// a few hundred KB for a store of a few thousand memories.
    pub fn tag_rows(&self, scopes: &[String]) -> Result<Vec<(String, String, String, String)>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT id, tags, category, created_at FROM memories
             WHERE archived = 0 AND scope IN ({})
             ORDER BY created_at DESC, rowid DESC",
            holes(scopes.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(scopes.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The live rows among `ids` inside `scopes`, in no particular order. An
    /// archived row, or one in another scope, is simply absent.
    pub fn live_by_ids(&self, scopes: &[String], ids: &[String]) -> Result<Vec<Memory>> {
        if ids.is_empty() || scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {MEMORY_COLS} FROM memories
             WHERE archived = 0 AND id IN ({}) AND scope IN ({})",
            holes(ids.len()),
            holes(scopes.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let raws: Vec<RawRow> = stmt
            .query_map(
                rusqlite::params_from_iter(ids.iter().chain(scopes.iter())),
                read_raw,
            )?
            .collect::<rusqlite::Result<_>>()?;
        raws.into_iter().map(raw_to_memory).collect()
    }

    /// `links_among` with the stored cosine: non-dismissed links whose BOTH
    /// ends are in `ids` and in `scopes`. The console draws these.
    ///
    /// The scope check joins each matched link to its two rows by primary key
    /// (join order forced with CROSS JOIN). `links_among`'s
    /// `IN (SELECT id FROM memories WHERE scope IN ..)` form walks every row of
    /// the scope first: 0.85 s against 0.04 s on a 47k-row, 1.1 GB copy.
    pub fn links_among_scored(
        &self,
        scopes: &[String],
        ids: &[String],
    ) -> Result<Vec<(String, String, f32)>> {
        if ids.len() < 2 || scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let h = holes(ids.len());
        let sh = holes(scopes.len());
        let sql = format!(
            "SELECT l.a_id, l.b_id, l.similarity FROM memory_links l
             CROSS JOIN memories ma ON ma.id = l.a_id
             CROSS JOIN memories mb ON mb.id = l.b_id
             WHERE l.status != 'dismissed' AND l.a_id IN ({h}) AND l.b_id IN ({h})
               AND ma.scope IN ({sh}) AND mb.scope IN ({sh})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let bound = ids
            .iter()
            .chain(ids.iter())
            .chain(scopes.iter())
            .chain(scopes.iter());
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bound), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The strongest `limit` non-dismissed links of `id` whose other end is a
    /// live row in `scopes`: `(other id, cosine)`, strongest first. Both link
    /// columns are indexed (primary key and `memory_links_b`). The CTE is
    /// MATERIALIZED so the scope filter is not pushed into the `b_id` branch,
    /// where the planner would seek the primary key once per row in scope.
    pub fn links_of(&self, scopes: &[String], id: &str, limit: u32) -> Result<Vec<(String, f32)>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let sql = format!(
            "WITH l AS MATERIALIZED (
               SELECT b_id AS o, similarity AS s FROM memory_links
                WHERE a_id = ?1 AND status != 'dismissed'
               UNION ALL
               SELECT a_id AS o, similarity AS s FROM memory_links
                WHERE b_id = ?1 AND status != 'dismissed')
             SELECT l.o, l.s FROM l CROSS JOIN memories m ON m.id = l.o
             WHERE m.archived = 0 AND m.scope IN ({})
             ORDER BY l.s DESC LIMIT ?2",
            (0..scopes.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut bound: Vec<&dyn ToSql> = vec![&id, &limit];
        bound.extend(scopes.iter().map(|s| s as &dyn ToSql));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(bound.as_slice(), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Non-dismissed links whose BOTH ends are live rows in `scopes`. Walks
    /// the links of each live row by primary key prefix and checks the other
    /// end against the live ids collected once; the `+` stops the planner
    /// from seeking `(a_id, b_id)` once per live id instead. 0.19 s warm on a
    /// copy with 2.86M links, so callers cache it (the console tag index).
    pub fn link_count(&self, scopes: &[String]) -> Result<u64> {
        if scopes.is_empty() {
            return Ok(0);
        }
        let conn = self.lock()?;
        let h = holes(scopes.len());
        let sql = format!(
            "SELECT COUNT(*) FROM memories ma CROSS JOIN memory_links l ON l.a_id = ma.id
             WHERE ma.archived = 0 AND ma.scope IN ({h}) AND l.status != 'dismissed'
               AND +l.b_id IN (SELECT id FROM memories WHERE archived = 0 AND scope IN ({h}))"
        );
        let n: i64 = conn.query_row(
            &sql,
            rusqlite::params_from_iter(scopes.iter().chain(scopes.iter())),
            |r| r.get(0),
        )?;
        Ok(n.cast_unsigned())
    }

    /// Distinct repos with at least one indexed section in `scopes`.
    pub fn repo_count(&self, scopes: &[String]) -> Result<u64> {
        if scopes.is_empty() {
            return Ok(0);
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT COUNT(DISTINCT repo) FROM repo_sections WHERE scope IN ({})",
            holes(scopes.len())
        );
        let n: i64 = conn.query_row(&sql, rusqlite::params_from_iter(scopes.iter()), |r| {
            r.get(0)
        })?;
        Ok(n.cast_unsigned())
    }

    /// `created_at` of the newest live memory in `scopes`, if any.
    pub fn newest_created(&self, scopes: &[String]) -> Result<Option<String>> {
        if scopes.is_empty() {
            return Ok(None);
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT MAX(created_at) FROM memories WHERE archived = 0 AND scope IN ({})",
            holes(scopes.len())
        );
        Ok(
            conn.query_row(&sql, rusqlite::params_from_iter(scopes.iter()), |r| {
                r.get(0)
            })?,
        )
    }

    /// When the last indexing run in `scopes` finished (`repo_set_marker`,
    /// which every run reaches, also one that embedded nothing), or the
    /// newest section's `indexed_at` for a store indexed before runs were
    /// timed. None when nothing was ever indexed there.
    pub fn newest_indexed(&self, scopes: &[String]) -> Result<Option<String>> {
        if scopes.is_empty() {
            return Ok(None);
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT MAX(indexed_at) FROM repo_sections WHERE scope IN ({})",
            holes(scopes.len())
        );
        let mut newest: Option<String> =
            conn.query_row(&sql, rusqlite::params_from_iter(scopes.iter()), |r| {
                r.get(0)
            })?;
        let mut stmt = conn.prepare(
            "SELECT MAX(value) FROM meta
             WHERE substr(key, 1, length(?1)) = ?1 AND key LIKE ?2",
        )?;
        for scope in scopes {
            let run: Option<String> = stmt.query_row(
                params![format!("repo_index:{scope}:"), format!("%:{FINISHED_AT}")],
                |r| r.get(0),
            )?;
            newest = newest.max(run);
        }
        Ok(newest)
    }

    pub fn clear_links(&self) -> Result<usize> {
        let conn = self.lock()?;
        Ok(conn.execute("DELETE FROM memory_links", [])?)
    }

    /// Nothing is deleted and the row is restored by clearing `archived`,
    /// which is what makes unattended archiving safe. `updated_at` is left
    /// alone: refreshing it would reshuffle recency ordering. The archive
    /// guard (`crate::detail`) archives the loser only when the winner's text
    /// covers every concrete token of it; otherwise the caller links the pair.
    ///
    /// Both rows must be in `scope`; a row elsewhere reads as `Gone`.
    pub fn archive_if_covered(
        &self,
        scope: &str,
        loser: &str,
        winner: &str,
        similarity: f32,
    ) -> Result<ArchiveOutcome> {
        {
            let conn = self.lock()?;
            let (Some(l), Some(w)) = (
                Self::get_with(&conn, &[scope], loser)?,
                Self::get_with(&conn, &[scope], winner)?,
            ) else {
                return Ok(ArchiveOutcome::Gone);
            };
            let involves_share: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM memory_shares WHERE copy_id IN (?1, ?2))",
                params![winner, loser],
                |r| r.get(0),
            )?;
            if involves_share {
                return Ok(ArchiveOutcome::Refused);
            }
            let missing = crate::detail::uncovered(&l.content, &w.content);
            if !missing.is_empty() {
                return Ok(ArchiveOutcome::Kept(missing));
            }
        }
        Ok(
            if self.archive_superseded(scope, loser, winner, similarity)? {
                ArchiveOutcome::Archived
            } else {
                ArchiveOutcome::Gone
            },
        )
    }

    /// The loser must be in `scope`. A winner in another scope is refused:
    /// one scope's row can never supersede another's.
    pub fn archive_superseded(
        &self,
        scope: &str,
        loser: &str,
        winner: &str,
        similarity: f32,
    ) -> Result<bool> {
        let mut conn = self.lock()?;
        let Some(existing) = Self::get_with(&conn, &[scope], loser)? else {
            return Ok(false);
        };
        let winner_elsewhere: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE id = ?1 AND scope != ?2)",
            params![winner, scope],
            |r| r.get(0),
        )?;
        if winner_elsewhere {
            return Ok(false);
        }
        let mut metadata = existing.metadata;
        let Some(obj) = metadata.as_object_mut() else {
            bail!("memory {loser} has non-object metadata");
        };
        obj.insert("superseded_by".into(), serde_json::json!(winner));
        obj.insert(
            "superseded_similarity".into(),
            serde_json::json!(similarity),
        );
        let metadata_json = serde_json::to_string(&metadata)?;
        let changed = conn.execute(
            "UPDATE memories SET archived = 1, metadata = ?2 WHERE id = ?1 AND scope = ?3",
            params![loser, metadata_json, scope],
        )?;
        conn.sync(loser);
        Ok(changed > 0)
    }

    /// FTS5 keyword search. Returns (id, bm25 rank) pairs, best first, up to
    /// `limit`. bm25 rank from SQLite is negative-is-better; return it raw and
    /// let search.rs normalize. Must NOT error on queries containing
    /// FTS5-special characters (quote/escape the user query).
    pub fn keyword_search(
        &self,
        scopes: &[String],
        query: &str,
        limit: u32,
    ) -> Result<Vec<(String, f64)>> {
        let Some(escaped) = fts_escape(query) else {
            return Ok(Vec::new());
        };
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT m.id, bm25(memories_fts) AS rank
             FROM memories_fts
             JOIN memories m ON m.rowid = memories_fts.rowid
             WHERE memories_fts MATCH ? AND m.archived = 0 AND m.scope IN ({})
             ORDER BY rank
             LIMIT ?",
            holes(scopes.len())
        ))?;
        let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(escaped)];
        for s in scopes {
            args.push(Box::new(s.clone()));
        }
        args.push(Box::new(limit));
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter().map(std::convert::AsRef::as_ref)),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}

// ---------------------------------------------------------------------------
// Repo index. Read-only for the server: only the indexer writes
// these rows. Nothing below touches `memories` or the memory vector cache.
// ---------------------------------------------------------------------------

const REPO_COLS: &str = "id, scope, repo, path, heading_path, kind, start_line, end_line, \
                         content, content_hash, model, indexed_at";
/// `REPO_COLS` for a query that joins `repo_files f` to `repo_sections s`.
const REPO_COLS_S: &str = "s.id, s.scope, s.repo, s.path, s.heading_path, s.kind, \
                           s.start_line, s.end_line, s.content, s.content_hash, s.model, s.indexed_at";

fn read_repo(r: &rusqlite::Row) -> rusqlite::Result<RepoRecord> {
    Ok(RepoRecord {
        id: r.get(0)?,
        scope: r.get(1)?,
        repo: r.get(2)?,
        path: r.get(3)?,
        heading_path: r.get(4)?,
        kind: r.get(5)?,
        start_line: r.get(6)?,
        end_line: r.get(7)?,
        content: r.get(8)?,
        content_hash: r.get(9)?,
        model: r.get(10)?,
        indexed_at: r.get(11)?,
    })
}

impl Store {
    /// Every stored row's (path, key, hash, model) for (scope, repo), in ONE
    /// query and without vectors: the indexer compares against these.
    pub fn repo_hashes(&self, scope: &str, repo: &str) -> Result<Vec<RepoHash>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT path, section_key, content_hash, model FROM repo_sections
             WHERE scope = ?1 AND repo = ?2 ORDER BY path, section_key",
        )?;
        let rows = stmt
            .query_map(params![scope, repo], |r| {
                Ok(RepoHash {
                    path: r.get(0)?,
                    section_key: r.get(1)?,
                    content_hash: r.get(2)?,
                    model: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// (last indexed commit, stored dirty list, current lease) of a repo.
    /// An expired lease is reported as it is stored; callers compare
    /// `expires_at_ms` with `now_ms()`.
    pub fn repo_state(
        &self,
        scope: &str,
        repo: &str,
    ) -> Result<(Option<String>, Vec<String>, Option<RepoLease>)> {
        let commit = self.meta_get(&repo_meta_key(scope, repo, "commit"))?;
        let dirty = self
            .meta_get(&repo_meta_key(scope, repo, "dirty"))?
            .map(|v| serde_json::from_str(&v).unwrap_or_default())
            .unwrap_or_default();
        let lease = self
            .meta_get(&repo_meta_key(scope, repo, "lease"))?
            .and_then(|v| serde_json::from_str(&v).ok());
        Ok((commit, dirty, lease))
    }

    /// The last recorded run of a repo slot, if any (an unreadable value
    /// reads as none).
    pub fn repo_progress(&self, scope: &str, repo: &str) -> Result<Option<IndexProgress>> {
        Ok(self
            .meta_get(&repo_meta_key(scope, repo, PROGRESS))?
            .and_then(|v| serde_json::from_str(&v).ok()))
    }

    /// Record what a run of a repo slot did. Not under the lease: a run that
    /// skipped before taking it records too, and the record moves no rows.
    pub fn set_repo_progress(&self, scope: &str, repo: &str, p: &IndexProgress) -> Result<()> {
        self.meta_set(
            &repo_meta_key(scope, repo, PROGRESS),
            &serde_json::to_string(p)?,
        )
    }

    /// The config fingerprint stored with the repo's marker, if any.
    pub fn repo_fingerprint(&self, scope: &str, repo: &str) -> Result<Option<String>> {
        self.meta_get(&repo_meta_key(scope, repo, "fingerprint"))
    }

    /// Acquire, renew or release the per-repo write lease, compare-and-set
    /// in one IMMEDIATE transaction. Acquire succeeds when there is no lease,
    /// it expired, or `holder` already holds it; renew needs `holder` to hold
    /// a live lease; release by a non-holder is a no-op that reports Busy.
    pub fn repo_lease(
        &self,
        scope: &str,
        repo: &str,
        holder: &str,
        op: LeaseOp,
    ) -> Result<LeaseOutcome> {
        let key = repo_meta_key(scope, repo, "lease");
        let mut guard = self.lock()?;
        let tx = guard_tx(&mut guard)?;
        let cur: Option<RepoLease> = tx
            .query_row("SELECT value FROM meta WHERE key = ?1", [&key], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|v| serde_json::from_str(&v).ok());
        let now = now_ms();
        let live_other = cur
            .clone()
            .filter(|l| l.holder != holder && l.expires_at_ms > now);
        if let Some(l) = live_other {
            return Ok(LeaseOutcome::Busy(l));
        }
        let out = match op {
            LeaseOp::Release => {
                if cur.is_some() {
                    tx.execute("DELETE FROM meta WHERE key = ?1", [&key])?;
                }
                LeaseOutcome::Held(None)
            }
            LeaseOp::Renew
                if !cur
                    .as_ref()
                    .is_some_and(|l| l.holder == holder && l.expires_at_ms > now) =>
            {
                return Err(LeaseLost("renew without a live lease".to_string()).into());
            }
            LeaseOp::Acquire | LeaseOp::Renew => {
                let next = RepoLease {
                    holder: holder.to_string(),
                    expires_at_ms: now + REPO_LEASE_TTL_MS,
                };
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, serde_json::to_string(&next)?],
                )?;
                LeaseOutcome::Held(Some(next))
            }
        };
        tx.commit()?;
        Ok(out)
    }

    /// Make the stored rows of one file equal `rows`, in ONE short
    /// transaction that first checks and renews `holder`'s lease: rows with a
    /// vector are upserted (same id when the key survives), rows without one
    /// keep their stored vector and must match a stored row's key, hash and
    /// model, vanished keys are deleted. Returns rows deleted.
    pub fn repo_write_file(
        &self,
        scope: &str,
        repo: &str,
        holder: &str,
        path: &str,
        rows: &[RepoRow],
    ) -> Result<usize> {
        self.repo_write_file_meta(scope, repo, holder, path, rows, None)
    }

    /// `repo_write_file` plus the file's frontmatter. `meta` None
    /// (a client that sends no frontmatter) keeps the stored frontmatter. With author
    /// tags every section of the file carries them; without, a section's
    /// tags are derived later (`crate::repo_tags`) and kept while its text
    /// is unchanged. A frontmatter change alone (say `status: stale`) moves
    /// the repo generation, so search sees it without a re-embed.
    #[allow(
        clippy::too_many_arguments,
        reason = "one flat insert per table row; a params struct would only rename the columns"
    )]
    pub fn repo_write_file_meta(
        &self,
        scope: &str,
        repo: &str,
        holder: &str,
        path: &str,
        rows: &[RepoRow],
        meta: Option<&FileMeta>,
    ) -> Result<usize> {
        let mut guard = self.lock()?;
        let tx = guard_tx(&mut guard)?;
        renew_lease_tx(&tx, scope, repo, holder)?;
        let stored = file_meta_tx(&tx, scope, repo, path)?;
        let meta = match meta {
            Some(m) => m.normalized(),
            None => stored.clone().unwrap_or_default(),
        };
        let author: Option<String> = if meta.tags.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&meta.tags)?)
        };
        for row in rows {
            if let Some(v) = &row.embedding {
                tx.execute(
                    &format!(
                        "INSERT INTO repo_sections (scope, repo, path, section_key, heading_path, kind,
                           start_line, end_line, content, content_hash, embedding, model, indexed_at,
                           tags, tags_derived)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, {NOW_SQL},
                           ?13, CASE WHEN ?13 IS NULL THEN {TAGS_FROM_WORDS} ELSE {TAGS_AUTHOR} END)
                         ON CONFLICT (scope, repo, path, section_key) DO UPDATE SET
                           heading_path = excluded.heading_path, kind = excluded.kind,
                           start_line = excluded.start_line, end_line = excluded.end_line,
                           content = excluded.content, content_hash = excluded.content_hash,
                           embedding = excluded.embedding, model = excluded.model,
                           indexed_at = CASE WHEN content_hash = excluded.content_hash
                                              AND model = excluded.model
                                        THEN indexed_at ELSE excluded.indexed_at END,
                           tags = excluded.tags, tags_derived = excluded.tags_derived"
                    ),
                    params![
                        scope,
                        repo,
                        path,
                        row.section_key,
                        row.heading_path,
                        row.kind,
                        row.start_line,
                        row.end_line,
                        row.content,
                        row.content_hash,
                        encode_embedding(v),
                        row.model,
                        author
                    ],
                )?;
            } else {
                // Author tags replace whatever is there; without them a
                // derived set survives (same text), author tags of an
                // earlier version are cleared for re-deriving.
                let n = tx.execute(
                    &format!(
                        "UPDATE repo_sections SET heading_path = ?5, kind = ?6, start_line = ?7,
                           end_line = ?8, content = ?9,
                           tags = CASE WHEN ?12 IS NOT NULL THEN ?12
                                       WHEN tags_derived = {TAGS_AUTHOR} THEN NULL ELSE tags END,
                           tags_derived = CASE WHEN ?12 IS NOT NULL THEN {TAGS_AUTHOR}
                                               WHEN tags_derived = {TAGS_AUTHOR} THEN {TAGS_FROM_WORDS}
                                               ELSE tags_derived END
                         WHERE scope = ?1 AND repo = ?2 AND path = ?3 AND section_key = ?4
                           AND content_hash = ?10 AND model = ?11"
                    ),
                    params![
                        scope,
                        repo,
                        path,
                        row.section_key,
                        row.heading_path,
                        row.kind,
                        row.start_line,
                        row.end_line,
                        row.content,
                        row.content_hash,
                        row.model,
                        author
                    ],
                )?;
                if n != 1 {
                    return Err(StaleKeep(format!(
                        "row {path} {:?} sent without a vector, but no stored row has that key, \
                         hash and model (the stored rows changed since they were read); rerun",
                        row.section_key
                    ))
                    .into());
                }
            }
        }
        let keep: Vec<&str> = rows.iter().map(|r| r.section_key.as_str()).collect();
        let sql = if keep.is_empty() {
            "DELETE FROM repo_sections WHERE scope = ? AND repo = ? AND path = ?".to_string()
        } else {
            format!(
                "DELETE FROM repo_sections WHERE scope = ? AND repo = ? AND path = ?
                 AND section_key NOT IN ({})",
                holes(keep.len())
            )
        };
        let mut bound: Vec<&dyn ToSql> = vec![&scope, &repo, &path];
        bound.extend(keep.iter().map(|k| k as &dyn ToSql));
        let deleted = tx.execute(&sql, bound.as_slice())?;
        let meta_changed = if rows.is_empty() {
            tx.execute(
                "DELETE FROM repo_files WHERE scope = ?1 AND repo = ?2 AND path = ?3",
                params![scope, repo, path],
            )? > 0
        } else if stored.as_ref() != Some(&meta) {
            tx.execute(
                "INSERT INTO repo_files (scope, repo, path, description, tags, doc_type, updated, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (scope, repo, path) DO UPDATE SET
                   description = excluded.description, tags = excluded.tags,
                   doc_type = excluded.doc_type, updated = excluded.updated, status = excluded.status",
                params![
                    scope,
                    repo,
                    path,
                    meta.description,
                    serde_json::to_string(&meta.tags)?,
                    meta.doc_type,
                    meta.updated,
                    meta.status
                ],
            )?;
            true
        } else {
            false
        };
        // New vectors, dropped rows or new frontmatter: move the generation in
        // this same transaction, so a run that fails later still leaves no
        // committed row the vector cache (and its stale filter) does not know.
        if deleted > 0 || meta_changed || rows.iter().any(|r| r.embedding.is_some()) {
            bump_repo_generation(&tx)?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Move every row of `from` to `to` (a git rename), lease checked and
    /// renewed. Rows already at `to` are dropped first so the unique key
    /// cannot collide. Returns rows moved.
    pub fn repo_rename_file(
        &self,
        scope: &str,
        repo: &str,
        holder: &str,
        from: &str,
        to: &str,
    ) -> Result<usize> {
        let mut guard = self.lock()?;
        let tx = guard_tx(&mut guard)?;
        renew_lease_tx(&tx, scope, repo, holder)?;
        let dropped = tx.execute(
            "DELETE FROM repo_sections WHERE scope = ?1 AND repo = ?2 AND path = ?3",
            params![scope, repo, to],
        )?;
        let moved = tx.execute(
            "UPDATE repo_sections SET path = ?4 WHERE scope = ?1 AND repo = ?2 AND path = ?3",
            params![scope, repo, from, to],
        )?;
        tx.execute(
            "DELETE FROM repo_files WHERE scope = ?1 AND repo = ?2 AND path = ?3",
            params![scope, repo, to],
        )?;
        tx.execute(
            "UPDATE repo_files SET path = ?4 WHERE scope = ?1 AND repo = ?2 AND path = ?3",
            params![scope, repo, from, to],
        )?;
        if dropped > 0 {
            bump_repo_generation(&tx)?;
        }
        tx.commit()?;
        Ok(moved)
    }

    /// End of a run: store the indexed commit, the dirty list and the config
    /// fingerprint (None removes it: an older writer, so nothing is compared
    /// later), and bump the repo generation when `bump`, in one transaction
    /// under the lease.
    #[allow(
        clippy::too_many_arguments,
        reason = "one flat insert per table row; a params struct would only rename the columns"
    )]
    pub fn repo_set_marker(
        &self,
        scope: &str,
        repo: &str,
        holder: &str,
        commit: &str,
        dirty: &[String],
        fingerprint: Option<&str>,
        bump: bool,
    ) -> Result<()> {
        let mut guard = self.lock()?;
        let tx = guard_tx(&mut guard)?;
        renew_lease_tx(&tx, scope, repo, holder)?;
        let set = "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value";
        tx.execute(
            set,
            params![
                repo_meta_key(scope, repo, "dirty"),
                serde_json::to_string(dirty)?
            ],
        )?;
        tx.execute(set, params![repo_meta_key(scope, repo, "commit"), commit])?;
        tx.execute(
            &format!(
                "INSERT INTO meta (key, value) VALUES (?1, {NOW_SQL})
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value"
            ),
            [repo_meta_key(scope, repo, FINISHED_AT)],
        )?;
        let fp_key = repo_meta_key(scope, repo, "fingerprint");
        match fingerprint {
            Some(f) => tx.execute(set, params![fp_key, f])?,
            None => tx.execute("DELETE FROM meta WHERE key = ?1", params![fp_key])?,
        };
        if bump {
            bump_repo_generation(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Every repo row in `scopes` with its vector, from the in-memory set,
    /// reloaded from disk when the generation in `meta` moved (a write by
    /// the indexer, in this process or another one).
    pub fn repo_embeddings(&self, scopes: &[String]) -> Result<Vec<(i64, Arc<[f32]>)>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .repo_vectors(scopes)?
            .into_iter()
            .map(|r| (r.id, r.vector))
            .collect())
    }

    /// The shown repo rows of `scopes` with their vectors, id order, from the
    /// same in-memory set as `repo_embeddings`.
    pub fn repo_vectors(&self, scopes: &[String]) -> Result<Vec<RepoVec>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        self.repo_vectors_where(|s| scopes.contains(s))
    }

    /// Every shown repo row of every scope (the maintenance worker, which
    /// has no key and judges each row within its own scope).
    pub fn repo_vectors_all(&self) -> Result<Vec<RepoVec>> {
        self.repo_vectors_where(|_| true)
    }

    fn repo_vectors_where(&self, keep: impl Fn(&String) -> bool) -> Result<Vec<RepoVec>> {
        Ok(self
            .repo_vectors_shared()?
            .iter()
            .filter(|r| keep(&r.scope))
            .cloned()
            .collect())
    }

    /// The whole shown repo vector set, shared rather than copied: the link
    /// pass reads it every slice, and a copy of 20k rows is not free on a
    /// small host.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the elapsed milliseconds of one load fit u64 by many orders of magnitude"
    )]
    #[expect(
        clippy::expect_used,
        reason = "the cache is filled just above when it is empty"
    )]
    pub fn repo_vectors_shared(&self) -> Result<Arc<Vec<RepoVec>>> {
        type Raw = (i64, String, String, String, String, Vec<u8>);
        let generation: String = {
            let conn = self.lock()?;
            conn.query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [REPO_GENERATION_KEY],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "0".to_string())
        };
        let mut cache = self
            .repo_vectors
            .lock()
            .map_err(|e| anyhow!("repo vector mutex poisoned: {e}"))?;
        if cache.as_ref().map(|c| c.generation.as_str()) != Some(generation.as_str()) {
            let started = std::time::Instant::now();
            let raws: Vec<Raw> = {
                let conn = self.lock()?;
                let mut stmt = conn.prepare(&format!(
                    "SELECT s.id, s.scope, s.repo, s.path, s.section_key, s.embedding
                     FROM repo_sections s {FILE_JOIN} WHERE {SHOWN_SQL} ORDER BY s.id"
                ))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                rows
            };
            let mut rows = Vec::with_capacity(raws.len());
            for (id, scope, repo, path, key, blob) in raws {
                let base = match key.rsplit_once('~') {
                    Some((b, k)) if !k.is_empty() && k.bytes().all(|c| c.is_ascii_digit()) => b,
                    _ => key.as_str(),
                };
                rows.push(RepoVec {
                    id,
                    scope,
                    repo,
                    piece_group: format!("{path}#{base}"),
                    vector: decode_embedding(&blob)?.into(),
                });
            }
            tracing::info!(
                rows = rows.len(),
                %generation,
                ms = started.elapsed().as_millis() as u64,
                "repo vector set loaded"
            );
            *cache = Some(RepoVectors {
                generation,
                rows: Arc::new(rows),
            });
        }
        Ok(Arc::clone(&cache.as_ref().expect("just loaded").rows))
    }

    /// FTS5 bm25 over repo heading paths and content, in `scopes`.
    pub fn repo_keyword_search(
        &self,
        scopes: &[String],
        query: &str,
        limit: u32,
    ) -> Result<Vec<(i64, f64)>> {
        let Some(escaped) = fts_escape(query) else {
            return Ok(Vec::new());
        };
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT s.id, bm25(repo_sections_fts) AS rank
             FROM repo_sections_fts
             JOIN repo_sections s ON s.id = repo_sections_fts.rowid
             {FILE_JOIN}
             WHERE repo_sections_fts MATCH ? AND s.scope IN ({}) AND {SHOWN_SQL}
             ORDER BY rank
             LIMIT ?",
            holes(scopes.len())
        ))?;
        let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(escaped)];
        for s in scopes {
            args.push(Box::new(s.clone()));
        }
        args.push(Box::new(limit));
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter().map(std::convert::AsRef::as_ref)),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// One repo row by id, only if it is in `scopes`.
    pub fn repo_get(&self, scopes: &[String], id: i64) -> Result<Option<RepoRecord>> {
        if scopes.is_empty() {
            return Ok(None);
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {REPO_COLS_S} FROM repo_sections s {FILE_JOIN}
             WHERE s.id = ? AND s.scope IN ({}) AND {SHOWN_SQL}",
            holes(scopes.len())
        );
        let mut bound: Vec<&dyn ToSql> = vec![&id];
        bound.extend(scopes.iter().map(|s| s as &dyn ToSql));
        Ok(conn
            .query_row(&sql, bound.as_slice(), read_repo)
            .optional()?)
    }

    /// Repo rows in `scopes`, newest indexed first, `limit` after the newest
    /// `offset` (the console window). Rows of one indexing run share
    /// an `indexed_at` to the millisecond, so the higher id breaks the tie:
    /// without it two windows could repeat or skip rows.
    pub fn repo_list(&self, scopes: &[String], limit: u32, offset: u32) -> Result<Vec<RepoRecord>> {
        if scopes.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {REPO_COLS} FROM repo_sections WHERE scope IN ({})
             ORDER BY indexed_at DESC, id DESC LIMIT ? OFFSET ?",
            holes(scopes.len())
        );
        let mut args: Vec<Box<dyn ToSql>> = scopes
            .iter()
            .map(|s| Box::new(s.clone()) as Box<dyn ToSql>)
            .collect();
        args.push(Box::new(i64::from(limit)));
        args.push(Box::new(i64::from(offset)));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter().map(std::convert::AsRef::as_ref)),
                read_repo,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Ids of the newest `limit` shown sections in `scopes`, newest
    /// `indexed_at` first, the higher id breaking a tie (the console's
    /// "last indexed" list). Same shown filter as `repo_tag_rows`.
    pub fn repo_newest_shown(&self, scopes: &[String], limit: usize) -> Result<Vec<i64>> {
        if scopes.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let sql = format!(
            "SELECT s.id FROM repo_sections s {FILE_JOIN}
             WHERE s.scope IN ({}) AND {SHOWN_SQL}
             ORDER BY s.indexed_at DESC, s.id DESC LIMIT ?",
            holes(scopes.len())
        );
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut bound: Vec<&dyn ToSql> = scopes.iter().map(|s| s as &dyn ToSql).collect();
        bound.push(&limit);
        let mut stmt = conn.prepare(&sql)?;
        let ids = stmt
            .query_map(bound.as_slice(), |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Live memory count per scope, for `scopes` (a scope with none is
    /// absent). One grouped query, for the console's scope picker.
    pub fn memory_counts(&self, scopes: &[String]) -> Result<BTreeMap<String, u64>> {
        if scopes.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT scope, COUNT(*) FROM memories WHERE archived = 0 AND scope IN ({}) GROUP BY scope",
            holes(scopes.len())
        ))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(scopes.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.cast_unsigned()))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Repo row count per scope, for `scopes` (a scope with none is absent).
    pub fn repo_counts(&self, scopes: &[String]) -> Result<BTreeMap<String, u64>> {
        if scopes.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT scope, COUNT(*) FROM repo_sections WHERE scope IN ({}) GROUP BY scope",
            holes(scopes.len())
        ))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(scopes.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.cast_unsigned()))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Shown sections per scope (the rows the console's tag graph counts).
    pub fn repo_shown_counts(&self, scopes: &[String]) -> Result<BTreeMap<String, u64>> {
        if scopes.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT s.scope, COUNT(*) FROM repo_sections s {FILE_JOIN}
             WHERE s.scope IN ({}) AND {SHOWN_SQL} GROUP BY s.scope",
            holes(scopes.len())
        ))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(scopes.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.cast_unsigned()))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The first `limit` sections of one file in line order, and how many it
    /// has in all.
    pub fn repo_file_sections(
        &self,
        scope: &str,
        repo: &str,
        path: &str,
        limit: u32,
    ) -> Result<(Vec<RepoRecord>, u64)> {
        let conn = self.lock()?;
        // The whole-file row is not a section: its description is the file
        // header (`file_meta`), and listing it put line 1 there twice.
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM repo_sections WHERE scope = ?1 AND repo = ?2 AND path = ?3
               AND kind != 'file'",
            params![scope, repo, path],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {REPO_COLS} FROM repo_sections WHERE scope = ?1 AND repo = ?2 AND path = ?3
               AND kind != 'file'
             ORDER BY start_line, id LIMIT ?4"
        ))?;
        let rows = stmt
            .query_map(params![scope, repo, path, i64::from(limit)], read_repo)?
            .collect::<rusqlite::Result<_>>()?;
        Ok((rows, total.cast_unsigned()))
    }

    /// A marker that changes whenever the repo rows of `scopes` may have:
    /// the repo generation (bumped at the end of every indexing run that
    /// changed anything), plus the row count, highest id and newest
    /// `indexed_at`, which also catch a run that has not finished yet.
    pub fn repo_marker(&self, scopes: &[String]) -> Result<String> {
        let conn = self.lock()?;
        let generation: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [REPO_GENERATION_KEY],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "0".to_string());
        if scopes.is_empty() {
            return Ok(format!("g{generation}"));
        }
        let (n, max_id, newest): (i64, i64, String) = conn.query_row(
            &format!(
                "SELECT COUNT(*), coalesce(max(id), 0), coalesce(max(indexed_at), '')
                 FROM repo_sections WHERE scope IN ({})",
                holes(scopes.len())
            ),
            rusqlite::params_from_iter(scopes.iter()),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(format!("g{generation} n{n} id{max_id} at{newest}"))
    }

    /// The stored frontmatter of one file (None: the writer stored none).
    pub fn file_meta(&self, scope: &str, repo: &str, path: &str) -> Result<Option<FileMeta>> {
        let conn = self.lock()?;
        file_meta_tx(&conn, scope, repo, path)
    }

    /// One page of the file catalog of `scopes`: every indexed file with at
    /// least one shown row (so `status: stale` files are left out, as in
    /// search), with its stored frontmatter, ordered by repo and path; and
    /// how many files match in all.
    pub fn repo_catalog(
        &self,
        scopes: &[String],
        filter: &CatalogFilter,
        limit: u32,
        offset: u32,
    ) -> Result<(Vec<CatalogEntry>, u64)> {
        if scopes.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let mut cond = format!("s.scope IN ({}) AND {SHOWN_SQL}", holes(scopes.len()));
        let mut bound: Vec<Box<dyn ToSql>> = scopes
            .iter()
            .map(|s| Box::new(s.clone()) as Box<dyn ToSql>)
            .collect();
        if let Some(repo) = &filter.repo {
            cond.push_str(" AND s.repo = ?");
            bound.push(Box::new(repo.clone()));
        }
        if let Some(prefix) = &filter.path_prefix {
            // substr, not LIKE: `_` and `%` are common in file names.
            cond.push_str(" AND substr(s.path, 1, length(?)) = ?");
            bound.push(Box::new(prefix.clone()));
            bound.push(Box::new(prefix.clone()));
        }
        if let Some(tag) = &filter.tag {
            cond.push_str(" AND EXISTS (SELECT 1 FROM json_each(f.tags) WHERE value = ?)");
            bound.push(Box::new(crate::server::canonical_tag(tag)));
        }
        if let Some(t) = &filter.doc_type {
            cond.push_str(" AND lower(f.doc_type) = lower(?)");
            bound.push(Box::new(t.trim().to_string()));
        }
        let files = format!(
            "SELECT s.scope, s.repo, s.path, coalesce(f.description, ''), coalesce(f.tags, '[]'),
               coalesce(f.doc_type, ''), coalesce(f.updated, '')
             FROM repo_sections s {FILE_JOIN} WHERE {cond}
             GROUP BY s.scope, s.repo, s.path"
        );
        let guard = self.lock()?;
        // One read transaction: another process (a local indexer) may commit
        // between the count and the page, and the two must agree.
        let conn = guard.unchecked_transaction()?;
        let params: Vec<&dyn ToSql> = bound.iter().map(std::convert::AsRef::as_ref).collect();
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM ({files})"),
            params.as_slice(),
            |r| r.get(0),
        )?;
        let mut page = params.clone();
        let (limit, offset) = (i64::from(limit), i64::from(offset));
        page.push(&limit);
        page.push(&offset);
        let mut stmt = conn.prepare(&format!(
            "{files} ORDER BY s.repo, s.path, s.scope LIMIT ? OFFSET ?"
        ))?;
        let rows = stmt
            .query_map(page.as_slice(), |r| {
                let tags: String = r.get(4)?;
                Ok(CatalogEntry {
                    scope: r.get(0)?,
                    repo: r.get(1)?,
                    path: r.get(2)?,
                    description: r.get(3)?,
                    tags: serde_json::from_str(&tags).unwrap_or_default(),
                    doc_type: r.get(5)?,
                    updated: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        conn.commit()?;
        Ok((rows, total.cast_unsigned()))
    }

    /// Every shown section of `scopes` with its tags, for the console's tag
    /// graph: (id, scope, repo, tags JSON or None while pending).
    pub fn repo_tag_rows(&self, scopes: &[String]) -> Result<Vec<SectionTags>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT s.id, s.scope, s.repo, s.path, s.tags FROM repo_sections s {FILE_JOIN}
             WHERE s.scope IN ({}) AND {SHOWN_SQL}
             ORDER BY s.repo, s.path, s.scope, s.start_line, s.id",
            holes(scopes.len())
        ))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(scopes.iter()), |r| {
                Ok(SectionTags {
                    id: r.get(0)?,
                    scope: r.get(1)?,
                    repo: r.get(2)?,
                    path: r.get(3)?,
                    tags: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Shown rows by id inside `scopes` with their tags and tag source, in
    /// no particular order (console nodes and lists).
    pub fn repo_by_ids(
        &self,
        scopes: &[String],
        ids: &[i64],
    ) -> Result<Vec<(RepoRecord, Vec<String>, i64)>> {
        if scopes.is_empty() || ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {REPO_COLS_S}, s.tags, s.tags_derived FROM repo_sections s {FILE_JOIN}
             WHERE s.id IN ({}) AND s.scope IN ({}) AND {SHOWN_SQL}",
            holes(ids.len()),
            holes(scopes.len())
        ))?;
        let mut bound: Vec<&dyn ToSql> = ids.iter().map(|i| i as &dyn ToSql).collect();
        bound.extend(scopes.iter().map(|s| s as &dyn ToSql));
        let rows = stmt
            .query_map(bound.as_slice(), |r| {
                let tags: Option<String> = r.get(12)?;
                Ok((
                    read_repo(r)?,
                    tags.and_then(|t| serde_json::from_str(&t).ok())
                        .unwrap_or_default(),
                    r.get(13)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Text of every shown section of one repo, and the ids (with text) of
    /// those whose tags are still to be derived: the input of
    /// `crate::repo_tags::fill_derived_tags`.
    pub fn repo_tag_input(&self, scope: &str, repo: &str) -> Result<TagInput> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT s.id, s.path, s.content, s.tags IS NULL FROM repo_sections s {FILE_JOIN}
             WHERE s.scope = ?1 AND s.repo = ?2 AND {SHOWN_SQL} ORDER BY s.id"
        ))?;
        let rows: Vec<(i64, String, String, bool)> = stmt
            .query_map(params![scope, repo], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let pending = rows
            .iter()
            .filter(|(_, _, _, p)| *p)
            .map(|(id, _, c, _)| (*id, c.clone()))
            .collect();
        Ok((
            rows.into_iter().map(|(_, p, c, _)| (p, c)).collect(),
            pending,
        ))
    }

    /// Make the word-derived tags of one repo pending again (the rule or
    /// the repo's vocabulary changed). Returns rows reset.
    pub fn repo_reset_word_tags(&self, scope: &str, repo: &str) -> Result<usize> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "UPDATE repo_sections SET tags = NULL WHERE scope = ?1 AND repo = ?2 AND tags_derived = ?3",
            params![scope, repo, TAGS_FROM_WORDS],
        )?)
    }

    /// Store derived tags, only on rows still pending (a writer that came in
    /// between with author tags wins). Returns rows written.
    pub fn repo_set_derived_tags(&self, rows: &[(i64, Vec<String>, i64)]) -> Result<usize> {
        let mut guard = self.lock()?;
        let tx = guard_tx(&mut guard)?;
        let mut n = 0;
        for (id, tags, source) in rows {
            n += tx.execute(
                "UPDATE repo_sections SET tags = ?2, tags_derived = ?3 WHERE id = ?1 AND tags IS NULL",
                params![id, serde_json::to_string(tags)?, source],
            )?;
        }
        if n > 0 {
            // The console tag index is keyed by the repo marker.
            bump_repo_generation(&tx)?;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Record a link between two graph nodes of `scope`, at least one a
    /// section (`section_node`). Canonical order, idempotent.
    pub fn record_repo_link(
        &self,
        scope: &str,
        x: &str,
        y: &str,
        similarity: f32,
        model: &str,
    ) -> Result<()> {
        let (a, b) = if x < y { (x, y) } else { (y, x) };
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO repo_links (a, b, scope, similarity, model) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (a, b) DO UPDATE SET similarity = excluded.similarity, model = excluded.model",
            params![a, b, scope, similarity, model],
        )?;
        Ok(())
    }

    /// Shown sections whose links are still to be computed, lowest id first.
    pub fn repo_links_pending(&self, limit: u32) -> Result<Vec<i64>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT s.id FROM repo_sections s {FILE_JOIN}
             WHERE s.links_pending = 1 AND {SHOWN_SQL} ORDER BY s.id LIMIT ?1"
        ))?;
        let rows = stmt
            .query_map([limit], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Store the links computed for a batch of sections in one transaction:
    /// each section's `(other node, cosine)` list is upserted, its links
    /// under `threshold` (left by an older threshold) are dropped, then every
    /// node touched keeps only its `cap` strongest links (ties: the other
    /// end that sorts first). The sections stop being pending. Returns the
    /// links written.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "cap is the small per-section link cap, far below i64::MAX"
    )]
    pub fn repo_write_section_links(
        &self,
        batch: &[SectionLinks],
        threshold: f32,
        cap: usize,
        model: &str,
    ) -> Result<usize> {
        let mut guard = self.lock()?;
        let tx = guard_tx(&mut guard)?;
        let mut written = 0;
        let mut touched: Vec<&str> = Vec::new();
        {
            let mut low =
                tx.prepare("DELETE FROM repo_links WHERE (a = ?1 OR b = ?1) AND similarity < ?2")?;
            let mut up = tx.prepare(
                "INSERT INTO repo_links (a, b, scope, similarity, model) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (a, b) DO UPDATE SET similarity = excluded.similarity, model = excluded.model
                 WHERE similarity != excluded.similarity OR model != excluded.model",
            )?;
            let mut done = tx.prepare(
                "UPDATE repo_sections SET links_pending = 0 WHERE id = ?1 AND links_pending = 1",
            )?;
            // The other end's weakest link it would keep: a link that loses
            // to it is not written, so a re-sweep does not write a link only
            // for the prune below to drop it again.
            let mut kth = tx.prepare(
                "SELECT similarity, CASE WHEN a = ?1 THEN b ELSE a END AS o FROM repo_links
                 WHERE (a = ?1 OR b = ?1) AND o != ?2
                 ORDER BY similarity DESC, o LIMIT 1 OFFSET ?3",
            )?;
            for s in batch {
                low.execute(params![s.node, threshold])?;
                touched.push(&s.node);
                for (other, sim) in &s.links {
                    let floor: Option<(f32, String)> = kth
                        .query_row(params![other, s.node, cap as i64 - 1], |r| {
                            Ok((r.get(0)?, r.get(1)?))
                        })
                        .optional()?;
                    if floor.is_some_and(|(f, o)| {
                        (f, std::cmp::Reverse(o)) > (*sim, std::cmp::Reverse(s.node.clone()))
                    }) {
                        continue;
                    }
                    let (a, b) = if s.node.as_str() < other.as_str() {
                        (s.node.as_str(), other.as_str())
                    } else {
                        (other.as_str(), s.node.as_str())
                    };
                    written += up.execute(params![a, b, s.scope, sim, model])?;
                    touched.push(other);
                }
                done.execute([s.id])?;
            }
            touched.sort_unstable();
            touched.dedup();
            let mut prune = tx.prepare(
                "DELETE FROM repo_links WHERE rowid IN (
                   SELECT rowid FROM repo_links WHERE a = ?1 OR b = ?1
                   ORDER BY similarity DESC, CASE WHEN a = ?1 THEN b ELSE a END
                   LIMIT -1 OFFSET ?2)",
            )?;
            for node in &touched {
                prune.execute(params![node, cap as i64])?;
            }
        }
        tx.commit()?;
        Ok(written)
    }

    /// Drop every section link (a model change makes their scores meaningless).
    /// Every section becomes pending again.
    pub fn clear_repo_links(&self) -> Result<usize> {
        let conn = self.lock()?;
        conn.execute(
            "UPDATE repo_sections SET links_pending = 1 WHERE links_pending = 0",
            [],
        )?;
        Ok(conn.execute("DELETE FROM repo_links", [])?)
    }

    /// Section links whose both ends are among `nodes`, in `scopes`.
    pub fn repo_links_among(
        &self,
        scopes: &[String],
        nodes: &[String],
    ) -> Result<Vec<(String, String, f32)>> {
        if nodes.len() < 2 || scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let h = holes(nodes.len());
        let mut stmt = conn.prepare(&format!(
            "SELECT a, b, similarity FROM repo_links
             WHERE a IN ({h}) AND b IN ({h}) AND scope IN ({})",
            holes(scopes.len())
        ))?;
        let bound = nodes.iter().chain(nodes.iter()).chain(scopes.iter());
        let rows = stmt
            .query_map(rusqlite::params_from_iter(bound), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The strongest `limit` section links of one node in `scopes`:
    /// (other node, cosine), strongest first.
    pub fn repo_links_of(
        &self,
        scopes: &[String],
        node: &str,
        limit: u32,
    ) -> Result<Vec<(String, f32)>> {
        if scopes.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT o, s FROM (
               SELECT b AS o, similarity AS s, scope FROM repo_links WHERE a = ?1
               UNION ALL
               SELECT a AS o, similarity AS s, scope FROM repo_links WHERE b = ?1)
             WHERE scope IN ({}) ORDER BY s DESC LIMIT ?2",
            (0..scopes.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(",")
        ))?;
        let mut bound: Vec<&dyn ToSql> = vec![&node, &limit];
        bound.extend(scopes.iter().map(|s| s as &dyn ToSql));
        let rows = stmt
            .query_map(bound.as_slice(), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Section links in `scopes` (console tile).
    pub fn repo_link_count(&self, scopes: &[String]) -> Result<u64> {
        if scopes.is_empty() {
            return Ok(0);
        }
        let conn = self.lock()?;
        let n: i64 = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM repo_links WHERE scope IN ({})",
                holes(scopes.len())
            ),
            rusqlite::params_from_iter(scopes.iter()),
            |r| r.get(0),
        )?;
        Ok(n.cast_unsigned())
    }

    /// Every (`a_id`, `b_id`) in `memory_links`, unfiltered. Tests only.
    #[cfg(test)]
    pub fn all_link_ids(&self) -> Result<Vec<(String, String)>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT a_id, b_id FROM memory_links")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Every repo row (all scopes), id order. Tests and audits only.
    pub fn repo_all(&self) -> Result<Vec<RepoRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {REPO_COLS} FROM repo_sections ORDER BY id"
        ))?;
        let rows = stmt
            .query_map([], read_repo)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}

/// Start an IMMEDIATE transaction on the guarded connection, so a second
/// process waits on the busy timeout up front instead of failing mid-write.
fn guard_tx<'a>(guard: &'a mut MutexGuard<'_, Inner>) -> Result<rusqlite::Transaction<'a>> {
    Ok(rusqlite::Transaction::new(
        &mut guard.conn,
        rusqlite::TransactionBehavior::Immediate,
    )?)
}

#[cfg(test)]
mod tests {
    use crate::storage::DEFAULT_SCOPE as H;

    /// The default read set every pre-scope test ran against.
    #[allow(
        dead_code,
        reason = "shared test helper; not every test module calls it"
    )]
    fn h() -> Vec<String> {
        vec![H.to_string()]
    }

    use super::*;
    use serde_json::json;

    fn mem_store() -> Store {
        Store::open(":memory:").expect("open in-memory store")
    }

    fn tags(v: &[&str]) -> Vec<String> {
        v.iter().map(std::string::ToString::to_string).collect()
    }

    #[test]
    fn link_cleanup_on_delete_uses_the_b_id_index() {
        let s = mem_store();
        let conn = s.lock().unwrap();
        let plan: Vec<String> = conn
            .prepare("EXPLAIN QUERY PLAN DELETE FROM memory_links WHERE a_id = 'x' OR b_id = 'x'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let joined = plan.join(" | ");
        assert!(joined.contains("memory_links_b"), "plan: {joined}");
        assert!(!joined.contains("SCAN memory_links"), "plan: {joined}");
    }

    #[test]
    fn create_get_round_trip_with_tags_and_metadata() {
        let store = mem_store();
        let meta = json!({"source": "test", "nested": {"a": [1, 2, 3]}, "flag": true});
        let created = store
            .create(
                H,
                "the sky is blue",
                "insights",
                &tags(&["color", "nature"]),
                meta.clone(),
                Some(&[0.5, 0.5]),
            )
            .unwrap();
        assert!(!created.id.is_empty());
        assert_eq!(created.content, "the sky is blue");
        assert_eq!(created.category, "insights");
        assert_eq!(created.tags, tags(&["color", "nature"]));
        assert_eq!(created.metadata, meta);
        assert!(created.created_at.ends_with('Z') && created.created_at.contains('T'));
        assert_eq!(created.created_at, created.updated_at);

        let fetched = store.get(&h(), &created.id).unwrap().expect("row exists");
        assert_eq!(fetched, created);

        assert!(store.get(&h(), "no-such-id").unwrap().is_none());
    }

    #[test]
    fn set_embedding_overwrites_vector_without_touching_updated_at() {
        let store = mem_store();
        let m = store
            .create(H, "x", "insights", &[], json!({}), Some(&[1.0, 0.0]))
            .unwrap();

        assert!(store.set_embedding(H, &m.id, &[0.0, 1.0]).unwrap());

        let all = store.all_embeddings(&h()).unwrap();
        assert_eq!(all, vec![(m.id.clone(), vec![0.0f32, 1.0].into())]);
        let after = store.get(&h(), &m.id).unwrap().expect("row exists");
        assert_eq!(after.updated_at, m.updated_at);

        assert!(!store.set_embedding(H, "no-such-id", &[0.0, 1.0]).unwrap());
    }

    #[test]
    fn create_rejects_invalid_category() {
        let store = mem_store();
        let err = store
            .create(H, "x", "not-a-category", &[], json!({}), None)
            .unwrap_err();
        assert!(err.to_string().contains("invalid category"));
    }

    #[test]
    fn create_rejects_non_object_metadata() {
        let store = mem_store();
        assert!(store
            .create(H, "x", "insights", &[], json!([1, 2]), None)
            .is_err());
    }

    #[test]
    fn update_rejects_invalid_category() {
        let store = mem_store();
        let m = store
            .create(H, "x", "insights", &[], json!({}), None)
            .unwrap();
        let err = store
            .update(H, &m.id, None, Some("bogus"), None, None, None, None)
            .unwrap_err();
        assert!(err.to_string().contains("invalid category"));
    }

    #[test]
    fn list_filters_pagination_and_order() {
        let store = mem_store();
        let a = store
            .create(H, "first", "insights", &tags(&["red"]), json!({}), None)
            .unwrap();
        let b = store
            .create(
                H,
                "second",
                "projects",
                &tags(&["red", "big"]),
                json!({}),
                None,
            )
            .unwrap();
        let c = store
            .create(H, "third", "insights", &tags(&["big"]), json!({}), None)
            .unwrap();

        let all = store.list(&h(), None, None, 10, 0, false).unwrap();
        let ids: Vec<&str> = all.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec![c.id.as_str(), b.id.as_str(), a.id.as_str()]);

        let facts = store
            .list(&h(), Some("insights"), None, 10, 0, false)
            .unwrap();
        let ids: Vec<&str> = facts.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec![c.id.as_str(), a.id.as_str()]);

        let red = store.list(&h(), None, Some("red"), 10, 0, false).unwrap();
        let ids: Vec<&str> = red.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec![b.id.as_str(), a.id.as_str()]);

        let page = store.list(&h(), None, None, 1, 1, false).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, b.id);
        assert!(store
            .list(&h(), None, None, 10, 3, false)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn update_partial_semantics() {
        let store = mem_store();
        let orig = store
            .create(
                H,
                "original content",
                "insights",
                &tags(&["keep"]),
                json!({"k": "v"}),
                None,
            )
            .unwrap();

        // Ensure the millisecond timestamp actually advances.
        std::thread::sleep(std::time::Duration::from_millis(10));

        let updated = store
            .update(
                H,
                &orig.id,
                Some("new content"),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap()
            .expect("row exists");
        assert_eq!(updated.content, "new content");
        // None kept the previous values.
        assert_eq!(updated.category, "insights");
        assert_eq!(updated.tags, tags(&["keep"]));
        assert_eq!(updated.metadata, json!({"k": "v"}));
        assert_eq!(updated.created_at, orig.created_at);
        assert_ne!(updated.updated_at, orig.updated_at);

        assert!(store
            .update(H, "missing", Some("x"), None, None, None, None, None)
            .unwrap()
            .is_none());
    }

    #[test]
    fn delete_and_fts_cleanup() {
        let store = mem_store();
        let m = store
            .create(H, "zebra crossing rules", "insights", &[], json!({}), None)
            .unwrap();
        assert_eq!(store.keyword_search(&h(), "zebra", 10).unwrap().len(), 1);

        assert!(store.delete(H, &m.id).unwrap());
        assert!(!store.delete(H, &m.id).unwrap());
        assert!(store.keyword_search(&h(), "zebra", 10).unwrap().is_empty());
    }

    #[test]
    fn keyword_search_finds_and_survives_special_chars() {
        let store = mem_store();
        let m = store
            .create(
                H,
                "rust ownership model explained",
                "insights",
                &[],
                json!({}),
                None,
            )
            .unwrap();

        let hits = store.keyword_search(&h(), "ownership", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, m.id);
        // bm25 rank: negative is better.
        assert!(hits[0].1 < 0.0);

        // FTS5-special input must not error.
        assert!(store
            .keyword_search(&h(), "what's this? (test)", 10)
            .is_ok());
        assert!(store.keyword_search(&h(), "\"unbalanced quote", 10).is_ok());
        assert!(store.keyword_search(&h(), "   ", 10).unwrap().is_empty());
    }

    #[test]
    fn keyword_search_ignores_stopwords() {
        let store = mem_store();
        let relevant = store
            .create(
                H,
                "rust ownership model explained",
                "insights",
                &[],
                json!({}),
                None,
            )
            .unwrap();
        let noise = store
            .create(
                H,
                "notes on the meeting schedule",
                "insights",
                &[],
                json!({}),
                None,
            )
            .unwrap();

        // "the" is dropped, so only the ownership memory matches.
        let hits = store.keyword_search(&h(), "the ownership", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, relevant.id);

        // Mixed case is still recognized as a stopword.
        let hits = store.keyword_search(&h(), "The ownership", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, relevant.id);

        // All-stopword query falls back to the raw tokens instead of
        // matching nothing.
        let hits = store.keyword_search(&h(), "on the", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, noise.id);
    }

    #[test]
    fn stopword_list_is_sorted_for_binary_search() {
        assert!(
            STOPWORDS.windows(2).all(|w| w[0] < w[1]),
            "STOPWORDS must be sorted and free of duplicates"
        );
    }

    #[test]
    fn embedding_blob_round_trip_and_validation() {
        let v = [1.0f32, -2.5, 0.0, 3.75];
        let blob = encode_embedding(&v);
        assert_eq!(decode_embedding(&blob).unwrap(), v.to_vec());
        assert!(decode_embedding(&blob[..5]).is_err());
    }

    #[test]
    fn stats_counts_and_size() {
        let store = mem_store();
        store
            .create(H, "a", "insights", &[], json!({}), None)
            .unwrap();
        store
            .create(H, "b", "insights", &[], json!({}), None)
            .unwrap();
        store
            .create(H, "c", "projects", &[], json!({}), None)
            .unwrap();
        let stats = store.stats(&h()).unwrap();
        assert_eq!(stats.total_memories, 3);
        assert_eq!(stats.by_category.get("insights"), Some(&2));
        assert_eq!(stats.by_category.get("projects"), Some(&1));
        assert!(stats.db_size_bytes > 0);
    }

    #[test]
    fn archive_lifecycle_excludes_and_restores() {
        let store = mem_store();
        let m = store
            .create(
                H,
                "zebra crossing rules",
                "insights",
                &[],
                json!({}),
                Some(&[0.0, 1.0]),
            )
            .unwrap();
        assert!(!m.archived);

        // Archive: hidden from list, keyword search, and embeddings;
        // still gettable; counted separately in stats.
        let archived = store
            .update(H, &m.id, None, None, None, None, None, Some(true))
            .unwrap()
            .expect("row exists");
        assert!(archived.archived);
        assert!(store
            .list(&h(), None, None, 10, 0, false)
            .unwrap()
            .is_empty());
        assert_eq!(store.list(&h(), None, None, 10, 0, true).unwrap().len(), 1);
        assert!(store.keyword_search(&h(), "zebra", 10).unwrap().is_empty());
        assert!(store.all_embeddings(&h()).unwrap().is_empty());
        assert!(store.get(&h(), &m.id).unwrap().expect("gettable").archived);
        let stats = store.stats(&h()).unwrap();
        assert_eq!(stats.total_memories, 0);
        assert_eq!(stats.archived_memories, 1);
        assert!(stats.by_category.is_empty());

        // Unarchive restores everything (reversible by design).
        let restored = store
            .update(H, &m.id, None, None, None, None, None, Some(false))
            .unwrap()
            .expect("row exists");
        assert!(!restored.archived);
        assert_eq!(store.list(&h(), None, None, 10, 0, false).unwrap().len(), 1);
        assert_eq!(store.keyword_search(&h(), "zebra", 10).unwrap().len(), 1);
        assert_eq!(store.all_embeddings(&h()).unwrap().len(), 1);
    }

    #[test]
    fn schema_v2_migrates_v1_database() {
        // Build a v1 database by hand, then reopen through Store to prove the
        // ALTER TABLE migration runs and old rows read as active.
        let dir = std::env::temp_dir().join(format!("mem0ri4n-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v1.db");
        let path_str = path.to_str().unwrap();
        {
            let conn = Connection::open(path_str).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute(
                &format!(
                    "INSERT INTO memories (id, content, category, tags, metadata, created_at, updated_at)
                     VALUES ('old-id', 'pre-migration row', 'facts', '[]', '{{}}', {NOW_SQL}, {NOW_SQL})"
                ),
                [],
            )
            .unwrap();
        }
        let store = Store::open(path_str).unwrap();
        let m = store
            .get(&h(), "old-id")
            .unwrap()
            .expect("row survives migration");
        assert!(!m.archived);
        assert_eq!(store.stats(&h()).unwrap().total_memories, 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn instance_id_is_stable_across_reopen_and_unique_per_store() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-inst-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inst.db");
        let path_str = path.to_str().unwrap();

        let first = Store::open(path_str).unwrap().instance_id().unwrap();
        assert!(!first.is_empty());
        // Reopening the same file must not mint a new identity: a client that
        // pinned the id keeps trusting the server across restarts.
        let second = Store::open(path_str).unwrap().instance_id().unwrap();
        assert_eq!(first, second);
        // A different store is a different server.
        assert_ne!(first, mem_store().instance_id().unwrap());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn schema_v3_migrates_v1_database() {
        // A pre-meta database gains the table and an id on first open.
        let dir = std::env::temp_dir().join(format!("mem0ri4n-v3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v1-to-v3.db");
        let path_str = path.to_str().unwrap();
        {
            let conn = Connection::open(path_str).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
        }
        let store = Store::open(path_str).unwrap();
        assert!(!store.instance_id().unwrap().is_empty());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn all_embeddings_skips_null_rows() {
        let store = mem_store();
        let with = store
            .create(
                H,
                "has embedding",
                "insights",
                &[],
                json!({}),
                Some(&[0.0, 1.0]),
            )
            .unwrap();
        store
            .create(H, "no embedding", "insights", &[], json!({}), None)
            .unwrap();
        let all = store.all_embeddings(&h()).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, with.id);
        assert_eq!(all[0].1, vec![0.0f32, 1.0].into());
    }

    #[test]
    fn links_among_returns_only_pairs_fully_inside_the_candidate_set() {
        let store = mem_store();
        let mk = |n: &str| {
            store
                .create(H, n, "insights", &[], json!({}), None)
                .unwrap()
                .id
        };
        let (a, b, c) = (mk("a"), mk("b"), mk("c"));

        store.record_link(H, &a, &b, 0.83, "m").unwrap();
        // One end outside the set: not the caller's business.
        store.record_link(H, &a, &c, 0.82, "m").unwrap();

        let found = store.links_among(&h(), &[a.clone(), b.clone()]).unwrap();
        assert_eq!(found.len(), 1);
        let pair = &found[0];
        assert!(
            (pair.0 == a && pair.1 == b) || (pair.0 == b && pair.1 == a),
            "the pair comes back whichever way it was canonicalised"
        );

        // A dismissed pair is one a human judged both-valid, so injecting both
        // is correct and it must NOT be reported.
        store.set_link_status(H, &a, &b, "dismissed").unwrap();
        assert!(store
            .links_among(&h(), &[a.clone(), b.clone()])
            .unwrap()
            .is_empty());

        // Degenerate inputs cost no query.
        assert!(store.links_among(&h(), &[]).unwrap().is_empty());
        assert!(store.links_among(&h(), &[a]).unwrap().is_empty());
    }

    #[test]
    fn a_read_bumps_the_usage_signal_and_leaves_updated_at_alone() {
        let store = mem_store();
        let m = store
            .create(H, "counted", "insights", &[], json!({}), None)
            .unwrap();
        let before = store.get(&h(), &m.id).unwrap().unwrap().updated_at;

        assert_eq!(store.usage(H, &m.id).unwrap(), Some((None, 0)));
        assert_eq!(
            store
                .record_access(&h(), std::slice::from_ref(&m.id))
                .unwrap(),
            1
        );
        let (last, count) = store.usage(H, &m.id).unwrap().unwrap();
        assert_eq!(count, 1);
        let stamp = last.expect("last_accessed is set on first use");
        assert!(
            stamp.ends_with('Z'),
            "RFC3339 UTC like every other timestamp"
        );

        store
            .record_access(&h(), std::slice::from_ref(&m.id))
            .unwrap();
        assert_eq!(store.usage(H, &m.id).unwrap().unwrap().1, 2);

        // The whole point: a read must never look like an edit.
        assert_eq!(store.get(&h(), &m.id).unwrap().unwrap().updated_at, before);
    }

    #[test]
    fn recording_access_is_bulk_and_ignores_unknown_ids() {
        let store = mem_store();
        let a = store
            .create(H, "a", "insights", &[], json!({}), None)
            .unwrap();
        let b = store
            .create(H, "b", "insights", &[], json!({}), None)
            .unwrap();

        let touched = store
            .record_access(&h(), &[a.id.clone(), b.id.clone(), "ghost".to_string()])
            .unwrap();
        assert_eq!(touched, 2, "one statement, only the rows that exist");
        assert_eq!(store.usage(H, &a.id).unwrap().unwrap().1, 1);
        assert_eq!(store.usage(H, &b.id).unwrap().unwrap().1, 1);
        assert_eq!(store.usage(H, "ghost").unwrap(), None);

        // No ids means no query at all.
        assert_eq!(store.record_access(&h(), &[]).unwrap(), 0);
    }

    #[test]
    fn note_access_swallows_a_write_failure_instead_of_breaking_the_read() {
        // A genuinely read-only FILE cannot reach this
        // path at all, because `Store::open` writes during open (migrations
        // plus the instance-id insert), so it fails before any read happens.
        // What note_access actually protects against is a write that fails on
        // an open store: a vanished table, a locked db, a full disk. A usage
        // counter must never be the thing that fails a search.
        let store = mem_store();
        let m = store
            .create(H, "counted", "insights", &[], json!({}), None)
            .unwrap();
        store.exec_raw("DROP TABLE memories").unwrap();
        // The loud variant reports the failure...
        assert!(store
            .record_access(&h(), std::slice::from_ref(&m.id))
            .is_err());
        // ...and the variant the server uses simply does nothing.
        store.note_access(&h(), &[m.id]);
    }

    #[test]
    fn schema_v5_migrates_a_v4_database_and_narrows_the_fts_trigger() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-v5-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v4-to-v5.db");
        let path_str = path.to_str().unwrap();
        {
            let conn = Connection::open(path_str).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch(SCHEMA_V2).unwrap();
            conn.execute_batch(SCHEMA_V3).unwrap();
            conn.execute_batch(SCHEMA_V4).unwrap();
        }
        let store = Store::open(path_str).unwrap();
        let m = store
            .create(H, "migrated", "insights", &[], json!({}), None)
            .unwrap();
        // The columns exist and start at zero for pre-existing rows.
        assert_eq!(store.usage(H, &m.id).unwrap(), Some((None, 0)));

        // Keyword search still works, which is the thing the trigger swap
        // could plausibly have broken.
        assert_eq!(store.keyword_search(&h(), "migrated", 5).unwrap().len(), 1);
        store
            .update(H, &m.id, Some("rewritten"), None, None, None, None, None)
            .unwrap();
        assert!(store
            .keyword_search(&h(), "migrated", 5)
            .unwrap()
            .is_empty());
        assert_eq!(store.keyword_search(&h(), "rewritten", 5).unwrap().len(), 1);

        // And a non-content update does not churn the FTS row.
        store
            .update(H, &m.id, None, None, Some(&tags(&["t"])), None, None, None)
            .unwrap();
        assert_eq!(store.keyword_search(&h(), "rewritten", 5).unwrap().len(), 1);
        std::fs::remove_file(&path).ok();
    }

    // ---------------- scopes ---------------------------------------

    const PA: &str = "project-a";

    fn pa() -> Vec<String> {
        vec![PA.to_string()]
    }

    #[test]
    fn schema_v7_migrates_a_v6_database_and_old_rows_read_as_the_default_scope() {
        let dir = std::env::temp_dir().join(format!("mem0ri4n-v7-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v6-to-v7.db");
        let path_str = path.to_str().unwrap();
        std::fs::remove_file(&path).ok();
        {
            let conn = Connection::open(path_str).unwrap();
            for sql in [
                SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6,
            ] {
                conn.execute_batch(sql).unwrap();
            }
            conn.execute(
                &format!(
                    "INSERT INTO memories (id, content, category, tags, metadata, created_at, updated_at)
                     VALUES ('old-id', 'pre-scope row', 'insights', '[]', '{{}}', {NOW_SQL}, {NOW_SQL})"
                ),
                [],
            )
            .unwrap();
        }
        let store = Store::open(path_str).unwrap();
        let m = store
            .get(&h(), "old-id")
            .unwrap()
            .expect("row survives migration");
        assert_eq!(m.scope, DEFAULT_SCOPE);
        assert_eq!(store.stats(&h()).unwrap().total_memories, 1);
        assert_eq!(store.keyword_search(&h(), "scope", 5).unwrap().len(), 1);
        // Invisible from any other scope.
        assert!(store.get(&pa(), "old-id").unwrap().is_none());
        assert_eq!(store.stats(&pa()).unwrap().total_memories, 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn create_rejects_an_invalid_scope() {
        let store = mem_store();
        for bad in ["", "Project-A", "project a", "a/b"] {
            assert!(
                store
                    .create(bad, "x", "insights", &[], json!({}), None)
                    .is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn every_read_sees_only_its_own_scope() {
        let store = mem_store();
        let mine = store
            .create(
                H,
                "zebra crossing rules",
                "insights",
                &tags(&["t"]),
                json!({}),
                Some(&[1.0, 0.0]),
            )
            .unwrap();
        let a1 = store
            .create(
                PA,
                "zebra crossing rules",
                "projects",
                &tags(&["t"]),
                json!({}),
                Some(&[1.0, 0.0]),
            )
            .unwrap();
        let a2 = store
            .create(
                PA,
                "zebra crossing again",
                "projects",
                &tags(&["t"]),
                json!({}),
                Some(&[1.0, 0.0]),
            )
            .unwrap();
        assert!(store.record_link(PA, &a1.id, &a2.id, 0.9, "m").unwrap());
        let theirs = vec![a1.id.clone(), a2.id.clone()];

        assert!(store.get(&h(), &a1.id).unwrap().is_none());
        let listed: Vec<String> = store
            .list(&h(), None, None, 10, 0, true)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(listed, vec![mine.id.clone()]);
        let kw: Vec<String> = store
            .keyword_search(&h(), "zebra", 10)
            .unwrap()
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(kw, vec![mine.id.clone()]);
        let emb: Vec<String> = store
            .all_embeddings(&h())
            .unwrap()
            .into_iter()
            .map(|r| r.0)
            .collect();
        assert_eq!(emb, vec![mine.id.clone()]);
        let rows: Vec<String> = store
            .embeddings_in(H)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(rows, vec![mine.id.clone()]);
        let st = store.stats(&h()).unwrap();
        assert_eq!(st.total_memories, 1);
        assert_eq!(st.by_category.get("projects"), None);
        assert!(store.links(&h(), None, 10).unwrap().is_empty());
        assert!(store.links_among(&h(), &theirs).unwrap().is_empty());
        assert_eq!(store.record_access(&h(), &theirs).unwrap(), 0);
        assert_eq!(store.usage(PA, &a1.id).unwrap(), Some((None, 0)));

        // The owning scope sees its rows, and a two-scope read sees both.
        assert_eq!(store.stats(&pa()).unwrap().total_memories, 2);
        assert_eq!(store.links(&pa(), None, 10).unwrap().len(), 1);
        assert_eq!(store.links_among(&pa(), &theirs).unwrap().len(), 1);
        let all = vec![H.to_string(), PA.to_string()];
        assert_eq!(store.list(&all, None, None, 10, 0, false).unwrap().len(), 3);
        // An empty scope set reads nothing.
        assert!(store.list(&[], None, None, 10, 0, true).unwrap().is_empty());
        assert_eq!(store.stats(&[]).unwrap().total_memories, 0);
    }

    #[test]
    fn writes_by_id_never_reach_another_scope() {
        let store = mem_store();
        let mine = store
            .create(H, "mine", "insights", &[], json!({}), Some(&[1.0, 0.0]))
            .unwrap();
        let theirs = store
            .create(PA, "theirs", "insights", &[], json!({}), Some(&[1.0, 0.0]))
            .unwrap();

        assert!(store
            .update(
                H,
                &theirs.id,
                Some("hijacked"),
                None,
                None,
                None,
                None,
                Some(true)
            )
            .unwrap()
            .is_none());
        assert!(!store.delete(H, &theirs.id).unwrap());
        assert!(!store.set_embedding(H, &theirs.id, &[0.0, 1.0]).unwrap());
        // No cross-scope link, from either side's scope.
        assert!(!store
            .record_link(H, &mine.id, &theirs.id, 0.99, "m")
            .unwrap());
        assert!(!store
            .record_link(PA, &mine.id, &theirs.id, 0.99, "m")
            .unwrap());
        // No cross-scope archive, either direction.
        assert!(!store
            .archive_superseded(PA, &theirs.id, &mine.id, 0.99)
            .unwrap());
        assert_eq!(
            store
                .archive_if_covered(H, &theirs.id, &mine.id, 0.99)
                .unwrap(),
            ArchiveOutcome::Gone
        );
        // A foreign id cannot be queued under the wrong scope.
        store.enqueue_dirty(H, &theirs.id).unwrap();
        assert_eq!(store.dirty_count().unwrap(), 0);

        assert_eq!(store.get(&pa(), &theirs.id).unwrap().unwrap(), theirs);
        let both = vec![H.to_string(), PA.to_string()];
        assert!(store.links(&both, None, 10).unwrap().is_empty());
        assert_eq!(
            store.all_embeddings(&pa()).unwrap(),
            vec![(theirs.id, vec![1.0f32, 0.0].into())]
        );
    }

    /// Every cached vector reader must return exactly what its pre-cache SQL
    /// twin returns: same rows, same order, same vector bits.
    fn assert_cache_matches_disk(store: &Store, ids: &[String]) {
        let scopes = vec![H.to_string(), PA.to_string()];
        let by_id = |mut v: Vec<(String, Arc<[f32]>)>| {
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        let cached = by_id(store.all_embeddings(&scopes).unwrap());
        let disk = by_id(store.disk_all_embeddings(&scopes).unwrap());
        assert_eq!(cached.len(), disk.len());
        for (c, d) in cached.iter().zip(&disk) {
            assert_eq!(c.0, d.0);
            assert_eq!(bits(&c.1), bits(&d.1));
        }
        assert_eq!(
            store.embeddings_in(H).unwrap(),
            store.disk_embeddings_in(H).unwrap()
        );
        assert_eq!(
            store.embeddings_in(PA).unwrap(),
            store.disk_embeddings_in(PA).unwrap()
        );
        for after in [0, 1, 2, 3] {
            for limit in [1, 2, u32::MAX] {
                assert_eq!(
                    store.embeddings_after(after, limit).unwrap(),
                    store.disk_embeddings_after(after, limit).unwrap()
                );
            }
        }
        let mut asked: Vec<String> = ids.to_vec();
        asked.push("no-such-id".into());
        asked.extend(ids.iter().take(1).cloned()); // a duplicate id
        assert_eq!(
            store.embeddings_for(&asked).unwrap(),
            store.disk_embeddings_for(&asked).unwrap()
        );
    }

    fn live_ids(store: &Store) -> Vec<String> {
        let mut ids: Vec<String> = store
            .all_embeddings(&[H.to_string(), PA.to_string()])
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn vector_cache_follows_every_mutation_path() {
        let store = mem_store();
        let a = store
            .create(H, "alpha", "insights", &[], json!({}), Some(&[1.0, 0.0]))
            .unwrap();
        let b = store
            .create(H, "beta", "insights", &[], json!({}), Some(&[0.6, 0.8]))
            .unwrap();
        // Two identical vectors, so tie order is part of what is compared.
        let twin = store
            .create(
                H,
                "beta twin",
                "insights",
                &[],
                json!({}),
                Some(&[0.6, 0.8]),
            )
            .unwrap();
        let other = store
            .create(
                PA,
                "other scope",
                "insights",
                &[],
                json!({}),
                Some(&[0.0, 1.0]),
            )
            .unwrap();
        let bare = store
            .create(H, "no vector", "insights", &[], json!({}), None)
            .unwrap();
        let all = vec![
            a.id.clone(),
            b.id.clone(),
            twin.id.clone(),
            other.id.clone(),
            bare.id.clone(),
        ];
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };

        // Built after the rows exist: the lazy build reads disk.
        assert_cache_matches_disk(&store, &all);
        assert_eq!(
            live_ids(&store),
            sorted(vec![
                a.id.clone(),
                b.id.clone(),
                twin.id.clone(),
                other.id.clone()
            ])
        );

        // create, with the cache already built.
        let c = store
            .create(H, "gamma", "insights", &[], json!({}), Some(&[0.0, 1.0]))
            .unwrap();
        assert!(live_ids(&store).contains(&c.id));
        assert_cache_matches_disk(&store, &all);

        // update with a re-embed: the new vector is served at once.
        store
            .update(
                H,
                &a.id,
                Some("alpha v2"),
                None,
                None,
                None,
                Some(&[0.0, -1.0]),
                None,
            )
            .unwrap();
        let in_h = store.embeddings_in(H).unwrap();
        assert_eq!(
            &*in_h.iter().find(|r| r.id == a.id).unwrap().embedding,
            &[0.0, -1.0]
        );
        assert_cache_matches_disk(&store, &all);

        // update giving a vector to a row that had none.
        store
            .update(H, &bare.id, None, None, None, None, Some(&[0.5, 0.5]), None)
            .unwrap();
        assert!(live_ids(&store).contains(&bare.id));
        assert_cache_matches_disk(&store, &all);

        // archive through update, then unarchive (no new vector: the stored
        // blob must come back).
        store
            .update(H, &b.id, None, None, None, None, None, Some(true))
            .unwrap();
        assert!(!live_ids(&store).contains(&b.id));
        assert_cache_matches_disk(&store, &all);
        store
            .update(H, &b.id, None, None, None, None, None, Some(false))
            .unwrap();
        let back = store.embeddings_for(std::slice::from_ref(&b.id)).unwrap();
        assert_eq!(&*back[0].embedding, &[0.6, 0.8]);
        assert_cache_matches_disk(&store, &all);

        // archive_superseded, and archive_if_covered which reaches it.
        assert!(store.archive_superseded(H, &twin.id, &b.id, 0.99).unwrap());
        assert!(!live_ids(&store).contains(&twin.id));
        assert_cache_matches_disk(&store, &all);
        let dup = store
            .create(H, "gamma", "insights", &[], json!({}), Some(&[0.0, 1.0]))
            .unwrap();
        assert_eq!(
            store.archive_if_covered(H, &c.id, &dup.id, 1.0).unwrap(),
            ArchiveOutcome::Archived
        );
        assert!(!live_ids(&store).contains(&c.id));
        assert_cache_matches_disk(&store, &all);

        // reembed path: set_embedding on a live row and on an archived one;
        // the archived one must surface with its NEW vector when unarchived.
        assert!(store.set_embedding(PA, &other.id, &[1.0, 1.0]).unwrap());
        assert!(store.set_embedding(H, &twin.id, &[-1.0, 0.0]).unwrap());
        assert!(!live_ids(&store).contains(&twin.id));
        store
            .update(H, &twin.id, None, None, None, None, None, Some(false))
            .unwrap();
        let twin_now = store
            .embeddings_for(std::slice::from_ref(&twin.id))
            .unwrap();
        assert_eq!(&*twin_now[0].embedding, &[-1.0, 0.0]);
        assert_cache_matches_disk(&store, &all);

        assert!(store.delete(H, &a.id).unwrap());
        assert!(!live_ids(&store).contains(&a.id));
        assert!(store
            .embeddings_for(std::slice::from_ref(&a.id))
            .unwrap()
            .is_empty());
        assert_cache_matches_disk(&store, &all);

        // Writes refused by scope change nothing in the cache either.
        assert!(!store.delete(H, &other.id).unwrap());
        assert!(!store.set_embedding(H, &other.id, &[9.0, 9.0]).unwrap());
        assert!(live_ids(&store).contains(&other.id));
        assert_cache_matches_disk(&store, &all);

        // Raw SQL drops the cache; the next read rebuilds it from disk.
        store.exec_raw("UPDATE memories SET archived = 1").unwrap();
        assert!(live_ids(&store).is_empty());
        assert_cache_matches_disk(&store, &all);
    }

    fn section(content: &str, embedding: Option<Vec<f32>>) -> RepoRow {
        RepoRow {
            section_key: "A#0".into(),
            heading_path: "A".into(),
            kind: "section".into(),
            start_line: 1,
            end_line: 2,
            content: content.into(),
            content_hash: format!("h-{content}"),
            embedding,
            model: "m".into(),
        }
    }

    fn unit(i: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; crate::embedding::EMBEDDING_DIM];
        v[i] = 1.0;
        v
    }

    #[test]
    fn frontmatter_alone_moves_search_and_section_tags_without_a_reembed() {
        let store = mem_store();
        let sc = h();
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        let active = FileMeta {
            tags: vec!["Topic One".into(), "topic_one".into()],
            ..Default::default()
        };
        store
            .repo_write_file_meta(
                H,
                "r",
                "w",
                "a.md",
                &[section("alpha words", Some(unit(0)))],
                Some(&active),
            )
            .unwrap();
        let id = store.repo_all().unwrap()[0].id;
        let (_, tags, source) = store.repo_by_ids(&sc, &[id]).unwrap().pop().unwrap();
        assert_eq!((tags, source), (vec!["topic-one".to_string()], TAGS_AUTHOR));
        let shown = |store: &Store| {
            (
                store.repo_embeddings(&sc).unwrap().len(),
                store.repo_keyword_search(&sc, "alpha", 10).unwrap().len(),
                store.repo_get(&sc, id).unwrap().is_some(),
            )
        };
        assert_eq!(shown(&store), (1, 1, true));

        // Same text, no vector, only the status changes: gone from search.
        let stale = FileMeta {
            status: "Stale".into(),
            ..active.clone()
        };
        let keep = [section("alpha words", None)];
        store
            .repo_write_file_meta(H, "r", "w", "a.md", &keep, Some(&stale))
            .unwrap();
        assert_eq!(shown(&store), (0, 0, false));
        // A client that sends no frontmatter: the stored one stays.
        store.repo_write_file(H, "r", "w", "a.md", &keep).unwrap();
        assert!(store.file_meta(H, "r", "a.md").unwrap().unwrap().is_stale());
        // Active again: back, still with its first vector.
        store
            .repo_write_file_meta(H, "r", "w", "a.md", &keep, Some(&active))
            .unwrap();
        assert_eq!(shown(&store), (1, 1, true));
        assert_eq!(store.repo_all().unwrap()[0].id, id);

        // Author tags removed: the section waits for derived tags.
        store
            .repo_write_file_meta(H, "r", "w", "a.md", &keep, Some(&FileMeta::default()))
            .unwrap();
        assert_eq!(store.repo_tag_input(H, "r").unwrap().1.len(), 1);
        store
            .repo_set_derived_tags(&[(id, vec!["word".into()], TAGS_FROM_WORDS)])
            .unwrap();
        // Unchanged text keeps derived tags; new text clears them.
        store
            .repo_write_file_meta(H, "r", "w", "a.md", &keep, Some(&FileMeta::default()))
            .unwrap();
        assert!(store.repo_tag_input(H, "r").unwrap().1.is_empty());
        store
            .repo_write_file_meta(
                H,
                "r",
                "w",
                "a.md",
                &[section("beta words", Some(unit(1)))],
                Some(&FileMeta::default()),
            )
            .unwrap();
        assert_eq!(store.repo_tag_input(H, "r").unwrap().1.len(), 1);

        // A rename carries the frontmatter; a delete drops it.
        store
            .repo_write_file_meta(
                H,
                "r",
                "w",
                "a.md",
                &[section("beta words", None)],
                Some(&stale),
            )
            .unwrap();
        store.repo_rename_file(H, "r", "w", "a.md", "b.md").unwrap();
        assert!(store.file_meta(H, "r", "a.md").unwrap().is_none());
        assert!(store.file_meta(H, "r", "b.md").unwrap().unwrap().is_stale());
        store.repo_write_file(H, "r", "w", "b.md", &[]).unwrap();
        assert!(store.file_meta(H, "r", "b.md").unwrap().is_none());
    }

    #[test]
    fn last_indexed_is_the_last_finished_run_even_when_nothing_changed() {
        let store = Store::open(":memory:").unwrap();
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        let row = RepoRow {
            section_key: "A#0".into(),
            heading_path: "A".into(),
            kind: "section".into(),
            start_line: 1,
            end_line: 2,
            content: "alpha".into(),
            content_hash: "h".into(),
            embedding: Some(vec![1.0; crate::embedding::EMBEDDING_DIM]),
            model: "m".into(),
        };
        store.repo_write_file(H, "r", "w", "a.md", &[row]).unwrap();
        store
            .exec_raw("UPDATE repo_sections SET indexed_at = '2026-01-01T00:00:00.000Z'")
            .unwrap();
        let scopes = [H.to_string()];
        assert_eq!(
            store.newest_indexed(&scopes).unwrap().as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        // A run that embedded nothing still finishes, and says so.
        store
            .repo_set_marker(H, "r", "w", "c1", &[], None, false)
            .unwrap();
        let after = store.newest_indexed(&scopes).unwrap().unwrap();
        assert!(after.as_str() > "2026-06-01", "{after}");
        assert_eq!(store.newest_indexed(&["other".to_string()]).unwrap(), None);
    }

    #[test]
    fn section_links_go_with_their_section_vector_or_memory() {
        let store = mem_store();
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        store
            .repo_write_file(H, "r", "w", "a.md", &[section("alpha", Some(unit(0)))])
            .unwrap();
        let id = store.repo_all().unwrap()[0].id;
        let m = store
            .create(H, "a memory", "insights", &[], json!({}), Some(&unit(0)))
            .unwrap();
        let s = section_node(id);
        store.record_repo_link(H, &s, &m.id, 0.9, "m").unwrap();
        assert_eq!(store.repo_links_of(&h(), &s, 10).unwrap().len(), 1);
        // The same vector written again keeps the link; a new one drops it.
        store
            .repo_write_file(H, "r", "w", "a.md", &[section("alpha", Some(unit(0)))])
            .unwrap();
        assert_eq!(store.repo_link_count(&h()).unwrap(), 1);
        store
            .repo_write_file(H, "r", "w", "a.md", &[section("alpha2", Some(unit(1)))])
            .unwrap();
        assert_eq!(store.repo_link_count(&h()).unwrap(), 0);
        store.record_repo_link(H, &m.id, &s, 0.9, "m").unwrap();
        assert!(store.delete(H, &m.id).unwrap());
        assert_eq!(store.repo_link_count(&h()).unwrap(), 0);
        store.record_repo_link(H, &s, "s:999", 0.9, "m").unwrap();
        store.repo_write_file(H, "r", "w", "a.md", &[]).unwrap();
        assert_eq!(store.repo_link_count(&h()).unwrap(), 0);
    }

    /// A shared copy never loses to a later team row either: the team row
    /// winning must not archive the copy, from the write path or the
    /// maintenance worker.
    #[test]
    fn a_shared_copy_is_never_archived_as_the_loser() {
        let store = mem_store();
        let src = store
            .create(
                H,
                "the gateway listens on 8080",
                "insights",
                &[],
                json!({}),
                Some(&[1.0, 0.0]),
            )
            .unwrap();
        let ShareOutcome::Created(copy, _) = store.share(H, PA, &src.id, None).unwrap() else {
            panic!("first share must create a copy");
        };
        let later = store
            .create(
                PA,
                "the gateway listens on 8080",
                "insights",
                &[],
                json!({}),
                Some(&[1.0, 0.0]),
            )
            .unwrap();
        assert_eq!(
            store
                .archive_if_covered(PA, &copy.id, &later.id, 0.99)
                .unwrap(),
            ArchiveOutcome::Refused
        );
        assert!(!store.get(&pa(), &copy.id).unwrap().unwrap().archived);
    }
}
