//! Hybrid search + dedup-on-store.
//!
//! Semantic side: brute-force cosine over all stored embeddings (personal scale;
//! deliberate — no ANN index, no sqlite-vec). Keyword side: FTS5 bm25 via
//! `Store::keyword_search`.
//!
//! Scoring: final = 0.7 * semantic + 0.3 * keyword, each side in [0, 1]:
//! - semantic: cosine similarity clamped to [0, 1] (embeddings are L2-normalized).
//! - keyword: bm25 ranks mapped to [0, 1] within the candidate set (best rank -> 1.0,
//!   worst -> small positive). A memory absent from one side contributes 0 there.
//!
//! Filters (category, tags, `min_similarity` on the semantic side) are applied
//! before the final truncation to `limit`.
//!
//! Scopes: both sides read only the caller's `scopes`, and the write
//! bands (`find_related`) compare only within the ONE scope being written.

use crate::domain::SearchResult;
use crate::storage::Store;
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};

pub const SEMANTIC_WEIGHT: f32 = 0.7;
pub const KEYWORD_WEIGHT: f32 = 0.3;

impl std::fmt::Debug for SearchParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchParams").finish_non_exhaustive()
    }
}

pub struct SearchParams {
    /// Computed by the caller via `Embedder::embed_query` (keeps this module sync
    /// and network-free).
    pub query_embedding: Vec<f32>,
    pub query_text: String,
    pub category: Option<String>,
    /// Memory must contain ALL of these tags to pass the filter.
    pub tags: Vec<String>,
    pub limit: u32,
    /// Drop results whose SEMANTIC score is below this, before truncation to
    /// `limit`. 0.0 disables the filter. Note: keyword-only hits have a
    /// semantic score of 0, so any positive value drops them.
    pub min_similarity: f32,
}

/// Cosine similarity. Returns 0.0 when either vector is all zeros or lengths differ.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

/// Map raw bm25 ranks (negative is better, best first) to keyword scores in
/// (0, 1]: best rank -> 1.0, others scaled by rank/best.
#[expect(
    clippy::cast_possible_truncation,
    reason = "rank / best is a ratio in (0, 1]; narrowing it to f32 only drops precision"
)]
fn keyword_scores(ranked: &[(String, f64)]) -> HashMap<String, f32> {
    let mut scores = HashMap::new();
    let Some(&(_, best)) = ranked.first() else {
        return scores;
    };
    for (id, rank) in ranked {
        let s = if best < 0.0 {
            ((rank / best) as f32).clamp(0.0, 1.0)
        } else {
            // Degenerate case (bm25 should be negative for matches): treat all
            // matches as equally good rather than dividing by zero.
            1.0
        };
        scores.insert(id.clone(), s);
    }
    scores
}

