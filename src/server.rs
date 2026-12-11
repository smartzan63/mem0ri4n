//! MCP server.
//!
//! Hand-rolled stateless MCP over streamable HTTP, plus the console and the
//! `/repo-index/` API. Routes, tools and auth: docs/mcp-tools.md and
//! docs/DECISIONS.md.
//!
//! - /health answers 200 even when the provider is down: the server itself
//!   is healthy, and a failing container healthcheck would restart-loop it
//!   for nothing. Without a key it returns only `{"status":"ok"}`.
//!   `?probe=1` needs a key and costs one real API request, so periodic
//!   healthchecks must not pass it.
//! - There is no open mode: without a valid key /mcp answers 401. Another
//!   scope's id behaves exactly like a missing id.
//! - Tool-level failures return `isError: true`, not a JSON-RPC error, so
//!   the agent sees the message. JSON-RPC batch requests are not supported.
//! - A near-duplicate write is stored and the older row archived, because
//!   newest wins: a corrected fact must beat the stale one it corrects. A
//!   write whose embedding fails is refused rather than stored unembedded.
//! - `share` never writes into a scope the caller names, only into the
//!   key's share scope.

use crate::auth::{KeyMap, Principal};
use crate::domain;
use crate::embedding::Embedder;
use crate::search;
use crate::storage::{ArchiveOutcome, ShareOutcome, Store};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;

mod console_api;

pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState").finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub embedder: Arc<Embedder>,
    /// Key digest -> principal. Empty means every request is refused.
    pub keys: Arc<KeyMap>,
    /// Archive band for the write gate: a row written now supersedes every
    /// LIVE row at or above this cosine. <= 0.0 disables the write bands
    /// entirely (both archiving and link recording).
    pub dedup_threshold: f32,
    /// Link band: pairs at or above this and below `dedup_threshold` are
    /// recorded for review and nothing is archived. Shares its value with the
    /// maintenance worker's `link_threshold` so the two cannot drift.
    pub link_threshold: f32,
    /// Provider/model labels for /health (the Embedder does not know them).
    pub embedding_provider: String,
    pub embedding_model: String,
    /// Set while one console build runs. Builds are CPU-heavy and the page
    /// polls, so without this every cache miss would start another one.
    pub console_building: Arc<std::sync::atomic::AtomicBool>,
    /// Origins allowed to read `/console/api/*` from a browser
    /// (`MEM0RI4N_CONSOLE_ORIGINS`). Empty: no CORS headers at all.
    pub console_origins: Arc<Vec<String>>,
    /// `POST /hooks/push` (team indexing trigger); `None` when
    /// `MEM0RI4N_WEBHOOK_SECRET` is unset.
    pub webhook: Option<Arc<crate::webhook::Webhook>>,
}

pub fn router(state: AppState) -> axum::Router {
    let console_api = axum::Router::new()
        .route("/console/api/overview", get(console_api::overview))
        .route("/console/api/tag", get(console_api::tag))
        .route("/console/api/memory", get(console_api::memory))
        .route("/console/api/search", get(console_api::search))
        .route("/console/api/feed", get(console_api::feed))
        .route("/console/api/stats", get(console_api::stats))
        .route("/console/api/file", get(console_api::file))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            console_api::cors,
        ));
    axum::Router::new()
        .merge(console_api)
        // The console is the only page here, so the bare host is a typo-free
        // way to reach it rather than a 404.
        .route(
            "/",
            get(|| async { axum::response::Redirect::to("/console") }),
        )
        .route("/health", get(health))
        .route("/mcp", post(mcp_handler))
        .route("/console", get(console_page))
        // The key is the body here, so it cannot be checked first; a small
        // cap bounds what an unauthenticated form post can make us buffer.
        .route(
            "/console/login",
            post(console_login).layer(axum::extract::DefaultBodyLimit::max(LOGIN_MAX_BODY_BYTES)),
        )
        .route("/console/logout", get(console_logout))
        .route("/console/data", get(console_data))
        .route("/repo-index/state", get(crate::repo_remote::get_state))
        .route("/repo-index/hashes", get(crate::repo_remote::get_hashes))
        .route("/repo-index/lease", post(crate::repo_remote::post_lease))
        .route("/repo-index/file", post(crate::repo_remote::post_file))
        .route("/repo-index/delete", post(crate::repo_remote::post_delete))
        .route("/repo-index/rename", post(crate::repo_remote::post_rename))
        .route("/repo-index/marker", post(crate::repo_remote::post_marker))
        .route(
            "/hooks/push",
            post(crate::webhook::post_push).get(crate::webhook::get_push),
        )
        .with_state(state)
}

/// Without a valid key `/health` says only that the server is up: the
/// instance id, the embedder labels and its last error (which can name the
/// provider address) need a key, and a probe spends a real embedding call,
/// so an anonymous `?probe=1` is refused.
async fn health(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let probe = matches!(params.get("probe").map(String::as_str), Some("1" | "true"));
    let provided = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    if resolve_principal(&state.keys, provided).is_none() {
        if probe {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "unauthorized: ?probe=1 needs a valid x-api-key"})),
            )
                .into_response();
        }
        return Json(json!({"status": "ok"})).into_response();
    }
    let status = if probe {
        state.embedder.probe().await
    } else {
        state.embedder.last_status()
    };
    Json(json!({
        "status": "ok",
        // Stable per-store id (storage::SCHEMA_V3). Clients pin it so they can
        // tell this server from any other device that happens to answer on the
        // same address; see hooks/claude-code/lib.sh.
        "instance": state.store.instance_id().ok(),
        "embedding": {
            "provider": state.embedding_provider,
            "model": state.embedding_model,
            "ok": status.ok,
            "error": status.error,
            "at": status.at,
        },
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Console: read-only live visualization. Key required (header or cookie);
// shows only scopes the key may read, defaulting to its write scope.
// ---------------------------------------------------------------------------

/// Minimum pairwise cosine for a graph edge (mirrors tools/console/build.py).
/// Every cosine constant here belongs to the nomic-embed-text space; another
/// model shifts the distribution and would silently widen or thin the graph.
pub(crate) const CONSOLE_EDGE_MIN: f32 = 0.740;
/// Lowest topic-link cosine the page can show: the minimum of its link
/// threshold slider (`#th` in the template). Links below it are not sent.
const CONSOLE_LINK_MIN: f32 = 0.68;
const CONSOLE_TEMPLATE: &str = include_str!("../tools/console/template.html");
/// Newest members drawn INSIDE one opened bubble. This is a drawing cap, not
/// a data cap: the console carries every memory and every bubble reports its
/// true size. A browser cannot settle a force graph of thousands of linked
/// nodes, so only this many are laid out at a time.
const CONSOLE_LIMIT: u32 = 200;
/// A tag must be on at least this many memories to carry clustering signal.
/// A tag used once links nothing to nothing, and in one test store about 73% of
/// distinct tags are used exactly once (28.7% of all tag slots). Rare tags
/// stay on the memory for display and search; they are ignored only when
/// building the tag vectors. Measured against 3 on that store: 2 raises
/// subject purity to 0.90-0.92 across every subject, halves the clusters that
/// mix two subjects (3 against 6) and leaves 56 memories unclustered instead
/// of 109, at the cost of more bubbles (224 against 163). Purity is the
/// property being bought here; extra bubbles are the acceptable failure.
const CONSOLE_TAG_MIN_DF: usize = 2;
/// Average-linkage similarity below which two topics are left apart. There is
/// deliberately NO target bubble count: merging to a fixed number is what put
/// two unrelated projects in one bubble. Measured over a test store of
/// about 2k memories: 0.05 gives 87 bubbles
/// with the largest at 261, 0.10 gives 163 with the largest at 99 and subject
/// purity 0.86 to 0.95, 0.15 gives 231 and starts fragmenting real topics.
const CONSOLE_TAG_FLOOR: f32 = 0.10;

/// How many bubbles the TOP level may draw. The leaf level deliberately has no
/// target count, because merging memories to a fixed number is what fused
/// two unrelated projects. At the parent level a forced
/// merge is safe and is the point: the leaves survive intact as separate
/// children, so two unrelated topics under one parent are still two bubbles
/// the moment it is opened. Nothing is ever fused; the top level only decides
/// what shares a first screen.
const CONSOLE_TOP_MAX: usize = 20;

/// Canonical form of a tag for matching: case and separator drift only.
/// `Claude Code`, `Claude-Code` and `claude-code` are one tag; in one test
/// store about 140 tags were variants of another. This is matching only, never display:
/// the memory keeps the spelling it was written with.
pub fn canonical_tag(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len());
    let mut prev_sep = false;
    for ch in tag.trim().chars() {
        if ch.is_whitespace() || ch == '_' {
            if !prev_sep && !out.is_empty() {
                out.push('-');
            }
            prev_sep = true;
        } else {
            out.extend(ch.to_lowercase());
            prev_sep = false;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Canonicalize a tag list on the way into the store, preserving order and
/// dropping tags that collide once canonical. Writing tags canonically is what
/// stops the drift recurring: the store accumulated 144 tags that were only
/// case or separator variants of another because nothing normalized on write.
/// Rows written before this stay as they are; the console canonicalizes when
/// it clusters, so both spellings group together either way.
fn canonical_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(tags.len());
    for t in tags {
        let c = canonical_tag(t);
        if !c.is_empty() && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// Hasher for the dense u32 tag ids of the console clustering. The default
/// SipHash was most of the cost of a similarity on a 42k scope; ids are
/// small integers, so a multiply spreads them well enough. Fixed, so the
/// iteration order, and with it every float sum, is the same on every run.
#[derive(Default, Clone, Copy)]
struct TagIdHasher(u64);
impl std::hash::Hasher for TagIdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u32(&mut self, i: u32) {
        self.0 = u64::from(i).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}
type TagMap = std::collections::HashMap<u32, f32, std::hash::BuildHasherDefault<TagIdHasher>>;

/// One cluster mid-merge: the SUM of its members' unit tf-idf tag vectors.
///
/// For unit vectors the average linkage between two clusters is exactly
/// (`sum_A` . `sum_B`) / (|A| * |B|), because mean(cos(i,j)) over the cross
/// product is the mean of the dot products. So a merge is a vector add and a
/// count add, with no pairwise matrix and no recomputation from members. That
/// is what keeps this affordable on a low-power ARM host.
struct TagCluster {
    sum: TagMap,
    size: f32,
    members: Vec<usize>,
}

/// Group memories into topic bubbles by their TAGS, not their embeddings.
///
/// The embeddings cannot do this job in this store: the random-pair mean
/// cosine is 0.617 and a memory sits at 0.612 from one on an unrelated
/// subject, which is the noise floor. Tags separate the same pair cleanly at
/// every threshold tried.
///
/// Average linkage with a similarity FLOOR and no target count: two topics
/// that never come close enough simply stay apart. Memories whose tags are all
/// too rare to carry signal are returned separately by the caller rather than
/// being attached to whichever cluster happens to be nearest.
/// Per-memory unit tf-idf vectors over canonical tags. Shared by the leaf
/// clustering and by the parent grouping above it, so both levels measure
/// topic distance the same way.
fn tag_vectors(tag_lists: &[Vec<String>]) -> Vec<TagMap> {
    tag_vectors_named(tag_lists).0
}

/// `tag_vectors` plus the canonical name of every tag id, for log lines.
#[expect(
    clippy::cast_possible_truncation,
    reason = "tag ids count the distinct tags of one build, far below u32::MAX"
)]
#[allow(
    clippy::type_complexity,
    reason = "a pair of parallel vectors, named at the call site"
)]
fn tag_vectors_named(tag_lists: &[Vec<String>]) -> (Vec<TagMap>, Vec<String>) {
    let n = tag_lists.len();
    let mut ids: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut names: Vec<String> = Vec::new();
    let mut df: Vec<usize> = Vec::new();
    let mut per_memory: Vec<Vec<u32>> = Vec::with_capacity(n);
    for tags in tag_lists {
        let mut seen: Vec<u32> = Vec::new();
        for t in tags {
            let c = canonical_tag(t);
            if c.is_empty() {
                continue;
            }
            let next = ids.len() as u32;
            let id = *ids.entry(c.clone()).or_insert(next);
            if id as usize == df.len() {
                df.push(0);
                names.push(c);
            }
            if !seen.contains(&id) {
                seen.push(id);
                df[id as usize] += 1;
            }
        }
        per_memory.push(seen);
    }

    let mut vecs: Vec<TagMap> = Vec::with_capacity(n);
    for seen in &per_memory {
        let mut v: TagMap = TagMap::default();
        for &id in seen {
            let d = df[id as usize];
            if d < CONSOLE_TAG_MIN_DF {
                continue;
            }
            // Smoothed idf. Plain ln(n/df) is exactly zero for a tag carried
            // by every memory, which collapses the vector to zero and makes
            // two memories sharing only that tag impossible to cluster. The
            // +1 keeps a universal tag weak but non-zero. Measured on the live
            // store it also helps generally: 2 mixed-subject clusters instead
            // of 3, and recall up on every subject at equal purity.
            v.insert(id, (n as f32 / d as f32).ln() + 1.0);
        }
        let norm = v.values().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in v.values_mut() {
                *x /= norm;
            }
        }
        vecs.push(v);
    }
    (vecs, names)
}

/// Most candidate pairs the leaf clustering scores up front: the sum over
/// tags of C(units holding the tag, 2). Under it the clustering is exact.
/// Over it, the tags on the most units are demoted one by one until the sum
/// fits: a demoted tag still counts in every similarity, but no longer
/// proposes a pair on its own, so two memories that share ONLY demoted tags
/// are never merged. A tag on every row of a 42k scope alone is 880M pairs,
/// which made an unbounded build super-linear. 2M pairs is about 0.3 s
/// on a desktop CPU (measured, `console_timing_42k`).
const CONSOLE_PAIR_BUDGET: usize = 2_000_000;

fn cluster_by_tags(tag_lists: &[Vec<String>]) -> (Vec<Vec<usize>>, Vec<usize>) {
    cluster_by_tags_budget(tag_lists, CONSOLE_PAIR_BUDGET)
}

#[expect(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "cluster slots are taken only after a liveness check; ids are small counts that fit u32, and sizes are f32 sums of whole members, non-negative and far below u32::MAX"
)]
#[expect(
    clippy::many_single_char_names,
    reason = "vector math; the names follow the formulas"
)]
fn cluster_by_tags_budget(
    tag_lists: &[Vec<String>],
    budget: usize,
) -> (Vec<Vec<usize>>, Vec<usize>) {
    #[derive(PartialEq)]
    struct Cand {
        s: f32,
        a: u32,
        b: u32,
        sa: u32,
        sb: u32,
    }
    // Max-heap of candidate merges. An entry is stale when either side has
    // changed size since it was pushed; stale entries are rescored, not
    // trusted, so the heap never merges on an out-of-date score. Equal
    // scores go to the smaller pair, so the order never depends on the heap.
    impl Eq for Cand {}
    impl Ord for Cand {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.s
                .partial_cmp(&other.s)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| (other.a, other.b).cmp(&(self.a, self.b)))
        }
    }
    impl PartialOrd for Cand {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    let n = tag_lists.len();
    let (vecs, names) = tag_vectors_named(tag_lists);
    let untagged: Vec<usize> = (0..n).filter(|&i| vecs[i].is_empty()).collect();

    // Memories with the same filtered tag set have the same unit vector, so
    // they merge first at similarity 1 and a group of k of them links to
    // anything exactly like one of them. Starting from one weighted unit per
    // tag set is therefore exact, and a scope of few distinct tags shrinks
    // to a few units.
    let mut clusters: Vec<Option<TagCluster>> = Vec::new();
    let mut unit_of: std::collections::HashMap<Vec<u32>, usize> = std::collections::HashMap::new();
    for (i, v) in vecs.iter().enumerate() {
        if v.is_empty() {
            continue;
        }
        let mut key: Vec<u32> = v.keys().copied().collect();
        key.sort_unstable();
        let ui = *unit_of.entry(key).or_insert_with(|| {
            clusters.push(Some(TagCluster {
                sum: TagMap::default(),
                size: 0.0,
                members: Vec::new(),
            }));
            clusters.len() - 1
        });
        let c = clusters[ui].as_mut().unwrap();
        for (t, x) in v {
            *c.sum.entry(*t).or_insert(0.0) += x;
        }
        c.size += 1.0;
        c.members.push(i);
    }

    // Inverted index tag -> units holding it, without the demoted tags.
    let mut inv: Vec<Vec<usize>> = vec![Vec::new(); names.len()];
    for (ci, c) in clusters.iter().enumerate() {
        for t in c.as_ref().unwrap().sum.keys() {
            inv[*t as usize].push(ci);
        }
    }
    let pairs = |k: usize| k * k.saturating_sub(1) / 2;
    let mut total: usize = inv.iter().map(|l| pairs(l.len())).sum();
    let mut demoted = vec![false; names.len()];
    if total > budget {
        let mut by_size: Vec<usize> = (0..inv.len()).collect();
        by_size.sort_by_key(|&t| std::cmp::Reverse(inv[t].len()));
        let mut dropped: Vec<(&str, usize)> = Vec::new();
        for t in by_size {
            if total <= budget {
                break;
            }
            total -= pairs(inv[t].len());
            dropped.push((names[t].as_str(), inv[t].len()));
            demoted[t] = true;
            inv[t] = Vec::new();
        }
        tracing::info!(
            units = clusters.len(),
            budget,
            pairs = total,
            demoted = ?dropped,
            "console clustering: tags demoted from proposing pairs (tag, units)"
        );
    }

    let link = |a: &TagCluster, b: &TagCluster| -> f32 {
        let (small, big) = if a.sum.len() < b.sum.len() {
            (&a.sum, &b.sum)
        } else {
            (&b.sum, &a.sum)
        };
        let dot: f32 = small
            .iter()
            .map(|(t, x)| big.get(t).copied().unwrap_or(0.0) * x)
            .sum();
        dot / (a.size * b.size)
    };

    // Live units sharing a proposing tag with `tags`, each once. `stamp`
    // marks what this call already returned; dead entries are dropped from
    // the lists on the way, which keeps every list at most its first length.
    let mut stamp: Vec<usize> = vec![usize::MAX; clusters.len()];
    let mut round = 0usize;
    let mut candidates = |ci: usize,
                          tags: &[u32],
                          clusters: &Vec<Option<TagCluster>>,
                          inv: &mut Vec<Vec<usize>>|
     -> Vec<usize> {
        round += 1;
        stamp[ci] = round;
        let mut out: Vec<usize> = Vec::new();
        for &t in tags {
            let list = &mut inv[t as usize];
            list.retain(|&o| clusters[o].is_some());
            for &o in list.iter() {
                if stamp[o] != round {
                    stamp[o] = round;
                    out.push(o);
                }
            }
        }
        out
    };

    // The first pairs, scored once and sorted best first, and a heap for the
    // pairs scored later. The loop takes the better head of the two, which is
    // the order one heap of everything gives, at a fraction of the heap work:
    // most of the build was popping millions of initial pairs.
    let mut first: Vec<Cand> = Vec::new();
    for ci in 0..clusters.len() {
        let tags: Vec<u32> = clusters[ci].as_ref().unwrap().sum.keys().copied().collect();
        for o in candidates(ci, &tags, &clusters, &mut inv) {
            if o > ci {
                let (a, b) = (
                    clusters[ci].as_ref().unwrap(),
                    clusters[o].as_ref().unwrap(),
                );
                let s = link(a, b);
                if s >= CONSOLE_TAG_FLOOR {
                    first.push(Cand {
                        s,
                        a: ci as u32,
                        b: o as u32,
                        sa: a.size as u32,
                        sb: b.size as u32,
                    });
                }
            }
        }
    }
    first.sort_unstable_by(|x, y| y.cmp(x));
    let mut first = first.into_iter().peekable();
    let mut heap: std::collections::BinaryHeap<Cand> = std::collections::BinaryHeap::new();

    loop {
        let from_first = match (first.peek(), heap.peek()) {
            (Some(x), Some(y)) => x >= y,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        let top = if from_first { first.next() } else { heap.pop() }.unwrap();
        if top.s < CONSOLE_TAG_FLOOR {
            break;
        }
        let (ta, tb) = (top.a as usize, top.b as usize);
        let (Some(ca), Some(cb)) = (&clusters[ta], &clusters[tb]) else {
            continue;
        };
        if ca.size as u32 != top.sa || cb.size as u32 != top.sb {
            let s = link(ca, cb);
            if s >= CONSOLE_TAG_FLOOR {
                heap.push(Cand {
                    s,
                    a: top.a,
                    b: top.b,
                    sa: ca.size as u32,
                    sb: cb.size as u32,
                });
            }
            continue;
        }
        // Merge the smaller tag map into the larger, so a tag moves a
        // logarithmic number of times however the merges fall.
        let (keep_i, gone_i) = if ca.sum.len() >= cb.sum.len() {
            (ta, tb)
        } else {
            (tb, ta)
        };
        let moved = clusters[gone_i].take().unwrap();
        let keep = clusters[keep_i].as_mut().unwrap();
        let mut moved_tags: Vec<u32> = Vec::with_capacity(moved.sum.len());
        for (t, x) in moved.sum {
            if !demoted[t as usize] {
                moved_tags.push(t);
                if !keep.sum.contains_key(&t) {
                    inv[t as usize].push(keep_i);
                }
            }
            *keep.sum.entry(t).or_insert(0.0) += x;
        }
        keep.size += moved.size;
        keep.members.extend(moved.members);
        // Only pairs through the merged-in side can have gained score: for
        // any other unit the dot product stays and the size grows, so its
        // existing entry over-estimates and is rescored when popped.
        for o in candidates(keep_i, &moved_tags, &clusters, &mut inv) {
            let (k, c) = (
                clusters[keep_i].as_ref().unwrap(),
                clusters[o].as_ref().unwrap(),
            );
            let s = link(k, c);
            if s >= CONSOLE_TAG_FLOOR {
                let (x, y) = if keep_i < o { (keep_i, o) } else { (o, keep_i) };
                let (sx, sy) = if keep_i < o {
                    (k.size, c.size)
                } else {
                    (c.size, k.size)
                };
                heap.push(Cand {
                    s,
                    a: x as u32,
                    b: y as u32,
                    sa: sx as u32,
                    sb: sy as u32,
                });
            }
        }
    }

    let mut groups: Vec<Vec<usize>> = clusters
        .into_iter()
        .flatten()
        .map(|mut c| {
            c.members.sort_unstable();
            c.members
        })
        .collect();
    // Biggest first, equal sizes by their oldest member: the order the
    // reference pass produces, which the leaf labels are handed out in.
    groups.sort_by_key(|g| (std::cmp::Reverse(g.len()), g[0]));
    (groups, untagged)
}

/// Group the leaf bubbles into at most `cap` top-level bubbles.
///
/// Same average linkage over the same tag vectors as the leaf pass, but driven
/// by a cap instead of a floor. At this level a forced merge is safe: the
/// leaves stay whole and stay separate inside the parent, so two unrelated
/// topics that end up under one parent are still drawn as two bubbles as soon
/// as it is opened. Merging best-first means the weakest pairings are the ones
/// left until last.
///
/// The tag graph runs out before the cap does. Two leaves that share no
/// canonical tag score exactly zero and are never a candidate, so agglomeration
/// stops at the number of connected components, which on this store is well
/// above the cap. The residual rule is explicit: keep the `cap - 1` largest
/// parents and fold every remaining component into one last parent. Folding the
/// SMALL ones keeps the merge honest, because the parents a reader actually
/// opens are the ones that were built by similarity.
///
/// A full matrix of leaf dot products is affordable at a few thousand leaves
/// (36 MB at 3000) and makes every merge one row add. A large scope reaches
/// that many leaves: 2959 on the 42k bench.
#[expect(
    clippy::unwrap_used,
    reason = "hold slots are read only while their group is live; an empty slot here is a logic bug that must panic in tests"
)]
fn group_leaves(vecs: &[TagMap], groups: &[Vec<usize>], cap: usize) -> Vec<Vec<usize>> {
    let m = groups.len();
    if m <= cap {
        return (0..m).map(|i| vec![i]).collect();
    }
    // One cluster per leaf: the member count that turns the dot product into
    // an average linkage, and the leaves it holds.
    let mut size: Vec<f32> = groups.iter().map(|g| g.len() as f32).collect();
    let mut holds: Vec<Option<Vec<usize>>> = (0..m).map(|gi| Some(vec![gi])).collect();

    // Dot products of the leaves' summed tag vectors, filled tag by tag over
    // the leaves holding each tag: the sum over tags of (leaves holding it)^2
    // multiply-adds, not m^2 sparse dot products. The dot product is linear
    // in the sums, so a merge adds row b into row a and nothing is recomputed.
    let mut holders: std::collections::HashMap<
        u32,
        Vec<(usize, f32)>,
        std::hash::BuildHasherDefault<TagIdHasher>,
    > = std::collections::HashMap::default();
    for (gi, g) in groups.iter().enumerate() {
        let mut v = TagMap::default();
        for &i in g {
            for (t, x) in &vecs[i] {
                *v.entry(*t).or_insert(0.0) += x;
            }
        }
        for (t, x) in v {
            holders.entry(t).or_default().push((gi, x));
        }
    }
    let mut dot = vec![0.0f32; m * m];
    for list in holders.values() {
        for (k, &(a, xa)) in list.iter().enumerate() {
            for &(b, xb) in &list[k + 1..] {
                dot[a * m + b] += xa * xb;
            }
        }
    }
    for a in 0..m {
        for b in (a + 1)..m {
            dot[b * m + a] = dot[a * m + b];
        }
    }

    // A cap on the top level alone is not enough. Best-first average linkage is
    // rich-get-richer: unconstrained, one parent absorbed 67 of the 212 leaves
    // and 704 memories, which reproduces the unreadable pack one level down.
    // Bounding the children spreads the merges instead, so BOTH levels stay
    // inside a screenful. Derived from the cap rather than fixed, so a small
    // store does not get an arbitrary limit: at 212 leaves and a cap of 24 this
    // is 18, leaving room for about twice the parents the cap asks for.
    let child_max = m.div_ceil(cap).max(2) * 2;
    // Best partner of each row among the rows after it: the highest score
    // above zero whose merge still fits, ties to the lower index. Picking the
    // best row, ties to the lower row, is the same choice as scanning every
    // pair in order, without rescanning the matrix for every merge.
    let row_best =
        |a: usize, holds: &[Option<Vec<usize>>], dot: &[f32], size: &[f32]| -> (f32, usize) {
            let mut best = (0.0f32, usize::MAX);
            let Some(ha) = &holds[a] else { return best };
            for b in (a + 1)..m {
                let Some(hb) = &holds[b] else { continue };
                if ha.len() + hb.len() > child_max {
                    continue;
                }
                let s = dot[a * m + b] / (size[a] * size[b]);
                if s > best.0 {
                    best = (s, b);
                }
            }
            best
        };
    let mut best_of: Vec<(f32, usize)> = (0..m).map(|a| row_best(a, &holds, &dot, &size)).collect();
    let mut live = m;
    while live > cap {
        let mut best = (0.0f32, usize::MAX, usize::MAX);
        for (a, &(s, b)) in best_of.iter().enumerate() {
            if b != usize::MAX && s > best.0 {
                best = (s, a, b);
            }
        }
        // Nothing left that shares a tag and still has room: the tag graph runs
        // out well above the cap, so the fold below finishes the job.
        if best.1 == usize::MAX || best.0 <= 0.0 {
            break;
        }
        let (_, a, b) = best;
        let moved = holds[b].take().unwrap();
        size[a] += size[b];
        holds[a].as_mut().unwrap().extend(moved);
        live -= 1;
        for c in 0..m {
            if c == a || holds[c].is_none() {
                continue;
            }
            let d = dot[a * m + c] + dot[b * m + c];
            dot[a * m + c] = d;
            dot[c * m + a] = d;
        }
        // Row a changed and row b is gone. Another row's best stays valid
        // unless it was a or b (score or room changed); otherwise only a new
        // score against a can beat it, and only rows before a hold a pair
        // with a.
        best_of[b] = (0.0, usize::MAX);
        best_of[a] = row_best(a, &holds, &dot, &size);
        let a_len = holds[a].as_ref().unwrap().len();
        for c in 0..m {
            if c == a || holds[c].is_none() {
                continue;
            }
            let (s, cb) = best_of[c];
            if cb == a || cb == b {
                best_of[c] = row_best(c, &holds, &dot, &size);
            } else if c < a && holds[c].as_ref().unwrap().len() + a_len <= child_max {
                let sa = dot[c * m + a] / (size[c] * size[a]);
                if sa > 0.0 && (sa > s || (sa == s && a < cb)) {
                    best_of[c] = (sa, a);
                }
            }
        }
    }

    let mut parents: Vec<Vec<usize>> = holds.into_iter().flatten().collect();
    // Biggest first, by memories held rather than by leaf count: a parent of
    // three big topics leads over a parent of ten one-memory ones.
    let weight = |p: &Vec<usize>| -> usize { p.iter().map(|&g| groups[g].len()).sum() };
    parents.sort_by_key(|p| std::cmp::Reverse(weight(p)));
    if parents.len() > cap {
        let tail: Vec<usize> = parents.split_off(cap - 1).into_iter().flatten().collect();
        parents.push(tail);
    }
    parents
}

/// Name a bubble after its most common tag, falling back to its dominant
/// category. The label is cosmetic; the partition is the real contract, so a
/// collision is disambiguated rather than allowed to merge two bubbles
/// visually into one.
/// How far ahead of the runner-up the top tag must be to name a bubble alone.
/// Measured over a test store: 1.5 leaves every clearly-dominated bubble
/// (e.g. debugging, docker, frontend) with its old single-word name and compounds
/// the 20 of 30 where no tag leads. Lower it toward 1.3 to compound less.
const CLUSTER_LABEL_LEAD: f32 = 1.5;

/// Names already handed out on one level, and per category the next number
/// to try for the "{category} {n}" fallback.
#[derive(Default)]
struct LabelPool {
    used: std::collections::HashSet<String>,
    next: std::collections::HashMap<String, usize>,
}

fn cluster_label(
    memories: &[crate::domain::Memory],
    members: &[usize],
    pool: &mut LabelPool,
) -> String {
    // Tally canonically, display the spelling the memories actually use most.
    // Counting raw text instead would let one tag compete with itself: a
    // bubble of Docker memories tagged both "docker" and "Docker" would look
    // like two rival topics and get named "docker / Docker".
    let mut tally: std::collections::HashMap<
        String,
        (usize, std::collections::HashMap<&str, usize>),
    > = std::collections::HashMap::new();
    for &i in members {
        for t in &memories[i].tags {
            let c = canonical_tag(t);
            if c.is_empty() {
                continue;
            }
            let e = tally.entry(c).or_default();
            e.0 += 1;
            *e.1.entry(t.as_str()).or_insert(0) += 1;
        }
    }
    let mut tags: Vec<(&str, usize)> = tally
        .values()
        .map(|(n, spellings)| {
            let best = spellings
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
                .map_or("", |(t, _)| *t);
            (best, *n)
        })
        .collect();
    tags.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));

    let mut cats: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for &i in members {
        *cats.entry(memories[i].category.as_str()).or_insert(0) += 1;
    }
    let mut cats: Vec<(&str, usize)> = cats.into_iter().collect();
    cats.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let cat = cats.first().map_or("memories", |c| c.0);

    // A bubble whose top tag barely leads the runner-up is a mixed topic, and
    // naming it after the winner alone reads as a claim the members do not
    // support (the store's biggest bubbles top out near a tenth of their
    // members). Both tags go in the name instead, so a mixed bubble looks
    // mixed. The dominant category is NOT a useful fallback here: nearly
    // every cluster is "insights", so it names them all the same.
    let mut candidates: Vec<String> = Vec::new();
    // A bubble of one repo's files is named by the path its members share
    //, and its numbered fallback counts on that path, not on the
    // "files" category.
    let path = file_path_label(memories, members);
    if let Some(p) = &path {
        candidates.push(p.clone());
    }
    if let (Some(t0), Some(t1)) = (tags.first(), tags.get(1)) {
        if (t0.1 as f32) < CLUSTER_LABEL_LEAD * t1.1 as f32 {
            // File tags nest ("repo", "repo/dir"): the pair would repeat the
            // repo, so the more specific tag alone names the bubble.
            let nested = |a: &str, b: &str| b.starts_with(a) && b[a.len()..].starts_with('/');
            if nested(t0.0, t1.0) {
                candidates.push(t1.0.to_string());
            } else if nested(t1.0, t0.0) {
                candidates.push(t0.0.to_string());
            } else {
                candidates.push(format!("{} / {}", t0.0, t1.0));
            }
        }
    }
    candidates.extend(tags.iter().take(3).map(|t| t.0.to_string()));
    if path.is_none() {
        candidates.push(cat.to_string());
        if let Some(top) = tags.first() {
            candidates.push(format!("{} / {}", top.0, cat));
        }
    }
    for c in candidates {
        if pool.used.insert(c.clone()) {
            return c;
        }
    }
    // The smallest free number, found by counting up from the last one this
    // category handed out: every number below it is taken, and restarting at
    // 2 for every collision was quadratic in the bubble count.
    let base = path.unwrap_or_else(|| cat.to_string());
    let n = pool.next.entry(base.clone()).or_insert(2);
    loop {
        let c = format!("{base} {n}");
        *n += 1;
        if pool.used.insert(c.clone()) {
            return c;
        }
    }
}

/// The label of a bubble made only of one repo's file sections:
/// `repo/path` when they are one file, `repo/dir` for the deepest directory
/// they share, `repo (root)` when every one sits at the repo root, and
/// `repo` otherwise. None for a bubble holding a memory or several repos.
/// Relies on `file_tags`: the first tag is the repo, the last `repo/path`.
fn file_path_label(memories: &[crate::domain::Memory], members: &[usize]) -> Option<String> {
    let mut repo: Option<&str> = None;
    let mut paths: Vec<Vec<&str>> = Vec::new();
    for &i in members {
        let m = &memories[i];
        if m.category != CONSOLE_FILE_CATEGORY || m.tags.len() < 2 {
            return None;
        }
        let r = m.tags[0].as_str();
        if repo.is_some_and(|x| x != r) {
            return None;
        }
        repo = Some(r);
        let rel = m.tags.last()?.strip_prefix(r)?.strip_prefix('/')?;
        paths.push(rel.split('/').collect());
    }
    let repo = repo?;
    if paths.iter().all(|p| p == &paths[0]) {
        return Some(format!("{repo}/{}", paths[0].join("/")));
    }
    // Shared directory segments (every path minus its file name).
    let dirs: Vec<&[&str]> = paths.iter().map(|p| &p[..p.len() - 1]).collect();
    let mut common = dirs[0].len();
    for d in &dirs[1..] {
        common = common.min(d.iter().zip(dirs[0]).take_while(|(a, b)| a == b).count());
    }
    Some(if common > 0 {
        format!("{repo}/{}", dirs[0][..common].join("/"))
    } else if dirs.iter().all(|d| d.is_empty()) {
        format!("{repo} (root)")
    } else {
        repo.to_string()
    })
}

