//! Shared domain types.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Validated on create and update. Why only five: docs/DECISIONS.md,
/// "Five categories".
pub const CATEGORIES: [&str; 5] = [
    "insights",
    "decisions",
    "preferences",
    "workflows",
    "projects",
];

pub fn is_valid_category(s: &str) -> bool {
    CATEGORIES.contains(&s)
}

/// Non-empty, at most 64 chars, lowercase ASCII letters, digits and `-`.
pub fn is_valid_scope(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A recorded near-duplicate pair. `a_id` < `b_id` lexicographically so a
/// pair has exactly one row regardless of which side the worker saw first.
/// `similarity` is a raw cosine and is only comparable within `model`: a
/// reembed into another space invalidates every stored score, which is why
/// the model is stored alongside it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryLink {
    pub a_id: String,
    pub b_id: String,
    pub similarity: f32,
    pub model: String,
    /// `open` (needs a look), `archived` (the worker superseded one side),
    /// or `dismissed` (judged both-valid; never re-surfaces).
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Memory {
    pub id: String,
    /// Chosen by the writing key, never by a tool argument.
    #[serde(default)]
    pub scope: String,
    pub content: String,
    pub category: String,
    pub tags: Vec<String>,
    /// Free-form JSON object, round-tripped as-is.
    pub metadata: serde_json::Value,
    /// RFC3339 UTC, e.g. "2026-07-05T19:00:00.000Z".
    pub created_at: String,
    pub updated_at: String,
    /// Soft-archived memories are excluded from search, list, and injection
    /// by default (consolidation supersede; reversible, nothing is deleted).
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub memory: Memory,
    /// 0.7 * semantic + 0.3 * keyword, each side in [0, 1].
    pub score: f32,
    pub semantic_score: f32,
    pub keyword_score: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    /// The scopes these counts cover.
    pub scopes: Vec<String>,
    /// Active (non-archived) memories; `by_category` counts the same set.
    pub total_memories: u64,
    pub archived_memories: u64,
    pub by_category: BTreeMap<String, u64>,
    pub db_size_bytes: u64,
    /// The last recorded index run per repo slot of these scopes, keyed
    /// `scope/repo`. Empty (and left out) when no run recorded one.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub index_slots: BTreeMap<String, IndexProgress>,
}

/// What the last index run of one (scope, repo) slot did, stored in `meta`
/// under `repo_index:<scope>:<repo>:progress`. A slot that a budgeted run
/// is catching up reads `partial` here while its marker stays behind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexProgress {
    /// Unix milliseconds of the record.
    pub time_ms: u64,
    /// current | partial | skipped | refused | error.
    pub outcome: String,
    /// Why a run skipped, was refused or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The commit the store's marker holds after the run.
    #[serde(default)]
    pub marker: Option<String>,
    /// The commit the run aimed at (the source head).
    #[serde(default)]
    pub target: Option<String>,
    /// Texts embedded since the marker last moved (catching-up progress).
    #[serde(default)]
    pub done: usize,
    /// Texts still to embed before the marker can move; None when unknown.
    #[serde(default)]
    pub pending: Option<usize>,
    /// `local` (this machine wrote the db) or `remote` (a client, recorded
    /// by the server when it set the marker).
    #[serde(default)]
    pub by: String,
}