pub fn hybrid_search(
    store: &Store,
    scopes: &[String],
    params: &SearchParams,
) -> Result<Vec<SearchResult>> {
    let t0 = std::time::Instant::now();
    // Semantic side: brute-force cosine over every stored embedding in scope.
    let mut semantic: HashMap<String, f32> = HashMap::new();
    for (id, emb) in store.all_embeddings(scopes)? {
        let sim = cosine(&params.query_embedding, &emb).clamp(0.0, 1.0);
        if sim > 0.0 {
            semantic.insert(id, sim);
        }
    }
    let cosine_ms = t0.elapsed().as_millis();

    // Keyword side: fetch a generous candidate set so post-filtering still has
    // enough rows to fill `limit`.
    let kw_limit = params.limit.saturating_mul(10).clamp(50, 500);
    let ranked = store.keyword_search(scopes, &params.query_text, kw_limit)?;
    let keyword = keyword_scores(&ranked);
    let keyword_ms = t0.elapsed().as_millis() - cosine_ms;

    // Union of candidates, deterministic iteration order. Every score is
    // known before any row is fetched, so rank first and fetch only until
    // `limit` rows pass the row filters. On a large scope nearly every row has
    // a positive cosine, and fetching each one to sort it was most of the
    // search time. The output is unchanged: the min_similarity, category and
    // tag filters are per-row predicates, and a stable sort followed by
    // filter-then-truncate selects the same rows in the same order as
    // filter, stable sort, truncate.
    let ids: BTreeSet<&String> = semantic.keys().chain(keyword.keys()).collect();
    let mut ranked: Vec<(&String, f32, f32, f32)> = Vec::with_capacity(ids.len());
    for id in ids {
        let semantic_score = semantic.get(id).copied().unwrap_or(0.0);
        if params.min_similarity > 0.0 && semantic_score < params.min_similarity {
            continue;
        }
        let keyword_score = keyword.get(id).copied().unwrap_or(0.0);
        let score = SEMANTIC_WEIGHT * semantic_score + KEYWORD_WEIGHT * keyword_score;
        ranked.push((id, semantic_score, keyword_score, score));
    }
    ranked.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    let candidates = ranked.len();
    let rank_ms = t0.elapsed().as_millis() - cosine_ms - keyword_ms;

    let mut results = Vec::new();
    let mut fetched = 0usize;
    for (id, semantic_score, keyword_score, score) in ranked {
        if results.len() >= params.limit as usize {
            break;
        }
        fetched += 1;
        let Some(memory) = store.get(scopes, id)? else {
            continue;
        };
        if let Some(cat) = &params.category {
            if &memory.category != cat {
                continue;
            }
        }
        if !params.tags.iter().all(|t| memory.tags.contains(t)) {
            continue;
        }
        results.push(SearchResult {
            memory,
            score,
            semantic_score,
            keyword_score,
        });
    }
    tracing::info!(
        ?scopes,
        limit = params.limit,
        semantic = semantic.len(),
        keyword = keyword.len(),
        candidates,
        fetched,
        returned = results.len(),
        cosine_ms,
        keyword_ms,
        rank_ms,
        fetch_ms = t0.elapsed().as_millis() - cosine_ms - keyword_ms - rank_ms,
        "hybrid search timing"
    );
    Ok(results)
}

/// The straightforward search, kept as the test oracle for the
/// rank-first rewrite above: fetch every candidate, filter, sort, truncate.
#[cfg(test)]
fn hybrid_search_reference(
    store: &Store,
    scopes: &[String],
    params: &SearchParams,
) -> Result<Vec<SearchResult>> {
    let mut semantic: HashMap<String, f32> = HashMap::new();
    for (id, emb) in store.all_embeddings(scopes)? {
        let sim = cosine(&params.query_embedding, &emb).clamp(0.0, 1.0);
        if sim > 0.0 {
            semantic.insert(id, sim);
        }
    }
    let kw_limit = params.limit.saturating_mul(10).clamp(50, 500);
    let ranked = store.keyword_search(scopes, &params.query_text, kw_limit)?;
    let keyword = keyword_scores(&ranked);

    // Union of candidates, deterministic iteration order.
    let ids: BTreeSet<&String> = semantic.keys().chain(keyword.keys()).collect();

    let mut results = Vec::new();
    for id in ids {
        let Some(memory) = store.get(scopes, id)? else {
            continue;
        };
        if let Some(cat) = &params.category {
            if &memory.category != cat {
                continue;
            }
        }
        if !params.tags.iter().all(|t| memory.tags.contains(t)) {
            continue;
        }
        let semantic_score = semantic.get(id).copied().unwrap_or(0.0);
        if params.min_similarity > 0.0 && semantic_score < params.min_similarity {
            continue;
        }
        let keyword_score = keyword.get(id).copied().unwrap_or(0.0);
        results.push(SearchResult {
            memory,
            score: SEMANTIC_WEIGHT * semantic_score + KEYWORD_WEIGHT * keyword_score,
            semantic_score,
            keyword_score,
        });
    }
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results.truncate(params.limit as usize);
    Ok(results)
}

/// One existing row that sits close to a row being written.
#[derive(Debug, Clone, PartialEq)]
pub struct Related {
    pub id: String,
    pub created_at: String,
    pub similarity: f32,
}