/// Dot product in 8 independent lanes, so it vectorises; a single running
/// sum is one long dependency chain.
pub(crate) fn dot_lanes(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let ((ca, ta), (cb, tb)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let tail: f32 = ta.iter().zip(tb).map(|(x, y)| x * y).sum();
    for (x, y) in ca.iter().zip(cb) {
        for k in 0..8 {
            acc[k] += x[k] * y[k];
        }
    }
    acc.iter().sum::<f32>() + tail
}

/// Live equivalent of tools/console/build.py: EVERY memory in `created_at` ASC
/// order, grouped into topic bubbles by tag similarity. There is no fixed
/// bubble count: bubbles that never reach `CONSOLE_TAG_FLOOR` stay apart, and
/// each reports its true size. Edges are pairwise cosine >= `CONSOLE_EDGE_MIN` indexed by
/// position, computed only WITHIN a bubble and only for the newest
/// `CONSOLE_LIMIT` of its members: that is the drawing cap the browser needs,
/// and it never hides a memory from the counts or from the store.
#[cfg(test)]
fn console_data_value(store: &Store, scopes: &[String]) -> anyhow::Result<Value> {
    console_data_window(store, scopes, u32::MAX, 0)
}

/// Category of a repo section drawn in the console. Not a memory
/// category: `validate_category` never sees it, only the page does.
const CONSOLE_FILE_CATEGORY: &str = "files";
/// Id prefix of a repo section in the console payload, so a section id can
/// never collide with a memory id.
const CONSOLE_FILE_ID: &str = "file:";

/// Tags a repo section clusters by: the repo, every directory prefix and
/// the file itself, each prefixed with the repo so two repos never share a
/// directory tag. Sections of one file then share a topic, files of one
/// directory sit close, and a memory tagged with the repo name can share a
/// bubble with that repo's files. The section text itself has no tags.
fn file_tags(repo: &str, path: &str) -> Vec<String> {
    let mut tags = vec![repo.to_string()];
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    for i in 1..=parts.len() {
        tags.push(format!("{repo}/{}", parts[..i].join("/")));
    }
    tags
}

/// `repo:path#heading` (the innermost heading), or `repo:path` for the
/// whole-file row (`kind` "file", which carries the title and description).
fn file_label(r: &crate::storage::RepoRecord) -> String {
    let heading = r.heading_path.rsplit(" > ").next().unwrap_or("").trim();
    if heading.is_empty() || r.kind == "file" {
        format!("{}:{}", r.repo, r.path)
    } else {
        format!("{}:{}#{}", r.repo, r.path, heading)
    }
}

/// The repo section as a console item: memory-shaped, so the clustering,
/// labels and per-category counts treat both kinds the same way.
fn file_item(r: &crate::storage::RepoRecord) -> domain::Memory {
    domain::Memory {
        id: format!("{CONSOLE_FILE_ID}{}", r.id),
        scope: r.scope.clone(),
        content: r.content.clone(),
        category: CONSOLE_FILE_CATEGORY.to_string(),
        tags: file_tags(&r.repo, &r.path),
        metadata: json!({}),
        created_at: r.indexed_at.clone(),
        updated_at: r.indexed_at.clone(),
        archived: false,
    }
}

/// How one window of `limit` items splits between memories and file
/// sections: in proportion to their totals in the selection, at
/// least 1 for each kind, so neither kind can vanish from a window.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the rounded share is non-negative and at most `limit`; a float-to-int `as` saturates anyway"
)]
fn console_shares(limit: u64, memories: u64, files: u64) -> (u64, u64) {
    let all = (memories + files).max(1);
    let lm = ((limit as f64) * (memories as f64) / (all as f64)).round() as u64;
    let lm = lm.clamp(1, limit.saturating_sub(1).max(1));
    (lm, limit.saturating_sub(lm).max(1))
}

/// Parts a windowed selection needs: with both kinds, the kind that runs
/// out last decides; with one kind, plain pages of `limit`.
fn console_parts(limit: u64, memories: u64, files: u64) -> u64 {
    let limit = limit.max(1);
    if memories > 0 && files > 0 {
        let (lm, lf) = console_shares(limit, memories, files);
        memories.div_ceil(lm).max(files.div_ceil(lf))
    } else {
        (memories + files).div_ceil(limit).max(1)
    }
}

/// `console_data_value` over one window of the selection, drawn in ASC
/// order. Items are live memories and repo sections. With one kind
/// the window is the `limit` items after the newest `offset`. With both
/// kinds the window is part `offset / limit` and `console_shares`
/// splits `limit` between the kinds in proportion to their totals, each kind
/// newest first within its share: a newest-first merge let a fresh index
/// crowd every memory out of the first window. `total_memories` and
/// `total_files` are still the whole selection's counts.
///
/// The payload comes back as JSON bytes with `<` escaped (`EscapeLt`), not
/// as a `Value`: the cache shares one buffer across requests instead of deep
/// copying a tree of every drawn row for each of them.
#[expect(
    clippy::cast_possible_truncation,
    reason = "offsets are clamped to u32::MAX before the cast, both shares are at most the u32 window, and elapsed milliseconds fit u64"
)]
#[expect(
    clippy::unwrap_used,
    reason = "next() follows a peek() of the same iterator that returned Some"
)]
fn console_data_bytes(
    store: &Store,
    scopes: &[String],
    limit: u32,
    offset: u32,
) -> anyhow::Result<ConsoleBuilt> {
    // Per-stage wall time, logged once per build: a slow build names its stage.
    let started = std::time::Instant::now();
    let mut stages: Vec<(&str, std::time::Duration)> = Vec::new();
    let mut lap = std::time::Instant::now();
    let mut mark = |name: &'static str, stages: &mut Vec<(&str, std::time::Duration)>| {
        stages.push((name, lap.elapsed()));
        lap = std::time::Instant::now();
    };
    let total = store.stats(scopes)?.total_memories;
    let total_files: u64 = store.repo_counts(scopes)?.values().sum();
    let mut files: std::collections::HashMap<String, crate::storage::RepoRecord> =
        std::collections::HashMap::new();
    let whole = u64::from(limit) >= total + total_files;
    let (mems, secs) = if total_files == 0 {
        (
            store.list(scopes, None, None, limit, offset, false)?,
            Vec::new(),
        )
    } else if total == 0 {
        (Vec::new(), store.repo_list(scopes, limit, offset)?)
    } else if whole {
        (
            store.list(scopes, None, None, u32::MAX, 0, false)?,
            store.repo_list(scopes, u32::MAX, 0)?,
        )
    } else {
        let (lm, lf) = console_shares(u64::from(limit), total, total_files);
        let part = u64::from(offset / limit.max(1));
        let at = |n: u64| (part * n).min(u64::from(u32::MAX)) as u32;
        (
            store.list(scopes, None, None, lm as u32, at(lm), false)?,
            store.repo_list(scopes, lf as u32, at(lf))?,
        )
    };
    // Newest first by time across both kinds (ties: the memory first).
    let mut memories: Vec<domain::Memory> = Vec::with_capacity(mems.len() + secs.len());
    let (mut a, mut b) = (mems.into_iter().peekable(), secs.into_iter().peekable());
    loop {
        let take_mem = match (a.peek(), b.peek()) {
            (Some(m), Some(s)) => m.created_at >= s.indexed_at,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_mem {
            memories.push(a.next().unwrap());
        } else {
            let r = b.next().unwrap();
            let item = file_item(&r);
            files.insert(item.id.clone(), r);
            memories.push(item);
        }
    }
    memories.reverse(); // newest-first above; the console wants ASC
                        // Only the drawn rows' vectors: the store's cache holds the whole scope.
    let drawn_ids: std::collections::HashSet<&str> =
        memories.iter().map(|m| m.id.as_str()).collect();
    let mut embeddings: std::collections::HashMap<String, std::sync::Arc<[f32]>> = store
        .all_embeddings(scopes)?
        .into_iter()
        .filter(|(id, _)| drawn_ids.contains(id.as_str()))
        .collect();
    if !files.is_empty() {
        embeddings.extend(
            store
                .repo_embeddings(scopes)?
                .into_iter()
                .map(|(id, v)| (format!("{CONSOLE_FILE_ID}{id}"), v))
                .filter(|(id, _)| files.contains_key(id)),
        );
    }
    let today = store.current_date()?;

    let vecs: Vec<Option<&std::sync::Arc<[f32]>>> =
        memories.iter().map(|m| embeddings.get(&m.id)).collect();
    mark("load", &mut stages);

    // Bubbles come from TAGS, not embeddings. In this store the embedding
    // geometry cannot separate subjects (random-pair mean cosine 0.617; a
    // memory sits 0.612 from one on an unrelated subject). Merging to a fixed
    // count with no floor is what put unrelated topics together.
    let tag_lists: Vec<Vec<String>> = memories.iter().map(|m| m.tags.clone()).collect();
    let tvecs = tag_vectors(&tag_lists);
    mark("tag_vectors", &mut stages);
    let (mut groups, untagged) = cluster_by_tags(&tag_lists);
    groups.retain(|g| !g.is_empty());
    groups.sort_by_key(|g| std::cmp::Reverse(g.len()));
    mark("cluster", &mut stages);

    // Second level. The leaves above are the real partition and never change;
    // this only decides which of them share a top-level bubble, so a reader
    // meets a couple of dozen topics instead of a couple of hundred.
    let mut parents = group_leaves(&tvecs, &groups, CONSOLE_TOP_MAX);
    mark("group_leaves", &mut stages);

    // Edges inside each bubble, over the newest CONSOLE_LIMIT of its members.
    // Up to 20k cosines per bubble, so the norms are taken once per memory
    // and the dot product runs in lanes. The score can differ from
    // `search::cosine` in the last float bit; it is rounded to 3 decimals.
    let norms: Vec<f32> = vecs
        .iter()
        .map(|v| v.map_or(0.0, |v| v.iter().map(|x| x * x).sum::<f32>().sqrt()))
        .collect();
    let mut edges = Vec::new();
    let mut drawn: Vec<Vec<usize>> = Vec::new();
    for g in &groups {
        let cap = CONSOLE_LIMIT as usize;
        // g is ascending (built by position), so the tail is the newest.
        let show: Vec<usize> = if g.len() > cap {
            g[g.len() - cap..].to_vec()
        } else {
            g.clone()
        };
        for a in 0..show.len() {
            for b in (a + 1)..show.len() {
                if let (Some(x), Some(y)) = (vecs[show[a]], vecs[show[b]]) {
                    let (na, nb) = (norms[show[a]], norms[show[b]]);
                    if x.len() != y.len() || na == 0.0 || nb == 0.0 {
                        continue;
                    }
                    let s = dot_lanes(x, y) / (na * nb);
                    if s >= CONSOLE_EDGE_MIN {
                        edges.push(json!([show[a], show[b], (s * 1000.0).round() / 1000.0]));
                    }
                }
            }
        }
        drawn.push(show);
    }
    mark("edges", &mut stages);

    // Bubble-to-bubble links. Memory-level cross edges would mean the full
    // pairwise pass this design avoids, so the link between two topics is the
    // cosine of their centroids: same scale as the edge slider, 30x30 work.
    let centroids: Vec<Vec<f32>> = groups
        .iter()
        .map(|g| {
            let mut c = vec![0.0f32; 768];
            let mut k = 0usize;
            for &i in g {
                if let Some(v) = vecs[i] {
                    if v.len() == c.len() {
                        for (x, y) in c.iter_mut().zip(v.iter()) {
                            *x += y;
                        }
                        k += 1;
                    }
                }
            }
            if k > 0 {
                let norm = c.iter().map(|x| x * x).sum::<f32>().sqrt();
                if norm > 0.0 {
                    for x in &mut c {
                        *x /= norm;
                    }
                }
            }
            c
        })
        .collect();
    // Only links the page can draw: it shows a topic link inside an open
    // parent between two of that parent's children, at or above the slider
    // minimum. Every other pair was m^2 work and most of a large payload.
    let mut parent_of = vec![0usize; groups.len()];
    for (pi, p) in parents.iter().enumerate() {
        for &g in p {
            parent_of[g] = pi;
        }
    }
    let mut blinks = Vec::new();
    for p in &parents {
        let mut kids = p.clone();
        kids.sort_unstable();
        for (x, &a) in kids.iter().enumerate() {
            for &b in &kids[x + 1..] {
                // Centroids are unit length (or zero), so the cosine is the
                // dot product.
                let s = dot_lanes(&centroids[a], &centroids[b]);
                if s >= CONSOLE_LINK_MIN {
                    blinks.push(json!([a, b, (s * 1000.0).round() / 1000.0]));
                }
            }
        }
    }
    mark("blinks", &mut stages);

    let mut used = LabelPool::default();
    let mut clusters: Vec<Value> = groups
        .iter()
        .zip(drawn.iter())
        .enumerate()
        .map(|(gi, (g, show))| {
            // Per-category totals let the page recompute a bubble's true size
            // when a legend chip or the today filter is toggled, without
            // shipping every member index to the browser.
            let mut stat: std::collections::BTreeMap<&str, [usize; 2]> =
                std::collections::BTreeMap::default();
            for &i in g {
                let e = stat.entry(memories[i].category.as_str()).or_insert([0, 0]);
                e[0] += 1;
                if memories[i].created_at.get(..10) == Some(today.as_str()) {
                    e[1] += 1;
                }
            }
            json!({
                "label": cluster_label(&memories, g, &mut used),
                "count": g.len(),
                "members": show,
                "stat": stat,
                "parent": parent_of[gi],
            })
        })
        .collect();
    // Memories whose every tag is too rare to link anything get their own
    // bubble rather than being attached to whichever cluster happens to be
    // nearest. The honest signal is that they need tagging.
    if !untagged.is_empty() {
        let cap = CONSOLE_LIMIT as usize;
        let show: Vec<usize> = if untagged.len() > cap {
            untagged[untagged.len() - cap..].to_vec()
        } else {
            untagged.clone()
        };
        let mut stat: std::collections::BTreeMap<&str, [usize; 2]> =
            std::collections::BTreeMap::default();
        for &i in &untagged {
            let e = stat.entry(memories[i].category.as_str()).or_insert([0, 0]);
            e[0] += 1;
            if memories[i].created_at.get(..10) == Some(today.as_str()) {
                e[1] += 1;
            }
        }
        // Its own top-level bubble on purpose. Folding it into a topic parent
        // would hide the one thing it is there to report.
        clusters.push(json!({
            "label": "needs tagging", "count": untagged.len(),
            "members": show, "stat": stat,
            "parent": parents.len(),
        }));
        parents.push(vec![groups.len()]);
    }
    mark("leaf_json", &mut stages);

    // Top level. Labelled from the memories it holds, exactly like a leaf, but
    // with its own name pool so a parent and one of its children never end up
    // with the same name on screen.
    let mut leaves: Vec<Vec<usize>> = groups.clone();
    if !untagged.is_empty() {
        leaves.push(untagged.clone());
    }
    let mut pused = LabelPool::default();
    let pmembers: Vec<Vec<usize>> = parents
        .iter()
        .map(|p| {
            let mut all: Vec<usize> = p.iter().flat_map(|&g| leaves[g].iter().copied()).collect();
            all.sort_unstable();
            all
        })
        .collect();
    let parent_json: Vec<Value> = parents
        .iter()
        .zip(pmembers.iter())
        .map(|(p, all)| {
            let mut stat: std::collections::BTreeMap<&str, [usize; 2]> =
                std::collections::BTreeMap::default();
            for &i in all {
                let e = stat.entry(memories[i].category.as_str()).or_insert([0, 0]);
                e[0] += 1;
                if memories[i].created_at.get(..10) == Some(today.as_str()) {
                    e[1] += 1;
                }
            }
            // The untagged leaf keeps its own name at the top level too;
            // naming that parent after whatever those memories happen to
            // mention would hide the one thing it is there to report.
            let label = if p.as_slice() == [groups.len()] && !untagged.is_empty() {
                "needs tagging".to_string()
            } else {
                cluster_label(&memories, all, &mut pused)
            };
            json!({
                "label": label,
                "count": all.len(),
                "children": p,
                "stat": stat,
            })
        })
        .collect();

    // Parent-to-parent links, same centroid cosine and same slider scale as
    // the leaf links, so the top view reads like the level below it.
    let pcent: Vec<Vec<f32>> = pmembers
        .iter()
        .map(|all| {
            let mut c = vec![0.0f32; 768];
            for &i in all {
                if let Some(v) = vecs[i] {
                    if v.len() == c.len() {
                        for (x, y) in c.iter_mut().zip(v.iter()) {
                            *x += y;
                        }
                    }
                }
            }
            let norm = c.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                for x in &mut c {
                    *x /= norm;
                }
            }
            c
        })
        .collect();
    let mut plinks = Vec::new();
    for a in 0..pcent.len() {
        for b in (a + 1)..pcent.len() {
            let s = search::cosine(&pcent[a], &pcent[b]);
            if s >= CONSOLE_LINK_MIN {
                plinks.push(json!([a, b, (s * 1000.0).round() / 1000.0]));
            }
        }
    }
    mark("parent_json", &mut stages);

    // Rows are serialized straight from the items they borrow: a JSON tree of
    // every drawn row was a second full copy of every content string.
    let mems: Vec<ConsoleMem> = memories
        .iter()
        .map(|m| {
            let today = m.created_at.get(..10) == Some(today.as_str());
            if let Some(r) = files.get(&m.id) {
                // A repo section. Its clustering tags are synthetic (repo and
                // path), so the page gets none; it shows the location instead.
                return ConsoleMem {
                    id: &m.id,
                    kind: "file",
                    scope: &m.scope,
                    content: &m.content,
                    category: &m.category,
                    tags: &[],
                    created_at: &m.created_at,
                    metadata: json!({}),
                    label: Some(file_label(r)),
                    repo: Some(&r.repo),
                    path: Some(&r.path),
                    heading: Some(&r.heading_path),
                    lines: Some([r.start_line, r.end_line]),
                    today,
                };
            }
            ConsoleMem {
                id: &m.id,
                kind: "memory",
                scope: &m.scope,
                content: &m.content,
                category: &m.category,
                tags: &m.tags,
                created_at: &m.created_at,
                // The page reads only metadata.source; the rest can be large.
                metadata: match m.metadata.get("source") {
                    Some(src) => json!({"source": src}),
                    None => json!({}),
                },
                label: None,
                repo: None,
                path: None,
                heading: None,
                lines: None,
                today,
            }
        })
        .collect();
    let shown_files = files.len();
    let out = ConsoleOut {
        memories: mems,
        edges,
        clusters,
        blinks,
        parents: parent_json,
        plinks,
        date: &today,
        total_memories: total,
        total_files,
    };
    let mut buf = Vec::new();
    serde_json::to_writer(EscapeLt(&mut buf), &out)?;
    mark("memory_json", &mut stages);
    tracing::info!(
        rows = memories.len(),
        leaves = groups.len(),
        parents = parents.len(),
        edges = out.edges.len(),
        bytes = buf.len(),
        total_ms = started.elapsed().as_millis() as u64,
        stages = ?stages,
        "console build"
    );
    Ok(ConsoleBuilt {
        data: Bytes::from(buf),
        shown: memories.len(),
        shown_files,
    })
}

/// One built console payload. `data` is a JSON object with `<` escaped;
/// `shown` and `shown_files` count its drawn items, so a response can fill
/// its `window` without parsing the payload back.
#[derive(Clone)]
struct ConsoleBuilt {
    /// Shared by every cache hit: cloning `Bytes` copies a pointer.
    data: Bytes,
    shown: usize,
    shown_files: usize,
}

#[derive(serde::Serialize)]
struct ConsoleMem<'a> {
    id: &'a str,
    kind: &'static str,
    scope: &'a str,
    content: &'a str,
    category: &'a str,
    tags: &'a [String],
    created_at: &'a str,
    metadata: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heading: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<[u32; 2]>,
    today: bool,
}

#[derive(serde::Serialize)]
struct ConsoleOut<'a> {
    memories: Vec<ConsoleMem<'a>>,
    edges: Vec<Value>,
    clusters: Vec<Value>,
    blinks: Vec<Value>,
    parents: Vec<Value>,
    plinks: Vec<Value>,
    date: &'a str,
    total_memories: u64,
    total_files: u64,
}

/// Writes JSON with every `<` as `\u003c`, so the same bytes are safe inside
/// the page's `<script>` and are still the same JSON for `/console/data`. In
/// serialized JSON a `<` can only occur inside a string.
struct EscapeLt<'a>(&'a mut Vec<u8>);
impl std::io::Write for EscapeLt<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        for part in buf.split_inclusive(|&b| b == b'<') {
            match part.split_last() {
                Some((b'<', head)) => {
                    self.0.extend_from_slice(head);
                    self.0.extend_from_slice(b"\\u003c");
                }
                _ => self.0.extend_from_slice(part),
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The parsed payload of one window, for tests that inspect its fields.
#[cfg(test)]
fn console_data_window(
    store: &Store,
    scopes: &[String],
    limit: u32,
    offset: u32,
) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(
        &console_data_bytes(store, scopes, limit, offset)?.data,
    )?)
}

/// Render cache. Clustering the whole store is real work (sub-second on a
/// desktop CPU, several times that on a low-power ARM host) and the page polls every 30s, so the
/// same payload would otherwise be rebuilt for every poll of every open tab.
/// Invalidated by the memory count, the newest row and the repo index marker
/// (`Store::repo_marker`), with a 5-minute
/// backstop so an in-place edit cannot pin a stale page forever. One entry per
/// sorted scope set, so viewers of different scopes never share a payload.
struct ConsoleCache {
    key: String,
    at: std::time::Instant,
    data: ConsoleBuilt,
}
type ConsoleCacheMap = std::collections::HashMap<String, ConsoleCache>;
static CONSOLE_CACHE: std::sync::OnceLock<std::sync::Mutex<ConsoleCacheMap>> =
    std::sync::OnceLock::new();

/// `scopes` must already be sorted and deduped (`Principal::select_reads`).
fn console_data_cached(
    store: &Store,
    building: &std::sync::atomic::AtomicBool,
    scopes: &[String],
    limit: u32,
    offset: u32,
) -> Result<ConsoleBuilt, ConsoleError> {
    let newest = store
        .list(scopes, None, None, 1, 0, false)?
        .first()
        .map(|m| m.updated_at.clone())
        .unwrap_or_default();
    let set = scopes.join(",");
    // The window is in the key, not in the map index: one entry per scope
    // set, so paging through a large scope never holds more than one payload.
    // The repo marker moves with every indexing run that changed a section
    //: a new indexed commit rebuilds the page even when no memory
    // changed and the section count stayed the same.
    let key = format!(
        "{}|{}|{}|{limit}+{offset}",
        store.stats(scopes)?.total_memories,
        newest,
        store.repo_marker(scopes)?,
    );
    let cell = CONSOLE_CACHE.get_or_init(|| std::sync::Mutex::new(ConsoleCacheMap::new()));
    if let Ok(guard) = cell.lock() {
        if let Some(c) = guard.get(&set) {
            if c.key == key && c.at.elapsed() < std::time::Duration::from_mins(5) {
                return Ok(c.data.clone());
            }
        }
    }
    let Some(_slot) = BuildSlot::take(building) else {
        return Err(ConsoleError::Busy);
    };
    // The stale payload goes before the build starts, so the old and the new
    // one are never held at the same time. A response in flight keeps its
    // own reference until it has been sent.
    if let Ok(mut guard) = cell.lock() {
        guard.remove(&set);
    }
    let data = console_data_bytes(store, scopes, limit, offset)?;
    if let Ok(mut guard) = cell.lock() {
        guard.insert(
            set,
            ConsoleCache {
                key,
                at: std::time::Instant::now(),
                data: data.clone(),
            },
        );
    }
    Ok(data)
}

const CONSOLE_COOKIE: &str = "mem0ri4n_key";

/// The key a console request carries: `x-api-key` first, else the cookie.
fn console_key(headers: &HeaderMap) -> Option<String> {
    if let Some(k) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Some(k.to_string());
    }
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == CONSOLE_COOKIE)
        .map(|(_, value)| value.to_string())
}

fn unauthorized(hint: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": format!("unauthorized: missing or invalid key; {hint}")})),
    )
        .into_response()
}

/// A key goes into the cookie verbatim, so it must be a plain cookie value.
fn cookie_safe(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
}

/// What a log line may say about a key: the first 8 hex digits of its
/// SHA-256 digest, the same digest `MEM0RI4N_KEYS` holds. Never the key itself.
fn key_tag(key: &str) -> String {
    crate::auth::hash_key(key)[..8].to_string()
}

/// Most live memories one console build draws in full. The
/// build is bounded (`CONSOLE_PAIR_BUDGET`) and ends at any size, but it is
/// still slow on a low-power ARM host: on a desktop CPU bench (`console_timing_42k`)
/// build plus clone plus serialize is 0.9 s at 10k rows, 1.3 s at 20k and 2.4 s at
/// 42k, about 9, 13 and 24 s on a low-power ARM host at an estimated 10x.
/// `MEM0RI4N_CONSOLE_MAX_ROWS` (default 20,000), read once. A selection over it
/// is drawn as a window of `console_window_rows()` memories instead
/// of being refused.
fn console_max_rows() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MEM0RI4N_CONSOLE_MAX_ROWS")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(20_000)
    })
}

/// Rows one window of an over-cap selection draws: `MEM0RI4N_CONSOLE_WINDOW`
/// (default 5,000), read once, never above the cap.
fn console_window_rows() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("MEM0RI4N_CONSOLE_WINDOW")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(5_000)
            .clamp(1, console_max_rows().max(1))
    })
}

/// Why a console build did not produce data.
enum ConsoleError {
    /// Another build is still running; this request does not start a second.
    Busy,
    Other(anyhow::Error),
}

impl From<anyhow::Error> for ConsoleError {
    fn from(e: anyhow::Error) -> Self {
        ConsoleError::Other(e)
    }
}

impl IntoResponse for ConsoleError {
    fn into_response(self) -> Response {
        match self {
            ConsoleError::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                [(axum::http::header::RETRY_AFTER, "10")],
                "the console is still being built; retry in a few seconds",
            )
                .into_response(),
            ConsoleError::Other(e) => {
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
            }
        }
    }
}

/// Holds `AppState::console_building` for one build; released on drop.
struct BuildSlot<'a>(&'a std::sync::atomic::AtomicBool);
impl<'a> BuildSlot<'a> {
    fn take(flag: &'a std::sync::atomic::AtomicBool) -> Option<BuildSlot<'a>> {
        use std::sync::atomic::Ordering;
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| BuildSlot(flag))
    }
}
impl Drop for BuildSlot<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// One console response: the selected scopes' data (shared cache) plus this
/// principal's own scope facts, which are never cached. Blocking: callers run
/// it on the blocking pool so a long build never stalls the async workers.
fn console_payload(
    state: &AppState,
    principal: &Principal,
    query: &std::collections::HashMap<String, String>,
) -> Result<ConsolePayload, ConsoleError> {
    console_payload_parts(
        state,
        principal,
        query,
        console_max_rows(),
        console_window_rows(),
    )
}

/// `console_payload` with the cap and the window size as arguments. A
/// selection of at most `cap` items (live memories plus repo sections)
/// is drawn whole. A
/// larger one is drawn as `window` items after the newest `?offset=`
/// (default 0, so the newest), and `window` in the payload says which part
/// is shown so the page can page through the rest.
#[expect(
    clippy::cast_possible_truncation,
    reason = "window and offset are clamped to u32::MAX before the cast"
)]
fn console_payload_parts(
    state: &AppState,
    principal: &Principal,
    query: &std::collections::HashMap<String, String>,
    cap: u64,
    window: u64,
) -> Result<ConsolePayload, ConsoleError> {
    let requested: Vec<&str> = query
        .get("scopes")
        .map(|s| s.split(',').filter(|x| !x.trim().is_empty()).collect())
        .unwrap_or_default();
    let selected = principal.select_reads(&requested);
    // Memories and repo sections both count toward the cap and the window.
    let mem_rows = state.store.stats(&selected)?.total_memories;
    let file_rows: u64 = state.store.repo_counts(&selected)?.values().sum();
    let rows = mem_rows + file_rows;
    let truncated = rows > cap;
    let window = window.clamp(1, cap.max(1));
    let parts = console_parts(window, mem_rows, file_rows);
    let (limit, offset) = if truncated {
        let asked: u64 = query
            .get("offset")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        // Both kinds: windows are whole parts, so the offset snaps to one.
        let asked = if mem_rows > 0 && file_rows > 0 {
            asked / window * window
        } else {
            asked
        };
        // Past the end: back to the newest window rather than an empty page.
        let offset = if asked / window < parts { asked } else { 0 };
        (
            window.min(u64::from(u32::MAX)) as u32,
            offset.min(u64::from(u32::MAX)) as u32,
        )
    } else {
        (u32::MAX, 0)
    };
    if truncated {
        tracing::info!(rows, cap, limit, offset, scopes = ?selected, "console selection over the cap: drawing one window");
    }
    let built = console_data_cached(
        &state.store,
        &state.console_building,
        &selected,
        limit,
        offset,
    )?;
    let (shown, shown_files) = (built.shown, built.shown_files);
    let head = match built.data.last() {
        Some(b'}') => built.data.slice(..built.data.len() - 1),
        _ => {
            return Err(ConsoleError::Other(anyhow::anyhow!(
                "console payload is not a JSON object"
            )))
        }
    };
    Ok(ConsolePayload {
        head,
        scopes: json!({
            "write": principal.write_scope,
            "readable": principal.read_scopes,
            "selected": selected,
        }),
        window: json!({
                "truncated": truncated,
                "shown": shown,
                "total": rows,
                "offset": if truncated { offset } else { 0 },
                "limit": if truncated { u64::from(limit) } else { rows },
                "cap": cap,
                // Which part of how many, and the split by kind.
                "part": if truncated { u64::from(offset) / window + 1 } else { 1 },
                "parts": if truncated { parts } else { 1 },
                "shown_memories": shown - shown_files,
                "shown_files": shown_files,
        }),
    })
}

/// A console response: `head` is the shared cached payload without its
/// closing brace; `scopes` and `window` belong to this request and are
/// spliced in after it, so the shared payload is never copied.
struct ConsolePayload {
    head: Bytes,
    scopes: Value,
    window: Value,
}

impl ConsolePayload {
    /// `,"scopes":...,"window":...}`, `<` escaped like the head.
    fn tail(&self) -> anyhow::Result<Bytes> {
        let mut tail = b",\"scopes\":".to_vec();
        serde_json::to_writer(EscapeLt(&mut tail), &self.scopes)?;
        tail.extend_from_slice(b",\"window\":");
        serde_json::to_writer(EscapeLt(&mut tail), &self.window)?;
        tail.push(b'}');
        Ok(Bytes::from(tail))
    }

    /// A body that sends `pre`, the payload and `post` without joining them.
    fn body(self, pre: &'static str, post: &'static str) -> Result<axum::body::Body, ConsoleError> {
        let tail = self.tail()?;
        let parts = [
            Bytes::from_static(pre.as_bytes()),
            self.head,
            tail,
            Bytes::from_static(post.as_bytes()),
        ];
        Ok(axum::body::Body::from_stream(futures_util::stream::iter(
            parts
                .into_iter()
                .filter(|b| !b.is_empty())
                .map(Ok::<_, std::io::Error>),
        )))
    }

    #[cfg(test)]
    fn to_value(&self) -> Value {
        let mut all = self.head.to_vec();
        all.extend_from_slice(&self.tail().unwrap());
        serde_json::from_slice(&all).unwrap()
    }
}

/// The parsed payload, for tests that inspect its fields.
#[cfg(test)]
fn console_payload_with(
    state: &AppState,
    principal: &Principal,
    query: &std::collections::HashMap<String, String>,
    cap: u64,
    window: u64,
) -> Result<Value, ConsoleError> {
    console_payload_parts(state, principal, query, cap, window).map(|p| p.to_value())
}

/// `console_payload` on the blocking pool.
async fn console_payload_blocking(
    state: &AppState,
    principal: Principal,
    query: std::collections::HashMap<String, String>,
) -> Result<ConsolePayload, ConsoleError> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || console_payload(&state, &principal, &query))
        .await
        .map_err(|e| ConsoleError::Other(anyhow::anyhow!("console build failed: {e}")))?
}

type QueryMap = axum::extract::Query<std::collections::HashMap<String, String>>;

const CONSOLE_LOGIN_PAGE: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>mem0ri4n console sign-in</title>
<style>
:root{color-scheme:light dark; --bg:#f6f6f4; --ink:#1d1d1b; --mute:#6b6b66; --card:#fff; --line:#d8d8d2; --err:#b3261e;}
@media (prefers-color-scheme: dark){:root{--bg:#161615; --ink:#ececea; --mute:#9a9a94; --card:#1f1f1d; --line:#3a3a37; --err:#f2b8b5;}}
body{margin:0; min-height:100vh; display:grid; place-items:center; background:var(--bg); color:var(--ink); font:15px/1.4 system-ui,sans-serif;}
form{background:var(--card); border:1px solid var(--line); border-radius:10px; padding:24px; width:min(340px,calc(100vw - 32px)); box-sizing:border-box;}
h1{font-size:18px; margin:0 0 16px;} label{display:block; color:var(--mute); margin-bottom:6px;}
input{width:100%; box-sizing:border-box; padding:8px 10px; font:inherit; border:1px solid var(--line); border-radius:6px; background:var(--bg); color:var(--ink);}
button{margin-top:14px; width:100%; padding:9px; font:inherit; border:0; border-radius:6px; background:var(--ink); color:var(--bg); cursor:pointer;}
.err{color:var(--err); margin:0 0 12px;}
</style></head><body>
<form method="post" action="/console/login">
<h1>mem0ri4n console</h1>
__ERROR__
<label for="key">API key</label>
<input id="key" name="key" type="password" autocomplete="current-password" required autofocus>
<button type="submit">Sign in</button>
</form>
</body></html>
"#;

const CLEAR_COOKIE: &str = "mem0ri4n_key=; HttpOnly; SameSite=Strict; Path=/console; Max-Age=0";

/// The sign-in form. `error` is one of this file's fixed strings, never
/// request input, so it needs no escaping.
fn login_page(status: StatusCode, error: Option<&str>, clear_cookie: bool) -> Response {
    let err = error
        .map(|e| format!(r#"<p class="err" role="alert">{e}</p>"#))
        .unwrap_or_default();
    let mut resp = (
        status,
        axum::response::Html(CONSOLE_LOGIN_PAGE.replace("__ERROR__", &err)),
    )
        .into_response();
    if clear_cookie {
        resp.headers_mut().insert(
            axum::http::header::SET_COOKIE,
            axum::http::HeaderValue::from_static(CLEAR_COOKIE),
        );
    }
    resp
}

/// The request reached a TLS-terminating proxy over https. The server has no
/// TLS of its own, so this header is the only sign; a client that forges it
/// only makes its own cookie stricter.
fn came_over_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
}

/// Validate a key and answer with the sign-in cookie and a redirect, or None.
/// `secure` adds the cookie's `Secure` flag (the request came over https).
fn sign_in(state: &AppState, key: &str, via: &str, secure: bool) -> Option<Response> {
    let Some(principal) = state.keys.resolve(key).filter(|_| cookie_safe(key)) else {
        tracing::warn!(key = %key_tag(key), via, "console sign-in refused");
        return None;
    };
    tracing::info!(key = %key_tag(key), scope = %principal.default_reads()[0], read_only = principal.write_scope.is_none(), via, "console sign-in");
    Some(
        (
            StatusCode::SEE_OTHER,
            [
                (
                    axum::http::header::SET_COOKIE,
                    format!(
                        "{CONSOLE_COOKIE}={key}; HttpOnly; SameSite=Strict; Path=/console; Max-Age=31536000{}",
                        if secure { "; Secure" } else { "" }
                    ),
                ),
                (axum::http::header::LOCATION, "/console".to_string()),
            ],
        )
            .into_response(),
    )
}

async fn console_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    // A `?key=` in the address is never read: keys in URLs end up in
    // browser history and proxy logs. Sign-in is the POST form only.
    let Some(key) = console_key(&headers) else {
        return login_page(StatusCode::OK, None, false);
    };
    let Some(principal) = state.keys.resolve(&key).cloned() else {
        // Typically a cookie saved before the key map changed.
        tracing::warn!(key = %key_tag(&key), "console request with a key that does not resolve");
        return login_page(
            StatusCode::UNAUTHORIZED,
            Some("Your saved key is no longer valid. Sign in again."),
            true,
        );
    };
    // The page inlines only the scope picker, the stats and the date;
    // every graph level and the feed are fetched from /console/api/*.
    let st = state.clone();
    let built = tokio::task::spawn_blocking(move || {
        let (selected, defaulted) = console_api::selected_scopes(&principal, &query);
        let mut data = console_api::page_value(&st.store, &principal, &selected, defaulted)?;
        // Per-scope counts for the scope picker.
        if let Some(sc) = data.get_mut("scopes").and_then(Value::as_object_mut) {
            sc.insert(
                "counts".into(),
                scope_counts(&st.store, &principal.read_scopes),
            );
        }
        anyhow::Ok(data)
    })
    .await;
    match built {
        Ok(Ok(data)) => axum::response::Html(render_console(&data)).into_response(),
        Ok(Err(e)) => ConsoleError::Other(e).into_response(),
        Err(e) => ConsoleError::Other(anyhow::anyhow!("console page failed: {e}")).into_response(),
    }
}

/// `{scope: {"memories": n, "files": m}}` for every scope in `scopes`. Two
/// grouped count queries; on an error the picker simply shows no counts.
fn scope_counts(store: &Store, scopes: &[String]) -> Value {
    let (mems, files) = match (store.memory_counts(scopes), store.repo_shown_counts(scopes)) {
        (Ok(m), Ok(f)) => (m, f),
        (Err(e), _) | (_, Err(e)) => {
            tracing::warn!(error = %e, "console scope counts failed");
            return json!({});
        }
    };
    let out: serde_json::Map<String, Value> = scopes
        .iter()
        .map(|s| {
            let (m, f) = (
                mems.get(s).copied().unwrap_or(0),
                files.get(s).copied().unwrap_or(0),
            );
            (s.clone(), json!({"memories": m, "files": f}))
        })
        .collect();
    Value::Object(out)
}

#[derive(serde::Deserialize)]
struct LoginForm {
    key: String,
}

/// Largest `/console/login` form body: one key, url-encoded.
const LOGIN_MAX_BODY_BYTES: usize = 16 * 1024;

async fn console_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Form(form): axum::extract::Form<LoginForm>,
) -> Response {
    sign_in(&state, form.key.trim(), "form", came_over_https(&headers)).unwrap_or_else(|| {
        login_page(
            StatusCode::UNAUTHORIZED,
            Some("That key is not valid."),
            false,
        )
    })
}

async fn console_logout() -> Response {
    (
        StatusCode::SEE_OTHER,
        [
            (axum::http::header::SET_COOKIE, CLEAR_COOKIE),
            (axum::http::header::LOCATION, "/console"),
        ],
    )
        .into_response()
}

/// The page with the data inlined into its `<script>`. Memory content is
/// arbitrary text, so a literal `</script>` in it would end the script tag
/// and run the rest as markup, and a `<!--<script` would swallow the
/// template's own closing tag. `<` is the same character to the JSON
/// and JS parsers but is never a `<` to the HTML tokenizer.
/// The page is streamed as the template split at its one `__DATA__`, with
/// the payload (already escaped by `EscapeLt`) in between.
#[expect(
    clippy::expect_used,
    reason = "the template is compiled in; a unit test fails if __DATA__ goes missing"
)]
fn console_template_parts() -> (&'static str, &'static str) {
    CONSOLE_TEMPLATE
        .split_once("__DATA__")
        .expect("console template holds __DATA__")
}