/// Write-path band input: every LIVE row whose cosine against `embedding` is
/// at or above `min_similarity`, best first, excluding `skip_id`.
///
/// Newest wins: refusing the incoming write would let a stale fact beat its
/// correction, and would disagree with the maintenance worker, which archives
/// the older side. The bands need the whole neighbourhood rather than one hit,
/// because a write can supersede a cluster and a cluster collapses to one
/// survivor.
///
/// Archived rows are excluded: superseding something already superseded would
/// churn `superseded_by` for no gain. A `min_similarity <= 0.0` disables the
/// check entirely, which is the kill switch behind `MEM0RI4N_DEDUP_THRESHOLD=0`.
///
/// Only rows of `scope` are candidates: a write never archives or links
/// another scope's row, however close it is.
pub fn find_related(
    store: &Store,
    scope: &str,
    embedding: &[f32],
    skip_id: Option<&str>,
    min_similarity: f32,
) -> Result<Vec<Related>> {
    if min_similarity <= 0.0 {
        return Ok(Vec::new());
    }
    let mut out: Vec<Related> = Vec::new();
    for row in store.embeddings_in(scope)? {
        let (id, created_at) = (row.id, row.created_at);
        if skip_id == Some(id.as_str()) {
            continue;
        }
        let similarity = cosine(embedding, &row.embedding);
        if similarity >= min_similarity {
            out.push(Related {
                id,
                created_at,
                similarity,
            });
        }
    }
    out.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(out)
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
    use std::sync::Arc;

    const DIM: usize = 768;

    fn one_hot(i: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; DIM];
        v[i] = 1.0;
        v
    }

    /// Unit vector `w` of the way from axis `a` toward axis `b`, so cosine
    /// against `one_hot(a)` is a predictable value strictly between 0 and 1.
    fn tilted(a: usize, b: usize, w: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; DIM];
        v[a] = 1.0 - w;
        v[b] = w;
        let norm = (v[a] * v[a] + v[b] * v[b]).sqrt();
        v[a] /= norm;
        v[b] /= norm;
        v
    }

    fn mem_store() -> Store {
        Store::open(":memory:").expect("open in-memory store")
    }

    fn params(query_embedding: Vec<f32>, query_text: &str) -> SearchParams {
        SearchParams {
            query_embedding,
            query_text: query_text.to_string(),
            category: None,
            tags: Vec::new(),
            limit: 10,
            min_similarity: 0.0,
        }
    }

    #[test]
    fn cosine_basics() {
        let a = [1.0f32, 0.0, 0.0];
        let b = [0.0f32, 1.0, 0.0];
        assert!((cosine(&a, &a) - 1.0).abs() < 1e-6);
        assert!(cosine(&a, &b).abs() < 1e-6);
        // Zero vector -> 0.0.
        assert_eq!(cosine(&a, &[0.0, 0.0, 0.0]), 0.0);
        // Length mismatch -> 0.0.
        assert_eq!(cosine(&a, &[1.0, 0.0]), 0.0);
        // Anti-parallel is -1 before any clamping.
        assert!((cosine(&a, &[-1.0, 0.0, 0.0]) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn hybrid_semantic_close_outranks_keyword_only() {
        let store = mem_store();
        let semantic_hit = store
            .create(
                H,
                "banana smoothie recipe",
                "insights",
                &[],
                json!({}),
                Some(&one_hot(0)),
            )
            .unwrap();
        let keyword_hit = store
            .create(
                H,
                "quarterly report numbers",
                "insights",
                &[],
                json!({}),
                Some(&one_hot(1)),
            )
            .unwrap();

        // Query embedding matches the smoothie memory; query text only matches
        // the report memory.
        let results = hybrid_search(&store, &h(), &params(one_hot(0), "report")).unwrap();
        assert_eq!(results.len(), 2);

        assert_eq!(results[0].memory.id, semantic_hit.id);
        assert!((results[0].semantic_score - 1.0).abs() < 1e-5);
        assert_eq!(results[0].keyword_score, 0.0);
        assert!((results[0].score - SEMANTIC_WEIGHT).abs() < 1e-5);

        assert_eq!(results[1].memory.id, keyword_hit.id);
        assert_eq!(results[1].semantic_score, 0.0);
        assert!((results[1].keyword_score - 1.0).abs() < 1e-5);
        assert!((results[1].score - KEYWORD_WEIGHT).abs() < 1e-5);
    }

    #[test]
    fn hybrid_filters_and_limit() {
        let store = mem_store();
        let fact = store
            .create(
                H,
                "alpha note",
                "insights",
                &["work".to_string(), "urgent".to_string()],
                json!({}),
                Some(&one_hot(0)),
            )
            .unwrap();
        let goal = store
            .create(
                H,
                "alpha plan",
                "projects",
                &["home".to_string()],
                json!({}),
                Some(&one_hot(2)),
            )
            .unwrap();

        // No filters: both match the keyword "alpha".
        let results = hybrid_search(&store, &h(), &params(one_hot(0), "alpha")).unwrap();
        assert_eq!(results.len(), 2);

        let mut p = params(one_hot(0), "alpha");
        p.category = Some("projects".to_string());
        let results = hybrid_search(&store, &h(), &p).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory.id, goal.id);

        // Tags filter requires ALL tags.
        let mut p = params(one_hot(0), "alpha");
        p.tags = vec!["work".to_string(), "urgent".to_string()];
        let results = hybrid_search(&store, &h(), &p).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory.id, fact.id);

        let mut p = params(one_hot(0), "alpha");
        p.tags = vec!["work".to_string(), "home".to_string()];
        assert!(hybrid_search(&store, &h(), &p).unwrap().is_empty());

        // Limit respected, best result kept.
        let mut p = params(one_hot(0), "alpha");
        p.limit = 1;
        let results = hybrid_search(&store, &h(), &p).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory.id, fact.id);
    }

    #[test]
    fn min_similarity_gates_the_semantic_side() {
        let store = mem_store();
        // Semantic score 1.0 for the strong hit, ~0.6 for the weak one.
        let strong = store
            .create(
                H,
                "strong match",
                "insights",
                &[],
                json!({}),
                Some(&one_hot(0)),
            )
            .unwrap();
        let mut weak_emb = vec![0.0f32; DIM];
        weak_emb[0] = 0.6;
        weak_emb[1] = 0.8; // unit length, cosine vs one_hot(0) = 0.6
        let weak = store
            .create(H, "weak match", "insights", &[], json!({}), Some(&weak_emb))
            .unwrap();
        // Keyword-only hit: orthogonal embedding, matches the query text.
        let keyword_only = store
            .create(
                H,
                "report numbers",
                "insights",
                &[],
                json!({}),
                Some(&one_hot(1)),
            )
            .unwrap();

        // min_similarity 0 keeps everything (filter off).
        let results = hybrid_search(&store, &h(), &params(one_hot(0), "report")).unwrap();
        assert_eq!(results.len(), 3);

        // 0.5 keeps strong (1.0) and weak (0.6), drops the keyword-only hit
        // (semantic 0) even though its keyword score is 1.0.
        let mut p = params(one_hot(0), "report");
        p.min_similarity = 0.5;
        let results = hybrid_search(&store, &h(), &p).unwrap();
        let ids: Vec<&str> = results.iter().map(|r| r.memory.id.as_str()).collect();
        assert_eq!(ids, [strong.id.as_str(), weak.id.as_str()]);
        assert!(!ids.contains(&keyword_only.id.as_str()));

        // 0.7 drops the weak hit too.
        let mut p = params(one_hot(0), "report");
        p.min_similarity = 0.7;
        let results = hybrid_search(&store, &h(), &p).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory.id, strong.id);
    }

    #[test]
    fn find_related_returns_the_neighbourhood_best_first() {
        let store = mem_store();
        let a = store
            .create(H, "original", "insights", &[], json!({}), Some(&one_hot(0)))
            .unwrap();
        let b = store
            .create(
                H,
                "near",
                "insights",
                &[],
                json!({}),
                Some(&tilted(0, 1, 0.3)),
            )
            .unwrap();
        store
            .create(H, "far", "insights", &[], json!({}), Some(&one_hot(2)))
            .unwrap();

        let found = find_related(&store, H, &one_hot(0), None, 0.5).unwrap();
        let ids: Vec<&str> = found.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec![a.id.as_str(), b.id.as_str()]);
        assert!(found[0].similarity > found[1].similarity);
        // created_at comes back because the bands need it for the tie-break.
        assert!(!found[0].created_at.is_empty());
    }

    #[test]
    fn find_related_skips_self_and_archived_rows() {
        let store = mem_store();
        let me = store
            .create(H, "me", "insights", &[], json!({}), Some(&one_hot(0)))
            .unwrap();
        let other = store
            .create(H, "other", "insights", &[], json!({}), Some(&one_hot(0)))
            .unwrap();

        // Without a skip, the twin is visible.
        assert_eq!(
            find_related(&store, H, &one_hot(0), None, 0.9)
                .unwrap()
                .len(),
            2
        );
        // Skipping self leaves only the twin.
        let found = find_related(&store, H, &one_hot(0), Some(&me.id), 0.9).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, other.id);

        // An archived row is invisible to the bands.
        store
            .archive_superseded(H, &other.id, &me.id, 0.99)
            .unwrap();
        assert!(find_related(&store, H, &one_hot(0), Some(&me.id), 0.9)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn find_related_threshold_zero_is_the_kill_switch() {
        let store = mem_store();
        store
            .create(H, "original", "insights", &[], json!({}), Some(&one_hot(0)))
            .unwrap();
        // A perfect match still returns nothing when the check is disabled.
        assert!(find_related(&store, H, &one_hot(0), None, 0.0)
            .unwrap()
            .is_empty());
        assert!(find_related(&store, H, &one_hot(0), None, -1.0)
            .unwrap()
            .is_empty());
    }

    /// Synthetic store for the timing test: `n` rows of 768-dim unit vectors
    /// that share a common direction, so pairwise cosine sits near 0.6 like
    /// a typical store (a pure random set would put half the rows below 0 and
    /// hide the per-candidate cost). Deterministic xorshift, no extra crate.
    fn synthetic_vectors(n: usize, seed: u64) -> Vec<Vec<f32>> {
        let mut state = seed | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0
        };
        let common: Vec<f32> = (0..DIM).map(|_| next()).collect();
        (0..n)
            .map(|_| {
                let v: Vec<f32> = common.iter().map(|c| 1.25 * c + next()).collect();
                let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                v.into_iter().map(|x| x / norm).collect()
            })
            .collect()
    }

    /// Timing, not a pass/fail check: `cargo test --release -- --ignored
    /// search_timing_50k --nocapture`. File-backed, like production.
    #[test]
    #[ignore = "benchmark: run by hand with --release -- --ignored"]
    fn search_timing_50k() {
        let n: usize = std::env::var("MEM0RI4N_BENCH_ROWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(50_000);
        let dir = std::env::temp_dir().join(format!("mem0ri4n-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bench.db");
        let _ = std::fs::remove_file(&path);
        let store = Store::open(path.to_str().unwrap()).unwrap();
        let vectors = synthetic_vectors(n + 1, 42);
        let t = std::time::Instant::now();
        store.exec_raw("BEGIN").unwrap();
        for (i, v) in vectors[..n].iter().enumerate() {
            store
                .create(
                    H,
                    &format!("note {i} about topic {}", i % 97),
                    "insights",
                    &[],
                    json!({}),
                    Some(v),
                )
                .unwrap();
        }
        store.exec_raw("COMMIT").unwrap();
        eprintln!(
            "bench: inserted {n} rows of {DIM} dims in {:?}",
            t.elapsed()
        );
        let query = vectors[n].clone();
        let p = SearchParams {
            limit: 10,
            ..params(query.clone(), "note topic 5")
        };
        let t = std::time::Instant::now();
        store.warm_vectors().unwrap();
        eprintln!("bench: first vector load {:?}", t.elapsed());
        for round in 0..3 {
            let t = std::time::Instant::now();
            let all = store.all_embeddings(&h()).unwrap();
            let load = t.elapsed();
            let t = std::time::Instant::now();
            let positive = all.iter().filter(|(_, e)| cosine(&query, e) > 0.0).count();
            let cos = t.elapsed();
            let t = std::time::Instant::now();
            let kw = store.keyword_search(&h(), &p.query_text, 100).unwrap();
            let kws = t.elapsed();
            eprintln!(
                "bench: round {round}: all_embeddings {load:?} ({} rows), cosine {cos:?} ({positive} > 0), keyword_search {kws:?} ({} hits)",
                all.len(),
                kw.len()
            );
            let t = std::time::Instant::now();
            let results = hybrid_search(&store, &h(), &p).unwrap();
            let search = t.elapsed();
            let t = std::time::Instant::now();
            let related = find_related(&store, H, &query, None, 0.85).unwrap();
            let bands = t.elapsed();
            eprintln!(
                "bench: round {round}: hybrid_search {search:?} (results {}), find_related {bands:?} (related {})",
                results.len(),
                related.len()
            );
        }
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_and_band_scores_are_bit_identical_to_the_disk_vectors() {
        let store = mem_store();
        let vectors = synthetic_vectors(40, 7);
        for (i, v) in vectors[..39].iter().enumerate() {
            store
                .create(H, &format!("note {i}"), "insights", &[], json!({}), Some(v))
                .unwrap();
        }
        let query = vectors[39].clone();
        // Warm first, then write more, so both the build and the per-write
        // resync are on the path being compared.
        store.warm_vectors().unwrap();
        store
            .create(
                H,
                "note late",
                "insights",
                &[],
                json!({}),
                Some(&vectors[0]),
            )
            .unwrap();

        let disk: HashMap<String, Arc<[f32]>> = store
            .disk_all_embeddings(&h())
            .unwrap()
            .into_iter()
            .collect();
        let results = hybrid_search(
            &store,
            &h(),
            &SearchParams {
                limit: 100,
                ..params(query.clone(), "zzz")
            },
        )
        .unwrap();
        assert_eq!(results.len(), disk.len());
        for r in &results {
            let want = cosine(&query, &disk[&r.memory.id]).clamp(0.0, 1.0);
            assert_eq!(
                r.semantic_score.to_bits(),
                want.to_bits(),
                "{}",
                r.memory.id
            );
        }
        let related = find_related(&store, H, &query, None, 0.01).unwrap();
        assert_eq!(related.len(), disk.len());
        for r in &related {
            assert_eq!(
                r.similarity.to_bits(),
                cosine(&query, &disk[&r.id]).to_bits()
            );
        }
    }

    /// The rank-first search must return exactly what the fetch-everything
    /// search returned, under every filter, with ties and keyword-only hits.
    #[test]
    fn rank_first_search_equals_the_reference_search() {
        let store = mem_store();
        let vectors = synthetic_vectors(60, 11);
        for (i, v) in vectors[..58].iter().enumerate() {
            let category = if i % 3 == 0 { "projects" } else { "insights" };
            let tags: Vec<String> = if i % 2 == 0 {
                vec!["even".into()]
            } else {
                vec![]
            };
            store
                .create(
                    H,
                    &format!("note {i} topic {}", i % 5),
                    category,
                    &tags,
                    json!({}),
                    Some(v),
                )
                .unwrap();
        }
        // A tie pair (identical vector and text) and keyword-only rows.
        store
            .create(
                H,
                "tied twin",
                "insights",
                &[],
                json!({}),
                Some(&vectors[58]),
            )
            .unwrap();
        store
            .create(
                H,
                "tied twin",
                "insights",
                &[],
                json!({}),
                Some(&vectors[58]),
            )
            .unwrap();
        store
            .create(H, "topic without vector", "insights", &[], json!({}), None)
            .unwrap();
        store
            .create(
                H,
                "topic 3 bare",
                "projects",
                &["even".into()],
                json!({}),
                None,
            )
            .unwrap();

        let query = vectors[59].clone();
        let mut cases = Vec::new();
        for limit in [0, 1, 3, 10, 100] {
            for (category, tags, min_similarity) in [
                (None, vec![], 0.0),
                (Some("projects".to_string()), vec![], 0.0),
                (None, vec!["even".to_string()], 0.0),
                (Some("projects".to_string()), vec!["even".to_string()], 0.0),
                (None, vec![], 0.5),
                (None, vec![], 2.0),
            ] {
                for (q, text) in [
                    (query.clone(), "topic 3"),
                    (vectors[58].clone(), "tied twin"),
                    (query.clone(), ""),
                ] {
                    cases.push(SearchParams {
                        query_embedding: q,
                        query_text: text.to_string(),
                        category: category.clone(),
                        tags: tags.clone(),
                        limit,
                        min_similarity,
                    });
                }
            }
        }
        for p in &cases {
            let got = hybrid_search(&store, &h(), p).unwrap();
            let want = hybrid_search_reference(&store, &h(), p).unwrap();
            let key = |r: &Vec<SearchResult>| {
                r.iter()
                    .map(|x| {
                        (
                            x.memory.id.clone(),
                            x.score.to_bits(),
                            x.semantic_score.to_bits(),
                            x.keyword_score.to_bits(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                key(&got),
                key(&want),
                "limit {} cat {:?} tags {:?} min {}",
                p.limit,
                p.category,
                p.tags,
                p.min_similarity
            );
        }
    }
}