/// The page with its (small) data inlined, `<` escaped.
#[expect(
    clippy::unwrap_used,
    reason = "serialising a serde_json::Value into a Vec cannot fail"
)]
fn render_console(data: &Value) -> String {
    let mut buf = Vec::new();
    serde_json::to_writer(EscapeLt(&mut buf), data).unwrap();
    let (pre, post) = console_template_parts();
    format!("{pre}{}{post}", String::from_utf8(buf).unwrap())
}

async fn console_data(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): QueryMap,
) -> Response {
    let Some(principal) = console_key(&headers).and_then(|k| state.keys.resolve(&k).cloned())
    else {
        return unauthorized("sign in at /console");
    };
    match console_payload_blocking(&state, principal, query)
        .await
        .and_then(|data| data.body("", ""))
    {
        Ok(body) => (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(e) => e.into_response(),
    }
}

/// Largest `/mcp` request body (axum's default, kept explicit because the
/// handler reads the raw body itself).
const MCP_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

async fn mcp_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let provided = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    // The key is checked before the body is read, so an unknown client
    // cannot make the server buffer a body.
    let Some(principal) = resolve_principal(&state.keys, provided) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized: missing or invalid x-api-key"})),
        )
            .into_response();
    };
    let Ok(body) = axum::body::to_bytes(body, MCP_MAX_BODY_BYTES).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": format!("request body larger than {MCP_MAX_BODY_BYTES} bytes")})),
        )
            .into_response();
    };
    match handle_jsonrpc(&body, &state, &principal).await {
        RpcResponse::Accepted => StatusCode::ACCEPTED.into_response(),
        RpcResponse::Json(v) => (StatusCode::OK, Json(v)).into_response(),
    }
}

/// Pure auth step: no key, an unknown key, or an empty map -> None (401).
fn resolve_principal(keys: &KeyMap, provided: Option<&str>) -> Option<Principal> {
    provided.and_then(|k| keys.resolve(k)).cloned()
}

// ---------------------------------------------------------------------------
// JSON-RPC framing (pure: no state access; tool dispatch goes through a seam)
// ---------------------------------------------------------------------------

/// Dispatch seam so the JSON-RPC framing is testable without Store/Embedder.
#[async_trait]
trait ToolBackend: Send + Sync {
    /// Ok(value) -> tool result; Err(message) -> tool-level failure (isError: true).
    async fn call_tool(
        &self,
        principal: &Principal,
        name: &str,
        args: Value,
    ) -> Result<Value, String>;
}

#[async_trait]
impl ToolBackend for AppState {
    async fn call_tool(
        &self,
        principal: &Principal,
        name: &str,
        args: Value,
    ) -> Result<Value, String> {
        call_tool(self, principal, name, args).await
    }
}

#[derive(Debug)]
enum RpcResponse {
    /// Notification: HTTP 202, empty body.
    Accepted,
    /// HTTP 200 with this JSON-RPC response body.
    Json(Value),
}

fn rpc_ok(id: Value, result: Value) -> Value {
    rpc_envelope(id, "result", result)
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    rpc_envelope(id, "error", json!({"code": code, "message": message}))
}

fn rpc_envelope(id: Value, field: &str, value: Value) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("jsonrpc".into(), "2.0".into());
    m.insert("id".into(), id);
    m.insert(field.into(), value);
    Value::Object(m)
}

/// Parse and answer a single (non-batch) JSON-RPC 2.0 request.
async fn handle_jsonrpc(
    body: &[u8],
    backend: &dyn ToolBackend,
    principal: &Principal,
) -> RpcResponse {
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return RpcResponse::Json(rpc_error(Value::Null, -32700, "Parse error")),
    };
    let Some(obj) = parsed.as_object() else {
        let msg = if parsed.is_array() {
            "Invalid Request: batch requests are not supported"
        } else {
            "Invalid Request: expected a JSON object"
        };
        return RpcResponse::Json(rpc_error(Value::Null, -32600, msg));
    };

    // Notification: no "id" member at all. 202 regardless of method.
    if !obj.contains_key("id") {
        return RpcResponse::Accepted;
    }
    let id = obj.get("id").cloned().unwrap_or(Value::Null);

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return RpcResponse::Json(rpc_error(
            id,
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"",
        ));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return RpcResponse::Json(rpc_error(id, -32600, "Invalid Request: missing method"));
    };
    let params = obj.get("params");

    let result = match method {
        "initialize" => initialize_result(params),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tool_definitions()}),
        "tools/call" => {
            let name = params.and_then(|p| p.get("name")).and_then(Value::as_str);
            let Some(name) = name else {
                return RpcResponse::Json(rpc_error(
                    id,
                    -32600,
                    "Invalid Request: tools/call requires params.name (string)",
                ));
            };
            let args = params
                .and_then(|p| p.get("arguments"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            match backend.call_tool(principal, name, args).await {
                Ok(v) => {
                    let text = serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string());
                    json!({"content": [{"type": "text", "text": text}], "isError": false})
                }
                Err(msg) => {
                    json!({"content": [{"type": "text", "text": msg}], "isError": true})
                }
            }
        }
        _ => return RpcResponse::Json(rpc_error(id, -32601, "Method not found")),
    };
    RpcResponse::Json(rpc_ok(id, result))
}

fn initialize_result(params: Option<&Value>) -> Value {
    let protocol_version = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);
    json!({
        "protocolVersion": protocol_version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "mem0ri4n", "version": env!("CARGO_PKG_VERSION")}
    })
}

/// The `scopes` input every reading tool accepts.
fn scopes_schema(applies_to: &str) -> Value {
    json!({
        "type": "array",
        "items": {"type": "string"},
        "description": format!(
            "{applies_to}Scopes to read, from the ones this key may read. Default: the \
             key's own write scope only. Name the key's own scope too to keep it in the \
             result. Scopes outside the key's grant are ignored; if none is left, the \
             default applies."
        )
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "memory",
            "description": "Store and manage persistent memories: create, get, list, update, delete. \
                create requires content and category and embeds the content. A write always \
                stores: if near-duplicate memories already exist (similarity >= the configured \
                dedup threshold) they are ARCHIVED as superseded by this write, newest wins, and \
                the response carries \"superseded\" with their ids; near neighbours just below \
                that threshold are recorded in \"linked\" and left alone. \
                get/update/delete require id. update re-embeds when content changes; \
                update with archived=true soft-archives a memory (hidden from search and \
                list by default, reversible with archived=false). \
                list returns newest first with optional category/tag filters and limit/offset paging. \
                get and list read the key's own scope unless scopes names other granted scopes; \
                writes always go to the key's own scope. \
                share requires id and copies that live memory of the key's own scope into the \
                key's share scope (granted in the key map with s=<scope>; there is no target \
                argument). The copy keeps content, category and tags, not metadata, and is \
                independent of its source. The answer is a receipt (copy id, \
                provenance, time), never the copy. Sharing the same memory again writes nothing \
                and returns the existing copy's receipt with \"shared\": false.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "operation": {
                        "type": "string",
                        "enum": ["create", "get", "list", "update", "delete", "share"],
                        "description": "Which memory operation to perform."
                    },
                    "id": {
                        "type": "string",
                        "description": "Memory id; required for get, update, delete, share."
                    },
                    "content": {
                        "type": "string",
                        "description": "Memory text; required for create, optional for update."
                    },
                    "category": {
                        "type": "string",
                        "enum": domain::CATEGORIES,
                        "description": "Memory category; required for create. For list, filters results."
                    },
                    "tags": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Tags stored with the memory, 2 to 5 of them. The first is the primary subject (the project, tool or topic this is about); the rest are facets such as the technology, the activity or the outcome. REUSE a tag the store already carries in preference to inventing a near-synonym: tags are what group memories into topics, and a tag used only once groups nothing. Tags are stored canonically (lowercase, spaces and underscores become hyphens), so casing does not matter. For list, only the first tag is used as a filter."
                    },
                    "metadata": {
                        "type": "object",
                        "description": "Free-form JSON object stored with the memory."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 20,
                        "description": "Page size for list."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Page offset for list."
                    },
                    "archived": {
                        "type": "boolean",
                        "description": "For update: true soft-archives the memory (excluded from search/list/injection), false restores it."
                    },
                    "include_archived": {
                        "type": "boolean",
                        "default": false,
                        "description": "For list: include archived memories in the result."
                    },
                    "scopes": scopes_schema("For get and list (writes ignore it). ")
                },
                "required": ["operation"]
            }
        },
        {
            "name": "search",
            "description": "Hybrid search over stored memories: 0.7 * semantic (embedding cosine) + \
                0.3 * keyword (FTS5 bm25). Returns scored results, best first. \
                min_similarity gates the SEMANTIC score only: any positive value also drops \
                keyword-only hits (their semantic score is 0). \
                source: \"repo\" searches the read-only repo index instead (markdown sections of \
                indexed git repos); each hit is a POINTER (repo, path, start_line, end_line, \
                heading_path, snippet) to open and read, not content to trust: the file is the \
                source of truth and may have changed since indexing. source: \"all\" interleaves \
                memories and repo hits by score, each tagged with type. scopes widens the read \
                to other scopes this key is granted, for memories and repo hits alike; by \
                default only the key's own scope is searched.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Natural-language search query."
                    },
                    "source": {
                        "type": "string",
                        "enum": ["memory", "repo", "all"],
                        "default": "memory",
                        "description": "memory: stored memories (default). repo: the read-only repo index; hits are path + line pointers to open, not content to trust. all: both, interleaved by score, each with a type field. category, tags and min_similarity apply to memories only."
                    },
                    "category": {
                        "type": "string",
                        "enum": domain::CATEGORIES,
                        "description": "Restrict results to one category."
                    },
                    "tags": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Results must contain ALL of these tags."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 10,
                        "description": "Maximum number of results."
                    },
                    "min_similarity": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 1,
                        "default": 0,
                        "description": "Drop results whose semantic score is below this. 0 disables the filter; any positive value also drops keyword-only hits."
                    },
                    "scopes": scopes_schema("For every source. ")
                },
                "required": ["query"]
            }
        },
        {
            "name": "catalog",
            "description": "Browse the read-only repo index as a file catalog: one entry per indexed \
                markdown file (scope, repo, path, and its frontmatter description, tags, type, \
                updated; empty fields are left out), ordered by repo and path. Use it to pick a \
                file to open, then read the file itself, or search with source: \"repo\" for its \
                sections. Files marked status: stale are not listed. Filters combine: repo, \
                path_prefix, tag (one frontmatter tag, case-insensitive; section tags derived by \
                the server do not count) and type. Paged: total is the number of matching files, \
                next_offset is present while more remain. scopes works as for search.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": {"type": "string", "description": "Only files of this indexed repo."},
                    "path_prefix": {
                        "type": "string",
                        "description": "Only paths starting with this string, e.g. \"docs/\"."
                    },
                    "tag": {"type": "string", "description": "Only files whose frontmatter tags include this tag."},
                    "type": {"type": "string", "description": "Only files whose frontmatter type is this, ignoring ASCII case."},
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": CATALOG_MAX_LIMIT,
                        "default": CATALOG_DEFAULT_LIMIT,
                        "description": "Page size."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Page offset; pass the previous next_offset."
                    },
                    "scopes": scopes_schema("")
                }
            }
        },
        {
            "name": "stats",
            "description": "Memory database statistics for the scopes read: total memories, count per category, database size in bytes. By default the key's own scope; scopes selects other granted scopes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "scopes": scopes_schema("")
                }
            }
        }
    ])
}

// ---------------------------------------------------------------------------
// Tool dispatch (touches Store/Embedder)
// ---------------------------------------------------------------------------

const CATALOG_DEFAULT_LIMIT: u32 = 50;
const CATALOG_MAX_LIMIT: u32 = 200;

/// `catalog` (OKF lazy loading): one page of indexed files with their
/// frontmatter, read from the scopes `search` would read.
fn catalog_tool(state: &AppState, principal: &Principal, args: &Value) -> Result<Value, String> {
    let reads = requested_reads(principal, args)?;
    let nonempty = |k: &str| -> Result<Option<String>, String> {
        Ok(get_str(args, k)?.filter(|v| !v.trim().is_empty()))
    };
    let filter = crate::storage::CatalogFilter {
        repo: nonempty("repo")?,
        path_prefix: nonempty("path_prefix")?,
        tag: nonempty("tag")?,
        doc_type: nonempty("type")?,
    };
    let limit = get_u32(args, "limit", CATALOG_DEFAULT_LIMIT)?;
    if limit == 0 || limit > CATALOG_MAX_LIMIT {
        return Err(format!("'limit' must be between 1 and {CATALOG_MAX_LIMIT}"));
    }
    let offset = get_u32(args, "offset", 0)?;
    let (files, total) = state
        .store
        .repo_catalog(&reads, &filter, limit, offset)
        .map_err(fmt_err)?;
    let mut out = json!({"files": files, "count": files.len(), "total": total});
    let next = u64::from(offset) + files.len() as u64;
    if !files.is_empty() && next < total {
        out["next_offset"] = json!(next);
    }
    Ok(out)
}

/// Single dispatch point for the tools. Err(message) means a tool-level
/// failure that the framing layer reports as isError: true.
///
/// Reads use the scopes named in the optional `scopes` argument, cut to the
/// key's grants (`requested_reads`); every write lands in the write scope.
async fn call_tool(
    state: &AppState,
    principal: &Principal,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    match name {
        "memory" => memory_tool(state, principal, args).await,
        "search" => search_tool(state, principal, args).await,
        "catalog" => catalog_tool(state, principal, &args),
        "stats" => {
            let reads = requested_reads(principal, &args)?;
            let stats = state.store.stats(&reads).map_err(fmt_err)?;
            serde_json::to_value(stats).map_err(|e| e.to_string())
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

/// What the write bands did for one row that was just written.
#[derive(Debug, Default, serde::Serialize)]
struct BandOutcome {
    /// Rows archived because this write supersedes them, best match first.
    superseded: Vec<String>,
    /// Rows recorded as near neighbours and left alone.
    linked: Vec<String>,
    /// Cosine of the closest live row, when there was one in either band.
    #[serde(skip_serializing_if = "Option::is_none")]
    top_similarity: Option<f32>,
}

/// Run the three write bands for the row `id`, which has just been created or
/// updated with `embedding` as its content vector.
///
/// The bands mirror `maintenance::run_slice` deliberately, and the one rule is
/// the same in both places: newest wins. The worker expresses it as a
/// `(created_at, id)` tuple compare, because both of its rows are historical.
/// Here the acting row is being written NOW, so it is newest by construction
/// and always wins. Two expressions of one rule, not two rules.
///
/// This runs AFTER the row is in the table, so the link rows have two real ids
/// to point at. The cost is that a band failure leaves the row stored and
/// unlinked; the worker's sweep re-derives it on its next pass, which is
/// exactly the self-healing property the cursor exists for.
///
/// Only rows of `scope` (the writer's scope) are ever judged.
fn apply_write_bands(
    state: &AppState,
    scope: &str,
    id: &str,
    embedding: &[f32],
) -> Result<BandOutcome, String> {
    let mut outcome = BandOutcome::default();
    if state.dedup_threshold <= 0.0 {
        return Ok(outcome);
    }
    let related = search::find_related(
        &state.store,
        scope,
        embedding,
        Some(id),
        state.link_threshold,
    )
    .map_err(fmt_err)?;
    outcome.top_similarity = related.first().map(|r| r.similarity);

    for candidate in related {
        if candidate.similarity < state.dedup_threshold {
            state
                .store
                .record_link(
                    scope,
                    id,
                    &candidate.id,
                    candidate.similarity,
                    &state.embedding_model,
                )
                .map_err(fmt_err)?;
            outcome.linked.push(candidate.id);
            continue;
        }
        match state
            .store
            .archive_if_covered(scope, &candidate.id, id, candidate.similarity)
            .map_err(fmt_err)?
        {
            ArchiveOutcome::Archived => {
                tracing::info!(
                    loser = %candidate.id,
                    winner = %id,
                    similarity = candidate.similarity,
                    "archived as superseded by a write"
                );
                outcome.superseded.push(candidate.id.clone());
            }
            ArchiveOutcome::Kept(missing) => {
                // The archive guard: the older row holds a detail this write
                // lacks, so it stays live and the pair is only linked.
                tracing::info!(
                    kept = %candidate.id,
                    writer = %id,
                    similarity = candidate.similarity,
                    ?missing,
                    "kept a near-duplicate that holds details the write lacks"
                );
                state
                    .store
                    .record_link(
                        scope,
                        id,
                        &candidate.id,
                        candidate.similarity,
                        &state.embedding_model,
                    )
                    .map_err(fmt_err)?;
                outcome.linked.push(candidate.id);
                continue;
            }
            ArchiveOutcome::Refused => {
                // The writer or the candidate is a shared copy: a share
                // never archives a team row and is never archived by one.
                // Link only.
                state
                    .store
                    .record_link(
                        scope,
                        id,
                        &candidate.id,
                        candidate.similarity,
                        &state.embedding_model,
                    )
                    .map_err(fmt_err)?;
                outcome.linked.push(candidate.id);
                continue;
            }
            ArchiveOutcome::Gone => {}
        }
        state
            .store
            .record_link(
                scope,
                id,
                &candidate.id,
                candidate.similarity,
                &state.embedding_model,
            )
            .map_err(fmt_err)?;
        state
            .store
            .set_link_status(scope, id, &candidate.id, "archived")
            .map_err(fmt_err)?;
    }
    Ok(outcome)
}

/// Fold the band outcome into the memory JSON, but only when it says
/// something. A quiet write keeps the exact shape clients already parse.
fn merge_bands(out: &mut Value, bands: &BandOutcome) {
    if bands.superseded.is_empty() && bands.linked.is_empty() {
        return;
    }
    if let Some(obj) = out.as_object_mut() {
        if !bands.superseded.is_empty() {
            obj.insert("superseded".into(), json!(bands.superseded));
        }
        if !bands.linked.is_empty() {
            obj.insert("linked".into(), json!(bands.linked));
        }
        if let Some(top) = bands.top_similarity {
            obj.insert("top_similarity".into(), json!(top));
        }
    }
}

/// Run the write bands, and never let them fail the write.
///
/// The row is already stored by the time the bands run, so a band error must
/// not tell the client the write failed. The row is parked on the dirty
/// queue and the next maintenance slice judges it.
///
/// The write is the thing the caller asked for; the bands are hygiene.
fn bands_or_queue(state: &AppState, scope: &str, id: &str, embedding: &[f32]) -> BandOutcome {
    match apply_write_bands(state, scope, id, embedding) {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::warn!(memory = %id, error = %e, "write bands failed; queued for maintenance");
            if let Err(q) = state.store.enqueue_dirty(scope, id) {
                // Nothing left to fall back on: the sweep still reaches this
                // row on its next full pass, which is the property the cursor
                // exists for.
                tracing::warn!(memory = %id, error = %q, "could not queue for maintenance");
            }
            BandOutcome::default()
        }
    }
}

/// The scope a write lands in. A read-only key (no `w=`) is refused here,
/// before anything is embedded or stored.
fn writable_scope(principal: &Principal) -> Result<&str, String> {
    principal.write_scope.as_deref().ok_or_else(|| {
        "this key is read-only (no w= in the key map): it cannot create, update, archive, \
         delete or share memories"
            .to_string()
    })
}

async fn memory_tool(
    state: &AppState,
    principal: &Principal,
    args: Value,
) -> Result<Value, String> {
    let operation = get_str(&args, "operation")?.ok_or_else(|| {
        "'operation' is required (create|get|list|update|delete|share)".to_string()
    })?;
    match operation.as_str() {
        "create" => {
            let scope = writable_scope(principal)?;
            let content = require_str(&args, "content", "create")?;
            let category = require_str(&args, "category", "create")?;
            validate_category(&category)?;
            let tags = canonical_tags(&get_str_array(&args, "tags")?);
            let metadata = get_object(&args, "metadata")?.unwrap_or_else(|| json!({}));
            let embedding = state
                .embedder
                .embed_document(&content)
                .await
                .map_err(|e| format!("embedding provider error: {e:#}"))?;
            let memory = state
                .store
                .create(
                    scope,
                    &content,
                    &category,
                    &tags,
                    metadata,
                    Some(&embedding),
                )
                .map_err(fmt_err)?;
            let bands = bands_or_queue(state, scope, &memory.id, &embedding);
            let mut out = serde_json::to_value(&memory).map_err(|e| e.to_string())?;
            merge_bands(&mut out, &bands);
            Ok(out)
        }
        "get" => {
            let id = require_str(&args, "id", "get")?;
            let reads = requested_reads(principal, &args)?;
            match state.store.get(&reads, &id).map_err(fmt_err)? {
                Some(memory) => {
                    // A get is a use: someone asked for this row by id.
                    state
                        .store
                        .note_access(&reads, std::slice::from_ref(&memory.id));
                    serde_json::to_value(memory).map_err(|e| e.to_string())
                }
                None => Err(format!("memory not found: {id}")),
            }
        }
        "list" => {
            let category = get_str(&args, "category")?;
            if let Some(c) = &category {
                validate_category(c)?;
            }
            let tags = get_str_array(&args, "tags")?;
            let tag = tags.first().map(String::as_str);
            let limit = get_u32(&args, "limit", 20)?;
            let offset = get_u32(&args, "offset", 0)?;
            let include_archived = get_bool(&args, "include_archived")?.unwrap_or(false);
            let reads = requested_reads(principal, &args)?;
            let memories = state
                .store
                .list(
                    &reads,
                    category.as_deref(),
                    tag,
                    limit,
                    offset,
                    include_archived,
                )
                .map_err(fmt_err)?;
            let count = memories.len();
            Ok(json!({"memories": memories, "count": count}))
        }
        "update" => {
            let scope = writable_scope(principal)?;
            let id = require_str(&args, "id", "update")?;
            let content = get_str(&args, "content")?;
            let category = get_str(&args, "category")?;
            if let Some(c) = &category {
                validate_category(c)?;
            }
            let tags: Option<Vec<String>> = match args.get("tags") {
                None | Some(Value::Null) => None,
                Some(_) => Some(canonical_tags(&get_str_array(&args, "tags")?)),
            };
            let metadata = get_object(&args, "metadata")?;
            let archived = get_bool(&args, "archived")?;
            let embedding = match &content {
                Some(c) => Some(
                    state
                        .embedder
                        .embed_document(c)
                        .await
                        .map_err(|e| format!("embedding provider error: {e:#}"))?,
                ),
                None => None,
            };
            match state
                .store
                .update(
                    scope,
                    &id,
                    content.as_deref(),
                    category.as_deref(),
                    tags.as_deref(),
                    metadata,
                    embedding.as_deref(),
                    archived,
                )
                .map_err(fmt_err)?
            {
                Some(memory) => {
                    let mut out = serde_json::to_value(&memory).map_err(|e| e.to_string())?;
                    // Only a content change re-embeds, and only a new vector can
                    // move the row into someone else's band. A tag or category
                    // edit must not re-judge anything.
                    if let Some(embedding) = embedding.as_deref() {
                        let bands = bands_or_queue(state, scope, &memory.id, embedding);
                        merge_bands(&mut out, &bands);
                    }
                    Ok(out)
                }
                None => Err(format!("memory not found: {id}")),
            }
        }
        "delete" => {
            let scope = writable_scope(principal)?;
            let id = require_str(&args, "id", "delete")?;
            let deleted = state.store.delete(scope, &id).map_err(fmt_err)?;
            Ok(json!({"deleted": deleted}))
        }
        "share" => share_memory(state, principal, &args).await,
        other => Err(format!(
            "unknown operation '{other}'; expected create|get|list|update|delete|share"
        )),
    }
}

/// Arguments a caller might use to pick the share destination. The
/// destination is the key's `s=` scope and nothing else, so naming one is an
/// error rather than silently ignored.
const SHARE_TARGET_ARGS: &[&str] = &["target", "scope", "to", "destination"];

/// `memory` operation `share`: copy one live memory of the key's write
/// scope into its share scope (`s=`). A one-time copy with server-owned
/// provenance; a retry or re-share writes nothing and names the existing
/// copy. The answer is a receipt (`shared`, `provenance`), never the copy. No write bands run: a share never archives a team row and writes
/// no links.
async fn share_memory(
    state: &AppState,
    principal: &Principal,
    args: &Value,
) -> Result<Value, String> {
    let source = writable_scope(principal)?;
    let Some(dest) = principal.share_scope.as_deref() else {
        return Err("this key has no share scope (the key map needs s=<scope> on this key)".into());
    };
    if let Some(name) = SHARE_TARGET_ARGS
        .iter()
        .find(|n| args.get(**n).is_some_and(|v| !v.is_null()))
    {
        return Err(format!(
            "share takes no '{name}' argument: the destination is always this key's share scope"
        ));
    }
    let id = require_str(args, "id", "share")?;
    let mut outcome = state
        .store
        .share(source, dest, &id, None)
        .map_err(fmt_err)?;
    if let ShareOutcome::NeedsEmbedding { content } = &outcome {
        // A legacy source without a vector: embed it first, outside the lock.
        let embedding = state
            .embedder
            .embed_document(content)
            .await
            .map_err(|e| format!("embedding provider error: {e:#}"))?;
        outcome = state
            .store
            .share(source, dest, &id, Some((content, &embedding)))
            .map_err(fmt_err)?;
    }
    // A receipt only. The copy belongs to the team scope once written,
    // and `s=` grants no reads of it.
    let (created, record) = match outcome {
        ShareOutcome::Created(_, record) => (true, record),
        ShareOutcome::Existing(_, record) => (false, record),
        ShareOutcome::SourceMissing => return Err(format!("memory not found: {id}")),
        ShareOutcome::NeedsEmbedding { .. } => {
            return Err(format!(
                "memory {id} changed while it was being embedded; share it again"
            ))
        }
    };
    tracing::info!(
        source = %record.source_id,
        copy = %record.copy_id,
        dest = %record.dest_scope,
        created,
        "share"
    );
    Ok(json!({
        "shared": created,
        "provenance": record,
    }))
}

async fn search_tool(
    state: &AppState,
    principal: &Principal,
    args: Value,
) -> Result<Value, String> {
    match get_str(&args, "source")?.as_deref() {
        None | Some("memory") => memory_search(state, principal, args).await,
        Some("repo") => repo_search_tool(state, principal, args, false).await,
        Some("all") => repo_search_tool(state, principal, args, true).await,
        Some(other) => Err(format!(
            "unknown source '{other}'; expected memory|repo|all"
        )),
    }
}

/// The scopes a tool read uses: the optional `scopes` argument cut
/// to the key's grants by `Principal::select_reads`. Ungranted names are
/// dropped silently; no argument, an empty list, or nothing granted left
/// reads the write scope alone. A non-array or a non-string element is an
/// error.
fn requested_reads(principal: &Principal, args: &Value) -> Result<Vec<String>, String> {
    Ok(principal.select_reads(&get_str_array(args, "scopes")?))
}

/// `source: "repo"` / `"all"`. Repo hits come from the store's
/// repo index, are pointers to open rather
/// than content to trust, and never count as an access. For "all" the
/// memory side is the unchanged memory search; both lists are interleaved
/// by score, each item tagged with `type`.
async fn repo_search_tool(
    state: &AppState,
    principal: &Principal,
    args: Value,
    all: bool,
) -> Result<Value, String> {
    let reads = requested_reads(principal, &args)?;
    let query = require_str(&args, "query", "search")?;
    let limit = get_u32(&args, "limit", 10)?;
    let query_embedding = state
        .embedder
        .embed_query(&query)
        .await
        .map_err(|e| format!("embedding provider error: {e:#}"))?;
    let hits =
        crate::repo_index::repo_search(&state.store, &reads, &query_embedding, &query, limit)
            .map_err(fmt_err)?;
    if !all {
        let count = hits.len();
        return Ok(json!({"results": hits, "count": count}));
    }
    let mem = memory_search(state, principal, args).await?;
    let mut items: Vec<(f64, Value)> = Vec::new();
    for r in mem["results"].as_array().into_iter().flatten() {
        let mut r = r.clone();
        r["type"] = json!("memory");
        items.push((r["score"].as_f64().unwrap_or(0.0), r));
    }
    for h in hits {
        let mut v = serde_json::to_value(&h).map_err(|e| e.to_string())?;
        v["type"] = json!("repo");
        items.push((f64::from(h.score), v));
    }
    items.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    items.truncate(limit as usize);
    let results: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
    let count = results.len();
    Ok(json!({"results": results, "count": count, "links": mem["links"].clone()}))
}

async fn memory_search(
    state: &AppState,
    principal: &Principal,
    args: Value,
) -> Result<Value, String> {
    let reads = requested_reads(principal, &args)?;
    let query = require_str(&args, "query", "search")?;
    let category = get_str(&args, "category")?;
    if let Some(c) = &category {
        validate_category(c)?;
    }
    let tags = get_str_array(&args, "tags")?;
    let limit = get_u32(&args, "limit", 10)?;
    let min_similarity = get_f32_unit(&args, "min_similarity", 0.0)?;
    let t0 = std::time::Instant::now();
    let query_embedding = state
        .embedder
        .embed_query(&query)
        .await
        .map_err(|e| format!("embedding provider error: {e:#}"))?;
    let embed_ms = t0.elapsed().as_millis();
    let params = search::SearchParams {
        query_embedding,
        query_text: query,
        category,
        tags,
        limit,
        min_similarity,
    };
    let results = search::hybrid_search(&state.store, &reads, &params).map_err(fmt_err)?;
    let count = results.len();
    // Near-duplicate pairs INSIDE this result set, so a client ranking the
    // pool can drop the second half of a pair instead of injecting both
    // Costs one indexed query, never an embedding call.
    let ids: Vec<String> = results.iter().map(|r| r.memory.id.clone()).collect();
    let links = state.store.links_among(&reads, &ids).map_err(fmt_err)?;
    // The usage signal. A returned result is a use; `list` is a browse
    // and deliberately does not count. Never fails a search: see note_access.
    state.store.note_access(&reads, &ids);
    tracing::info!(
        returned = count,
        embed_ms,
        total_ms = t0.elapsed().as_millis(),
        "search tool timing"
    );
    Ok(json!({"results": results, "count": count, "links": links}))
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

#[expect(
    clippy::needless_pass_by_value,
    reason = "passed to map_err, which hands over the error by value"
)]
fn fmt_err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

fn validate_category(category: &str) -> Result<(), String> {
    if domain::is_valid_category(category) {
        Ok(())
    } else {
        Err(format!(
            "invalid category '{category}'; valid categories: {}",
            domain::CATEGORIES.join(", ")
        ))
    }
}

fn get_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("'{key}' must be a string")),
    }
}

fn require_str(args: &Value, key: &str, operation: &str) -> Result<String, String> {
    get_str(args, key)?.ok_or_else(|| format!("'{key}' is required for '{operation}'"))
}

fn get_str_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("'{key}' must be an array of strings"))
            })
            .collect(),
        Some(_) => Err(format!("'{key}' must be an array of strings")),
    }
}

fn get_object(args: &Value, key: &str) -> Result<Option<Value>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v.clone())),
        Some(_) => Err(format!("'{key}' must be a JSON object")),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "only values in 0..=1 pass the filter; narrowing them to f32 only drops precision"
)]
fn get_f32_unit(args: &Value, key: &str, default: f32) -> Result<f32, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| (0.0..=1.0).contains(n))
            .ok_or_else(|| format!("'{key}' must be a number between 0 and 1")),
    }
}

fn get_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a boolean")),
    }
}

fn get_u32(args: &Value, key: &str, default: u32) -> Result<u32, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| format!("'{key}' must be a non-negative integer")),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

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

    /// Framing-test backend: never touches Store/Embedder.
    struct StubBackend;

    #[async_trait]
    impl ToolBackend for StubBackend {
        async fn call_tool(
            &self,
            principal: &Principal,
            name: &str,
            args: Value,
        ) -> Result<Value, String> {
            match name {
                "echo" => Ok(json!({"echo": args})),
                "whoami" => Ok(json!({"write": principal.write_scope})),
                other => Err(format!("stub failure for tool '{other}'")),
            }
        }
    }

    /// The principal every pre-scope test acted as: writes and reads `H`.
    fn hp() -> Principal {
        principal(H, &[H])
    }

    fn principal(write: &str, reads: &[&str]) -> Principal {
        let mut read_scopes = vec![write.to_string()];
        for r in reads {
            if !read_scopes.iter().any(|x| x == r) {
                read_scopes.push(r.to_string());
            }
        }
        Principal {
            write_scope: Some(write.to_string()),
            read_scopes,
            share_scope: None,
        }
    }

    async fn rpc(body: &str) -> RpcResponse {
        handle_jsonrpc(body.as_bytes(), &StubBackend, &hp()).await
    }

    fn expect_json(resp: RpcResponse) -> Value {
        match resp {
            RpcResponse::Json(v) => v,
            RpcResponse::Accepted => panic!("expected JSON-RPC response, got 202 Accepted"),
        }
    }

    // ---------------- console data assembly ---------------------------------

    #[test]
    fn console_data_orders_ascending_and_builds_edges() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        // Two near-identical vectors (edge) + one orthogonal (no edge).
        let mut va = vec![0.0f32; 768];
        va[0] = 1.0;
        let mut vb = va.clone();
        vb[1] = 0.05; // cosine(va, vb) ~ 0.999
        let mut vc = vec![0.0f32; 768];
        vc[2] = 1.0;
        // Edges are drawn only WITHIN a bubble and bubbles come from tags, so
        // the pair that must produce an edge shares a tag. "t1" is on all
        // three, which is what puts them in one bubble at CONSOLE_TAG_MIN_DF.
        let a = store
            .create(H, "first", "insights", &["t1".into()], json!({}), Some(&va))
            .unwrap();
        let b = store
            .create(
                H,
                "second",
                "projects",
                &["t1".into()],
                json!({}),
                Some(&vb),
            )
            .unwrap();
        let c = store
            .create(H, "third", "insights", &["t1".into()], json!({}), Some(&vc))
            .unwrap();

        let data = console_data_value(&store, &h()).unwrap();
        let mems = data["memories"].as_array().unwrap();
        assert_eq!(mems.len(), 3);
        // created_at ASC (insertion order), unlike list()'s newest-first.
        let ids: Vec<&str> = mems.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, [a.id.as_str(), b.id.as_str(), c.id.as_str()]);
        // Rows created just now are flagged today.
        assert_eq!(mems[0]["today"], true);
        // Exactly one edge, between indexes 0 and 1, above the threshold.
        let edges = data["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 1, "expected one edge, got {edges:?}");
        assert_eq!(edges[0][0], 0);
        assert_eq!(edges[0][1], 1);
        assert!(edges[0][2].as_f64().unwrap() >= f64::from(CONSOLE_EDGE_MIN));
        let _ = c;
        assert!(data["date"].as_str().unwrap().len() == 10);
    }

    #[test]
    fn console_data_renders_every_memory_and_caps_only_bubble_members() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        // More memories than one bubble may draw, all in one tight topic so
        // they land in the same bubble and the drawing cap actually bites.
        let n = CONSOLE_LIMIT as usize + 5;
        let mut ids = Vec::with_capacity(n);
        for i in 0..n {
            let mut v = vec![0.0f32; 768];
            v[0] = 1.0;
            v[1] = 0.01 * (i % 3) as f32;
            ids.push(
                store
                    .create(H, &format!("m{i}"), "insights", &[], json!({}), Some(&v))
                    .unwrap()
                    .id,
            );
        }

        let data = console_data_value(&store, &h()).unwrap();
        let mems = data["memories"].as_array().unwrap();
        // Nothing is dropped from the payload: the cap is a drawing cap.
        assert_eq!(mems.len(), n);
        assert_eq!(mems[0]["id"], json!(ids[0]));
        assert_eq!(mems.last().unwrap()["id"], json!(ids[n - 1]));
        assert_eq!(data["total_memories"], json!(n));

        let clusters = data["clusters"].as_array().unwrap();
        let counted: u64 = clusters.iter().map(|c| c["count"].as_u64().unwrap()).sum();
        assert_eq!(
            counted, n as u64,
            "bubble counts must add up to every memory"
        );
        for c in clusters {
            let members = c["members"].as_array().unwrap();
            assert!(
                members.len() <= CONSOLE_LIMIT as usize,
                "a bubble drew {} members",
                members.len()
            );
            // The drawn slice is the NEWEST members of the bubble.
            if (members.len() as u64) < c["count"].as_u64().unwrap() {
                assert_eq!(members.last().unwrap(), &json!(n - 1));
            }
        }
    }

    #[test]
    fn cluster_label_compounds_when_no_tag_leads() {
        fn m(tags: &[&str]) -> crate::domain::Memory {
            crate::domain::Memory {
                id: String::new(),
                scope: H.to_string(),
                content: String::new(),
                category: "insights".into(),
                tags: tags.iter().map(std::string::ToString::to_string).collect(),
                metadata: json!({}),
                created_at: String::new(),
                updated_at: String::new(),
                archived: false,
            }
        }
        // A clear leader (4 vs 1) keeps its single-word name.
        let led = vec![
            m(&["alpha"]),
            m(&["alpha"]),
            m(&["alpha"]),
            m(&["alpha"]),
            m(&["beta"]),
        ];
        let mut used = LabelPool::default();
        let all: Vec<usize> = (0..led.len()).collect();
        assert_eq!(cluster_label(&led, &all, &mut used), "alpha");

        // A near-tie (4 vs 3) is a mixed bubble, and the name says so instead
        // of claiming the bubble is about the winner.
        let mixed = vec![
            m(&["alpha", "beta"]),
            m(&["alpha", "beta"]),
            m(&["alpha", "beta"]),
            m(&["alpha"]),
            m(&["gamma"]),
        ];
        let mut used = LabelPool::default();
        assert_eq!(cluster_label(&mixed, &all, &mut used), "alpha / beta");

        // The category is never the lead candidate: nearly every cluster in a
        // typical store shares one, so it would name them all the same.
        let mut used = LabelPool::default();
        assert_ne!(cluster_label(&mixed, &all, &mut used), "insights");
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "test fixture values are small and in range"
    )]
    #[test]
    fn console_clusters_cover_every_memory_once() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        // 120 memories over 40 directions: real structure, and enough leaders
        // that the merge pass has to run down to the bubble budget.
        let n = 120usize;
        for i in 0..n {
            let mut v = vec![0.0f32; 768];
            v[i % 40] = 1.0;
            v[(i * 7) % 768] += 0.3;
            store
                .create(
                    H,
                    &format!("m{i}"),
                    "insights",
                    &[format!("tag{}", i % 6)],
                    json!({}),
                    Some(&v),
                )
                .unwrap();
        }

        let data = console_data_value(&store, &h()).unwrap();
        let clusters = data["clusters"].as_array().unwrap();
        assert!(
            !clusters.is_empty(),
            "expected at least one bubble, got {}",
            clusters.len()
        );
        // Counts cover the whole store, and nothing is drawn twice.
        let counted: usize = clusters
            .iter()
            .map(|c| c["count"].as_u64().unwrap() as usize)
            .sum();
        assert_eq!(counted, n, "bubble counts must cover every memory once");
        let mut seen = vec![0u32; n];
        for c in clusters {
            assert!(!c["members"].as_array().unwrap().is_empty());
            assert!(!c["label"].as_str().unwrap().is_empty());
            for m in c["members"].as_array().unwrap() {
                seen[m.as_u64().unwrap() as usize] += 1;
            }
            // Per-category totals must agree with the bubble's own count, or
            // the page recomputes the wrong size when a filter is toggled.
            let stat = c["stat"].as_object().unwrap();
            let from_stat: u64 = stat.values().map(|v| v[0].as_u64().unwrap()).sum();
            assert_eq!(from_stat, c["count"].as_u64().unwrap());
        }
        assert!(
            seen.iter().all(|&c| c <= 1),
            "a memory is drawn in more than one bubble: {seen:?}"
        );
        let labels: std::collections::HashSet<&str> = clusters
            .iter()
            .map(|c| c["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels.len(), clusters.len());
    }

    #[test]
    fn console_clusters_keep_unembedded_memories_visible() {
        // Bubbles come from tags, so a memory with no embedding clusters with
        // whatever shares its tags.
        let store = Arc::new(Store::open(":memory:").unwrap());
        let mut v = vec![0.0f32; 768];
        v[0] = 1.0;
        store
            .create(
                H,
                "embedded",
                "insights",
                &["shared".into()],
                json!({}),
                Some(&v),
            )
            .unwrap();
        store
            .create(H, "bare", "insights", &["shared".into()], json!({}), None)
            .unwrap();

        let data = console_data_value(&store, &h()).unwrap();
        let clusters = data["clusters"].as_array().unwrap();
        let counted: u64 = clusters.iter().map(|c| c["count"].as_u64().unwrap()).sum();
        assert_eq!(counted, 2, "every memory belongs to exactly one bubble");
        assert_eq!(clusters.len(), 1, "a shared tag puts both in one bubble");
    }

    #[test]
    fn parents_stay_under_the_top_cap_and_keep_leaves_whole() {
        // Many unrelated subjects: far more leaves than the top level may
        // draw. The cap must hold, and every leaf must survive intact inside
        // exactly one parent, because a leaf is the partition the reader
        // trusts and a parent only decides what shares a first screen.
        let store = Arc::new(Store::open(":memory:").unwrap());
        for t in 0..60 {
            for i in 0..3 {
                store
                    .create(
                        H,
                        &format!("m{t}-{i}"),
                        "insights",
                        &[format!("subject{t}")],
                        json!({}),
                        None,
                    )
                    .unwrap();
            }
        }
        let data = console_data_value(&store, &h()).unwrap();
        let parents = data["parents"].as_array().unwrap();
        let clusters = data["clusters"].as_array().unwrap();
        assert_eq!(clusters.len(), 60, "one leaf per subject");
        assert!(
            parents.len() <= CONSOLE_TOP_MAX,
            "{} parents, cap is {CONSOLE_TOP_MAX}",
            parents.len()
        );
        let mut seen: Vec<u64> = Vec::new();
        for p in parents {
            for c in p["children"].as_array().unwrap() {
                let c = c.as_u64().unwrap();
                assert!(!seen.contains(&c), "leaf {c} is in two parents");
                seen.push(c);
            }
        }
        assert_eq!(
            seen.len(),
            clusters.len(),
            "every leaf has exactly one parent"
        );
        let total: u64 = parents.iter().map(|p| p["count"].as_u64().unwrap()).sum();
        assert_eq!(total, 180, "parent counts must add up to the store");
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "test fixture values are small and in range"
    )]
    #[test]
    fn a_parent_never_fuses_two_subjects_into_one_bubble() {
        // The standing constraint. Two unrelated subjects may share a PARENT
        // once the cap forces it, but they must still be two leaves, so the
        // separation is one click away and no memory is ever fused.
        let store = Arc::new(Store::open(":memory:").unwrap());
        for t in 0..40 {
            for i in 0..2 {
                store
                    .create(
                        H,
                        &format!("m{t}-{i}"),
                        "insights",
                        &[format!("subject{t}")],
                        json!({}),
                        None,
                    )
                    .unwrap();
            }
        }
        let data = console_data_value(&store, &h()).unwrap();
        for c in data["clusters"].as_array().unwrap() {
            let tags: Vec<String> = c["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| {
                    data["memories"][i.as_u64().unwrap() as usize]["tags"][0]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect();
            let first = &tags[0];
            assert!(
                tags.iter().all(|t| t == first),
                "leaf mixes subjects: {tags:?}"
            );
        }
    }

    #[test]
    fn a_bubble_draws_at_most_the_limit_but_reports_its_true_size() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        let n = CONSOLE_LIMIT as usize + 25;
        for i in 0..n {
            store
                .create(
                    H,
                    &format!("m{i}"),
                    "insights",
                    &["onetopic".into()],
                    json!({}),
                    None,
                )
                .unwrap();
        }
        let data = console_data_value(&store, &h()).unwrap();
        let c = &data["clusters"].as_array().unwrap()[0];
        assert_eq!(c["count"].as_u64().unwrap(), n as u64, "true size");
        assert_eq!(
            c["members"].as_array().unwrap().len(),
            CONSOLE_LIMIT as usize,
            "drawn slice"
        );
    }

    #[test]
    fn console_never_merges_topics_that_share_no_tag() {
        // The defect this clustering exists to remove: two unrelated subjects
        // ending up in one bubble because the merge had to reach a fixed count.
        let store = Arc::new(Store::open(":memory:").unwrap());
        for i in 0..6 {
            let subject = if i % 2 == 0 { "alpha" } else { "beta-project" };
            store
                .create(
                    H,
                    &format!("m{i}"),
                    "insights",
                    &[subject.into()],
                    json!({}),
                    None,
                )
                .unwrap();
        }
        let data = console_data_value(&store, &h()).unwrap();
        let clusters = data["clusters"].as_array().unwrap();
        assert_eq!(clusters.len(), 2, "got {clusters:?}");
        for c in clusters {
            assert_eq!(c["count"], json!(3));
        }
    }

    /// The straightforward leaf clustering, kept as the oracle the faster
    /// one must reproduce on small stores. O(n^3) through a universal tag, so
    /// only small fixtures may call it.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test oracle: cluster slots are live where read; sizes are f32 sums of whole members, non-negative and small"
    )]
    fn cluster_by_tags_reference(tag_lists: &[Vec<String>]) -> (Vec<Vec<usize>>, Vec<usize>) {
        #[derive(PartialEq)]
        struct Cand {
            s: f32,
            a: usize,
            b: usize,
            sa: u32,
            sb: u32,
        }
        // Max-heap of candidate merges. An entry is stale when either side has
        // changed size since it was pushed; stale entries are rescored, not
        // trusted, so the heap never merges on an out-of-date score.
        impl Eq for Cand {}
        impl Ord for Cand {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                self.s
                    .partial_cmp(&other.s)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }
        }
        impl PartialOrd for Cand {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        let n = tag_lists.len();
        let vecs = tag_vectors(tag_lists);

        let untagged: Vec<usize> = (0..n).filter(|&i| vecs[i].is_empty()).collect();
        let mut clusters: Vec<Option<TagCluster>> = Vec::new();
        let mut slot_of: Vec<usize> = Vec::new();
        for (i, v) in vecs.iter().enumerate() {
            if v.is_empty() {
                continue;
            }
            slot_of.push(i);
            clusters.push(Some(TagCluster {
                sum: v.clone(),
                size: 1.0,
                members: vec![i],
            }));
        }

        // Inverted index over tag -> clusters holding it, so a merge only ever
        // rescores the clusters that actually share a tag with the result.
        let mut inv: std::collections::HashMap<u32, Vec<usize>> = std::collections::HashMap::new();
        for (ci, c) in clusters.iter().enumerate() {
            for t in c.as_ref().unwrap().sum.keys() {
                inv.entry(*t).or_default().push(ci);
            }
        }

        let link = |a: &TagCluster, b: &TagCluster| -> f32 {
            let (small, big) = if a.sum.len() < b.sum.len() {
                (&a.sum, &b.sum)
            } else {
                (&b.sum, &a.sum)
            };
            let dot: f32 = small
                .iter()
                .map(|(t, x)| big.get(t).copied().unwrap_or(0.0) * x)
                .sum();
            dot / (a.size * b.size)
        };

        let candidates = |ci: usize,
                          clusters: &Vec<Option<TagCluster>>,
                          inv: &std::collections::HashMap<u32, Vec<usize>>|
         -> Vec<usize> {
            let mut out: Vec<usize> = Vec::new();
            if let Some(c) = &clusters[ci] {
                for t in c.sum.keys() {
                    if let Some(list) = inv.get(t) {
                        for &o in list {
                            if o != ci && clusters[o].is_some() && !out.contains(&o) {
                                out.push(o);
                            }
                        }
                    }
                }
            }
            out
        };

        let mut heap: std::collections::BinaryHeap<Cand> = std::collections::BinaryHeap::new();
        for ci in 0..clusters.len() {
            for o in candidates(ci, &clusters, &inv) {
                if o > ci {
                    let s = link(
                        clusters[ci].as_ref().unwrap(),
                        clusters[o].as_ref().unwrap(),
                    );
                    if s >= CONSOLE_TAG_FLOOR {
                        heap.push(Cand {
                            s,
                            a: ci,
                            b: o,
                            sa: 1,
                            sb: 1,
                        });
                    }
                }
            }
        }

        while let Some(top) = heap.pop() {
            if top.s < CONSOLE_TAG_FLOOR {
                break;
            }
            let (Some(ca), Some(cb)) = (&clusters[top.a], &clusters[top.b]) else {
                continue;
            };
            if ca.size as u32 != top.sa || cb.size as u32 != top.sb {
                let s = link(ca, cb);
                if s >= CONSOLE_TAG_FLOOR {
                    heap.push(Cand {
                        s,
                        a: top.a,
                        b: top.b,
                        sa: ca.size as u32,
                        sb: cb.size as u32,
                    });
                }
                continue;
            }
            let moved = clusters[top.b].take().unwrap();
            let keep = clusters[top.a].as_mut().unwrap();
            for (t, x) in moved.sum {
                *keep.sum.entry(t).or_insert(0.0) += x;
                let list = inv.entry(t).or_default();
                if !list.contains(&top.a) {
                    list.push(top.a);
                }
            }
            keep.size += moved.size;
            keep.members.extend(moved.members);
            for o in candidates(top.a, &clusters, &inv) {
                let s = link(
                    clusters[top.a].as_ref().unwrap(),
                    clusters[o].as_ref().unwrap(),
                );
                if s >= CONSOLE_TAG_FLOOR {
                    let (x, y) = if top.a < o { (top.a, o) } else { (o, top.a) };
                    heap.push(Cand {
                        s,
                        a: x,
                        b: y,
                        sa: clusters[x].as_ref().unwrap().size as u32,
                        sb: clusters[y].as_ref().unwrap().size as u32,
                    });
                }
            }
        }

        let mut groups: Vec<Vec<usize>> = clusters
            .into_iter()
            .flatten()
            .map(|mut c| {
                c.members.sort_unstable();
                c.members
            })
            .collect();
        groups.sort_by_key(|g| std::cmp::Reverse(g.len()));
        (groups, untagged)
    }

    /// The straightforward parent grouping, kept as the oracle (O(m^3)).
    #[allow(
        clippy::manual_div_ceil,
        reason = "kept as the old code was, so the oracle stays a faithful copy"
    )]
    fn group_leaves_reference(
        vecs: &[TagMap],
        groups: &[Vec<usize>],
        cap: usize,
    ) -> Vec<Vec<usize>> {
        let m = groups.len();
        if m <= cap {
            return (0..m).map(|i| vec![i]).collect();
        }
        // One cluster per leaf: the summed tag vector, the member count that turns
        // the dot product into an average linkage, and the leaves it holds.
        let mut sum: Vec<TagMap> = Vec::with_capacity(m);
        let mut size: Vec<f32> = Vec::with_capacity(m);
        let mut holds: Vec<Option<Vec<usize>>> = Vec::with_capacity(m);
        for (gi, g) in groups.iter().enumerate() {
            let mut v: TagMap = TagMap::default();
            for &i in g {
                for (t, x) in &vecs[i] {
                    *v.entry(*t).or_insert(0.0) += x;
                }
            }
            sum.push(v);
            size.push(g.len() as f32);
            holds.push(Some(vec![gi]));
        }

        let dot = |a: &TagMap, b: &TagMap| -> f32 {
            let (small, big) = if a.len() < b.len() { (a, b) } else { (b, a) };
            small
                .iter()
                .map(|(t, x)| big.get(t).copied().unwrap_or(0.0) * x)
                .sum()
        };

        let mut sim = vec![0.0f32; m * m];
        for a in 0..m {
            for b in (a + 1)..m {
                let s = dot(&sum[a], &sum[b]) / (size[a] * size[b]);
                sim[a * m + b] = s;
                sim[b * m + a] = s;
            }
        }

        // A cap on the top level alone is not enough. Best-first average linkage is
        // rich-get-richer: unconstrained, one parent absorbed 67 of the 212 leaves
        // and 704 memories, which reproduces the unreadable pack one level down.
        // Bounding the children spreads the merges instead, so BOTH levels stay
        // inside a screenful. Derived from the cap rather than fixed, so a small
        // store does not get an arbitrary limit: at 212 leaves and a cap of 24 this
        // is 18, leaving room for about twice the parents the cap asks for.
        let child_max = m.div_ceil(cap).max(2) * 2;
        let mut live = m;
        while live > cap {
            let mut best = (0.0f32, usize::MAX, usize::MAX);
            for a in 0..m {
                let Some(ha) = &holds[a] else { continue };
                for b in (a + 1)..m {
                    let Some(hb) = &holds[b] else { continue };
                    if ha.len() + hb.len() > child_max {
                        continue;
                    }
                    let s = sim[a * m + b];
                    if s > best.0 {
                        best = (s, a, b);
                    }
                }
            }
            // Nothing left that shares a tag and still has room: the tag graph runs
            // out well above the cap, so the fold below finishes the job.
            if best.1 == usize::MAX || best.0 <= 0.0 {
                break;
            }
            let (_, a, b) = best;
            let moved = holds[b].take().unwrap();
            let mb = std::mem::take(&mut sum[b]);
            for (t, x) in mb {
                *sum[a].entry(t).or_insert(0.0) += x;
            }
            size[a] += size[b];
            holds[a].as_mut().unwrap().extend(moved);
            live -= 1;
            for c in 0..m {
                if c == a || holds[c].is_none() {
                    continue;
                }
                let s = dot(&sum[a], &sum[c]) / (size[a] * size[c]);
                sim[a * m + c] = s;
                sim[c * m + a] = s;
            }
        }

        let mut parents: Vec<Vec<usize>> = holds.into_iter().flatten().collect();
        // Biggest first, by memories held rather than by leaf count: a parent of
        // three big topics leads over a parent of ten one-memory ones.
        let weight = |p: &Vec<usize>| -> usize { p.iter().map(|&g| groups[g].len()).sum() };
        parents.sort_by_key(|p| std::cmp::Reverse(weight(p)));
        if parents.len() > cap {
            let tail: Vec<usize> = parents.split_off(cap - 1).into_iter().flatten().collect();
            parents.push(tail);
        }
        parents
    }

    /// Seeded tag lists: optional universal tag, a few type tags, a project
    /// tag, and a tail of 0 to 3 rarer tags drawn from `tail` names.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test fixture values are small and in range"
    )]
    fn seeded_tag_lists(n: usize, seed: u64, universal: bool, tail: usize) -> Vec<Vec<String>> {
        let mut state = seed | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        (0..n)
            .map(|_| {
                let mut tags = Vec::new();
                if universal {
                    tags.push("claude-mem".to_string());
                }
                if next() < 0.7 {
                    tags.push(format!("Type {}", (next() * next() * 5.0) as usize));
                }
                if next() < 0.6 {
                    tags.push(format!("project-{}", (next() * 4.0) as usize));
                }
                for _ in 0..(next() * 4.0) as usize {
                    let t = format!("concept-{}", (next() * next() * tail as f64) as usize);
                    if !tags.contains(&t) {
                        tags.push(t);
                    }
                }
                tags
            })
            .collect()
    }

    /// Memories that would have to change leaf to turn `got` into `want`:
    /// each leaf of `got` keeps its biggest overlap with one leaf of `want`.
    fn moved_memories(got: &[Vec<usize>], want: &[Vec<usize>], n: usize) -> usize {
        let mut leaf_of = vec![usize::MAX; n];
        for (wi, g) in want.iter().enumerate() {
            for &i in g {
                leaf_of[i] = wi;
            }
        }
        let kept: usize = got
            .iter()
            .map(|g| {
                let mut count: std::collections::HashMap<usize, usize> =
                    std::collections::HashMap::default();
                for &i in g {
                    *count.entry(leaf_of[i]).or_default() += 1;
                }
                count.values().copied().max().unwrap_or(0)
            })
            .sum();
        got.iter().map(std::vec::Vec::len).sum::<usize>() - kept
    }

    #[test]
    fn console_clustering_matches_the_previous_pass_under_the_budget() {
        // Under the budget the fast pass runs the same average linkage as the
        // reference pass, so it gives the same leaves except where two merges
        // tie to within float rounding: its sums run in another order, and
        // the old pass itself gave two answers across runs on seed 4 (its
        // sums followed HashMap order). Observed: seeds 1, 2, 3 and 5 equal,
        // seed 4 moves 2 of 250 memories. Labels, parents and links are
        // computed from this ordered list.
        let cases = [
            (300, 1, true, 60),
            (300, 2, false, 60),
            (250, 3, true, 8),
            (250, 4, false, 400),
            (200, 5, false, 25),
        ];
        for (n, seed, universal, tail) in cases {
            let lists = seeded_tag_lists(n, seed, universal, tail);
            let want = cluster_by_tags_reference(&lists);
            assert!(
                want.0.iter().any(|g| g.len() > 1) && want.0.len() > 1,
                "seed {seed}: trivial fixture"
            );
            let got = cluster_by_tags(&lists);
            assert_eq!(got.1, want.1, "seed {seed}: untagged differ");
            let moved = moved_memories(&got.0, &want.0, n);
            assert!(
                moved * 100 <= n,
                "seed {seed}: {moved} of {n} memories changed leaf"
            );
            if seed != 4 {
                assert_eq!(
                    got.0, want.0,
                    "seed {seed}: leaves differ from the reference pass"
                );
            }
        }
    }

    #[test]
    fn parent_grouping_matches_the_previous_pass() {
        // Enough leaves that the cap and the per-parent room both bite.
        for (n, seed, universal, tail) in [
            (600, 11, true, 300),
            (600, 12, false, 500),
            (600, 13, false, 150),
        ] {
            let lists = seeded_tag_lists(n, seed, universal, tail);
            let vecs = tag_vectors(&lists);
            let (groups, _) = cluster_by_tags(&lists);
            assert!(
                groups.len() > CONSOLE_TOP_MAX,
                "seed {seed}: only {} leaves",
                groups.len()
            );
            for cap in [CONSOLE_TOP_MAX, 5] {
                assert_eq!(
                    group_leaves(&vecs, &groups, cap),
                    group_leaves_reference(&vecs, &groups, cap),
                    "seed {seed}, cap {cap}"
                );
            }
        }
    }

    #[test]
    fn over_the_budget_a_demoted_tag_no_longer_merges_on_its_own() {
        // Two memories sharing only the universal tag merge under the old
        // rule (smoothed idf keeps it non-zero). With the universal tag
        // demoted they stay apart, while a shared rarer tag still merges.
        let lists: Vec<Vec<String>> = vec![
            vec!["claude-mem".into(), "alpha".into()],
            vec!["claude-mem".into(), "alpha".into(), "x1".into()],
            vec!["claude-mem".into()],
            vec!["claude-mem".into()],
            vec!["claude-mem".into(), "beta".into()],
            vec!["claude-mem".into(), "beta".into()],
        ];
        let (groups, untagged) = cluster_by_tags_budget(&lists, 1);
        assert!(untagged.is_empty());
        let mut all: Vec<usize> = groups.iter().flatten().copied().collect();
        all.sort_unstable();
        assert_eq!(
            all,
            (0..6).collect::<Vec<_>>(),
            "every memory once: {groups:?}"
        );
        assert!(
            groups.contains(&vec![0, 1]),
            "shared rare tag still merges: {groups:?}"
        );
        assert!(
            groups.contains(&vec![2, 3]),
            "identical tag sets still merge: {groups:?}"
        );
        assert!(groups.contains(&vec![4, 5]), "got {groups:?}");
        // Under a big enough budget nothing is demoted: the old answer.
        assert_eq!(
            cluster_by_tags_budget(&lists, usize::MAX),
            cluster_by_tags_reference(&lists)
        );
    }

    /// Synthetic store shaped like a large imported scope: every row carries
    /// one universal tag, most carry one of a few type tags and a project
    /// tag, and a long Zipf tail adds 0 to 3 rare tags. Content is 200 to 2000
    /// characters. Embeddings share a common direction, like the real space.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test fixture values are small and in range"
    )]
    fn console_bench_store(path: &str, n: usize) -> Arc<Store> {
        let store = Arc::new(Store::open(path).unwrap());
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        // Zipf sample over 1..=k with exponent 1.1, by inverse CDF.
        let zipf = |k: usize| -> Vec<f64> {
            let w: Vec<f64> = (1..=k).map(|r| 1.0 / (r as f64).powf(1.1)).collect();
            let total: f64 = w.iter().sum();
            let mut acc = 0.0;
            w.iter()
                .map(|x| {
                    acc += x / total;
                    acc
                })
                .collect()
        };
        let pick = |cdf: &[f64], u: f64| cdf.partition_point(|&c| c < u).min(cdf.len() - 1);
        let types = [
            "cm-discovery",
            "cm-change",
            "cm-bugfix",
            "cm-feature",
            "cm-decision",
            "cm-refactor",
        ];
        let type_cdf = zipf(types.len());
        let proj_cdf = zipf(8);
        let tail_cdf = zipf(4000);
        let words = [
            "the", "server", "console", "build", "memory", "tag", "cluster", "rust", "sqlite",
            "page", "fixed", "measured", "desktop", "scope", "snapshot", "query",
        ];
        let common: Vec<f32> = (0..768).map(|_| next() as f32 * 2.0 - 1.0).collect();
        store.exec_raw("BEGIN").unwrap();
        for i in 0..n {
            let mut tags = vec!["claude-mem".to_string()];
            if next() < 0.9 {
                tags.push(types[pick(&type_cdf, next())].to_string());
            }
            if next() < 0.8 {
                tags.push(format!("project-{}", pick(&proj_cdf, next())));
            }
            for _ in 0..(next() * 4.0) as usize {
                let t = format!("concept-{}", pick(&tail_cdf, next()));
                if !tags.contains(&t) {
                    tags.push(t);
                }
            }
            let len = 200 + (next() * 1800.0) as usize;
            let mut content = format!("note {i}:");
            while content.len() < len {
                content.push(' ');
                content.push_str(words[(next() * words.len() as f64) as usize % words.len()]);
            }
            let v: Vec<f32> = common
                .iter()
                .map(|c| 1.25 * c + next() as f32 * 2.0 - 1.0)
                .collect();
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            let v: Vec<f32> = v.into_iter().map(|x| x / norm).collect();
            store
                .create(
                    H,
                    &content,
                    "insights",
                    &tags,
                    json!({"source": "bench"}),
                    Some(&v),
                )
                .unwrap();
        }
        store.exec_raw("COMMIT").unwrap();
        store
    }

    /// Console build time and payload size on a large skewed-tag scope.
    /// Ignored; run with `cargo test --release console_timing_42k --
    /// --ignored --nocapture` (`MEM0RI4N_BENCH_ROWS` overrides the 42000 rows;
    /// `MEM0RI4N_BENCH_WINDOW` builds only the newest that many, the over-cap
    /// path). Run one setting per process: `VmHWM` is a process peak.
    /// The bound is loose on purpose: it catches a return to super-linear
    /// clustering, not a few percent of drift.
    #[test]
    #[ignore = "benchmark: run by hand with --release -- --ignored"]
    fn console_timing_42k() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let n: usize = std::env::var("MEM0RI4N_BENCH_ROWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(42_000);
        let dir =
            std::env::temp_dir().join(format!("mem0ri4n-console-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bench.db");
        let _ = std::fs::remove_file(&path);
        let t = std::time::Instant::now();
        let store = console_bench_store(path.to_str().unwrap(), n);
        eprintln!("bench: inserted {n} rows in {:?}", t.elapsed());
        let window: u32 = std::env::var("MEM0RI4N_BENCH_WINDOW")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(u32::MAX);
        let hwm = || {
            std::fs::read_to_string("/proc/self/status")
                .unwrap_or_default()
                .lines()
                .find(|l| l.starts_with("VmHWM"))
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
                .unwrap_or_default()
        };
        eprintln!("bench: window {window}; after insert {}", hwm());
        for round in 0..2 {
            let t = std::time::Instant::now();
            let data = console_data_window(&store, &h(), window, 0).unwrap();
            let build = t.elapsed();
            // Before the list and select controls below, which load every row.
            eprintln!("bench: round {round}: after build {}", hwm());
            let t = std::time::Instant::now();
            let bytes = serde_json::to_vec(&data).unwrap().len();
            let ser = t.elapsed();
            let t = std::time::Instant::now();
            let listed = store
                .list(&h(), None, None, u32::MAX, 0, false)
                .unwrap()
                .len();
            let list = t.elapsed();
            let t = std::time::Instant::now();
            let embedded = store.all_embeddings(&h()).unwrap().len();
            let emb = t.elapsed();
            let t = std::time::Instant::now();
            let copy = data.clone();
            let clone = t.elapsed();
            drop(copy);
            let mut kids: Vec<usize> = data["parents"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["children"].as_array().unwrap().len())
                .collect();
            kids.sort_unstable();
            let content: usize = data["memories"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["content"].as_str().unwrap().len())
                .sum();
            let rss = std::fs::read_to_string("/proc/self/status")
                .unwrap_or_default()
                .lines()
                .filter(|l| l.starts_with("VmRSS") || l.starts_with("VmHWM"))
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!("bench: round {round}: serialize {ser:?}, clone {clone:?}; list {list:?} ({listed} rows), all_embeddings {emb:?} ({embedded}); content {content} bytes; children per parent {kids:?}; {rss}");
            // Control for the list cost: the same SELECT with and without
            // its ORDER BY, straight on the file.
            let conn = rusqlite::Connection::open(&path).unwrap();
            for order in ["", " ORDER BY created_at DESC, rowid DESC"] {
                let sql = format!(
                    "SELECT id, content, category, tags, metadata, created_at, updated_at, archived, scope FROM memories WHERE scope IN (?) AND archived = 0{order}"
                );
                let t = std::time::Instant::now();
                let mut stmt = conn.prepare(&sql).unwrap();
                let rows = stmt
                    .query_map([H], |r| r.get::<_, String>(1).map(|c| c.len()))
                    .unwrap()
                    .count();
                eprintln!(
                    "bench: round {round}: raw select{order:?}: {:?} ({rows} rows)",
                    t.elapsed()
                );
            }
            eprintln!(
                "bench: round {round}: build {build:?}, payload {bytes} bytes, {} leaves, {} parents, {} edges",
                data["clusters"].as_array().unwrap().len(),
                data["parents"].as_array().unwrap().len(),
                data["edges"].as_array().unwrap().len()
            );
            assert!(
                build < std::time::Duration::from_secs(10),
                "build took {build:?}"
            );
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_tags_dedupes_variants_of_one_tag() {
        let got = canonical_tags(&[
            "Claude Code".into(),
            "claude-code".into(),
            "Rust".into(),
            "  ".into(),
        ]);
        assert_eq!(got, vec!["claude-code".to_string(), "rust".to_string()]);
    }

    #[test]
    fn canonical_tag_folds_case_and_separators() {
        assert_eq!(canonical_tag("Claude Code"), "claude-code");
        assert_eq!(canonical_tag("Claude-Code"), "claude-code");
        assert_eq!(canonical_tag("claude_code"), "claude-code");
        assert_eq!(canonical_tag("  Claude   Code  "), "claude-code");
        assert_eq!(canonical_tag("SomeTool"), "sometool");
    }

    #[test]
    fn console_template_carries_data_placeholder() {
        assert!(CONSOLE_TEMPLATE.contains("__DATA__"));
        // The page fetches its levels; it never polls console/data.
        assert!(CONSOLE_TEMPLATE.contains("console/api/"));
        assert!(!CONSOLE_TEMPLATE.contains("console/data"));
    }

    #[test]
    fn memory_text_cannot_close_the_console_script_tag() {
        let data = json!({"memories": [
            {"content": "x</script><img src=x onerror=alert(1)>"},
            {"content": "<!--<script>"}
        ]});
        let page = render_console(&data);
        let inlined = page.split("const DATA = ").nth(1).unwrap();
        let json_text = inlined[..inlined.find(";\n").unwrap()].to_string();
        assert!(
            !json_text.contains('<'),
            "no markup can start inside the inlined data"
        );
        let script_end = inlined.find("</script>").unwrap();
        assert!(
            script_end > json_text.len(),
            "the first </script> is the template's own"
        );
        // The escaped form still parses back to the original text.
        let back: Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(back, data);
    }

    // ---------------- framing unit tests (no state, no stubs executed) -----

    #[tokio::test]
    async fn notification_without_id_returns_accepted() {
        let resp = rpc(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert!(matches!(resp, RpcResponse::Accepted));
        // Any method without an id is a notification, even unknown ones.
        let resp = rpc(r#"{"jsonrpc":"2.0","method":"no/such/method"}"#).await;
        assert!(matches!(resp, RpcResponse::Accepted));
    }

    #[tokio::test]
    async fn initialize_echoes_client_protocol_version() {
        let v = expect_json(
            rpc(r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#)
                .await,
        );
        assert_eq!(v["id"], 7);
        assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(v["result"]["serverInfo"]["name"], "mem0ri4n");
        assert!(v["result"]["capabilities"]["tools"].is_object());
    }

    #[tokio::test]
    async fn initialize_defaults_protocol_version_when_absent() {
        let v = expect_json(rpc(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).await);
        assert_eq!(v["result"]["protocolVersion"], DEFAULT_PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn tools_list_returns_exactly_four_tools() {
        let v = expect_json(rpc(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await);
        let tools = v["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), 4);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["memory", "search", "catalog", "stats"]);
        for tool in tools {
            assert!(!tool["description"].as_str().unwrap().is_empty());
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(tool["inputSchema"]["properties"].is_object());
        }
        // memory schema details agents rely on
        let memory = &tools[0];
        let op_enum = memory["inputSchema"]["properties"]["operation"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(
            op_enum,
            &[
                json!("create"),
                json!("get"),
                json!("list"),
                json!("update"),
                json!("delete"),
                json!("share")
            ]
        );
        assert!(memory["description"]
            .as_str()
            .unwrap()
            .contains("share requires id"));
        // The dedup contract agents rely on: a write
        // is never refused, the loser is archived and named.
        let desc = memory["description"].as_str().unwrap();
        assert!(desc.contains("superseded"));
        assert!(!desc.contains("duplicate_of"));
        assert_eq!(memory["inputSchema"]["required"], json!(["operation"]));
        // search requires query and category enum matches the vocabulary
        let search_tool = &tools[1];
        assert_eq!(search_tool["inputSchema"]["required"], json!(["query"]));
        let min_sim = &search_tool["inputSchema"]["properties"]["min_similarity"];
        assert_eq!(min_sim["type"], "number");
        assert_eq!(min_sim["minimum"], 0);
        assert_eq!(min_sim["maximum"], 1);
        let cat_enum = search_tool["inputSchema"]["properties"]["category"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(cat_enum.len(), domain::CATEGORIES.len());
    }

    #[tokio::test]
    async fn unknown_method_returns_method_not_found() {
        let v = expect_json(rpc(r#"{"jsonrpc":"2.0","id":"abc","method":"resources/list"}"#).await);
        assert_eq!(v["id"], "abc");
        assert_eq!(v["error"]["code"], -32601);
        assert!(v.get("result").is_none());
    }

    #[tokio::test]
    async fn parse_error_returns_32700_with_null_id() {
        let v = expect_json(rpc("{not valid json").await);
        assert_eq!(v["error"]["code"], -32700);
        assert_eq!(v["id"], Value::Null);
    }

    #[tokio::test]
    async fn batch_requests_are_rejected() {
        let v = expect_json(rpc(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#).await);
        assert_eq!(v["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn non_object_body_is_invalid_request() {
        let v = expect_json(rpc("42").await);
        assert_eq!(v["error"]["code"], -32600);
    }

    #[tokio::test]
    async fn missing_jsonrpc_version_is_invalid_request() {
        let v = expect_json(rpc(r#"{"id":1,"method":"ping"}"#).await);
        assert_eq!(v["error"]["code"], -32600);
        assert_eq!(v["id"], 1);
    }

    #[tokio::test]
    async fn ping_returns_empty_object() {
        let v = expect_json(rpc(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).await);
        assert_eq!(v["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_call_success_wraps_pretty_json_text_content() {
        let v = expect_json(
            rpc(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"echo","arguments":{"a":1}}}"#)
                .await,
        );
        let result = &v["result"];
        assert_eq!(result["isError"], false);
        assert_eq!(result["content"][0]["type"], "text");
        let text = result["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).expect("text is JSON");
        assert_eq!(parsed, json!({"echo": {"a": 1}}));
    }

    #[tokio::test]
    async fn tools_call_failure_is_tool_level_not_protocol_error() {
        let v = expect_json(
            rpc(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#)
                .await,
        );
        assert!(v.get("error").is_none(), "must not be a JSON-RPC error");
        assert_eq!(v["result"]["isError"], true);
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("nope"));
    }

    #[tokio::test]
    async fn tools_call_without_name_is_invalid_request() {
        let v = expect_json(
            rpc(r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"arguments":{}}}"#)
                .await,
        );
        assert_eq!(v["error"]["code"], -32600);
    }

    #[test]
    fn auth_resolves_only_a_known_key() {
        let map = test_keys();
        assert_eq!(
            resolve_principal(&map, Some("alice-key"))
                .unwrap()
                .write_scope
                .as_deref(),
            Some("alice")
        );
        assert!(resolve_principal(&map, None).is_none());
        assert!(resolve_principal(&map, Some("wrong")).is_none());
        assert!(resolve_principal(&map, Some("")).is_none());
        // No key map at all: nothing gets in, there is no open mode.
        assert!(resolve_principal(&KeyMap::default(), Some("alice-key")).is_none());
        assert!(resolve_principal(&KeyMap::default(), None).is_none());
    }

    #[tokio::test]
    async fn the_principal_reaches_tool_dispatch() {
        let p = principal("project-a", &[]);
        let v = expect_json(
            handle_jsonrpc(
                br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"whoami","arguments":{}}}"#,
                &StubBackend,
                &p,
            )
            .await,
        );
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap()["write"],
            "project-a"
        );
    }

    /// Keys used by the HTTP tests. Neutral names only.
    fn test_keys() -> KeyMap {
        use crate::auth::hash_key;
        KeyMap::parse(&format!(
            "{}:w=alice:r=alice,project-a;{}:w=project-a;{}:w=project-b;{}:w={H}",
            hash_key("alice-key"),
            hash_key("a-key"),
            hash_key("b-key"),
            hash_key("default-key"),
        ))
        .unwrap()
    }

    // ---------------- HTTP integration tests --------------------------------
    // Real AppState, offline embedding provider, server on 127.0.0.1:0.

    use crate::embedding::{EmbedKind, EmbeddingProvider, EMBEDDING_DIM};

    /// Deterministic offline provider so ignored tests never need Ollama.
    struct FixedProvider;

    #[async_trait]
    impl EmbeddingProvider for FixedProvider {
        async fn embed(&self, texts: &[String], _kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|_| {
                    let mut v = vec![0.0f32; EMBEDDING_DIM];
                    v[0] = 1.0;
                    v
                })
                .collect())
        }
    }

    fn integration_state(keys: KeyMap) -> AppState {
        AppState {
            store: Arc::new(Store::open(":memory:").expect("storage impl merged")),
            embedder: Arc::new(Embedder::new(Box::new(FixedProvider))),
            keys: Arc::new(keys),
            dedup_threshold: 0.90,
            link_threshold: 0.80,
            embedding_provider: "fixed-test".to_string(),
            embedding_model: "fixed-test-model".to_string(),
            console_building: Arc::default(),
            console_origins: Arc::default(),
            webhook: None,
        }
    }

    /// Axis vector in the server test module's dimension.
    fn axis(i: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; EMBEDDING_DIM];
        v[i] = 1.0;
        v
    }

    /// Unit vector `w` of the way from axis `a` toward axis `b`, so the cosine
    /// against `axis(a)` lands on a chosen value strictly between 0 and 1.
    fn blend(a: usize, b: usize, w: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; EMBEDDING_DIM];
        v[a] = 1.0 - w;
        v[b] = w;
        let norm = (v[a] * v[a] + v[b] * v[b]).sqrt();
        v[a] /= norm;
        v[b] /= norm;
        v
    }

    fn band_state(archive: f32, link: f32) -> AppState {
        let mut state = integration_state(test_keys());
        state.dedup_threshold = archive;
        state.link_threshold = link;
        state
    }

    #[tokio::test]
    async fn repo_rows_are_never_touched_by_write_bands_or_maintenance() {
        use crate::repo_index::test_support::{cfg, git_repo};
        let state = band_state(0.85, 0.80);
        let body = "the indexer writes sections of markdown into the store ".repeat(8);
        let dir = git_repo("bands", &[("notes.md", &format!("# Notes\n\n{body}\n"))]);
        // FixedProvider: every repo row and every memory gets axis(0), so a
        // repo row is a perfect duplicate of each memory if anything compared them.
        crate::repo_index::index_repo(&state.store, &state.embedder, &cfg(&dir, H, "fixture"))
            .await
            .unwrap();
        let before = state.store.repo_all().unwrap();
        assert_eq!(before.len(), 1, "one section, no file row (no description)");

        for _ in 0..3 {
            call_tool(
                &state,
                &hp(),
                "memory",
                json!({"operation": "create", "content": body.clone(), "category": "insights"}),
            )
            .await
            .unwrap();
        }
        // The bands acted on the memories (archive + link rows)...
        let band_links = state.store.all_link_ids().unwrap();
        assert!(
            !band_links.is_empty(),
            "the bands ran and linked/archived memories"
        );
        let mcfg = crate::maintenance::MaintenanceConfig {
            enabled: true,
            archive_threshold: 0.85,
            link_threshold: 0.80,
            slice_rows: 100,
            tick: std::time::Duration::from_secs(30),
            budget: std::time::Duration::from_secs(5),
            section_budget: std::time::Duration::from_secs(5),
            model: "fixed-test-model".to_string(),
        };
        for _ in 0..3 {
            crate::maintenance::run_slice(&state.store, &mcfg).unwrap();
        }

        // ...and neither they nor the worker (whose first slice resets the
        // links for the model stamp) ever touched a repo row.
        let mut links = band_links;
        links.extend(state.store.all_link_ids().unwrap());
        assert_eq!(state.store.repo_all().unwrap(), before, "repo rows changed");
        let repo_ids: Vec<String> = before.iter().map(|r| r.id.to_string()).collect();
        for (a, b) in &links {
            assert!(
                !repo_ids.contains(a) && !repo_ids.contains(b),
                "link {a}-{b} hits a repo row"
            );
        }
        let all = state.store.list(&h(), None, None, 100, 0, true).unwrap();
        assert_eq!(all.len(), 3, "repo rows are not memories");
        assert_eq!(
            all.iter().filter(|m| m.archived).count(),
            2,
            "the bands archived the older twins"
        );
    }

    #[tokio::test]
    async fn search_source_repo_returns_path_and_line_and_memory_default_is_unchanged() {
        use crate::repo_index::test_support::{cfg, git_in, git_repo, write};
        let tmp =
            std::env::temp_dir().join(format!("mem0ri4n-repo-search-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = tmp.join("mem0ri4n.db");
        let mut state = integration_state(test_keys());
        state.store = Arc::new(Store::open(db.to_str().unwrap()).unwrap());
        // The indexer is another process in production: a second Store on the same file.
        let indexer = Store::open(db.to_str().unwrap()).unwrap();

        call_tool(&state, &hp(), "memory", json!({"operation": "create", "content": "a memory about gardens", "category": "insights"}))
            .await
            .unwrap();
        let mem_before = call_tool(&state, &hp(), "search", json!({"query": "gardens"}))
            .await
            .unwrap();
        let empty = call_tool(
            &state,
            &hp(),
            "search",
            json!({"query": "zebra", "source": "repo"}),
        )
        .await
        .unwrap();
        assert_eq!(empty["count"], 0);

        let intro = "this guide explains the whole setup in plain words ".repeat(8);
        let install = "install the zebra package and then configure zebra paths ".repeat(8);
        let dir = git_repo(
            "search",
            &[(
                "docs/guide.md",
                &format!("# Guide\n\n{intro}\n\n## Install\n\n{install}\n"),
            )],
        );
        crate::repo_index::index_repo(&indexer, &state.embedder, &cfg(&dir, H, "fixture"))
            .await
            .unwrap();

        let out = call_tool(
            &state,
            &hp(),
            "search",
            json!({"query": "zebra", "source": "repo"}),
        )
        .await
        .unwrap();
        let top = &out["results"][0];
        assert_eq!(top["path"], "docs/guide.md", "{out}");
        assert_eq!(top["start_line"], 5);
        assert_eq!(top["heading_path"], "Guide > Install");
        assert_eq!(top["kind"], "section");
        assert_eq!(top["repo"], "fixture");
        assert!(top["end_line"].as_u64().unwrap() >= 7);
        assert!(top["snippet"]
            .as_str()
            .unwrap()
            .starts_with("install the zebra"));
        assert!(
            top["snippet"].as_str().unwrap().chars().count() <= crate::repo_index::SNIPPET_CHARS
        );
        for k in ["score", "semantic_score", "keyword_score"] {
            assert!(top[k].is_number(), "{k} missing");
        }

        // A later indexer run is seen without restarting the server.
        write(
            &dir,
            "docs/new.md",
            &format!(
                "# New\n\n{}\n",
                "okapi habitat notes and okapi diet ".repeat(10)
            ),
        );
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "add"]);
        crate::repo_index::index_repo(&indexer, &state.embedder, &cfg(&dir, H, "fixture"))
            .await
            .unwrap();
        let out = call_tool(
            &state,
            &hp(),
            "search",
            json!({"query": "okapi", "source": "repo"}),
        )
        .await
        .unwrap();
        assert_eq!(out["results"][0]["path"], "docs/new.md", "{out}");

        // Default source: byte-for-byte the memory-only search.
        let mem_after = call_tool(&state, &hp(), "search", json!({"query": "gardens"}))
            .await
            .unwrap();
        let explicit = call_tool(
            &state,
            &hp(),
            "search",
            json!({"query": "gardens", "source": "memory"}),
        )
        .await
        .unwrap();
        let strip = |mut v: Value| {
            for r in v["results"].as_array_mut().unwrap() {
                r["memory"].as_object_mut().unwrap().remove("updated_at");
            }
            v
        };
        assert_eq!(strip(mem_after.clone()), strip(mem_before.clone()));
        assert_eq!(strip(explicit), strip(mem_after.clone()));
        assert!(mem_after["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("type").is_none() && r.get("path").is_none()));

        // all: both kinds, tagged.
        let out = call_tool(
            &state,
            &hp(),
            "search",
            json!({"query": "gardens zebra", "source": "all"}),
        )
        .await
        .unwrap();
        let types: Vec<&str> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["type"].as_str().unwrap())
            .collect();
        assert!(
            types.contains(&"memory") && types.contains(&"repo"),
            "{out}"
        );
        let err = call_tool(
            &state,
            &hp(),
            "search",
            json!({"query": "x", "source": "web"}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("memory|repo|all"));
    }

    /// A state with one zebra memory and one zebra repo section in each of
    /// `H`, `work` and `secret`, and the key `w=H r=H,work`.
    async fn three_scope_state() -> (AppState, Principal) {
        use crate::repo_index::test_support::{cfg, git_repo};
        let state = integration_state(test_keys());
        for scope in [H, "work", "secret"] {
            state
                .store
                .create(
                    scope,
                    &format!("zebra memory in {scope}"),
                    "insights",
                    &[],
                    json!({}),
                    None,
                )
                .unwrap();
            let body = format!("zebra notes for the {scope} scope ").repeat(10);
            let dir = git_repo(scope, &[("docs/zebra.md", &format!("# Zebra\n\n{body}\n"))]);
            crate::repo_index::index_repo(
                &state.store,
                &state.embedder,
                &cfg(&dir, scope, &format!("repo-{scope}")),
            )
            .await
            .unwrap();
        }
        (state, principal(H, &[H, "work"]))
    }

    /// The scopes the results of a search came from: memories carry `scope`,
    /// repo hits carry the repo name `repo-<scope>`.
    fn result_scopes(out: &Value) -> Vec<String> {
        let mut s: Vec<String> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| match r.get("memory") {
                Some(m) => format!("memory:{}", m["scope"].as_str().unwrap()),
                None => format!(
                    "repo:{}",
                    r["repo"].as_str().unwrap().trim_start_matches("repo-")
                ),
            })
            .collect();
        s.sort();
        s.dedup();
        s
    }

    /// One scope holds sections of two repos, as `index-repos`
    /// writes them; `source: "all"` returns hits of both, each naming its
    /// repo and scope.
    #[tokio::test]
    async fn one_scope_two_repos_search_all_returns_both() {
        use crate::repo_index::test_support::{cfg, git_repo};
        let state = integration_state(test_keys());
        let body = "okapi field notes and okapi habitat ".repeat(10);
        for name in ["handbook", "notes"] {
            let dir = git_repo(
                name,
                &[("docs/okapi.md", &format!("# Okapi {name}\n\n{body}\n"))],
            );
            crate::repo_index::index_repo(&state.store, &state.embedder, &cfg(&dir, H, name))
                .await
                .unwrap();
        }
        let out = call_tool(
            &state,
            &principal(H, &[H]),
            "search",
            json!({"query": "okapi habitat", "source": "all", "limit": 50}),
        )
        .await
        .unwrap();
        let mut seen: Vec<String> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["type"] == "repo")
            .map(|r| {
                format!(
                    "{}/{}:{}",
                    r["scope"].as_str().unwrap(),
                    r["repo"].as_str().unwrap(),
                    r["path"].as_str().unwrap()
                )
            })
            .collect();
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen,
            [
                format!("{H}/handbook:docs/okapi.md"),
                format!("{H}/notes:docs/okapi.md")
            ],
            "{out}"
        );
    }

    #[tokio::test]
    async fn catalog_lists_indexed_files_with_filters_paging_and_scope_grants() {
        use crate::storage::{FileMeta, LeaseOp, RepoRow};
        let state = integration_state(test_keys());
        let st = &state.store;
        let row = RepoRow {
            section_key: "Doc".to_string(),
            heading_path: "Doc".to_string(),
            kind: "section".to_string(),
            start_line: 1,
            end_line: 3,
            content: "some text".to_string(),
            content_hash: "h".to_string(),
            embedding: Some(axis(0)),
            model: "fixed-test-model".to_string(),
        };
        let guide = FileMeta {
            description: "How to set up the example".into(),
            tags: vec!["Alpha".into(), "setup".into()],
            doc_type: "Guide".into(),
            updated: "2026-01-02".into(),
            status: String::new(),
        };
        let stale = FileMeta {
            status: "stale".into(),
            ..guide.clone()
        };
        let files: [(&str, &str, &str, FileMeta); 6] = [
            ("alice", "notes", "docs/a_b.md", guide.clone()),
            ("alice", "notes", "docs/old.md", stale),
            ("alice", "notes", "readme.md", FileMeta::default()),
            ("alice", "other", "x.md", FileMeta::default()),
            ("work", "notes", "w.md", guide.clone()),
            ("secret", "notes", "s.md", guide),
        ];
        for (scope, repo, path, meta) in &files {
            st.repo_lease(scope, repo, "t", LeaseOp::Acquire).unwrap();
            st.repo_write_file_meta(
                scope,
                repo,
                "t",
                path,
                std::slice::from_ref(&row),
                Some(meta),
            )
            .unwrap();
        }
        let p = principal("alice", &["work"]);
        let cat = |args: Value| {
            let state = &state;
            let p = &p;
            async move { call_tool(state, p, "catalog", args).await }
        };
        let paths = |v: &Value| -> Vec<String> {
            v["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| format!("{}/{}:{}", f["scope"], f["repo"], f["path"]).replace('"', ""))
                .collect()
        };

        // Default: the key's own scope, stale files left out, repo then path order.
        let v = cat(json!({})).await.unwrap();
        assert_eq!(
            paths(&v),
            [
                "alice/notes:docs/a_b.md",
                "alice/notes:readme.md",
                "alice/other:x.md"
            ],
            "{v}"
        );
        assert_eq!(
            (v["count"].clone(), v["total"].clone()),
            (json!(3), json!(3))
        );
        assert!(v.get("next_offset").is_none());
        assert_eq!(
            v["files"][0],
            json!({"scope": "alice", "repo": "notes", "path": "docs/a_b.md",
                   "description": "How to set up the example", "tags": ["alpha", "setup"],
                   "type": "Guide", "updated": "2026-01-02"})
        );
        assert_eq!(
            v["files"][1],
            json!({"scope": "alice", "repo": "notes", "path": "readme.md"}),
            "empty frontmatter fields are left out"
        );

        // Each filter, and that path_prefix is literal (no LIKE wildcards).
        let only = |v: &Value| paths(v);
        assert_eq!(
            only(&cat(json!({"repo": "other"})).await.unwrap()),
            ["alice/other:x.md"]
        );
        assert_eq!(
            only(&cat(json!({"path_prefix": "docs/a_"})).await.unwrap()),
            ["alice/notes:docs/a_b.md"]
        );
        assert!(only(&cat(json!({"path_prefix": "docs/%"})).await.unwrap()).is_empty());
        assert_eq!(
            only(&cat(json!({"tag": "ALPHA"})).await.unwrap()),
            ["alice/notes:docs/a_b.md"]
        );
        assert_eq!(
            only(&cat(json!({"type": "guide"})).await.unwrap()),
            ["alice/notes:docs/a_b.md"]
        );
        assert!(only(&cat(json!({"repo": "notes", "type": "note"})).await.unwrap()).is_empty());

        let v = cat(json!({"limit": 2})).await.unwrap();
        assert_eq!(
            (v["count"].clone(), v["total"].clone()),
            (json!(2), json!(3))
        );
        assert_eq!(v["next_offset"], 2);
        let v = cat(json!({"limit": 2, "offset": 2})).await.unwrap();
        assert_eq!(paths(&v), ["alice/other:x.md"]);
        assert!(v.get("next_offset").is_none());
        for bad in [json!(0), json!(201), json!(-1)] {
            assert!(cat(json!({"limit": bad})).await.is_err());
        }

        // Scopes: a granted one is read; an ungranted one falls back to the
        // write scope, so the secret file never shows.
        assert_eq!(
            paths(&cat(json!({"scopes": ["work"]})).await.unwrap()),
            ["work/notes:w.md"]
        );
        let v = cat(json!({"scopes": ["secret"]})).await.unwrap();
        assert_eq!(v["total"], 3);
        assert!(!v.to_string().contains("s.md"), "{v}");
    }

    #[tokio::test]
    async fn search_scopes_arg_reads_granted_scopes_only() {
        let (state, p) = three_scope_state().await;
        let q = |extra: Value| {
            let mut a = json!({"query": "zebra", "source": "all", "limit": 50});
            if let Value::Object(m) = extra {
                a.as_object_mut().unwrap().extend(m);
            }
            a
        };

        // A granted extra scope: both halves of "all" read it.
        let out = call_tool(&state, &p, "search", q(json!({"scopes": ["work"]})))
            .await
            .unwrap();
        assert_eq!(result_scopes(&out), ["memory:work", "repo:work"], "{out}");
        let out = call_tool(&state, &p, "search", q(json!({"scopes": [H, "work"]})))
            .await
            .unwrap();
        assert_eq!(
            result_scopes(&out),
            [
                format!("memory:{H}"),
                "memory:work".into(),
                format!("repo:{H}"),
                "repo:work".into()
            ],
            "{out}"
        );
        let mem = call_tool(
            &state,
            &p,
            "search",
            json!({"query": "zebra", "scopes": ["work"]}),
        )
        .await
        .unwrap();
        assert_eq!(result_scopes(&mem), ["memory:work"], "{mem}");
        let repo = call_tool(
            &state,
            &p,
            "search",
            json!({"query": "zebra", "source": "repo", "scopes": ["work"]}),
        )
        .await
        .unwrap();
        assert_eq!(result_scopes(&repo), ["repo:work"], "{repo}");

        // No scopes: the write scope only.
        let home = [format!("memory:{H}"), format!("repo:{H}")];
        let out = call_tool(&state, &p, "search", q(json!({}))).await.unwrap();
        assert_eq!(result_scopes(&out), home, "{out}");

        // Ungranted names are dropped; nothing left falls back to the write scope.
        let out = call_tool(&state, &p, "search", q(json!({"scopes": ["secret"]})))
            .await
            .unwrap();
        assert_eq!(result_scopes(&out), home, "{out}");
        let out = call_tool(&state, &p, "search", q(json!({"scopes": []})))
            .await
            .unwrap();
        assert_eq!(result_scopes(&out), home, "{out}");

        // Bad shapes are refused, not ignored.
        for bad in [json!("work"), json!([1]), json!({"a": "work"})] {
            let err = call_tool(&state, &p, "search", q(json!({"scopes": bad})))
                .await
                .unwrap_err();
            assert!(
                err.contains("'scopes' must be an array of strings"),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn memory_and_stats_scopes_arg_read_selected_scopes() {
        let (state, p) = three_scope_state().await;
        state
            .store
            .create("work", "second work row", "projects", &[], json!({}), None)
            .unwrap();
        let scopes_of = |v: &Value| {
            let mut s: Vec<String> = v["memories"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["scope"].as_str().unwrap().to_string())
                .collect();
            s.sort();
            s
        };

        let list = call_tool(
            &state,
            &p,
            "memory",
            json!({"operation": "list", "scopes": ["work"]}),
        )
        .await
        .unwrap();
        assert_eq!(scopes_of(&list), ["work", "work"], "{list}");
        let list = call_tool(&state, &p, "memory", json!({"operation": "list"}))
            .await
            .unwrap();
        assert_eq!(scopes_of(&list), [H], "{list}");
        let list = call_tool(
            &state,
            &p,
            "memory",
            json!({"operation": "list", "scopes": ["secret"]}),
        )
        .await
        .unwrap();
        assert_eq!(scopes_of(&list), [H], "{list}");

        // get by id reaches a granted scope only when it is selected.
        let work_id = state
            .store
            .list(&["work".to_string()], None, None, 1, 0, false)
            .unwrap()[0]
            .id
            .clone();
        call_tool(
            &state,
            &p,
            "memory",
            json!({"operation": "get", "id": work_id}),
        )
        .await
        .unwrap_err();
        let got = call_tool(
            &state,
            &p,
            "memory",
            json!({"operation": "get", "id": work_id, "scopes": ["work"]}),
        )
        .await
        .unwrap();
        assert_eq!(got["scope"], "work");
        let secret_id = state
            .store
            .list(&["secret".to_string()], None, None, 1, 0, false)
            .unwrap()[0]
            .id
            .clone();
        call_tool(
            &state,
            &p,
            "memory",
            json!({"operation": "get", "id": secret_id, "scopes": ["secret"]}),
        )
        .await
        .unwrap_err();

        // Writes stay on the write scope whatever scopes says.
        let made = call_tool(&state, &p, "memory", json!({"operation": "create", "content": "new", "category": "insights", "scopes": ["work"]})).await.unwrap();
        assert_eq!(made["scope"], H);

        // stats counts the selected scopes.
        let s = call_tool(&state, &p, "stats", json!({})).await.unwrap();
        assert_eq!(s["total_memories"], 2, "{s}");
        let s = call_tool(&state, &p, "stats", json!({"scopes": ["work"]}))
            .await
            .unwrap();
        assert_eq!(s["total_memories"], 2, "{s}");
        let s = call_tool(
            &state,
            &p,
            "stats",
            json!({"scopes": [H, "work", "secret"]}),
        )
        .await
        .unwrap();
        assert_eq!(s["total_memories"], 4, "{s}");
        assert_eq!(s["scopes"], json!([H, "work"]), "{s}");
        let err = call_tool(&state, &p, "stats", json!({"scopes": "work"}))
            .await
            .unwrap_err();
        assert!(
            err.contains("'scopes' must be an array of strings"),
            "{err}"
        );
    }

    #[test]
    fn a_write_supersedes_the_older_row_instead_of_being_refused() {
        let state = band_state(0.85, 0.80);
        let old = state
            .store
            .create(
                H,
                "the db path is X",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();
        let new = state
            .store
            .create(
                H,
                "the db path is Y",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();

        let out = apply_write_bands(&state, H, &new.id, &axis(0)).unwrap();
        assert_eq!(out.superseded, vec![old.id.clone()]);
        assert!(out.linked.is_empty());

        // The loser is archived and recoverable, the winner untouched.
        let loser = state.store.get(&h(), &old.id).unwrap().unwrap();
        assert!(loser.archived);
        assert_eq!(loser.content, "the db path is X");
        assert_eq!(loser.metadata["superseded_by"], json!(new.id));
        assert!(loser.metadata["superseded_similarity"].as_f64().unwrap() > 0.99);
        assert!(!state.store.get(&h(), &new.id).unwrap().unwrap().archived);

        // The decision is on the link table too, marked archived not open.
        let links = state.store.links(&h(), Some("archived"), 10).unwrap();
        assert_eq!(links.len(), 1);
        assert!((links[0].similarity - 1.0).abs() < 1e-5);
    }

    #[test]
    fn the_archive_guard_keeps_an_older_row_with_details_the_write_lacks() {
        let state = band_state(0.85, 0.80);
        let old = state
            .store
            .create(
                H,
                "the db lives at /data/mem0ri4n.db",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();
        let new = state
            .store
            .create(
                H,
                "the db lives on the server",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();

        let out = apply_write_bands(&state, H, &new.id, &axis(0)).unwrap();
        assert!(out.superseded.is_empty());
        assert_eq!(out.linked, vec![old.id.clone()]);
        assert!(!state.store.get(&h(), &old.id).unwrap().unwrap().archived);
        assert_eq!(state.store.links(&h(), Some("open"), 10).unwrap().len(), 1);

        // A later write that carries the detail supersedes it after all.
        let full = state
            .store
            .create(
                H,
                "the db lives on the server at /data/mem0ri4n.db",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();
        let out = apply_write_bands(&state, H, &full.id, &axis(0)).unwrap();
        assert!(out.superseded.contains(&old.id));
    }

    #[test]
    fn the_middle_band_records_a_link_and_archives_nothing() {
        let state = band_state(0.85, 0.80);
        let other = state
            .store
            .create(
                H,
                "neighbour",
                "insights",
                &[],
                json!({}),
                Some(&blend(0, 1, 0.411)),
            )
            .unwrap();
        let me = state
            .store
            .create(H, "writer", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();

        let out = apply_write_bands(&state, H, &me.id, &axis(0)).unwrap();
        assert!(out.superseded.is_empty());
        assert_eq!(out.linked, vec![other.id.clone()]);
        assert!(!state.store.get(&h(), &other.id).unwrap().unwrap().archived);

        let open = state.store.links(&h(), Some("open"), 10).unwrap();
        assert_eq!(open.len(), 1);
        let sim = open[0].similarity;
        assert!(
            (0.80..0.85).contains(&sim),
            "similarity {sim} in the link band"
        );
    }

    #[test]
    fn a_distant_row_is_neither_linked_nor_archived() {
        let state = band_state(0.85, 0.80);
        state
            .store
            .create(H, "unrelated", "insights", &[], json!({}), Some(&axis(7)))
            .unwrap();
        let me = state
            .store
            .create(H, "writer", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();

        let out = apply_write_bands(&state, H, &me.id, &axis(0)).unwrap();
        assert!(out.superseded.is_empty());
        assert!(out.linked.is_empty());
        assert!(out.top_similarity.is_none());
        assert!(state
            .store
            .links(&h(), Some("open"), 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn threshold_zero_disables_the_bands_completely() {
        let state = band_state(0.0, 0.80);
        let old = state
            .store
            .create(H, "twin", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();
        let me = state
            .store
            .create(H, "twin", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();

        let out = apply_write_bands(&state, H, &me.id, &axis(0)).unwrap();
        assert!(out.superseded.is_empty());
        assert!(out.linked.is_empty());
        assert!(!state.store.get(&h(), &old.id).unwrap().unwrap().archived);
        assert!(state
            .store
            .links(&h(), Some("open"), 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn one_write_collapses_a_whole_cluster() {
        let state = band_state(0.85, 0.80);
        let a = state
            .store
            .create(H, "first", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();
        let b = state
            .store
            .create(H, "second", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();
        let me = state
            .store
            .create(H, "third", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();

        let out = apply_write_bands(&state, H, &me.id, &axis(0)).unwrap();
        assert_eq!(out.superseded.len(), 2);
        for id in [&a.id, &b.id] {
            assert!(state.store.get(&h(), id).unwrap().unwrap().archived);
            assert_eq!(
                state.store.get(&h(), id).unwrap().unwrap().metadata["superseded_by"],
                json!(me.id)
            );
        }
        assert!(!state.store.get(&h(), &me.id).unwrap().unwrap().archived);
    }

    #[tokio::test]
    async fn update_with_content_runs_the_bands_and_the_edited_row_wins() {
        // Without the bands on update, an edit could mint a near-twin that
        // no gate ever inspected. The FixedProvider embeds everything to
        // axis(0), so changing content is what pulls this row into the other's
        // band.
        let state = band_state(0.85, 0.80);
        let victim = state
            .store
            .create(H, "older twin", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();
        let editable = state
            .store
            .create(H, "far away", "insights", &[], json!({}), Some(&axis(9)))
            .unwrap();

        let out = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "update", "id": editable.id, "content": "now a twin"}),
        )
        .await
        .expect("update succeeds");

        assert_eq!(out["superseded"], json!([victim.id]));
        // The row the caller just edited survives; the older one loses.
        assert!(
            !state
                .store
                .get(&h(), &editable.id)
                .unwrap()
                .unwrap()
                .archived
        );
        let loser = state.store.get(&h(), &victim.id).unwrap().unwrap();
        assert!(loser.archived);
        assert_eq!(loser.metadata["superseded_by"], json!(editable.id));
    }

    #[tokio::test]
    async fn a_metadata_only_update_does_not_re_judge_anything() {
        // No content change means no re-embed, and no re-embed must mean no
        // band run: a tag edit is not a new claim about the world.
        let state = band_state(0.85, 0.80);
        let twin = state
            .store
            .create(H, "twin", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();
        let other = state
            .store
            .create(H, "twin", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();

        let out = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "update", "id": other.id, "tags": ["retagged"]}),
        )
        .await
        .expect("update succeeds");

        assert!(out.get("superseded").is_none());
        assert!(!state.store.get(&h(), &twin.id).unwrap().unwrap().archived);
    }

    #[tokio::test]
    async fn create_stores_the_new_row_and_names_what_it_superseded() {
        let state = band_state(0.85, 0.80);
        let old = state
            .store
            .create(H, "stale", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();

        let out = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "create", "content": "corrected", "category": "insights"}),
        )
        .await
        .expect("create succeeds");

        // The write was NOT refused: there is a real new id in the response.
        let new_id = out["id"].as_str().expect("a stored memory").to_string();
        assert_ne!(new_id, old.id);
        assert_eq!(out["superseded"], json!([old.id]));
        assert!(out.get("duplicate_of").is_none());
        assert!(state.store.get(&h(), &old.id).unwrap().unwrap().archived);
    }

    #[tokio::test]
    async fn search_and_get_count_as_use_but_list_does_not() {
        let state = band_state(0.0, 0.0); // bands off: this is about the usage signal only
        let m = state
            .store
            .create(
                H,
                "the usage signal",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();

        call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "list", "limit": 10}),
        )
        .await
        .unwrap();
        assert_eq!(
            state.store.usage(H, &m.id).unwrap().unwrap().1,
            0,
            "a bulk listing is a browse, not a use"
        );

        call_tool(&state, &hp(), "search", json!({"query": "usage signal"}))
            .await
            .unwrap();
        assert_eq!(state.store.usage(H, &m.id).unwrap().unwrap().1, 1);

        call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "get", "id": m.id}),
        )
        .await
        .unwrap();
        assert_eq!(state.store.usage(H, &m.id).unwrap().unwrap().1, 2);

        // And none of it moved updated_at.
        assert_eq!(
            state.store.get(&h(), &m.id).unwrap().unwrap().updated_at,
            m.updated_at
        );
    }

    #[tokio::test]
    async fn a_failed_band_pass_queues_the_row_and_still_reports_the_write() {
        // The row is stored BEFORE the bands run, so a band error must not
        // tell the caller the write failed.
        let state = band_state(0.85, 0.80);
        state
            .store
            .create(
                H,
                "neighbour",
                "insights",
                &[],
                json!({}),
                Some(&blend(0, 1, 0.411)),
            )
            .unwrap();
        // Break the band pass without breaking the write.
        state.store.exec_raw("DROP TABLE memory_links").unwrap();

        let out = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "create", "content": "fresh", "category": "insights"}),
        )
        .await
        .expect("the write itself succeeds");

        let id = out["id"].as_str().expect("a stored memory").to_string();
        // No band fields, because the bands did not run.
        assert!(out.get("linked").is_none());
        assert!(out.get("superseded").is_none());
        // The row exists and is parked for the worker to re-judge.
        assert!(state.store.get(&h(), &id).unwrap().is_some());
        assert_eq!(state.store.dirty_count().unwrap(), 1);
        assert_eq!(state.store.dirty_batch(10).unwrap(), vec![id]);
    }

    async fn spawn_server(state: AppState) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn http_root_redirects_to_the_console() {
        let base = spawn_server(integration_state(test_keys())).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(resp.status(), 303);
        assert_eq!(resp.headers()["location"], "/console");
    }

    // Both console routes stream the shared cached payload plus this
    // request's `scopes` and `window`; the result is still one JSON object,
    // and memory text cannot end the page's script tag.
    #[tokio::test]
    async fn http_console_routes_stream_one_json_object() {
        let state = integration_state(test_keys());
        state
            .store
            .create(
                "alice",
                "x</script><img src=x onerror=alert(1)>",
                "insights",
                &["w".into()],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("{base}/console/data"))
            .header("x-api-key", "alice-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["content-type"], "application/json");
        let text = resp.text().await.unwrap();
        assert!(!text.contains('<'), "every < is escaped");
        let data: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            data["memories"][0]["content"],
            "x</script><img src=x onerror=alert(1)>"
        );
        assert_eq!(data["scopes"]["write"], "alice");
        assert_eq!(data["window"]["shown"], 1);
        assert!(
            data["scopes"].get("counts").is_none(),
            "counts are for the page only"
        );

        let resp = client
            .get(format!("{base}/console"))
            .header("x-api-key", "alice-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        let page = resp.text().await.unwrap();
        let inlined = page.split("const DATA = ").nth(1).unwrap();
        let json_text = &inlined[..inlined.find(";\n").unwrap()];
        let data: Value = serde_json::from_str(json_text).unwrap();
        // The page inlines the scope picker and the stats only; the
        // memories come from /console/api/*.
        assert!(data.get("memories").is_none(), "no memory rows inlined");
        assert!(!json_text.contains('<'), "every < is escaped");
        assert_eq!(data["scopes"]["counts"]["alice"]["memories"], 1);
    }

    // ---------------- repo-index store API --------------------------

    async fn ri_post(base: &str, what: &str, key: Option<&str>, body: Value) -> (u16, Value) {
        let mut req = reqwest::Client::new()
            .post(format!("{base}/repo-index/{what}"))
            .json(&body);
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    async fn ri_get(base: &str, what: &str, key: Option<&str>, query: &str) -> (u16, Value) {
        let mut req = reqwest::Client::new().get(format!("{base}/repo-index/{what}?{query}"));
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    fn wire_row(key: &str, model: &str, vector: Option<Vec<f32>>) -> Value {
        json!({
            "key": key, "heading_path": "Doc", "kind": "section", "start_line": 1, "end_line": 3,
            "content": "some text", "content_hash": "h", "model": model,
            "vector": vector.map(|v| crate::repo_remote::encode_vector(&v)),
        })
    }

    #[tokio::test]
    async fn http_repo_index_needs_a_key_and_write_access_to_the_scope() {
        let base = spawn_server(integration_state(test_keys())).await;
        // No key, or a wrong one: 401 on reads and writes.
        assert_eq!(ri_get(&base, "state", None, "repo=r").await.0, 401);
        assert_eq!(
            ri_get(&base, "hashes", Some("wrong"), "repo=r").await.0,
            401
        );
        assert_eq!(
            ri_post(
                &base,
                "lease",
                None,
                json!({"repo": "r", "holder": "x", "op": "acquire"})
            )
            .await
            .0,
            401
        );
        // Reads: the write scope by default, a granted read scope, never another.
        let (s, v) = ri_get(&base, "state", Some("alice-key"), "repo=r").await;
        assert_eq!((s, v["scope"].as_str()), (200, Some("alice")));
        assert_eq!(v["model"], "fixed-test-model");
        assert_eq!(v["dim"], EMBEDDING_DIM);
        assert_eq!(
            ri_get(&base, "state", Some("alice-key"), "repo=r&scope=project-a")
                .await
                .0,
            200
        );
        assert_eq!(
            ri_get(&base, "state", Some("alice-key"), "repo=r&scope=project-b")
                .await
                .0,
            403
        );
        // A key that only READS project-a cannot write it: lease, file, marker.
        for (what, body) in [
            ("lease", json!({"op": "acquire"})),
            ("file", json!({"path": "a.md", "rows": []})),
            ("delete", json!({"path": "a.md"})),
            ("rename", json!({"from": "a.md", "to": "b.md"})),
            ("marker", json!({"commit": "abc", "dirty": []})),
        ] {
            let mut b = body;
            b["repo"] = json!("r");
            b["scope"] = json!("project-a");
            b["holder"] = json!("x");
            let (s, v) = ri_post(&base, what, Some("alice-key"), b).await;
            assert_eq!(s, 403, "{what}: {v}");
        }
        // Bad repo names are refused (they go into meta keys).
        assert_eq!(
            ri_get(&base, "state", Some("alice-key"), "repo=a:b")
                .await
                .0,
            400
        );
    }

    #[tokio::test]
    async fn http_repo_index_refuses_wrong_model_wrong_dimension_no_lease_and_huge_bodies() {
        let state = integration_state(test_keys());
        let base = spawn_server(state.clone()).await;
        let k = Some("default-key");
        let file = |rows: Vec<Value>, holder: &str| json!({"repo": "r", "holder": holder, "path": "a.md", "rows": rows});
        // Without the lease: 409.
        let (s, v) = ri_post(
            &base,
            "file",
            k,
            file(
                vec![wire_row("k#0", "fixed-test-model", Some(axis(1)))],
                "me",
            ),
        )
        .await;
        assert_eq!(s, 409, "{v}");
        assert!(v["error"].as_str().unwrap().contains("lease"), "{v}");
        assert_eq!(
            ri_post(
                &base,
                "lease",
                k,
                json!({"repo": "r", "holder": "me", "op": "acquire"})
            )
            .await
            .0,
            200
        );
        // Another model: 409 naming both models; nothing stored.
        let (s, v) = ri_post(
            &base,
            "file",
            k,
            file(vec![wire_row("k#0", "other-model", Some(axis(1)))], "me"),
        )
        .await;
        assert_eq!(s, 409, "{v}");
        let msg = v["error"].as_str().unwrap();
        assert!(
            msg.contains("other-model") && msg.contains("fixed-test-model"),
            "{msg}"
        );
        // Wrong dimension: 422.
        let (s, v) = ri_post(
            &base,
            "file",
            k,
            file(
                vec![wire_row(
                    "k#0",
                    "fixed-test-model",
                    Some(vec![1.0, 0.0, 0.0]),
                )],
                "me",
            ),
        )
        .await;
        assert_eq!(s, 422, "{v}");
        assert!(state.store.repo_all().unwrap().is_empty());
        // "Keep" a vector that is not stored: refused, nothing stored.
        let (s, v) = ri_post(
            &base,
            "file",
            k,
            file(vec![wire_row("k#0", "fixed-test-model", None)], "me"),
        )
        .await;
        assert_eq!(s, 409, "{v}");
        assert!(v["error"].as_str().unwrap().contains("rerun"), "{v}");
        // A good row lands.
        let (s, v) = ri_post(
            &base,
            "file",
            k,
            file(
                vec![wire_row("k#0", "fixed-test-model", Some(axis(1)))],
                "me",
            ),
        )
        .await;
        assert_eq!(s, 200, "{v}");
        assert_eq!(state.store.repo_all().unwrap().len(), 1);
        // Over the body cap: 413 with a clear message.
        let big = "x".repeat(crate::repo_remote::MAX_BODY_BYTES + 10);
        let mut row = wire_row("k#1", "fixed-test-model", Some(axis(1)));
        row["content"] = json!(big);
        let (s, v) = ri_post(&base, "file", k, file(vec![row], "me")).await;
        assert_eq!(s, 413, "{v}");
        assert!(
            v["error"].as_str().unwrap().contains("one file's rows"),
            "{v}"
        );
    }

    #[test]
    fn wire_size_of_a_64_section_file_fits() {
        // 64 fresh sections at the full 3000-char budget, plus the file row.
        let text = "word ".repeat(600);
        let rows: Vec<crate::repo_remote::WireRow> = (0..65)
            .map(|i| crate::repo_remote::WireRow {
                key: format!("Doc > Section {i}#0"),
                heading_path: format!("Doc > Section {i}"),
                kind: "section".into(),
                start_line: i,
                end_line: i + 40,
                content: text.clone(),
                content_hash: "0".repeat(64),
                model: "fixed-test-model".into(),
                vector: Some(crate::repo_remote::encode_vector(&axis(3))),
            })
            .collect();
        let n =
            serde_json::to_vec(&json!({"repo": "r", "holder": "h", "path": "a.md", "rows": rows}))
                .unwrap()
                .len();
        eprintln!("64-section wire size: {n} bytes");
        assert!(n < crate::repo_remote::MAX_BODY_BYTES / 3, "{n}");
        assert_eq!(
            crate::repo_remote::decode_vector(&crate::repo_remote::encode_vector(&axis(3)))
                .unwrap(),
            axis(3)
        );
    }

    #[tokio::test]
    async fn http_repo_index_lease_is_exclusive_until_it_expires_and_a_local_run_skips() {
        use crate::repo_index::test_support::{cfg, git_repo};
        let state = integration_state(test_keys());
        let base = spawn_server(state.clone()).await;
        let k = Some("default-key");
        let lease = |holder: &str, op: &str| json!({"repo": "fixture", "holder": holder, "op": op});
        let (s, v) = ri_post(&base, "lease", k, lease("remote-a", "acquire")).await;
        assert_eq!(s, 200, "{v}");
        assert!(v["expires_in_ms"].as_u64().unwrap() > 9 * 60 * 1000);
        // A second holder is refused and told who holds it.
        let (s, v) = ri_post(&base, "lease", k, lease("remote-b", "acquire")).await;
        assert_eq!((s, v["holder"].as_str()), (409, Some("remote-a")));
        // The state endpoint shows the lease.
        let (_, v) = ri_get(&base, "state", k, "repo=fixture").await;
        assert_eq!(v["lease"]["holder"], "remote-a");
        // A local run on the server machine skips (exit 0 path) and leaves it.
        let dir = git_repo(
            "httplease",
            &[("a.md", &format!("# A\n\n{}\n", "alpha words ".repeat(40)))],
        );
        let r =
            crate::repo_index::index_repo(&state.store, &state.embedder, &cfg(&dir, H, "fixture"))
                .await
                .unwrap();
        assert!(r.skipped.as_deref().unwrap().contains("remote-a"), "{r:?}");
        assert!(state.store.repo_all().unwrap().is_empty());
        // Expired: the second holder takes it over; the first can no longer write.
        let expired = crate::storage::RepoLease {
            holder: "remote-a".into(),
            expires_at_ms: crate::storage::now_ms() - 1,
        };
        state
            .store
            .meta_set(
                &format!("repo_index:{H}:fixture:lease"),
                &serde_json::to_string(&expired).unwrap(),
            )
            .unwrap();
        assert_eq!(
            ri_post(&base, "lease", k, lease("remote-b", "acquire"))
                .await
                .0,
            200
        );
        let (s, _) = ri_post(
            &base,
            "marker",
            k,
            json!({"repo": "fixture", "holder": "remote-a", "commit": "abc"}),
        )
        .await;
        assert_eq!(s, 409);
        assert_eq!(
            ri_post(&base, "lease", k, lease("remote-b", "release"))
                .await
                .0,
            200
        );
        let (_, v) = ri_get(&base, "state", k, "repo=fixture").await;
        assert!(v["lease"].is_null(), "{v}");
    }

    #[tokio::test]
    async fn remote_marker_carries_the_config_fingerprint_and_an_old_client_clears_it() {
        use crate::repo_index::test_support::{cfg, git_repo, recording};
        use crate::repo_index::IndexStore;
        use crate::storage::LeaseOp;
        let state = integration_state(test_keys());
        let base = spawn_server(state.clone()).await;
        let dir = git_repo("remote-fp", &[("a.md", "# A\n\nsome text\n")]);
        let (embedder, _) = recording(crate::repo_index::EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.git_ref = Some("HEAD".to_string());
        cfg.model = "fixed-test-model".to_string();
        let client =
            || crate::repo_remote::RemoteStore::new(&base, "default-key", H, "fixture").unwrap();
        let r = crate::repo_index::index_with(&client(), &embedder, &cfg)
            .await
            .unwrap();
        let st = client().state().await.unwrap();
        assert_eq!(
            st.fingerprint.as_deref(),
            Some(crate::repo_index::config_fingerprint(&cfg).as_str())
        );
        // The server records the remote run when it sets the marker.
        let p = st.progress.clone().unwrap();
        assert_eq!(
            (p.outcome.as_str(), p.by.as_str(), p.pending),
            ("current", "remote", Some(0)),
            "{p:?}"
        );
        assert_eq!(p.marker.as_deref(), Some(r.head.as_str()), "{p:?}");
        let stats = state.store.stats(&[H.to_string()]).unwrap();
        assert_eq!(stats.index_slots[&format!("{H}/fixture")], p);
        let check = |c| async move {
            crate::repo_index::check_with(&client(), c)
                .await
                .unwrap()
                .mode
        };
        assert_eq!(check(&cfg).await, "current");
        let mut changed = crate::repo_index::test_support::cfg(&dir, H, "fixture");
        changed.git_ref = Some("HEAD".to_string());
        changed.model = "fixed-test-model".to_string();
        changed.excludes = vec!["a.md".into()];
        assert_eq!(check(&changed).await, "stale");
        // A client that sends no fingerprint (an older client) clears it.
        let old = client();
        old.lease(LeaseOp::Acquire).await.unwrap();
        old.set_marker(&r.head, &[], None, false).await.unwrap();
        old.lease(LeaseOp::Release).await.unwrap();
        assert_eq!(client().state().await.unwrap().fingerprint, None);
        assert_eq!(check(&changed).await, "current");
    }

    #[tokio::test]
    async fn remote_client_indexes_committed_files_only_and_reembeds_only_changes() {
        use crate::repo_index::test_support::{cfg, git_in, git_repo, recording, write};
        let state = integration_state(test_keys());
        let base = spawn_server(state.clone()).await;
        let s = |w: &str| format!("{w}-word ").repeat(60);
        let a = format!(
            "# A\n\n{}\n\n## One\n\n{}\n\n## Two\n\n{}\n",
            s("a0"),
            s("a1"),
            s("a2")
        );
        let c = format!("# C\n\n{}\n", s("c0"));
        let dir = git_repo(
            "remote",
            &[
                ("a.md", &a),
                ("c.md", &c),
                ("d.md", &format!("# D\n\n{}\n", s("d0"))),
            ],
        );
        let (embedder, texts) = recording(crate::repo_index::EMBED_BUDGET_CHARS, None);
        let mut cfg = cfg(&dir, H, "fixture");
        cfg.git_ref = Some("HEAD".to_string());
        let rows_of = |p: &str| {
            state
                .store
                .repo_all()
                .unwrap()
                .into_iter()
                .filter(|r| r.path == p)
                .collect::<Vec<_>>()
        };
        let client =
            || crate::repo_remote::RemoteStore::new(&base, "default-key", H, "fixture").unwrap();

        // A client whose model differs is refused before it embeds anything.
        let err = crate::repo_index::index_with(&client(), &embedder, &cfg)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("fixed-test-model"), "{err:#}");
        assert!(texts.lock().unwrap().is_empty());
        cfg.model = "fixed-test-model".to_string();

        // An uncommitted working-tree edit in the client clone must never be uploaded.
        write(&dir, "c.md", &c.replace(&s("c0"), &s("uncommitted")));
        let r1 = crate::repo_index::index_with(&client(), &embedder, &cfg)
            .await
            .unwrap();
        assert_eq!(r1.mode, "full", "{r1:?}");
        assert_eq!(r1.embedded, 3 + 1 + 1, "{r1:?}");
        assert!(state
            .store
            .repo_all()
            .unwrap()
            .iter()
            .all(|r| !r.content.contains("uncommitted")));
        assert!(texts
            .lock()
            .unwrap()
            .iter()
            .all(|t| !t.contains("uncommitted")));
        let a_ids: Vec<i64> = rows_of("a.md").iter().map(|r| r.id).collect();
        let c_ids: Vec<i64> = rows_of("c.md").iter().map(|r| r.id).collect();
        assert_eq!(
            state.store.repo_state(H, "fixture").unwrap().0.as_deref(),
            Some(r1.head.as_str())
        );
        assert!(
            state.store.repo_state(H, "fixture").unwrap().2.is_none(),
            "lease released"
        );

        // Edit one committed section: only that piece is re-embedded.
        write(&dir, "c.md", &c);
        write(&dir, "a.md", &a.replace(&s("a1"), &s("changed")));
        git_in(&dir, &["add", "-A"]);
        git_in(&dir, &["commit", "-q", "-m", "edit"]);
        texts.lock().unwrap().clear();
        let r2 = crate::repo_index::index_with(&client(), &embedder, &cfg)
            .await
            .unwrap();
        assert_eq!(r2.mode, "incremental", "{r2:?}");
        assert_eq!(r2.embedded, 1, "{r2:?}");
        assert!(texts.lock().unwrap()[0].contains("changed"));
        assert_eq!(
            rows_of("a.md").iter().map(|r| r.id).collect::<Vec<_>>(),
            a_ids,
            "kept rows keep their id"
        );

        // Delete one file and rename another: no embedding, rows moved in place.
        git_in(&dir, &["rm", "-q", "d.md"]);
        git_in(&dir, &["mv", "c.md", "moved.md"]);
        git_in(&dir, &["commit", "-q", "-m", "delete+rename"]);
        texts.lock().unwrap().clear();
        let r3 = crate::repo_index::index_with(&client(), &embedder, &cfg)
            .await
            .unwrap();
        assert_eq!(
            (r3.embedded, r3.files_deleted, r3.files_renamed),
            (0, 1, 1),
            "{r3:?}"
        );
        assert!(texts.lock().unwrap().is_empty());
        assert!(rows_of("d.md").is_empty() && rows_of("c.md").is_empty());
        assert_eq!(
            rows_of("moved.md").iter().map(|r| r.id).collect::<Vec<_>>(),
            c_ids
        );

        // A full pass (the server forgot the commit) still embeds nothing new.
        state
            .store
            .meta_set(&format!("repo_index:{H}:fixture:commit"), &"0".repeat(40))
            .unwrap();
        cfg.allow_rewind = true;
        let r4 = crate::repo_index::index_with(&client(), &embedder, &cfg)
            .await
            .unwrap();
        assert_eq!((r4.mode.as_str(), r4.embedded), ("full", 0), "{r4:?}");

        // The server's own search sees the uploaded rows.
        let out = call_tool(
            &state,
            &hp(),
            "search",
            json!({"query": "changed", "source": "repo"}),
        )
        .await
        .unwrap();
        assert!(out["count"].as_u64().unwrap() > 0, "{out}");
    }

    #[tokio::test]
    async fn http_health_is_open_and_ok() {
        let base = spawn_server(integration_state(test_keys())).await;
        let client = reqwest::Client::new();
        // Without a key (or with a wrong one): status only, no details.
        for key in [None, Some("nope")] {
            let mut req = client.get(format!("{base}/health"));
            if let Some(k) = key {
                req = req.header("x-api-key", k);
            }
            let resp = req.send().await.unwrap();
            assert_eq!(resp.status(), 200);
            let body: Value = resp.json().await.unwrap();
            assert_eq!(body, json!({"status": "ok"}), "key {key:?}");
        }
        // An anonymous probe is refused: it would spend an embedding call.
        let resp = reqwest::get(format!("{base}/health?probe=1"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        let resp = client
            .get(format!("{base}/health"))
            .header("x-api-key", "default-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["embedding"]["provider"], "fixed-test");
        assert_eq!(body["embedding"]["model"], "fixed-test-model");
        // No embed attempted yet -> cached status is unknown.
        assert_eq!(body["embedding"]["ok"], Value::Null);
        // The pinnable identity is published and is not null.
        assert!(body["instance"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[tokio::test]
    async fn memory_tool_archive_flow_hides_and_restores() {
        let state = integration_state(test_keys());

        let created = memory_tool(&state, &hp(), json!({"operation": "create", "content": "zebra crossing rules", "category": "insights"}),
        )
        .await
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        // Archive via the tool; list and search stop returning it.
        let archived = memory_tool(
            &state,
            &hp(),
            json!({"operation": "update", "id": id, "archived": true}),
        )
        .await
        .unwrap();
        assert_eq!(archived["archived"], true);

        let listed = memory_tool(&state, &hp(), json!({"operation": "list"}))
            .await
            .unwrap();
        assert_eq!(listed["count"], 0);
        let listed_all = memory_tool(
            &state,
            &hp(),
            json!({"operation": "list", "include_archived": true}),
        )
        .await
        .unwrap();
        assert_eq!(listed_all["count"], 1);

        let found = search_tool(&state, &hp(), json!({"query": "zebra"}))
            .await
            .unwrap();
        assert_eq!(found["results"].as_array().unwrap().len(), 0);

        let stats = call_tool(&state, &hp(), "stats", json!({})).await.unwrap();
        assert_eq!(stats["total_memories"], 0);
        assert_eq!(stats["archived_memories"], 1);

        // Restore; visible again.
        memory_tool(
            &state,
            &hp(),
            json!({"operation": "update", "id": id, "archived": false}),
        )
        .await
        .unwrap();
        let found = search_tool(&state, &hp(), json!({"query": "zebra"}))
            .await
            .unwrap();
        assert_eq!(found["results"].as_array().unwrap().len(), 1);
    }

    /// Provider that always fails, for /health probe tests.
    struct BrokenProvider;

    #[async_trait]
    impl EmbeddingProvider for BrokenProvider {
        async fn embed(
            &self,
            _texts: &[String],
            _kind: EmbedKind,
        ) -> anyhow::Result<Vec<Vec<f32>>> {
            anyhow::bail!("provider exploded")
        }
    }

    #[tokio::test]
    async fn http_health_probe_reports_provider_ok() {
        let base = spawn_server(integration_state(test_keys())).await;
        let resp = reqwest::Client::new()
            .get(format!("{base}/health?probe=1"))
            .header("x-api-key", "default-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["embedding"]["ok"], true);
        assert!(body["embedding"]["at"].is_u64());
    }

    #[tokio::test]
    async fn http_health_probe_reports_provider_down_with_http_200() {
        let mut state = integration_state(test_keys());
        state.embedder = Arc::new(Embedder::new(Box::new(BrokenProvider)));
        let base = spawn_server(state).await;

        let resp = reqwest::Client::new()
            .get(format!("{base}/health?probe=1"))
            .header("x-api-key", "default-key")
            .send()
            .await
            .unwrap();
        // Server itself is healthy; the docker healthcheck must not fail.
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["embedding"]["ok"], false);
        let err = body["embedding"]["error"].as_str().unwrap();
        assert!(err.contains("provider exploded"), "got: {err}");

        // The failed probe outcome is cached for probe-less /health.
        let resp = reqwest::Client::new()
            .get(format!("{base}/health"))
            .header("x-api-key", "default-key")
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["embedding"]["ok"], false);
    }

    #[tokio::test]
    async fn http_initialize_tools_list_stats_round_trip() {
        let base = spawn_server(integration_state(test_keys())).await;
        let client = reqwest::Client::new();
        let mcp = format!("{base}/mcp");

        let resp = client
            .post(&mcp)
            .header("x-api-key", "default-key")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                          "params":{"protocolVersion":"2025-03-26","capabilities":{},
                                    "clientInfo":{"name":"test","version":"0"}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json"));
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");

        // notifications/initialized -> 202 empty
        let resp = client
            .post(&mcp)
            .header("x-api-key", "default-key")
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 202);
        assert!(resp.bytes().await.unwrap().is_empty());

        let resp = client
            .post(&mcp)
            .header("x-api-key", "default-key")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["result"]["tools"].as_array().unwrap().len(), 4);

        // tools/call stats on an empty database
        let resp = client
            .post(&mcp)
            .header("x-api-key", "default-key")
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                          "params":{"name":"stats","arguments":{}}}))
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["result"]["isError"], false);
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        let stats: Value = serde_json::from_str(text).unwrap();
        assert_eq!(stats["total_memories"], 0);
    }

    #[tokio::test]
    async fn http_mcp_refuses_missing_unknown_and_unconfigured_keys() {
        let ping = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
        let client = reqwest::Client::new();

        let base = spawn_server(integration_state(test_keys())).await;
        // /health stays open.
        assert_eq!(
            reqwest::get(format!("{base}/health"))
                .await
                .unwrap()
                .status(),
            200
        );
        // Missing key.
        let resp = client
            .post(format!("{base}/mcp"))
            .json(&ping)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        // Unknown key.
        let resp = client
            .post(format!("{base}/mcp"))
            .header("x-api-key", "nope")
            .json(&ping)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        // A known key gets in.
        let resp = client
            .post(format!("{base}/mcp"))
            .header("x-api-key", "alice-key")
            .json(&ping)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // No key map configured: even a key that would be valid is refused.
        let open = spawn_server(integration_state(KeyMap::default())).await;
        for key in [None, Some("alice-key")] {
            let mut req = client.post(format!("{open}/mcp")).json(&ping);
            if let Some(k) = key {
                req = req.header("x-api-key", k);
            }
            assert_eq!(req.send().await.unwrap().status(), 401, "key {key:?}");
        }
        let resp = client
            .get(format!("{open}/console/data"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    // ---------------- scope isolation ------------------------------

    const PA: &str = "project-a";

    fn pa() -> Vec<String> {
        vec![PA.to_string()]
    }

    fn both() -> Vec<String> {
        vec![H.to_string(), PA.to_string()]
    }

    #[tokio::test]
    async fn a_project_a_write_is_invisible_to_a_home_key_on_every_read_path() {
        let state = band_state(0.0, 0.0); // bands off: this is about reads
                                          // Positive control: a home row the home key DOES see.
        let mine = state
            .store
            .create(
                H,
                "own row about gardens",
                "insights",
                &["t".into()],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();
        // Semantic-only leak probe: same vector as every query (FixedProvider
        // embeds to axis(0)), no shared keyword.
        let sem = state
            .store
            .create(
                PA,
                "unrelated words",
                "insights",
                &["t".into()],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();
        // Keyword-only leak probe: orthogonal vector, matching keyword.
        let kw = state
            .store
            .create(
                PA,
                "zebra crossing rules",
                "insights",
                &["t".into()],
                json!({}),
                Some(&axis(5)),
            )
            .unwrap();
        assert!(state
            .store
            .record_link(PA, &sem.id, &kw.id, 0.83, "m")
            .unwrap());
        let theirs = [sem.id.clone(), kw.id.clone()];

        // search (semantic side)
        let out = call_tool(&state, &hp(), "search", json!({"query": "gardens"}))
            .await
            .unwrap();
        let ids: Vec<&str> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["memory"]["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![mine.id.as_str()]);
        // search (keyword-only side)
        let out = call_tool(&state, &hp(), "search", json!({"query": "zebra"}))
            .await
            .unwrap();
        assert!(
            out["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["memory"]["id"] != json!(kw.id)),
            "keyword path leaked: {out}"
        );
        let out = call_tool(&state, &hp(), "memory", json!({"operation": "list"}))
            .await
            .unwrap();
        assert_eq!(out["count"], 1);
        assert_eq!(out["memories"][0]["id"], json!(mine.id));
        assert_eq!(out["memories"][0]["scope"], json!(H));
        // get: exactly the missing-id answer.
        for id in &theirs {
            let err = call_tool(
                &state,
                &hp(),
                "memory",
                json!({"operation": "get", "id": id}),
            )
            .await
            .unwrap_err();
            assert_eq!(err, format!("memory not found: {id}"));
        }
        let out = call_tool(&state, &hp(), "stats", json!({})).await.unwrap();
        assert_eq!(out["total_memories"], 1);
        assert_eq!(out["scopes"], json!([H]));
        assert!(state.store.links(&h(), None, 10).unwrap().is_empty());
        assert!(state.store.links_among(&h(), &theirs).unwrap().is_empty());
        let data = console_data_value(&state.store, &h()).unwrap();
        let shown: Vec<&str> = data["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(shown, vec![mine.id.as_str()]);
        assert_eq!(data["total_memories"], 1);

        // And the project-a key still sees its own rows and its link.
        let out = call_tool(
            &state,
            &principal(PA, &[]),
            "memory",
            json!({"operation": "list"}),
        )
        .await
        .unwrap();
        assert_eq!(out["count"], 2);
        assert_eq!(state.store.links(&pa(), None, 10).unwrap().len(), 1);
    }

    /// `n` rows in `scope`, oldest first; returns their ids in that order.
    fn console_rows(state: &AppState, scope: &str, n: usize) -> Vec<String> {
        (0..n)
            .map(|i| {
                state
                    .store
                    .create(
                        scope,
                        &format!("window row {scope} {i}"),
                        "insights",
                        &["w".into()],
                        json!({}),
                        Some(&axis(i)),
                    )
                    .unwrap()
                    .id
            })
            .collect()
    }

    fn console_q(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn shown_ids(data: &Value) -> Vec<String> {
        data["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect()
    }

    // A selection over the cap is drawn as a bounded window with the
    // notice fields, not refused with 413; ?offset= pages through the rest.
    #[test]
    fn an_over_cap_console_selection_draws_a_bounded_window() {
        let state = band_state(0.0, 0.0);
        let ids = console_rows(&state, "cap-win-a", 7);
        let p = principal("cap-win-a", &[]);
        let data = console_payload_with(&state, &p, &console_q(&[]), 5, 3)
            .unwrap_or_else(|_| panic!("over-cap selection refused"));
        // The newest three, drawn oldest first.
        assert_eq!(shown_ids(&data), ids[4..7].to_vec());
        assert_eq!(
            data["window"],
            json!({"truncated": true, "shown": 3, "total": 7, "offset": 0, "limit": 3, "cap": 5,
                   "part": 1, "parts": 3, "shown_memories": 3, "shown_files": 0})
        );
        assert_eq!(data["total_memories"], 7);
        let data = console_payload_with(&state, &p, &console_q(&[("offset", "3")]), 5, 3)
            .unwrap_or_else(|_| panic!("refused"));
        assert_eq!(shown_ids(&data), ids[1..4].to_vec());
        assert_eq!(data["window"]["offset"], 3);
        let data = console_payload_with(&state, &p, &console_q(&[("offset", "6")]), 5, 3)
            .unwrap_or_else(|_| panic!("refused"));
        assert_eq!(shown_ids(&data), ids[0..1].to_vec());
        assert_eq!(data["window"]["shown"], 1);
        // Past the end goes back to the newest window, never an empty page.
        let data = console_payload_with(&state, &p, &console_q(&[("offset", "99")]), 5, 3)
            .unwrap_or_else(|_| panic!("refused"));
        assert_eq!(shown_ids(&data), ids[4..7].to_vec());
        assert_eq!(data["window"]["offset"], 0);
        // The window is never larger than the cap.
        let data = console_payload_with(&state, &p, &console_q(&[]), 5, 50)
            .unwrap_or_else(|_| panic!("refused"));
        assert_eq!(data["window"]["shown"], 5);
    }

    // The over-cap page carries the scope picker data and the notice, so the
    // user can narrow the selection instead of meeting a dead end.
    #[test]
    fn an_over_cap_console_page_keeps_the_scope_picker() {
        let state = band_state(0.0, 0.0);
        console_rows(&state, "cap-pick-a", 4);
        console_rows(&state, "cap-pick-b", 3);
        let p = principal("cap-pick-a", &["cap-pick-b"]);
        let data = console_payload_with(
            &state,
            &p,
            &console_q(&[("scopes", "cap-pick-a,cap-pick-b")]),
            5,
            2,
        )
        .unwrap_or_else(|_| panic!("over-cap selection refused"));
        assert_eq!(
            data["scopes"]["readable"],
            json!(["cap-pick-a", "cap-pick-b"])
        );
        assert_eq!(
            data["scopes"]["selected"],
            json!(["cap-pick-a", "cap-pick-b"])
        );
        assert_eq!(data["window"]["truncated"], true);
        assert_eq!(data["window"]["total"], 7);
        let page = render_console(&data);
        // The scope note is the picker's "i" icon now, drawn by the script.
        assert!(page.contains(r#"id="scopes""#) && page.contains("sp-info"));
        assert!(
            page.contains(r#""readable":["cap-pick-a","cap-pick-b"]"#),
            "picker data missing"
        );
    }

    // ---------------- repo sections in the console ----------------

    /// Index `files` (path, heading, text, vector axis) into `scope` as repo
    /// `repo` the way the indexer does: lease, one write per file, then the
    /// end-of-run marker that bumps the repo generation.
    fn index_sections(
        state: &AppState,
        scope: &str,
        repo: &str,
        files: &[(&str, &str, &str, usize)],
    ) {
        use crate::storage::{LeaseOp, RepoRow};
        let st = &state.store;
        st.repo_lease(scope, repo, "test", LeaseOp::Acquire)
            .unwrap();
        let mut by_path: std::collections::BTreeMap<&str, Vec<RepoRow>> =
            std::collections::BTreeMap::default();
        for (path, heading, text, ax) in files {
            by_path.entry(path).or_default().push(RepoRow {
                section_key: heading.to_string(),
                heading_path: format!("Title > {heading}"),
                kind: "section".to_string(),
                start_line: 1,
                end_line: 9,
                content: text.to_string(),
                content_hash: format!("hash of {text}"),
                embedding: Some(axis(*ax)),
                model: "fixed-test-model".to_string(),
            });
        }
        for (path, rows) in &by_path {
            st.repo_write_file(scope, repo, "test", path, rows).unwrap();
        }
        st.repo_set_marker(scope, repo, "test", &"a".repeat(40), &[], None, true)
            .unwrap();
        st.repo_lease(scope, repo, "test", LeaseOp::Release)
            .unwrap();
    }

    #[test]
    fn a_scope_holding_only_repo_sections_draws_them_as_file_nodes() {
        let state = band_state(0.0, 0.0);
        index_sections(
            &state,
            "files-only-a",
            "proj",
            &[
                ("docs/guide.md", "Install", "install the tool", 3),
                ("docs/guide.md", "Usage", "use the tool", 3),
                ("README.md", "Intro", "what this is", 5),
            ],
        );
        let p = principal("files-only-a", &[]);
        let data = console_payload_with(&state, &p, &console_q(&[]), 100, 100)
            .unwrap_or_else(|_| panic!("refused"));
        let items = data["memories"].as_array().unwrap();
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(items
            .iter()
            .all(|m| m["kind"] == "file" && m["category"] == "files"));
        let labels: Vec<&str> = items.iter().map(|m| m["label"].as_str().unwrap()).collect();
        assert!(labels.contains(&"proj:docs/guide.md#Install"), "{labels:?}");
        assert!(labels.contains(&"proj:README.md#Intro"), "{labels:?}");
        assert!(items.iter().any(|m| m["content"] == "use the tool"));
        assert_eq!(data["total_memories"], 0);
        assert_eq!(data["total_files"], 3);
        assert_eq!(data["window"]["total"], 3);
        // Every section sits in exactly one bubble, and the two sections of one
        // file share a bubble and a cosine link.
        let mut seen: Vec<u64> = data["clusters"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|c| {
                c["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|i| i.as_u64().unwrap())
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2]);
        let guide: Vec<u64> = items
            .iter()
            .enumerate()
            .filter(|(_, m)| m["path"] == "docs/guide.md")
            .map(|(i, _)| i as u64)
            .collect();
        let edges = data["edges"].as_array().unwrap();
        assert!(
            edges.iter().any(|e| {
                let (a, b) = (e[0].as_u64().unwrap(), e[1].as_u64().unwrap());
                guide.contains(&a) && guide.contains(&b)
            }),
            "no link between the sections of one file: {edges:?}"
        );
    }

    #[test]
    fn a_scope_selection_mixes_memories_and_sections_in_one_window() {
        let state = band_state(0.0, 0.0);
        let mem_ids = console_rows(&state, "files-mix-a", 2);
        // Sections are indexed after the memories were written.
        std::thread::sleep(std::time::Duration::from_millis(5));
        index_sections(
            &state,
            "files-mix-b",
            "proj",
            &[
                ("a.md", "One", "first section", 7),
                ("b.md", "Two", "second section", 8),
            ],
        );
        let p = principal("files-mix-a", &["files-mix-b"]);
        let both = console_q(&[("scopes", "files-mix-a,files-mix-b")]);
        let data =
            console_payload_with(&state, &p, &both, 100, 100).unwrap_or_else(|_| panic!("refused"));
        let kinds: Vec<&str> = data["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["kind"].as_str().unwrap())
            .collect();
        // Oldest first: the two memories, then the two sections.
        assert_eq!(kinds, ["memory", "memory", "file", "file"]);
        assert_eq!(data["total_memories"], 2);
        assert_eq!(data["total_files"], 2);

        // Sections count toward the cap: 4 items over a cap of 3 is a window.
        // Each window holds both kinds in proportion (2 and 2 here: 1 each),
        // so the fresher sections cannot crowd the memories out.
        let data =
            console_payload_with(&state, &p, &both, 3, 2).unwrap_or_else(|_| panic!("refused"));
        assert_eq!(data["window"]["truncated"], true);
        assert_eq!(data["window"]["total"], 4);
        assert_eq!(data["window"]["parts"], 2);
        assert_eq!(data["window"]["shown_memories"], 1);
        assert_eq!(data["window"]["shown_files"], 1);
        assert_eq!(shown_ids(&data)[0], mem_ids[1], "the newest memory");
        let mut q = both.clone();
        q.insert("offset".into(), "2".into());
        let data = console_payload_with(&state, &p, &q, 3, 2).unwrap_or_else(|_| panic!("refused"));
        assert_eq!(data["window"]["part"], 2);
        assert_eq!(shown_ids(&data)[0], mem_ids[0], "the older memory");

        // The picker counts both kinds per scope.
        let counts = scope_counts(
            &state.store,
            &["files-mix-a".to_string(), "files-mix-b".to_string()],
        );
        assert_eq!(
            counts,
            json!({"files-mix-a": {"memories": 2, "files": 0},
                   "files-mix-b": {"memories": 0, "files": 2}})
        );
    }

    // A fresh index must not crowd memories out of a mixed window.
    // 6 memories and 3 newer sections, window 6: 4 memories and 2 sections
    // per part, every item in exactly one part.
    #[test]
    fn a_mixed_window_splits_between_the_kinds_in_proportion() {
        let state = band_state(0.0, 0.0);
        let mem_ids = console_rows(&state, "files-share-a", 6);
        std::thread::sleep(std::time::Duration::from_millis(5));
        index_sections(
            &state,
            "files-share-b",
            "proj",
            &[
                ("a.md", "One", "s1", 7),
                ("b.md", "Two", "s2", 8),
                ("c.md", "Three", "s3", 9),
            ],
        );
        assert_eq!(console_shares(6, 6, 3), (4, 2));
        assert_eq!(console_shares(5000, 11209, 22013), (1687, 3313));
        assert_eq!(
            console_shares(2, 1000, 1),
            (1, 1),
            "a small kind keeps one row"
        );
        let p = principal("files-share-a", &["files-share-b"]);
        let mut seen: Vec<String> = Vec::new();
        for (off, mems, secs) in [("0", 4, 2), ("6", 2, 1)] {
            let q = console_q(&[("scopes", "files-share-a,files-share-b"), ("offset", off)]);
            let data =
                console_payload_with(&state, &p, &q, 8, 6).unwrap_or_else(|_| panic!("refused"));
            assert_eq!(data["window"]["parts"], 2);
            assert_eq!(data["window"]["shown_memories"], mems, "offset {off}");
            assert_eq!(data["window"]["shown_files"], secs, "offset {off}");
            seen.extend(shown_ids(&data));
        }
        seen.sort();
        let mut all = mem_ids.clone();
        all.extend(
            state
                .store
                .repo_all()
                .unwrap()
                .iter()
                .filter(|r| r.scope == "files-share-b")
                .map(|r| format!("file:{}", r.id)),
        );
        all.sort();
        assert_eq!(seen, all, "every item in exactly one part");
    }

    #[test]
    fn file_bubbles_are_named_by_their_path() {
        let f = |path: &str| {
            file_item(&crate::storage::RepoRecord {
                id: 1,
                scope: "s".into(),
                repo: "proj".into(),
                path: path.into(),
                heading_path: "T".into(),
                kind: "section".into(),
                start_line: 1,
                end_line: 2,
                content: "x".into(),
                content_hash: "h".into(),
                model: "m".into(),
                indexed_at: "2026-01-01T00:00:00.000Z".into(),
            })
        };
        let items = vec![
            f("Tasks/a/x.md"),
            f("Tasks/b/y.md"),
            f("README.md"),
            f("AGENTS.md"),
            f("Tasks/a/x.md"),
        ];
        let mut pool = LabelPool::default();
        assert_eq!(cluster_label(&items, &[0, 1], &mut pool), "proj/Tasks");
        assert_eq!(cluster_label(&items, &[2, 3], &mut pool), "proj (root)");
        assert_eq!(
            cluster_label(&items, &[0, 4], &mut pool),
            "proj/Tasks/a/x.md"
        );
        assert_eq!(cluster_label(&items, &[0, 2], &mut pool), "proj");
        // A collision falls back to a file tag, then counts on the path,
        // never on the "files" category.
        assert_eq!(cluster_label(&items, &[3, 2], &mut pool), "proj/AGENTS.md");
        assert_eq!(cluster_label(&items, &[3, 2], &mut pool), "proj/README.md");
        assert_eq!(cluster_label(&items, &[3, 2], &mut pool), "proj (root) 2");
    }

    #[test]
    fn the_console_cache_rebuilds_after_a_repo_index_update() {
        let state = band_state(0.0, 0.0);
        index_sections(
            &state,
            "files-cache-a",
            "proj",
            &[("a.md", "One", "old text", 2)],
        );
        let p = principal("files-cache-a", &[]);
        let first = console_payload_with(&state, &p, &console_q(&[]), 100, 100)
            .unwrap_or_else(|_| panic!("refused"));
        assert_eq!(first["memories"][0]["content"], "old text");
        // A new indexed commit rewrites the same section in place: the row
        // count and the memories stay exactly as they were.
        index_sections(
            &state,
            "files-cache-a",
            "proj",
            &[("a.md", "One", "new text", 2)],
        );
        assert_eq!(
            state
                .store
                .repo_counts(&["files-cache-a".to_string()])
                .unwrap()["files-cache-a"],
            1
        );
        let second = console_payload_with(&state, &p, &console_q(&[]), 100, 100)
            .unwrap_or_else(|_| panic!("refused"));
        assert_eq!(second["memories"][0]["content"], "new text");
    }

    // Under the cap nothing changes: every memory, the same data as the
    // whole-scope build, and a window that says so.
    #[test]
    fn an_under_cap_console_selection_is_drawn_whole() {
        let state = band_state(0.0, 0.0);
        let ids = console_rows(&state, "cap-under-a", 7);
        let p = principal("cap-under-a", &[]);
        let data = console_payload_with(&state, &p, &console_q(&[("offset", "3")]), 7, 3)
            .unwrap_or_else(|_| panic!("refused"));
        assert_eq!(shown_ids(&data), ids);
        assert_eq!(
            data["window"],
            json!({"truncated": false, "shown": 7, "total": 7, "offset": 0, "limit": 7, "cap": 7,
                   "part": 1, "parts": 1, "shown_memories": 7, "shown_files": 0})
        );
        let whole = console_data_value(&state.store, &["cap-under-a".to_string()]).unwrap();
        for k in [
            "memories",
            "edges",
            "clusters",
            "blinks",
            "parents",
            "plinks",
            "total_memories",
        ] {
            assert_eq!(data[k], whole[k], "{k}");
        }
    }

    #[tokio::test]
    async fn a_home_write_never_archives_or_links_a_project_a_twin() {
        let state = band_state(0.85, 0.80);
        let theirs = state
            .store
            .create(
                PA,
                "the db path is X",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap();
        let out = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "create", "content": "the db path is X", "category": "insights"}),
        )
        .await
        .unwrap();
        assert!(out.get("superseded").is_none(), "{out}");
        assert!(out.get("linked").is_none(), "{out}");
        assert_eq!(out["scope"], json!(H));
        let after = state.store.get(&pa(), &theirs.id).unwrap().unwrap();
        assert!(!after.archived);
        assert!(after.metadata.get("superseded_by").is_none());
        // Read over BOTH scopes, so a cross-scope link could not hide.
        assert!(state.store.links(&both(), None, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn update_and_delete_of_another_scopes_id_answer_like_a_missing_id() {
        let state = band_state(0.0, 0.0);
        let theirs = state
            .store
            .create(PA, "keep me", "insights", &[], json!({}), Some(&axis(0)))
            .unwrap();
        let ghost = "00000000-0000-4000-8000-000000000000";

        let err = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "update", "id": theirs.id, "content": "hijacked", "archived": true}),
        )
        .await
        .unwrap_err();
        let ghost_err = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "update", "id": ghost, "content": "hijacked", "archived": true}),
        )
        .await
        .unwrap_err();
        assert_eq!(err, format!("memory not found: {}", theirs.id));
        assert_eq!(ghost_err, format!("memory not found: {ghost}"));

        let del = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "delete", "id": theirs.id}),
        )
        .await
        .unwrap();
        let ghost_del = call_tool(
            &state,
            &hp(),
            "memory",
            json!({"operation": "delete", "id": ghost}),
        )
        .await
        .unwrap();
        assert_eq!(del, ghost_del);
        assert_eq!(del, json!({"deleted": false}));

        // Nothing changed.
        let after = state
            .store
            .get(&pa(), &theirs.id)
            .unwrap()
            .expect("still there");
        assert_eq!(after, theirs);
    }

    #[tokio::test]
    async fn http_console_ignores_a_key_in_the_url_and_the_cookie_signs_in() {
        let base = spawn_server(integration_state(test_keys())).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // No key, no cookie: the page is the sign-in form, the data is a 401.
        assert_eq!(
            client
                .get(format!("{base}/console"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            client
                .get(format!("{base}/console/data"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        // A key in the address is never read, valid or not: the sign-in
        // form, no cookie.
        for key in ["wrong", "b-key"] {
            let resp = client
                .get(format!("{base}/console?key={key}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "{key}");
            assert!(resp.headers().get("set-cookie").is_none(), "{key}");
            assert!(resp
                .text()
                .await
                .unwrap()
                .contains(r#"action="/console/login""#));
        }

        for path in ["console", "console/data"] {
            let resp = client
                .get(format!("{base}/{path}"))
                .header("cookie", "other=1; mem0ri4n_key=b-key")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "{path}");
        }
        let data: Value = client
            .get(format!("{base}/console/data"))
            .header("cookie", "mem0ri4n_key=b-key")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(data["scopes"]["write"], "project-b");
        assert_eq!(data["scopes"]["selected"], json!(["project-b"]));
        // The header works too, and a wrong cookie does not.
        let resp = client
            .get(format!("{base}/console/data"))
            .header("x-api-key", "b-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let resp = client
            .get(format!("{base}/console/data"))
            .header("cookie", "mem0ri4n_key=wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    #[tokio::test]
    async fn http_console_sign_in_form_sets_the_cookie_and_sign_out_clears_it() {
        let base = spawn_server(integration_state(test_keys())).await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // Without a key the console is a form with a password field that posts
        // to the login route; the key never travels in a URL.
        let resp = client.get(format!("{base}/console")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.headers().get("set-cookie").is_none());
        let page = resp.text().await.unwrap();
        assert!(
            page.contains(r#"<form method="post" action="/console/login">"#),
            "{page}"
        );
        assert!(page.contains(r#"name="key" type="password""#), "{page}");
        assert!(
            !page.contains(r#"role="alert""#),
            "no error on a first visit"
        );

        // A wrong key shows the form again with an error and sets nothing.
        let resp = client
            .post(format!("{base}/console/login"))
            .form(&[("key", "wrong")])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert!(resp.headers().get("set-cookie").is_none());
        let page = resp.text().await.unwrap();
        assert!(page.contains("That key is not valid."), "{page}");
        assert!(page.contains(r#"type="password""#));
        // A value that would break the cookie header is refused the same way.
        let resp = client
            .post(format!("{base}/console/login"))
            .form(&[("key", "bad;key")])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert!(resp.headers().get("set-cookie").is_none());

        // The right key sets a strict cookie and redirects.
        let resp = client
            .post(format!("{base}/console/login"))
            .form(&[("key", "b-key")])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 303);
        assert_eq!(resp.headers()["location"], "/console");
        let cookie = resp.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(cookie.starts_with("mem0ri4n_key=b-key;"), "{cookie}");
        for part in ["HttpOnly", "SameSite=Strict", "Path=/console"] {
            assert!(cookie.contains(part), "{part} missing: {cookie}");
        }
        assert!(!cookie.contains("Secure"), "plain http: {cookie}");
        // Behind a TLS proxy the cookie is also Secure.
        let resp = client
            .post(format!("{base}/console/login"))
            .header("x-forwarded-proto", "https")
            .form(&[("key", "b-key")])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 303);
        let cookie = resp.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(cookie.ends_with("; Secure"), "{cookie}");
        // The cookie signs in, and the console page links to sign-out.
        let page = client
            .get(format!("{base}/console"))
            .header("cookie", "mem0ri4n_key=b-key")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(page.contains(r#"href="console/logout""#));

        // A saved cookie that no longer resolves (a key since removed)
        // gets the form with its own message and the cookie cleared.
        let resp = client
            .get(format!("{base}/console"))
            .header("cookie", "mem0ri4n_key=retired-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        let clear = resp.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(
            clear.starts_with("mem0ri4n_key=;") && clear.contains("Max-Age=0"),
            "{clear}"
        );
        assert!(clear.contains("Path=/console"), "{clear}");
        assert!(resp.text().await.unwrap().contains("no longer valid"));

        // Sign-out clears the cookie on the same path and returns to /console.
        let resp = client
            .get(format!("{base}/console/logout"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 303);
        assert_eq!(resp.headers()["location"], "/console");
        let clear = resp.headers()["set-cookie"].to_str().unwrap().to_string();
        assert!(
            clear.starts_with("mem0ri4n_key=;") && clear.contains("Max-Age=0"),
            "{clear}"
        );
        assert!(
            clear.contains("Path=/console") && clear.contains("HttpOnly"),
            "{clear}"
        );
        // Sign-out ends the session only: the team settings the page keeps
        // in localStorage must survive it.
        assert!(resp.headers().get("clear-site-data").is_none());
    }

    #[test]
    fn key_tag_is_a_digest_prefix_never_the_key() {
        let tag = key_tag("b-key");
        assert_eq!(tag.len(), 8);
        assert!(crate::auth::hash_key("b-key").starts_with(&tag));
        assert!(!tag.contains("b-key"));
    }

    #[tokio::test]
    async fn http_console_shows_a_granted_scope_only_when_selected_and_never_without_the_grant() {
        let state = integration_state(test_keys());
        let own = state
            .store
            .create("alice", "alice row", "insights", &[], json!({}), None)
            .unwrap();
        let granted = state
            .store
            .create(PA, "project-a row", "insights", &[], json!({}), None)
            .unwrap();
        let base = spawn_server(state).await;
        let client = reqwest::Client::new();
        let fetch = |key: &'static str, q: &'static str| {
            let client = client.clone();
            let url = format!("{base}/console/data{q}");
            async move {
                let v: Value = client
                    .get(url)
                    .header("x-api-key", key)
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let ids: Vec<String> = v["memories"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["id"].as_str().unwrap().to_string())
                    .collect();
                (v, ids)
            }
        };

        // Default: the write scope only.
        let (v, ids) = fetch("alice-key", "").await;
        assert_eq!(ids, vec![own.id.clone()]);
        assert_eq!(v["scopes"]["readable"], json!(["alice", PA]));
        assert_eq!(v["scopes"]["selected"], json!(["alice"]));
        // Selected: both, each labelled with its scope.
        let (v, ids) = fetch("alice-key", "?scopes=project-a,alice").await;
        assert_eq!(ids, vec![own.id.clone(), granted.id.clone()]);
        assert_eq!(v["scopes"]["selected"], json!(["alice", PA]));
        let scopes: Vec<&str> = v["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["scope"].as_str().unwrap())
            .collect();
        assert_eq!(scopes, vec!["alice", PA]);
        // A scope outside the grants is dropped.
        let (_, ids) = fetch("alice-key", "?scopes=project-a,project-b").await;
        assert_eq!(ids, vec![granted.id.clone()]);
        // A key without the grant never sees it, even when it asks.
        let (v, ids) = fetch("b-key", "?scopes=project-a").await;
        assert!(ids.is_empty(), "{ids:?}");
        assert_eq!(v["scopes"]["selected"], json!(["project-b"]));
        // The page itself honours the same selection.
        let page = client
            .get(format!("{base}/console?scopes=project-a"))
            .header("x-api-key", "b-key")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!page.contains(&granted.id));
    }

    // ---------------- console levels ------------------------------

    /// GET a console level with an optional key; status, JSON body and the
    /// Server-Timing header.
    async fn level_get(base: &str, path: &str, key: Option<&str>) -> (u16, Value, Option<String>) {
        let mut req = reqwest::Client::new().get(format!("{base}/console/api/{path}"));
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let timing = resp
            .headers()
            .get("server-timing")
            .map(|v| v.to_str().unwrap().to_string());
        let body = resp.json().await.unwrap_or(Value::Null);
        (status, body, timing)
    }

    /// Four tagged rows in `alice` (spellings drift on purpose) and one in
    /// project-a, all embedded on axis 0. Returns the alice ids, oldest first,
    /// and the project-a id.
    fn level_rows(state: &AppState) -> (Vec<String>, String) {
        let mk = |scope: &str, text: &str, tags: &[&str]| {
            state
                .store
                .create(
                    scope,
                    text,
                    "insights",
                    &tags
                        .iter()
                        .map(std::string::ToString::to_string)
                        .collect::<Vec<_>>(),
                    json!({"source": "test"}),
                    Some(&axis(0)),
                )
                .unwrap()
                .id
        };
        let ids = vec![
            mk("alice", "first alpha note\nmore", &["Alpha", "beta"]),
            mk("alice", "second alpha note", &["alpha", "Beta", "gamma"]),
            mk("alice", "third alpha note", &["alpha_", "gamma"]),
            mk("alice", "lonely delta note", &["delta"]),
        ];
        let other = mk(PA, "project secret note", &["secret", "alpha"]);
        (ids, other)
    }

    #[tokio::test]
    async fn http_console_levels_refuse_a_missing_or_wrong_key() {
        let base = spawn_server(integration_state(test_keys())).await;
        for path in [
            "overview",
            "tag?t=alpha",
            "memory?id=x",
            "search?q=alpha",
            "feed",
            "stats",
            "file?scope=alice&repo=r&path=a.md",
        ] {
            assert_eq!(level_get(&base, path, None).await.0, 401, "{path}");
            assert_eq!(level_get(&base, path, Some("wrong")).await.0, 401, "{path}");
        }
        // The cookie the sign-in form sets works the same as the header.
        let resp = reqwest::Client::new()
            .get(format!("{base}/console/api/overview"))
            .header("cookie", "mem0ri4n_key=b-key")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn http_console_overview_counts_canonical_tags_and_pairs_of_two() {
        let state = integration_state(test_keys());
        level_rows(&state);
        let base = spawn_server(state).await;
        let (status, v, timing) =
            level_get(&base, "overview?scopes=alice", Some("alice-key")).await;
        assert_eq!(status, 200, "{v}");
        assert!(timing.unwrap().starts_with("app;dur="));
        assert_eq!(v["total"], 4);
        assert_eq!(v["tags_total"], 4);
        // Canonical counts: case and separator drift fold into one tag.
        assert_eq!(
            v["tags"],
            json!([
                {"tag": "alpha", "count": 3, "mem": 3, "sec": 0, "cat": "insights"},
                {"tag": "beta", "count": 2, "mem": 2, "sec": 0, "cat": "insights"},
                {"tag": "gamma", "count": 2, "mem": 2, "sec": 0, "cat": "insights"},
                {"tag": "delta", "count": 1, "mem": 1, "sec": 0, "cat": "insights"},
            ])
        );
        // beta and gamma meet once only: below the pair floor of two.
        assert_eq!(
            v["edges"],
            json!([
                {"a": "alpha", "b": "beta", "n": 2},
                {"a": "alpha", "b": "gamma", "n": 2},
            ])
        );
        // n caps the tags drawn and the pairs follow.
        let (_, v, _) = level_get(&base, "overview?n=1&scopes=alice", Some("alice-key")).await;
        assert_eq!(v["tags"].as_array().unwrap().len(), 1);
        assert_eq!(v["edges"], json!([]));
        // Without scopes the console reads every readable scope
        // and the stats level says it did.
        let (_, v, _) = level_get(&base, "overview", Some("alice-key")).await;
        assert_eq!(v["total"], 5);
        let (_, v, _) = level_get(&base, "stats", Some("alice-key")).await;
        assert_eq!(v["scopes"]["defaulted"], true);
        assert_eq!(v["scopes"]["selected"], json!(["alice", "project-a"]));
        assert_eq!(v["stats"]["memories"], 5);
        let (_, v, _) = level_get(&base, "stats?scopes=alice", Some("alice-key")).await;
        assert_eq!(v["scopes"]["defaulted"], false);
        assert_eq!(v["stats"]["memories"], 4);
    }

    #[tokio::test]
    async fn http_console_levels_never_read_an_ungranted_scope() {
        let state = integration_state(test_keys());
        let (ids, other) = level_rows(&state);
        let base = spawn_server(state).await;
        // b-key asks for project-a and alice: both are dropped, it reads project-b.
        let q = "scopes=project-a,alice";
        let (_, v, _) = level_get(&base, &format!("overview?{q}"), Some("b-key")).await;
        assert_eq!(v["total"], 0);
        assert_eq!(v["tags"], json!([]));
        for path in [
            format!("tag?t=secret&{q}"),
            format!("tag?t=alpha&{q}"),
            format!("memory?id={other}&{q}"),
            format!("memory?id={}&{q}", ids[0]),
        ] {
            assert_eq!(
                level_get(&base, &path, Some("b-key")).await.0,
                404,
                "{path}"
            );
        }
        let (_, v, _) = level_get(&base, &format!("feed?filter=all&{q}"), Some("b-key")).await;
        assert_eq!(v["items"], json!([]));
        let (_, v, _) = level_get(&base, &format!("search?q=alpha&{q}"), Some("b-key")).await;
        assert_eq!(v["results"], json!([]));
        // alice reads project-a only when she selects it.
        let (_, v, _) = level_get(&base, "tag?t=secret&scopes=alice", Some("alice-key")).await;
        assert_eq!(v["error"], "no memory or section carries the tag 'secret'");
        let (status, v, _) = level_get(
            &base,
            "tag?t=secret&scopes=alice,project-a",
            Some("alice-key"),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(v["count"], 1);
        let (_, v, _) =
            level_get(&base, "overview?scopes=alice,project-a", Some("alice-key")).await;
        assert_eq!(v["total"], 5);
        assert_eq!(
            v["tags"][0],
            json!({"tag": "alpha", "count": 4, "mem": 4, "sec": 0, "cat": "insights"})
        );
    }

    #[tokio::test]
    async fn http_console_tag_level_draws_members_links_and_related_tags() {
        let state = integration_state(test_keys());
        let (ids, _) = level_rows(&state);
        let st = &state.store;
        assert!(st
            .record_link("alice", &ids[0], &ids[1], 0.86, "m")
            .unwrap());
        assert!(st
            .record_link("alice", &ids[1], &ids[2], 0.83, "m")
            .unwrap());
        // A dismissed pair is a human's "keep both": never drawn.
        assert!(st
            .record_link("alice", &ids[0], &ids[2], 0.81, "m")
            .unwrap());
        assert!(st
            .set_link_status("alice", &ids[0], &ids[2], "dismissed")
            .unwrap());
        let base = spawn_server(state).await;
        let (status, v, _) = level_get(&base, "tag?t=ALPHA&scopes=alice", Some("alice-key")).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["tag"], "alpha");
        assert_eq!(v["count"], 3);
        assert_eq!(v["shown"], 3);
        let drawn: Vec<&str> = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(drawn, vec![&*ids[2], &*ids[1], &*ids[0]], "newest first");
        assert_eq!(v["items"][2]["title"], "first alpha note");
        assert_eq!(v["items"][2]["type"], "memory");
        assert!(
            v["items"][0].get("content").is_none(),
            "nodes carry no content"
        );
        let mut links: Vec<(String, String)> = v["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["a"].as_str().unwrap().to_string(),
                    l["b"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        links.sort();
        let pair = |x: &str, y: &str| {
            if x <= y {
                (x.to_string(), y.to_string())
            } else {
                (y.to_string(), x.to_string())
            }
        };
        let mut want = vec![pair(&ids[0], &ids[1]), pair(&ids[1], &ids[2])];
        want.sort();
        assert_eq!(links, want);
        assert_eq!(
            v["related"],
            json!([
                {"tag": "beta", "n": 2, "count": 2, "mem": 2, "sec": 0, "cat": "insights"},
                {"tag": "gamma", "n": 2, "count": 2, "mem": 2, "sec": 0, "cat": "insights"},
            ])
        );
        assert_eq!(v["list"]["page"], 0);
        assert_eq!(v["list"]["pages"], 1);
        assert_eq!(v["list"]["items"].as_array().unwrap().len(), 3);
        // The pager form carries the page only.
        let (_, v, _) = level_get(
            &base,
            "tag?t=alpha&graph=0&page=9&scopes=alice",
            Some("alice-key"),
        )
        .await;
        assert!(v.get("items").is_none() && v.get("links").is_none());
        assert_eq!(v["list"]["page"], 0, "past the end clamps to the last page");
        // Missing tag parameter.
        assert_eq!(level_get(&base, "tag", Some("alice-key")).await.0, 400);
    }

    #[tokio::test]
    async fn http_console_memory_level_draws_the_memory_and_its_links() {
        let state = integration_state(test_keys());
        let (ids, _) = level_rows(&state);
        let st = &state.store;
        st.record_link("alice", &ids[0], &ids[1], 0.86, "m")
            .unwrap();
        st.record_link("alice", &ids[0], &ids[2], 0.82, "m")
            .unwrap();
        st.record_link("alice", &ids[1], &ids[2], 0.84, "m")
            .unwrap();
        st.record_link("alice", &ids[0], &ids[3], 0.81, "m")
            .unwrap();
        // An archived neighbour is not a live memory: not drawn.
        st.update("alice", &ids[3], None, None, None, None, None, Some(true))
            .unwrap();
        let base = spawn_server(state).await;
        let (status, v, _) =
            level_get(&base, &format!("memory?id={}", ids[0]), Some("alice-key")).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["content"], "first alpha note\nmore");
        assert_eq!(v["title"], "first alpha note");
        assert_eq!(v["tags"], json!(["alpha", "beta"]));
        assert_eq!(v["source"], "test");
        let linked: Vec<(&str, f64)> = v["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["id"].as_str().unwrap(), l["similarity"].as_f64().unwrap()))
            .collect();
        assert_eq!(linked.len(), 2, "{linked:?}");
        assert_eq!(linked[0].0, ids[1], "strongest first");
        assert!((linked[0].1 - 0.86).abs() < 1e-6);
        assert_eq!(linked[1].0, ids[2]);
        // Edges: the two spokes plus the link between the two neighbours.
        assert_eq!(v["edges"].as_array().unwrap().len(), 3);
        // The archived memory itself is not a level.
        let (status, _, _) =
            level_get(&base, &format!("memory?id={}", ids[3]), Some("alice-key")).await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn http_console_search_level_returns_ranked_hits_links_and_tags() {
        let state = integration_state(test_keys());
        let (ids, _) = level_rows(&state);
        state
            .store
            .record_link("alice", &ids[0], &ids[1], 0.9, "m")
            .unwrap();
        let base = spawn_server(state).await;
        let (status, v, timing) =
            level_get(&base, "search?q=alpha%20note&n=3", Some("alice-key")).await;
        assert_eq!(status, 200, "{v}");
        assert!(timing.is_some());
        let hits = v["results"].as_array().unwrap();
        assert_eq!(hits.len(), 3);
        for h in hits {
            assert!(h["score"].as_f64().unwrap() > 0.0);
            assert!(h["semantic"].as_f64().is_some() && h["keyword"].as_f64().is_some());
            assert!(h.get("content").is_none());
        }
        // Scores never increase down the list.
        let scores: Vec<f64> = hits.iter().map(|h| h["score"].as_f64().unwrap()).collect();
        assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
        assert!(v["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["tag"] == "alpha"));
        assert_eq!(
            level_get(&base, "search?q=%20", Some("alice-key")).await.0,
            400
        );
    }

    #[tokio::test]
    async fn http_console_feed_and_page_carry_no_whole_store_payload() {
        let state = integration_state(test_keys());
        let (ids, _) = level_rows(&state);
        let base = spawn_server(state).await;
        let (_, v, _) = level_get(&base, "feed?filter=today&scopes=alice", Some("alice-key")).await;
        assert_eq!(v["today"], 4);
        assert_eq!(v["total"], 4);
        assert_eq!(v["items"][0]["id"], ids[3], "newest first");
        assert_eq!(v["items"][0]["content"], "lonely delta note");
        // The page inlines the picker and the stats, never a memory.
        let page = reqwest::Client::new()
            .get(format!("{base}/console"))
            .header("x-api-key", "alice-key")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(page.contains(r#""stats":{"#), "stats missing");
        assert!(page.contains(r#""readable":["alice","project-a"]"#));
        assert!(!page.contains("alpha note") && !page.contains(&ids[0]));
    }

    #[tokio::test]
    async fn http_console_feed_pages_the_whole_store_never_all_at_once() {
        let state = integration_state(test_keys());
        for i in 0..120 {
            state
                .store
                .create(
                    "alice",
                    &format!("paged note {i}"),
                    "insights",
                    &[],
                    json!({}),
                    Some(&axis(0)),
                )
                .unwrap();
        }
        let base = spawn_server(state).await;
        let key = Some("alice-key");
        let ids = |v: &Value| -> Vec<String> {
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect()
        };
        let url = |q: &str| format!("feed?filter=all&scopes=alice{q}");
        // No paging parameter: the first page of 50.
        let (status, p0, _) = level_get(&base, &url(""), key).await;
        assert_eq!(status, 200, "{p0}");
        assert_eq!(
            (&p0["total"], &p0["page"], &p0["pages"]),
            (&json!(120), &json!(0), &json!(3))
        );
        assert_eq!(ids(&p0).len(), 50);
        let (_, p1, _) = level_get(&base, &url("&page=1"), key).await;
        let (_, p2, _) = level_get(&base, &url("&page=2"), key).await;
        assert_eq!((ids(&p1).len(), ids(&p2).len()), (50, 20));
        let mut seen: Vec<String> = [ids(&p0), ids(&p1), ids(&p2)].concat();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), 120, "pages overlap or skip");
        // A page past the end is the last page.
        let (_, past, _) = level_get(&base, &url("&page=9"), key).await;
        assert_eq!((&past["page"], ids(&past)), (&json!(2), ids(&p2)));
        // offset/limit window the same list.
        let (_, w, _) = level_get(&base, &url("&offset=100&limit=50"), key).await;
        assert_eq!((&w["offset"], ids(&w)), (&json!(100), ids(&p2)));
        let (_, w, _) = level_get(&base, &url("&offset=10&limit=5"), key).await;
        assert_eq!(ids(&w), ids(&p0)[10..15].to_vec());
        // A limit above the cap is cut to it.
        let (_, w, _) = level_get(&base, &url("&limit=100000"), key).await;
        assert_eq!((&w["limit"], ids(&w).len()), (&json!(200), 120));
    }

    #[tokio::test]
    async fn http_console_feed_lists_the_newest_indexed_sections_of_the_selection() {
        let state = integration_state(test_keys());
        repo_fixture(&state);
        let base = spawn_server(state).await;
        let key = Some("alice-key");
        let (status, v, _) = level_get(&base, "feed?filter=indexed&scopes=alice", key).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(
            (&v["filter"], &v["total"], &v["pages"]),
            (&json!("indexed"), &json!(7), &json!(1))
        );
        let items = v["items"].as_array().unwrap();
        // The last repo indexed comes first; project-a is not selected.
        assert_eq!(items[0]["ref"], "small:a.md:1-2");
        assert_eq!(items[0]["heading_path"], "Doc > A");
        assert!(items[0]["indexed_at"]
            .as_str()
            .is_some_and(|t| !t.is_empty()));
        assert!(items
            .iter()
            .all(|s| s["scope"] == "alice" && s["type"] == "section"));
        // The same paging as the memories.
        let (_, w, _) = level_get(
            &base,
            "feed?filter=indexed&scopes=alice&limit=3&page=2",
            key,
        )
        .await;
        assert_eq!((&w["page"], &w["pages"]), (&json!(2), &json!(3)));
        assert_eq!(w["items"].as_array().unwrap().len(), 1);
        // The tiles carry the list's size for the filter button.
        let (_, st, _) = level_get(&base, "stats?scopes=alice", key).await;
        assert_eq!(st["stats"]["recent_sections"], 7);
    }

    #[test]
    fn console_page_stats_count_links_repos_and_the_newest_memory_and_index_per_scope() {
        let state = integration_state(test_keys());
        let (ids, other) = level_rows(&state);
        let st = &state.store;
        let other2 = st
            .create(
                PA,
                "second project note",
                "insights",
                &[],
                json!({}),
                Some(&axis(0)),
            )
            .unwrap()
            .id;
        // alice: 0-1 and 1-2 count; 0-2 is dismissed; 2-3 loses its archived end.
        for (x, y) in [(0, 1), (1, 2), (0, 2), (2, 3)] {
            assert!(st.record_link("alice", &ids[x], &ids[y], 0.9, "m").unwrap());
        }
        assert!(st
            .set_link_status("alice", &ids[0], &ids[2], "dismissed")
            .unwrap());
        assert!(st.record_link(PA, &other, &other2, 0.9, "m").unwrap());
        // Fixed dates, so the newest row is known; the archived alice row is
        // the newest of all and must not count.
        for (id, at, archived) in [
            (&ids[0], "2026-01-01T00:00:00.000Z", 0),
            (&ids[1], "2026-01-02T00:00:00.000Z", 0),
            (&ids[2], "2026-01-03T00:00:00.000Z", 0),
            (&ids[3], "2026-03-01T00:00:00.000Z", 1),
            (&other, "2026-02-01T00:00:00.000Z", 0),
            (&other2, "2026-02-02T00:00:00.000Z", 0),
        ] {
            st.exec_raw(&format!(
                "UPDATE memories SET created_at = '{at}', archived = {archived} WHERE id = '{id}'"
            ))
            .unwrap();
        }
        index_sections(&state, "alice", "repo-one", &[("a.md", "A", "one", 1)]);
        index_sections(&state, "alice", "repo-two", &[("b.md", "B", "two", 2)]);
        index_sections(&state, PA, "repo-three", &[("c.md", "C", "three", 3)]);
        st.exec_raw(
            "UPDATE repo_sections SET indexed_at = CASE repo \
             WHEN 'repo-one' THEN '2026-04-01T00:00:00.000Z' \
             WHEN 'repo-two' THEN '2026-04-02T00:00:00.000Z' \
             ELSE '2026-05-01T00:00:00.000Z' END",
        )
        .unwrap();
        // As a store indexed before runs were timed: the newest section's
        // time stands in (storage test `last_indexed_is_...` covers runs).
        st.exec_raw("DELETE FROM meta WHERE key LIKE 'repo_index:%:finished_at'")
            .unwrap();

        let stats = |key: &str, scopes: &[&str]| {
            let p = state.keys.resolve(key).unwrap();
            let scopes: Vec<String> = scopes
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            console_api::page_value(st, p, &scopes, false).unwrap()["stats"].clone()
        };
        let alice = stats("alice-key", &["alice"]);
        assert_eq!(
            (
                &alice["links"],
                &alice["repos"],
                &alice["newest"],
                &alice["indexed"]
            ),
            (
                &json!(2),
                &json!(2),
                &json!("2026-01-03T00:00:00.000Z"),
                &json!("2026-04-02T00:00:00.000Z")
            ),
            "{alice}"
        );
        let pa = stats("a-key", &[PA]);
        assert_eq!(
            (&pa["links"], &pa["repos"], &pa["newest"], &pa["indexed"]),
            (
                &json!(1),
                &json!(1),
                &json!("2026-02-02T00:00:00.000Z"),
                &json!("2026-05-01T00:00:00.000Z")
            ),
            "{pa}"
        );
        let both = stats("alice-key", &["alice", PA]);
        assert_eq!(
            (
                &both["links"],
                &both["repos"],
                &both["newest"],
                &both["indexed"]
            ),
            (
                &json!(3),
                &json!(3),
                &json!("2026-02-02T00:00:00.000Z"),
                &json!("2026-05-01T00:00:00.000Z")
            ),
            "{both}"
        );
        let none = stats("b-key", &["project-b"]);
        assert_eq!(
            (
                &none["links"],
                &none["repos"],
                &none["newest"],
                &none["indexed"]
            ),
            (&json!(0), &json!(0), &Value::Null, &Value::Null),
            "{none}"
        );
    }

    // ---------------- console repo levels -------------------------

    /// Index `(path, heading, start, end, text)` rows in the order given, all
    /// on axis 0, then the marker with commit "c" x 40.
    fn index_lines(
        state: &AppState,
        scope: &str,
        repo: &str,
        rows: &[(&str, &str, u32, u32, &str)],
    ) {
        use crate::storage::{LeaseOp, RepoRow};
        let st = &state.store;
        st.repo_lease(scope, repo, "test", LeaseOp::Acquire)
            .unwrap();
        let mut by_path: std::collections::BTreeMap<&str, Vec<RepoRow>> =
            std::collections::BTreeMap::default();
        for (path, heading, start, end, text) in rows {
            by_path.entry(path).or_default().push(RepoRow {
                section_key: heading.to_string(),
                heading_path: format!("Doc > {heading}"),
                kind: "section".to_string(),
                start_line: *start,
                end_line: *end,
                content: text.to_string(),
                content_hash: format!("hash of {text}"),
                embedding: Some(axis(0)),
                model: "fixed-test-model".to_string(),
            });
        }
        for (path, rows) in &by_path {
            st.repo_write_file(scope, repo, "test", path, rows).unwrap();
        }
        st.repo_set_marker(scope, repo, "test", &"c".repeat(40), &[], None, true)
            .unwrap();
        st.repo_lease(scope, repo, "test", LeaseOp::Release)
            .unwrap();
    }

    /// Two repos in alice and one in project-a. The sections of
    /// docs/guide.md go in out of line order (40, 3, 17), so an id order
    /// cannot pass for a line order.
    fn repo_fixture(state: &AppState) {
        let long = "y".repeat(300);
        let long: &str = &long;
        index_lines(
            state,
            "alice",
            "docs-repo",
            &[
                ("README.md", "Intro", 1, 5, "what this okapi repo is"),
                ("docs/guide.md", "Late", 40, 52, "late okapi section"),
                ("docs/guide.md", "Early", 3, 10, "early okapi section"),
                ("docs/guide.md", "Middle", 17, 30, long),
                ("docs/api/ref.md", "Ref", 1, 8, "reference"),
                ("src/notes.md", "Notes", 1, 4, "notes"),
            ],
        );
        index_lines(state, "alice", "small", &[("a.md", "A", 1, 2, "small one")]);
        index_lines(
            state,
            PA,
            "secret-repo",
            &[("s.md", "S", 1, 3, "secret okapi section")],
        );
    }

    #[tokio::test]
    async fn http_console_repo_levels_list_repos_folders_files_and_sections_in_line_order() {
        let state = integration_state(test_keys());
        repo_fixture(&state);
        let base = spawn_server(state).await;
        let key = Some("alice-key");

        // The repo names feed the graph's repo filter.
        let (status, v, timing) = level_get(&base, "overview?scopes=alice", key).await;
        assert_eq!(status, 200, "{v}");
        assert!(timing.is_some());
        assert_eq!(v["repos"], json!(["docs-repo", "small"]));
        assert_eq!(v["sections"], 7);

        // One file: its sections in line order, each with its pointer.
        let (status, v, _) = level_get(
            &base,
            "file?scope=alice&repo=docs-repo&path=docs/guide.md",
            key,
        )
        .await;
        assert_eq!(status, 200, "{v}");
        assert_eq!((&v["total"], &v["shown"]), (&json!(3), &json!(3)));
        let secs = v["sections"].as_array().unwrap();
        let starts: Vec<u64> = secs
            .iter()
            .map(|s| s["start_line"].as_u64().unwrap())
            .collect();
        assert_eq!(starts, vec![3, 17, 40]);
        assert_eq!(secs[0]["ref"], "docs-repo:docs/guide.md:3-10");
        assert_eq!(secs[0]["heading_path"], "Doc > Early");
        assert_eq!(secs[0]["end_line"], 10);
        assert_eq!(secs[0]["snippet"], "early okapi section");
        assert_eq!(
            secs[1]["snippet"].as_str().unwrap().chars().count(),
            crate::repo_index::SNIPPET_CHARS
        );

        // Scope is required.
        assert_eq!(
            level_get(&base, "file?repo=docs-repo&path=README.md", key)
                .await
                .0,
            400
        );
    }

    #[tokio::test]
    async fn http_console_repo_levels_never_read_an_ungranted_scope() {
        let state = integration_state(test_keys());
        repo_fixture(&state);
        let base = spawn_server(state).await;
        // b-key asks for both scopes: both are dropped, project-b has no repo.
        let q = "scopes=project-a,alice";
        let (_, v, _) = level_get(&base, &format!("overview?{q}"), Some("b-key")).await;
        assert_eq!((&v["repos"], &v["sections"]), (&json!([]), &json!(0)));
        for path in [
            format!("file?scope=project-a&repo=secret-repo&path=s.md&{q}"),
            format!("file?scope=alice&repo=docs-repo&path=README.md&{q}"),
        ] {
            assert_eq!(
                level_get(&base, &path, Some("b-key")).await.0,
                404,
                "{path}"
            );
        }
        let (_, v, _) = level_get(&base, &format!("search?q=okapi&{q}"), Some("b-key")).await;
        assert_eq!(v["results"], json!([]));

        // alice reads project-a only when she selects it, and an unselected
        // scope answers exactly like a repo that does not exist.
        let (_, v, _) = level_get(&base, "overview?scopes=alice", Some("alice-key")).await;
        assert_eq!(v["repos"], json!(["docs-repo", "small"]));
        let (s3, hidden_file, _) = level_get(
            &base,
            "file?scope=project-a&repo=secret-repo&path=s.md&scopes=alice",
            Some("alice-key"),
        )
        .await;
        let (s4, missing_file, _) = level_get(
            &base,
            "file?scope=alice&repo=docs-repo&path=nope.md",
            Some("alice-key"),
        )
        .await;
        assert_eq!((s3, s4), (404, 404));
        assert_eq!(hidden_file, missing_file);
        let (_, v, _) =
            level_get(&base, "search?q=okapi&n=50&scopes=alice", Some("alice-key")).await;
        assert!(v["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["repo"] != "secret-repo"));

        let sel = "scopes=alice,project-a";
        let (status, v, _) = level_get(
            &base,
            &format!("file?scope=project-a&repo=secret-repo&path=s.md&{sel}"),
            Some("alice-key"),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["sections"][0]["path"], "s.md");
        let (_, v, _) = level_get(&base, &format!("overview?{sel}"), Some("alice-key")).await;
        assert_eq!(v["repos"], json!(["docs-repo", "secret-repo", "small"]));
    }

    #[tokio::test]
    async fn http_console_search_returns_memories_and_sections_labelled_in_one_ranking() {
        let state = integration_state(test_keys());
        level_rows(&state);
        repo_fixture(&state);
        let base = spawn_server(state).await;
        let (status, v, _) =
            level_get(&base, "search?q=okapi&n=40&scopes=alice", Some("alice-key")).await;
        assert_eq!(status, 200, "{v}");
        let hits = v["results"].as_array().unwrap();
        let types: Vec<&str> = hits.iter().map(|h| h["type"].as_str().unwrap()).collect();
        assert!(
            types.contains(&"memory") && types.contains(&"section"),
            "{types:?}"
        );
        for h in hits {
            assert!(h["score"].as_f64().is_some());
            if h["type"] == "section" {
                let want = format!(
                    "{}:{}:{}-{}",
                    h["repo"].as_str().unwrap(),
                    h["path"].as_str().unwrap(),
                    h["start_line"],
                    h["end_line"]
                );
                assert_eq!(h["ref"], want);
                assert!(h["snippet"].is_string() && h["heading_path"].is_string());
                assert_eq!(h["scope"], "alice");
            } else {
                assert!(h["id"].is_string() && h.get("content").is_none());
            }
        }
        let scores: Vec<f64> = hits.iter().map(|h| h["score"].as_f64().unwrap()).collect();
        assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
        // The keyword side ranks the okapi sections above the memories.
        assert_eq!(hits[0]["type"], "section", "{v}");
        // n caps the merged list, not each side.
        let (_, v, _) = level_get(&base, "search?q=okapi&n=2", Some("alice-key")).await;
        assert_eq!(v["results"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn http_console_tags_count_memories_and_sections_under_a_repo_filter() {
        use crate::storage::{FileMeta, LeaseOp, RepoRow};
        let state = integration_state(test_keys());
        level_rows(&state);
        let st = &state.store;
        let row = |key: &str, start: u32| RepoRow {
            section_key: key.to_string(),
            heading_path: format!("Doc > {key}"),
            kind: "section".to_string(),
            start_line: start,
            end_line: start + 1,
            content: format!("text of {key}"),
            content_hash: format!("hash of {key}"),
            embedding: Some(axis(0)),
            model: "fixed-test-model".to_string(),
        };
        let meta = |tags: &[&str], status: &str| FileMeta {
            description: "About alpha".into(),
            tags: tags.iter().map(std::string::ToString::to_string).collect(),
            status: status.into(),
            ..Default::default()
        };
        for repo in ["notes", "other"] {
            st.repo_lease("alice", repo, "t", LeaseOp::Acquire).unwrap();
        }
        let write = |repo: &str, path: &str, rows: &[RepoRow], m: &FileMeta| {
            st.repo_write_file_meta("alice", repo, "t", path, rows, Some(m))
                .unwrap();
        };
        write(
            "notes",
            "a.md",
            &[row("A", 1), row("B", 5)],
            &meta(&["Alpha", "zeta"], ""),
        );
        write(
            "notes",
            "old.md",
            &[row("C", 1)],
            &meta(&["alpha"], "stale"),
        );
        write("other", "o.md", &[row("D", 1)], &meta(&["alpha"], ""));
        let store = Arc::clone(&state.store);
        let base = spawn_server(state).await;
        let key = Some("alice-key");
        let tag_of = |v: &Value, t: &str| -> Value {
            v["tags"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["tag"] == t)
                .cloned()
                .unwrap_or(Value::Null)
        };

        // One graph: a tag counts memories and sections; a stale file counts not.
        let (_, v, _) = level_get(&base, "overview?scopes=alice", key).await;
        assert_eq!(v["repos"], json!(["notes", "other"]));
        assert_eq!(v["sections"], 3);
        let alpha = tag_of(&v, "alpha");
        assert_eq!(
            (&alpha["count"], &alpha["mem"], &alpha["sec"]),
            (&json!(6), &json!(3), &json!(3))
        );
        assert_eq!(
            (&tag_of(&v, "zeta")["mem"], &tag_of(&v, "zeta")["sec"]),
            (&json!(0), &json!(2))
        );
        // a.md's two sections carry both tags, but one file is one item:
        // a tagged file alone does not join its tags.
        let joined = |v: &Value| -> Option<Value> {
            v["edges"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["a"] == "alpha" && e["b"] == "zeta")
                .map(|e| e["n"].clone())
        };
        assert_eq!(joined(&v), None, "{v}");
        assert!(v.get("repos_total").is_none(), "no repo nodes");
        // The repo filter: memories only, or one repo's sections.
        let (_, v, _) = level_get(&base, "overview?scopes=alice&src=memories", key).await;
        assert_eq!(tag_of(&v, "alpha")["sec"], 0);
        assert_eq!(tag_of(&v, "zeta"), Value::Null);
        let (_, v, _) = level_get(&base, "overview?scopes=alice&src=repo:other", key).await;
        assert_eq!(tag_of(&v, "alpha")["sec"], 1);
        assert_eq!(v["src"], "repo:other");

        // A tag lists its memories and sections together, labelled.
        let (_, v, _) = level_get(&base, "tag?t=alpha&scopes=alice", key).await;
        let types: Vec<&str> = v["list"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            ["memory", "memory", "memory", "section", "section", "section"]
        );
        let sec = &v["list"]["items"][3];
        assert_eq!(sec["ref"], "notes:a.md:1-2");
        assert_eq!(sec["tags"], json!(["alpha", "zeta"]));
        assert_eq!(sec["tags_source"], "author");
        assert!(sec["id"].as_str().unwrap().starts_with("s:"));
        assert_eq!(v["items"].as_array().unwrap().len(), 6);
        let (_, v, _) = level_get(&base, "tag?t=zeta&scopes=alice&src=memories", key).await;
        assert_eq!(v["error"], "no memory or section carries the tag 'zeta'");

        // The file view: frontmatter as the header, sections only.
        let (_, v, _) = level_get(
            &base,
            "file?scope=alice&repo=notes&path=a.md&scopes=alice",
            key,
        )
        .await;
        assert_eq!(v["meta"]["description"], "About alpha");
        assert_eq!(v["meta"]["tags"], json!(["alpha", "zeta"]));
        assert_eq!(v["total"], 2);

        // A second file with both tags makes the edge, counted per file.
        store
            .repo_write_file_meta(
                "alice",
                "other",
                "t",
                "p.md",
                &[row("E", 1), row("F", 5), row("G", 9)],
                Some(&meta(&["alpha", "zeta"], "")),
            )
            .unwrap();
        let (_, v, _) = level_get(&base, "overview?scopes=alice", key).await;
        assert_eq!(joined(&v), Some(json!(2)), "{v}");
        assert_eq!(v["sections"], 6);
        // The tile counts what the graph counts: no stale file, no row
        // that is not shown.
        let (_, st, _) = level_get(&base, "stats?scopes=alice", key).await;
        assert_eq!(st["stats"]["files"], v["sections"], "{st}");
    }

    /// One CORS exchange: status and the CORS headers of the answer.
    async fn cors_get(
        base: &str,
        method: reqwest::Method,
        path: &str,
        origin: &str,
    ) -> (u16, std::collections::HashMap<String, String>) {
        let resp = reqwest::Client::new()
            .request(method, format!("{base}/{path}"))
            .header("origin", origin)
            .header("x-api-key", "alice-key")
            .header("access-control-request-method", "GET")
            .header("access-control-request-headers", "x-api-key")
            .send()
            .await
            .unwrap();
        let headers = resp
            .headers()
            .iter()
            .filter(|(k, _)| k.as_str().starts_with("access-control-") || k.as_str() == "vary")
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string()))
            .collect();
        (resp.status().as_u16(), headers)
    }

    #[tokio::test]
    async fn http_console_api_has_no_cors_by_default() {
        let base = spawn_server(integration_state(test_keys())).await;
        let (status, h) = cors_get(
            &base,
            reqwest::Method::GET,
            "console/api/overview",
            "https://team.example",
        )
        .await;
        assert_eq!(status, 200);
        assert!(h.is_empty(), "{h:?}");
        let (status, h) = cors_get(
            &base,
            reqwest::Method::OPTIONS,
            "console/api/overview",
            "https://team.example",
        )
        .await;
        assert_ne!(status, 204);
        assert!(h.is_empty(), "{h:?}");
    }

    #[tokio::test]
    async fn http_console_api_allows_only_listed_origins() {
        let mut state = integration_state(test_keys());
        state.console_origins = Arc::new(vec!["https://team.example".to_string()]);
        let base = spawn_server(state).await;
        let ok = "https://team.example";

        let (status, h) = cors_get(&base, reqwest::Method::GET, "console/api/stats", ok).await;
        assert_eq!(status, 200);
        assert_eq!(h["access-control-allow-origin"], ok);
        assert!(h["vary"].to_lowercase().contains("origin"), "{h:?}");
        assert!(h["access-control-expose-headers"].contains("server-timing"));
        assert!(!h.contains_key("access-control-allow-credentials"));

        let (status, h) = cors_get(&base, reqwest::Method::OPTIONS, "console/api/search", ok).await;
        assert_eq!(status, 204);
        assert_eq!(h["access-control-allow-origin"], ok);
        assert!(h["access-control-allow-headers"].contains("x-api-key"));
        assert!(h["access-control-allow-methods"].contains("GET"));

        // Another origin, or a route outside the console API, gets nothing.
        for (method, path, origin) in [
            (
                reqwest::Method::GET,
                "console/api/overview",
                "https://evil.example",
            ),
            (
                reqwest::Method::OPTIONS,
                "console/api/overview",
                "https://evil.example",
            ),
            (reqwest::Method::GET, "console", ok),
            (reqwest::Method::OPTIONS, "mcp", ok),
        ] {
            let (_, h) = cors_get(&base, method.clone(), path, origin).await;
            assert!(
                !h.contains_key("access-control-allow-origin"),
                "{method} {path} {origin}: {h:?}"
            );
        }
    }

    // ---------------- share into a team scope --------------------------------

    /// A key that writes `me`, shares into `team`, and reads `team` only when
    /// `reads_team`.
    fn sharer(reads_team: bool) -> Principal {
        let mut p = principal("me", if reads_team { &["team"] } else { &[] });
        p.share_scope = Some("team".into());
        p
    }

    /// A team member's key: writes and reads `team`.
    fn team_key() -> Principal {
        principal("team", &[])
    }

    async fn share(state: &AppState, p: &Principal, args: Value) -> Result<Value, String> {
        let mut args = args;
        args["operation"] = json!("share");
        call_tool(state, p, "memory", args).await
    }

    async fn team_copy(state: &AppState, id: &str) -> Value {
        call_tool(
            state,
            &team_key(),
            "memory",
            json!({"operation": "get", "id": id}),
        )
        .await
        .unwrap()
    }

    async fn create_as(state: &AppState, p: &Principal, content: &str) -> String {
        let out = call_tool(
            state,
            p,
            "memory",
            json!({"operation": "create", "content": content, "category": "insights",
                   "tags": ["gateway", "ports"], "metadata": {"private": "note"}}),
        )
        .await
        .unwrap();
        out["id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn share_copies_a_live_memory_into_the_share_scope() {
        let state = integration_state(test_keys());
        let me = sharer(true);
        let src = create_as(&state, &me, "the gateway listens on port 8080").await;

        let out = share(&state, &me, json!({"id": src})).await.unwrap();
        assert_eq!(out["shared"], true, "{out}");
        let copy_id = out["provenance"]["copy_id"].as_str().unwrap().to_string();
        let copy = &call_tool(
            &state,
            &me,
            "memory",
            json!({"operation": "get", "id": copy_id, "scopes": ["team"]}),
        )
        .await
        .unwrap();
        assert_ne!(copy_id, src);
        assert_eq!(copy["scope"], "team");
        assert_eq!(copy["content"], "the gateway listens on port 8080");
        assert_eq!(copy["category"], "insights");
        assert_eq!(copy["tags"], json!(["gateway", "ports"]));
        // Metadata is not copied and provenance stays out of it.
        assert_eq!(copy["metadata"], json!({}));
        assert_eq!(out["provenance"]["source_id"], json!(src));
        assert_eq!(out["provenance"]["source_scope"], "me");
        assert_eq!(out["provenance"]["dest_scope"], "team");
        assert_eq!(out["provenance"]["copy_id"], json!(copy_id));
        assert!(out["provenance"]["shared_at"].as_str().unwrap().len() >= 20);
        // The copy carries an embedding: it is searchable in the team scope.
        let team_rows = state.store.embeddings_in("team").unwrap();
        assert_eq!(
            team_rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            [copy_id.as_str()]
        );
        // The source is untouched.
        let got = call_tool(
            &state,
            &me,
            "memory",
            json!({"operation": "get", "id": src}),
        )
        .await
        .unwrap();
        assert_eq!(got["scope"], "me");
        assert_eq!(got["archived"], false);
        assert_eq!(got["metadata"], json!({"private": "note"}));
    }

    /// A publish-only key (s= without r=team) must not read the team's
    /// later edits of its copy by sharing again. Every share answers with a
    /// receipt (ids, time), never the copy itself.
    #[tokio::test]
    async fn a_repeated_share_returns_a_receipt_not_the_team_copy() {
        let state = integration_state(test_keys());
        let publisher = sharer(false);
        let src = create_as(&state, &publisher, "the gateway listens on port 8080").await;
        let first = share(&state, &publisher, json!({"id": src})).await.unwrap();
        let copy_id = first["provenance"]["copy_id"].as_str().unwrap().to_string();
        call_tool(
            &state,
            &team_key(),
            "memory",
            json!({"operation": "update", "id": copy_id,
                   "content": "team secret: the gateway moved to port 9443"}),
        )
        .await
        .unwrap();

        let again = share(&state, &publisher, json!({"id": src})).await.unwrap();
        assert_eq!(again["shared"], false, "{again}");
        assert!(
            !again.to_string().contains("9443"),
            "team edit leaked: {again}"
        );
        assert!(again.get("memory").is_none(), "{again}");
        for out in [&first, &again] {
            assert_eq!(out["provenance"]["copy_id"], json!(copy_id), "{out}");
            assert_eq!(out["provenance"]["source_id"], json!(src), "{out}");
            assert!(out["provenance"]["shared_at"].as_str().unwrap().len() >= 20);
        }
    }

    #[tokio::test]
    async fn the_copy_is_readable_only_with_r_on_the_team_scope() {
        let state = integration_state(test_keys());
        let reader = sharer(true);
        let publisher = sharer(false);
        let src = create_as(&state, &publisher, "the gateway listens on port 8080").await;
        let out = share(&state, &publisher, json!({"id": src})).await.unwrap();
        let copy_id = out["provenance"]["copy_id"].as_str().unwrap().to_string();

        // s= grants no reads: the publisher cannot read its own copy back.
        let err = call_tool(
            &state,
            &publisher,
            "memory",
            json!({"operation": "get", "id": copy_id, "scopes": ["team"]}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("memory not found"), "{err}");
        let list = call_tool(
            &state,
            &publisher,
            "memory",
            json!({"operation": "list", "scopes": ["team"]}),
        )
        .await
        .unwrap();
        assert_eq!(list["count"], 1, "only the publisher's own row: {list}");
        assert_eq!(list["memories"][0]["id"], json!(src));

        // A key with r=team reads it.
        let got = call_tool(
            &state,
            &reader,
            "memory",
            json!({"operation": "get", "id": copy_id, "scopes": ["team"]}),
        )
        .await
        .unwrap();
        assert_eq!(got["scope"], "team");
        let hits = call_tool(
            &state,
            &reader,
            "search",
            json!({"query": "gateway port", "scopes": ["team"]}),
        )
        .await
        .unwrap();
        assert!(hits.to_string().contains(&copy_id), "{hits}");
    }

    #[tokio::test]
    async fn share_is_refused_without_the_grant_or_with_a_target() {
        let state = integration_state(test_keys());
        let plain = principal("me", &["team"]);
        let src = create_as(&state, &plain, "a fact").await;
        let err = share(&state, &plain, json!({"id": src})).await.unwrap_err();
        assert!(err.contains("this key has no share scope"), "{err}");

        let me = sharer(true);
        for target in ["target", "scope", "to", "destination"] {
            let err = share(&state, &me, json!({"id": src, target: "other"}))
                .await
                .unwrap_err();
            assert!(err.contains(&format!("no '{target}' argument")), "{err}");
        }
        let err = share(&state, &me, json!({})).await.unwrap_err();
        assert!(err.contains("'id' is required for 'share'"), "{err}");
        // Nothing reached the team scope.
        assert_eq!(
            state
                .store
                .stats(&["team".to_string()])
                .unwrap()
                .total_memories,
            0
        );
    }

    #[tokio::test]
    async fn share_needs_a_live_source_in_the_write_scope() {
        let state = integration_state(test_keys());
        let me = sharer(true);
        // Another scope's row, even one the key may read, is not a source.
        let theirs = create_as(&state, &team_key(), "a team fact").await;
        let other = create_as(&state, &principal("elsewhere", &[]), "not mine").await;
        // An archived source of the key's own scope.
        let archived = create_as(&state, &me, "an archived fact").await;
        call_tool(
            &state,
            &me,
            "memory",
            json!({"operation": "update", "id": archived, "archived": true}),
        )
        .await
        .unwrap();
        for id in [
            theirs.as_str(),
            other.as_str(),
            archived.as_str(),
            "no-such-id",
        ] {
            let err = share(&state, &me, json!({"id": id})).await.unwrap_err();
            assert_eq!(err, format!("memory not found: {id}"));
        }
        assert_eq!(
            state
                .store
                .stats(&["team".to_string()])
                .unwrap()
                .total_memories,
            1
        );
    }

    #[tokio::test]
    async fn a_reshare_writes_nothing_until_the_copy_is_hard_deleted() {
        let state = integration_state(test_keys());
        let me = sharer(true);
        let src = create_as(&state, &me, "the gateway listens on port 8080").await;
        let first = share(&state, &me, json!({"id": src})).await.unwrap();
        let copy_id = first["provenance"]["copy_id"].as_str().unwrap().to_string();

        // A team edit of the copy is never overwritten by a re-share, even
        // after the source changed.
        call_tool(
            &state,
            &team_key(),
            "memory",
            json!({"operation": "update", "id": copy_id, "tags": ["edited"]}),
        )
        .await
        .unwrap();
        call_tool(
            &state,
            &me,
            "memory",
            json!({"operation": "update", "id": src, "content": "the gateway moved to 9090"}),
        )
        .await
        .unwrap();
        let again = share(&state, &me, json!({"id": src})).await.unwrap();
        assert_eq!(again["shared"], false, "{again}");
        assert_eq!(again["provenance"]["copy_id"], json!(copy_id));
        let copy = team_copy(&state, &copy_id).await;
        assert_eq!(copy["tags"], json!(["edited"]));
        assert_eq!(copy["content"], "the gateway listens on port 8080");
        assert_eq!(again["provenance"], first["provenance"]);

        // An archived copy still blocks a new share.
        call_tool(
            &state,
            &team_key(),
            "memory",
            json!({"operation": "update", "id": copy_id, "archived": true}),
        )
        .await
        .unwrap();
        let blocked = share(&state, &me, json!({"id": src})).await.unwrap();
        assert_eq!(blocked["shared"], false);
        assert_eq!(blocked["provenance"]["copy_id"], json!(copy_id));
        assert_eq!(team_copy(&state, &copy_id).await["archived"], true);

        // A hard-deleted copy allows a new one, with the current content.
        let del = call_tool(
            &state,
            &team_key(),
            "memory",
            json!({"operation": "delete", "id": copy_id}),
        )
        .await
        .unwrap();
        assert_eq!(del["deleted"], true);
        let fresh = share(&state, &me, json!({"id": src})).await.unwrap();
        assert_eq!(fresh["shared"], true);
        assert_ne!(fresh["provenance"]["copy_id"], json!(copy_id));
        let fresh_id = fresh["provenance"]["copy_id"].as_str().unwrap();
        assert_eq!(
            team_copy(&state, fresh_id).await["content"],
            "the gateway moved to 9090"
        );
    }

    #[tokio::test]
    async fn a_legacy_source_without_an_embedding_is_embedded_first() {
        let state = integration_state(test_keys());
        let me = sharer(true);
        let legacy = state
            .store
            .create("me", "an old fact", "insights", &[], json!({}), None)
            .unwrap();
        let out = share(&state, &me, json!({"id": legacy.id})).await.unwrap();
        assert_eq!(out["shared"], true);
        let rows = state.store.embeddings_in("team").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].embedding.as_ref(), axis(0).as_slice());
    }

    #[tokio::test]
    async fn a_share_never_archives_a_team_row_nor_loses_to_one() {
        // Write-time dedup off: only the maintenance worker could archive.
        let state = band_state(0.0, 0.0);
        let me = sharer(true);
        let team = team_key();
        let fact = "the gateway listens on port 8080";
        // FixedProvider: every row gets axis(0), so all pairs are cosine 1.
        let team_row = create_as(&state, &team, fact).await;
        std::thread::sleep(std::time::Duration::from_millis(5));
        let src = create_as(&state, &me, fact).await;
        let out = share(&state, &me, json!({"id": src})).await.unwrap();
        let copy_id = out["provenance"]["copy_id"].as_str().unwrap().to_string();
        assert!(out.get("superseded").is_none() && out.get("linked").is_none());
        // Deleting the personal source keeps the copy's provenance, so the
        // copy stays protected and cannot be shared again from a dead id.
        call_tool(
            &state,
            &me,
            "memory",
            json!({"operation": "delete", "id": src}),
        )
        .await
        .unwrap();
        let err = share(&state, &me, json!({"id": src})).await.unwrap_err();
        assert_eq!(err, format!("memory not found: {src}"));

        let mcfg = crate::maintenance::MaintenanceConfig {
            enabled: true,
            archive_threshold: 0.85,
            link_threshold: 0.80,
            slice_rows: 100,
            tick: std::time::Duration::from_secs(30),
            budget: std::time::Duration::from_secs(5),
            section_budget: std::time::Duration::from_secs(5),
            model: "fixed-test-model".to_string(),
        };
        for _ in 0..3 {
            crate::maintenance::run_slice(&state.store, &mcfg).unwrap();
        }
        let live = |id: &str| {
            !state
                .store
                .get(&["team".to_string()], id)
                .unwrap()
                .unwrap()
                .archived
        };
        // The copy is newer and a perfect twin, yet the team row survives.
        assert!(
            live(&team_row),
            "the worker archived a team row for a share"
        );
        assert!(live(&copy_id));

        // A later team write never archives the copy either: both stay live
        // and the pair is linked (loser-side guard).
        std::thread::sleep(std::time::Duration::from_millis(5));
        let state_on = AppState {
            dedup_threshold: 0.85,
            link_threshold: 0.80,
            ..state.clone()
        };
        let newer = call_tool(
            &state_on,
            &team,
            "memory",
            json!({"operation": "create", "content": fact, "category": "insights"}),
        )
        .await
        .unwrap();
        let superseded: Vec<String> =
            serde_json::from_value(newer["superseded"].clone()).unwrap_or_default();
        assert!(!superseded.contains(&copy_id), "{newer}");
        let linked: Vec<String> = serde_json::from_value(newer["linked"].clone()).unwrap();
        assert!(linked.contains(&copy_id), "{newer}");
        assert!(live(&copy_id));
    }

    // ---------------- read-only keys (no w=) ---------------------------------

    /// `alice-key` writes alice; `ro-key` only reads alice (a team client's key).
    fn read_only_keys() -> KeyMap {
        use crate::auth::hash_key;
        KeyMap::parse(&format!(
            "{}:w=alice;{}:r=alice",
            hash_key("alice-key"),
            hash_key("ro-key"),
        ))
        .unwrap()
    }

    async fn mcp_call(base: &str, key: &str, args: Value) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": args});
        let resp = reqwest::Client::new()
            .post(format!("{base}/mcp"))
            .header("x-api-key", key)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        resp.json::<Value>().await.unwrap()["result"].clone()
    }

    fn tool_text(result: &Value) -> String {
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn http_a_read_only_key_reads_but_every_memory_write_is_refused() {
        let state = integration_state(read_only_keys());
        let store = state.store.clone();
        let base = spawn_server(state).await;
        let created = mcp_call(
            &base,
            "alice-key",
            json!({"name": "memory", "arguments": {"operation": "create",
                "content": "the gateway listens on 8080", "category": "insights"}}),
        )
        .await;
        let id = serde_json::from_str::<Value>(&tool_text(&created)).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let writes = [
            json!({"operation": "create", "content": "a new fact", "category": "insights"}),
            json!({"operation": "update", "id": id, "content": "changed"}),
            json!({"operation": "update", "id": id, "tags": ["x"]}),
            json!({"operation": "update", "id": id, "archived": true}),
            json!({"operation": "delete", "id": id}),
            json!({"operation": "share", "id": id}),
        ];
        for args in writes {
            let r = mcp_call(
                &base,
                "ro-key",
                json!({"name": "memory", "arguments": args}),
            )
            .await;
            assert_eq!(r["isError"], true, "{args} -> {r}");
            assert!(tool_text(&r).contains("read-only"), "{args} -> {r}");
        }
        let alice = vec!["alice".to_string()];
        assert_eq!(store.stats(&alice).unwrap().total_memories, 1);
        let row = store.get(&alice, &id).unwrap().expect("still there");
        assert_eq!(row.content, "the gateway listens on 8080");
        assert!(row.tags.is_empty());
        assert!(!row.archived);

        // Reads work on the r= scope without naming it.
        let reads = [
            json!({"name": "memory", "arguments": {"operation": "get", "id": id}}),
            json!({"name": "memory", "arguments": {"operation": "list"}}),
            json!({"name": "search", "arguments": {"query": "gateway port"}}),
            json!({"name": "stats", "arguments": {}}),
        ];
        for args in reads {
            let r = mcp_call(&base, "ro-key", args.clone()).await;
            assert_eq!(r["isError"], false, "{args} -> {r}");
        }
        let r = mcp_call(
            &base,
            "ro-key",
            json!({"name": "search", "arguments": {"query": "gateway port"}}),
        )
        .await;
        assert!(tool_text(&r).contains(&id), "{r}");
    }

    #[tokio::test]
    async fn http_a_read_only_key_cannot_write_the_repo_index() {
        let base = spawn_server(integration_state(read_only_keys())).await;
        let client = reqwest::Client::new();
        let post = |key: &'static str, path: &'static str, body: Value| {
            let client = client.clone();
            let base = base.clone();
            async move {
                client
                    .post(format!("{base}/repo-index/{path}"))
                    .header("x-api-key", key)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
            }
        };
        let r = post(
            "alice-key",
            "lease",
            json!({"repo": "r", "holder": "h", "op": "acquire"}),
        )
        .await;
        assert_eq!(r.status(), 200);
        let r = post(
            "alice-key",
            "marker",
            json!({"repo": "r", "holder": "h", "commit": "abc123", "dirty": []}),
        )
        .await;
        assert_eq!(r.status(), 200);

        let writes = [
            ("lease", json!({"repo": "r", "holder": "h", "op": "renew"})),
            (
                "file",
                json!({"repo": "r", "holder": "h", "path": "a.md", "rows": []}),
            ),
            (
                "delete",
                json!({"repo": "r", "holder": "h", "path": "a.md"}),
            ),
            (
                "rename",
                json!({"repo": "r", "holder": "h", "from": "a.md", "to": "b.md"}),
            ),
            (
                "marker",
                json!({"repo": "r", "holder": "h", "commit": "def456", "dirty": []}),
            ),
        ];
        for (path, body) in writes {
            for scope in [None, Some("alice")] {
                let mut body = body.clone();
                if let Some(s) = scope {
                    body["scope"] = json!(s);
                }
                let r = post("ro-key", path, body.clone()).await;
                assert_eq!(r.status(), 403, "{path} {body}");
                let text = r.text().await.unwrap();
                assert!(text.contains("read-only"), "{path}: {text}");
            }
            // A body that does not parse still gets the 403, not a 400.
            let r = client
                .post(format!("{base}/repo-index/{path}"))
                .header("x-api-key", "ro-key")
                .header("content-type", "application/json")
                .body("{not json")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403, "{path} with a malformed body");
        }

        // Reads still work, on the r= scope by default.
        for path in ["state", "hashes"] {
            let r = client
                .get(format!("{base}/repo-index/{path}?repo=r"))
                .header("x-api-key", "ro-key")
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200, "{path}");
        }
        let st: Value = client
            .get(format!("{base}/repo-index/state?repo=r"))
            .header("x-api-key", "ro-key")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["scope"], "alice");
        assert_eq!(st["commit"], "abc123", "the refused marker changed nothing");
    }

    #[tokio::test]
    async fn http_the_console_names_a_read_only_key_as_such() {
        let base = spawn_server(integration_state(read_only_keys())).await;
        let data: Value = reqwest::Client::new()
            .get(format!("{base}/console/data"))
            .header("x-api-key", "ro-key")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(data["scopes"]["write"], Value::Null);
        assert_eq!(data["scopes"]["selected"], json!(["alice"]));
    }
}
