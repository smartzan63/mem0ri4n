//! Sliced maintenance worker.
//!
//! Why a background worker at all, when dedup-on-store already pays an O(n)
//! scan on every create: the write path structurally cannot see some of the
//! duplicates.
//!
//! - `update` never calls `find_duplicate`, so an edit can mint a near-twin
//!   that no gate ever inspects.
//! - The backlog predates the gate, and predates the current threshold.
//! - A threshold change re-judges nothing already written.
//! - A reembed invalidates every stored similarity, because cosines from two
//!   different vector spaces are not comparable.
//!
//! What makes it defensible is a watermark plus slicing, not a bare timer.
//! Each tick takes a bounded slice (`slice_rows` rows, or `budget`, whichever
//! comes first), so draining a whole memory backlog is thirty minutes of invisible
//! load rather than one multi-second spike on a four-core ARM host. There is no
//! separate "full sweep" path: a reembed resets the cursor and the same slow
//! drain re-derives everything.
//! Repo sections are the exception: they wait in a pending queue with their
//! own `section_budget` and a 1 s pause between slices while any wait
//! (`section_slice`), because 20k sections at memory pace took days.
//!
//! The worker archives unattended, where silent loss usually lives. Why that
//! is safe here:
//!
//! - Archiving is not deletion. The row keeps its content and comes back by
//!   clearing one flag.
//! - Every archive records `superseded_by` and the similarity that caused it,
//!   so the decision is auditable after the fact.
//! - Newest wins, so a corrected fact supersedes the stale one it corrected,
//!   which is the opposite of what the write gate does.
//! - It never merges content and never triggers a reembed. Merging needs a
//!   model and would rewrite text unattended; a reembed is a billing event
//!   under a cloud provider. Neither belongs on a timer.
//!
//! The worker has no key, so it walks every scope, but it judges each row
//! only against live rows of that row's own scope.

use crate::domain::MemoryLink;
use crate::search::cosine;
use crate::server::dot_lanes;
use crate::storage::{section_node, ArchiveOutcome, EmbRow, RepoVec, SectionLinks, Store};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CURSOR_KEY: &str = "maintenance_cursor";
const SECTION_CURSOR_KEY: &str = "maintenance_section_cursor";

/// A memory id and its vector.
type MemVec = (String, Arc<[f32]>);
const MODEL_KEY: &str = "maintenance_model";

#[derive(Debug, Clone)]
pub struct MaintenanceConfig {
    pub enabled: bool,
    /// Archive the older side of any pair at or above this cosine.
    pub archive_threshold: f32,
    /// Record (but never act on) pairs at or above this cosine and below
    /// `archive_threshold`. This is the band a human looks at.
    pub link_threshold: f32,
    pub slice_rows: u32,
    pub tick: Duration,
    pub budget: Duration,
    /// Time per slice for repo sections still waiting for their links.
    pub section_budget: Duration,
    /// Embedding model the scores belong to. A change resets the cursor and
    /// discards every stored link.
    pub model: String,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "a report of independent yes/no outcomes, serialised as one JSON object"
)]
#[derive(Debug, Default, PartialEq)]
pub struct SliceReport {
    pub scanned: usize,
    pub archived: usize,
    pub linked: usize,
    /// Pairs in the archive band left live by the archive guard.
    pub kept: usize,
    /// The cursor reached the end and wrapped back to the start.
    pub wrapped: bool,
    /// The model stamp changed, so links were discarded and the cursor reset.
    pub reset: bool,
    /// Rows taken off the dirty queue this slice.
    pub drained: usize,
    /// Repo sections compared this slice.
    pub sections_scanned: usize,
    /// Section links recorded or refreshed (either end a section).
    pub section_links: usize,
    /// The section cursor reached the end and wrapped.
    pub sections_wrapped: bool,
    /// Sections still wait for their links after this slice.
    pub sections_pending: bool,
}

/// Run one bounded slice. Synchronous and self-contained so it can be driven
/// by a test directly instead of only by the timer.
pub fn run_slice(store: &Store, cfg: &MaintenanceConfig) -> Result<SliceReport> {
    let started = Instant::now();
    let mut report = SliceReport::default();

    // A model change makes every stored score meaningless. Drop the links and
    // re-derive from zero rather than mixing two spaces in one table.
    let stamp = store.meta_get(MODEL_KEY)?;
    if stamp.as_deref() != Some(cfg.model.as_str()) {
        store.clear_links()?;
        store.clear_repo_links()?;
        store.meta_set(CURSOR_KEY, "0")?;
        store.meta_set(SECTION_CURSOR_KEY, "0")?;
        store.meta_set(MODEL_KEY, &cfg.model)?;
        report.reset = true;
    }

    let cursor: i64 = store
        .meta_get(CURSOR_KEY)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    // One snapshot per slice, not per row: loading dominates the cosines.
    // Grouped by scope, because a row is only ever judged against its own.
    let mut by_scope: HashMap<String, Vec<EmbRow>> = HashMap::new();
    for row in store.embeddings_after(0, u32::MAX)? {
        by_scope.entry(row.scope.clone()).or_default().push(row);
    }
    let empty: Vec<EmbRow> = Vec::new();
    // Rows archived inside THIS slice. The snapshot above is already stale for
    // them, and without this a row could supersede something already gone.
    let mut gone: HashSet<String> = HashSet::new();

    // The dirty queue comes FIRST. These are rows whose band pass
    // failed on the write path, so they are stored and unjudged; the cursor
    // might not reach them for a full pass. Draining here also means the queue
    // cannot grow without bound while the sweep grinds on.
    //
    // Dequeued whether or not judging found anything: the queue records "this
    // needs looking at", not "this is a duplicate". A row that turns out to be
    // unique is finished, not pending.
    let queued = store.dirty_batch(cfg.slice_rows)?;
    if !queued.is_empty() {
        for row in store.embeddings_for(&queued)? {
            let peers = by_scope.get(&row.scope).unwrap_or(&empty);
            judge_row(store, cfg, &row, peers, &mut gone, &mut report)?;
            if started.elapsed() >= cfg.budget {
                break;
            }
        }
        report.drained = store.dequeue_dirty(&queued)?;
    }

    let slice = store.embeddings_after(cursor, cfg.slice_rows)?;
    if slice.is_empty() {
        store.meta_set(CURSOR_KEY, "0")?;
        report.wrapped = true;
        section_slice(store, cfg, &mut report)?;
        return Ok(report);
    }

    let mut last_rowid = cursor;

    for row in &slice {
        last_rowid = row.rowid;
        let peers = by_scope.get(&row.scope).unwrap_or(&empty);
        judge_row(store, cfg, row, peers, &mut gone, &mut report)?;
        // Checked between rows, so worst-case overshoot is a single row.
        if started.elapsed() >= cfg.budget {
            break;
        }
    }

    store.meta_set(CURSOR_KEY, &last_rowid.to_string())?;
    section_slice(store, cfg, &mut report)?;
    Ok(report)
}

/// Links a section keeps at most (either end counts): the strongest. A
/// section in a dense part of a repo meets dozens of others at the link
/// threshold, and the graph only ever draws a few per node.
pub const SECTION_LINKS_MAX: usize = 5;
/// Sections compared per step: each other vector is read once per block
/// and stays in cache while the block's dots are taken.
const SECTION_BLOCK: usize = 64;
/// Sections per refresh step: small, so a refresh slice on a slow host stays
/// near `budget` (a 64-section block is over a second there).
const REFRESH_BLOCK: usize = 4;
/// The pause between slices while sections still wait for their links.
const CATCH_UP_PAUSE: Duration = Duration::from_secs(1);

/// The repo section part of a slice. First the sections still pending
/// (new, re-embedded, or from before the cap) within `section_budget`, so a
/// fresh index of 20k sections is linked within minutes and not days; then,
/// with nothing pending, a refresh of the next sections after the section
/// cursor within `budget`, which picks up memories written since. At least
/// one block per slice, so both always move on.
///
/// Each section is compared with every shown section and every live memory
/// of its own scope; its `SECTION_LINKS_MAX` strongest at or above
/// `link_threshold` are written (`Store::repo_write_section_links`, which
/// also caps every node it touches). Same threshold as memory links, but a
/// section is never archived and never makes a memory archived: sections
/// mirror files, which only their author changes. Split pieces of one
/// section are not linked to each other (they share `OVERLAP_CHARS` of text
/// by construction). Scores are plain dot products: every stored vector is
/// unit length (`Embedder` normalises).
#[expect(
    clippy::cast_possible_truncation,
    reason = "SECTION_BLOCK is 64, which fits u32"
)]
fn section_slice(store: &Store, cfg: &MaintenanceConfig, report: &mut SliceReport) -> Result<()> {
    let started = Instant::now();
    let all = store.repo_vectors_shared()?;
    let mut by_scope: HashMap<&str, Vec<&RepoVec>> = HashMap::new();
    for r in all.iter() {
        by_scope.entry(r.scope.as_str()).or_default().push(r);
    }
    let mut memories: HashMap<String, Vec<MemVec>> = HashMap::new();
    let mut refreshing = false;
    loop {
        let budget = if refreshing {
            cfg.budget
        } else {
            cfg.section_budget
        };
        if report.sections_scanned > 0 && started.elapsed() >= budget {
            break;
        }
        let mut block: Vec<&RepoVec> = Vec::new();
        if !refreshing {
            let pending = store.repo_links_pending(SECTION_BLOCK as u32)?;
            block = pending
                .iter()
                .filter_map(|id| all.binary_search_by_key(id, |r| r.id).ok())
                .map(|i| &all[i])
                .collect();
            if block.is_empty() && !pending.is_empty() {
                // Written but not yet in the vector set (the run has not
                // bumped the generation): the next slice has them.
                report.sections_pending = true;
                return Ok(());
            }
            if block.is_empty() {
                if report.sections_scanned > 0 {
                    break;
                }
                refreshing = true;
            }
        }
        if refreshing {
            let cursor: i64 = store
                .meta_get(SECTION_CURSOR_KEY)?
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let from = all.partition_point(|r| r.id <= cursor);
            block = all.iter().skip(from).take(REFRESH_BLOCK).collect();
            if block.is_empty() {
                if cursor != 0 {
                    store.meta_set(SECTION_CURSOR_KEY, "0")?;
                    report.sections_wrapped = true;
                }
                break;
            }
            store.meta_set(SECTION_CURSOR_KEY, &block[block.len() - 1].id.to_string())?;
        }
        for r in &block {
            if !memories.contains_key(&r.scope) {
                let m = store.all_embeddings(std::slice::from_ref(&r.scope))?;
                memories.insert(r.scope.clone(), m);
            }
        }
        let batch = block_links(&block, &by_scope, &memories, cfg.link_threshold);
        report.section_links += store.repo_write_section_links(
            &batch,
            cfg.link_threshold,
            SECTION_LINKS_MAX,
            &cfg.model,
        )?;
        report.sections_scanned += block.len();
    }
    if !refreshing {
        report.sections_pending = !store.repo_links_pending(1)?.is_empty();
    }
    Ok(())
}

/// The `SECTION_LINKS_MAX` strongest links at or above `threshold` of each
/// section of `block`, among the sections and memories of its scope.
fn block_links(
    block: &[&RepoVec],
    by_scope: &HashMap<&str, Vec<&RepoVec>>,
    memories: &HashMap<String, Vec<MemVec>>,
    threshold: f32,
) -> Vec<SectionLinks> {
    // (similarity, other node) per block row, strongest first.
    let mut best: Vec<Vec<(f32, String)>> = vec![Vec::new(); block.len()];
    let keep = |list: &mut Vec<(f32, String)>, sim: f32, node: &dyn Fn() -> String| {
        if sim < threshold
            || (list.len() == SECTION_LINKS_MAX && sim <= list[SECTION_LINKS_MAX - 1].0)
        {
            return;
        }
        let at = list.partition_point(|(s, _)| *s >= sim);
        list.insert(at, (sim, node()));
        list.truncate(SECTION_LINKS_MAX);
    };
    let empty = Vec::new();
    for other in block
        .iter()
        .map(|r| r.scope.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .flat_map(|s| by_scope.get(s).unwrap_or(&empty))
    {
        for (i, row) in block.iter().enumerate() {
            if other.id == row.id || other.scope != row.scope {
                continue;
            }
            let sim = dot_lanes(&row.vector, &other.vector);
            if sim >= threshold && other.piece_group != row.piece_group {
                keep(&mut best[i], sim, &|| section_node(other.id));
            }
        }
    }
    block
        .iter()
        .zip(best)
        .map(|(row, mut list)| {
            for (id, v) in memories.get(&row.scope).into_iter().flatten() {
                keep(&mut list, dot_lanes(&row.vector, v), &|| id.clone());
            }
            SectionLinks {
                id: row.id,
                node: section_node(row.id),
                scope: row.scope.clone(),
                links: list.into_iter().map(|(s, n)| (n, s)).collect(),
            }
        })
        .collect()
}

/// Compare one row against the live rows of its own scope (`peers`) and act
/// on each band.
///
/// Shared by the cursor sweep and the dirty-queue drain so the two can never
/// disagree about what a band means. `gone` carries rows archived earlier in
/// the same slice, because the `all` snapshot is already stale for them and
/// without it a row could supersede something that is already superseded.
fn judge_row(
    store: &Store,
    cfg: &MaintenanceConfig,
    row: &EmbRow,
    peers: &[EmbRow],
    gone: &mut HashSet<String>,
    report: &mut SliceReport,
) -> Result<()> {
    let (id, created_at, scope) = (&row.id, row.created_at.as_str(), row.scope.as_str());
    report.scanned += 1;
    if gone.contains(id) {
        return Ok(());
    }
    for other in peers {
        let (other_id, other_created) = (&other.id, &other.created_at);
        // Belt and braces: `peers` is already one scope's rows.
        if other_id == id || other.scope != row.scope || gone.contains(other_id) {
            continue;
        }
        let sim = cosine(&row.embedding, &other.embedding);
        if sim < cfg.link_threshold {
            continue;
        }
        if sim < cfg.archive_threshold {
            store.record_link(scope, id, other_id, sim, &cfg.model)?;
            report.linked += 1;
            continue;
        }
        // Newest wins. Ties break on id so two rows created in the same
        // millisecond still resolve to one deterministic survivor.
        let this_wins = (created_at, id.as_str()) > (other_created.as_str(), other_id.as_str());
        let (winner, loser) = if this_wins {
            (id, other_id)
        } else {
            (other_id, id)
        };
        match store.archive_if_covered(scope, loser, winner, sim)? {
            ArchiveOutcome::Archived => {
                gone.insert(loser.clone());
                report.archived += 1;
                tracing::info!(%loser, %winner, similarity = sim, "archived as superseded");
            }
            ArchiveOutcome::Kept(missing) => {
                // The archive guard: the older row holds a detail the newer
                // one lacks. Both stay live; the pair is an open link.
                store.record_link(scope, id, other_id, sim, &cfg.model)?;
                report.kept += 1;
                tracing::debug!(%loser, %winner, similarity = sim, ?missing, "kept by the archive guard");
                continue;
            }
            ArchiveOutcome::Refused => {
                // One row is a shared copy: a share never archives a
                // team row and is never archived by one. Both stay live; the
                // pair is an open link.
                store.record_link(scope, id, other_id, sim, &cfg.model)?;
                report.kept += 1;
                tracing::debug!(%loser, %winner, similarity = sim, "kept: one row is a shared copy");
                continue;
            }
            ArchiveOutcome::Gone => {}
        }
        store.record_link(scope, id, other_id, sim, &cfg.model)?;
        store.set_link_status(scope, id, other_id, "archived")?;
        if !this_wins {
            break; // this row is gone; stop looking for its partners
        }
    }
    Ok(())
}

/// Start the timer. Sleeps AFTER each slice rather than firing at a fixed
/// rate, so two slices can never overlap and a slow one cannot pile up.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the elapsed milliseconds of one slice fit u64 by many orders of magnitude"
)]
pub fn spawn(store: Arc<Store>, cfg: MaintenanceConfig) {
    if !cfg.enabled {
        tracing::info!("maintenance worker disabled");
        return;
    }
    tracing::info!(
        archive_threshold = cfg.archive_threshold,
        link_threshold = cfg.link_threshold,
        slice_rows = cfg.slice_rows,
        tick_secs = cfg.tick.as_secs(),
        budget_ms = cfg.budget.as_millis(),
        section_budget_ms = cfg.section_budget.as_millis(),
        model = %cfg.model,
        "maintenance worker enabled"
    );
    tokio::spawn(async move {
        let mut pause = cfg.tick;
        loop {
            tokio::time::sleep(pause).await;
            pause = cfg.tick;
            let store = Arc::clone(&store);
            let cfg = cfg.clone();
            // spawn_blocking: single worker, no parallelism, so it can never
            // occupy more than one of a small host's four cores.
            let t0 = std::time::Instant::now();
            let result = tokio::task::spawn_blocking(move || run_slice(&store, &cfg)).await;
            let ms = t0.elapsed().as_millis() as u64;
            // Only while slices make progress: rows written by a run that
            // never reached its marker are not in the vector set and would
            // otherwise keep the worker polling every second.
            if matches!(&result, Ok(Ok(r)) if r.sections_pending && r.sections_scanned > 0) {
                pause = CATCH_UP_PAUSE;
            }
            match result {
                // `wrapped` belongs in this guard: a pass that finishes
                // having changed nothing is exactly the event worth seeing,
                // and leaving it out made completing a full drain invisible.
                Ok(Ok(r))
                    if r.archived > 0
                        || r.linked > 0
                        || r.kept > 0
                        || r.reset
                        || r.wrapped
                        || r.drained > 0
                        || r.section_links > 0
                        || r.sections_wrapped =>
                {
                    tracing::info!(
                        scanned = r.scanned,
                        archived = r.archived,
                        linked = r.linked,
                        kept = r.kept,
                        wrapped = r.wrapped,
                        reset = r.reset,
                        drained = r.drained,
                        sections_scanned = r.sections_scanned,
                        section_links = r.section_links,
                        sections_wrapped = r.sections_wrapped,
                        sections_pending = r.sections_pending,
                        ms,
                        "maintenance slice"
                    );
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => tracing::warn!(error = %e, "maintenance slice failed"),
                Err(e) => tracing::warn!(error = %e, "maintenance task panicked"),
            }
        }
    });
}

/// Pairs still waiting for a human look in `scopes`, strongest first.
pub fn open_links(store: &Store, scopes: &[String], limit: u32) -> Result<Vec<MemoryLink>> {
    store.links(scopes, Some("open"), limit)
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
    use crate::storage::Store;

    fn cfg(archive: f32, link: f32) -> MaintenanceConfig {
        MaintenanceConfig {
            enabled: true,
            archive_threshold: archive,
            link_threshold: link,
            slice_rows: 100,
            tick: Duration::from_secs(30),
            budget: Duration::from_mins(1),
            section_budget: Duration::from_mins(1),
            model: "test-model".into(),
        }
    }

    fn vec_at(angle: f32) -> Vec<f32> {
        vec![angle.cos(), angle.sin(), 0.0]
    }

    fn add(store: &Store, content: &str, embedding: &[f32]) -> String {
        store
            .create(
                H,
                content,
                "insights",
                &[],
                serde_json::json!({}),
                Some(embedding),
            )
            .unwrap()
            .id
    }

    #[test]
    fn the_dirty_queue_is_judged_before_the_cursor_reaches_it() {
        let store = Store::open(":memory:").unwrap();
        let old = add(&store, "the db path is X", &vec_at(0.0));
        std::thread::sleep(std::time::Duration::from_millis(10));
        let new = add(&store, "the db path is Y", &vec_at(0.01));

        // Pretend the sweep has already passed both rows, which is the state
        // that made a failed write-path band pass wait a whole cursor cycle.
        store.meta_set(CURSOR_KEY, "9999").unwrap();
        store.meta_set(MODEL_KEY, "test-model").unwrap();
        store.enqueue_dirty(H, &new).unwrap();

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.drained, 1);
        assert_eq!(r.archived, 1, "judged now, not on the next full pass");
        assert!(store.get(&h(), &old).unwrap().unwrap().archived);
        assert!(!store.get(&h(), &new).unwrap().unwrap().archived);
        assert_eq!(store.dirty_count().unwrap(), 0);
    }

    #[test]
    fn a_queued_row_with_no_duplicate_still_leaves_the_queue() {
        // The queue records "this needs looking at", not "this is a
        // duplicate". A row judged unique is finished, not pending, or the
        // queue would never drain.
        let store = Store::open(":memory:").unwrap();
        let lonely = add(&store, "nothing like this exists twice", &vec_at(0.0));
        store.enqueue_dirty(H, &lonely).unwrap();

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.drained, 1);
        assert_eq!(r.archived, 0);
        assert_eq!(store.dirty_count().unwrap(), 0);
        assert!(!store.get(&h(), &lonely).unwrap().unwrap().archived);
    }

    #[test]
    fn losing_the_queue_costs_nothing_because_the_sweep_still_finds_the_row() {
        // The queue is a hint, never a substitute for the cursor. This is the
        // property that lets it stay cheap and unsynchronised.
        let store = Store::open(":memory:").unwrap();
        let old = add(&store, "the db path is X", &vec_at(0.0));
        std::thread::sleep(std::time::Duration::from_millis(10));
        let new = add(&store, "the db path is Y", &vec_at(0.01));

        store.enqueue_dirty(H, &new).unwrap();
        store.dequeue_dirty(std::slice::from_ref(&new)).unwrap();
        assert_eq!(store.dirty_count().unwrap(), 0);

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.drained, 0, "nothing was queued");
        assert_eq!(r.archived, 1, "the sweep found it anyway");
        assert!(store.get(&h(), &old).unwrap().unwrap().archived);
    }

    #[test]
    fn queueing_is_idempotent_and_deleting_a_memory_clears_its_queue_entry() {
        let store = Store::open(":memory:").unwrap();
        let id = add(&store, "queued twice", &vec_at(0.0));
        store.enqueue_dirty(H, &id).unwrap();
        store.enqueue_dirty(H, &id).unwrap();
        assert_eq!(store.dirty_count().unwrap(), 1, "primary key dedups");

        // An archived row has nothing left to judge, so it is not handed out.
        store
            .archive_superseded(H, &id, "someone-else", 0.99)
            .unwrap();
        assert!(store.dirty_batch(10).unwrap().is_empty());

        store.delete(H, &id).unwrap();
        assert_eq!(store.dirty_count().unwrap(), 0, "the gc trigger fired");
    }

    #[test]
    fn the_archive_guard_leaves_both_rows_live_and_links_them() {
        let store = Store::open(":memory:").unwrap();
        let old = add(
            &store,
            "set `--pooling mean` for the embed server",
            &vec_at(0.0),
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
        let new = add(
            &store,
            "the embed server needs a pooling flag",
            &vec_at(0.01),
        );

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.archived, 0);
        assert!(r.kept > 0);
        assert!(!store.get(&h(), &old).unwrap().unwrap().archived);
        assert!(!store.get(&h(), &new).unwrap().unwrap().archived);
        assert_eq!(open_links(&store, &h(), 10).unwrap().len(), 1);
    }

    #[test]
    fn archives_the_older_side_and_keeps_it_recoverable() {
        let store = Store::open(":memory:").unwrap();
        let old = add(&store, "the db path is X", &vec_at(0.0));
        std::thread::sleep(std::time::Duration::from_millis(10));
        let new = add(&store, "the db path is Y", &vec_at(0.01));

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.archived, 1);

        // Newest wins: the correction survives, the stale row does not.
        assert!(!store.get(&h(), &new).unwrap().unwrap().archived);
        let loser = store.get(&h(), &old).unwrap().unwrap();
        assert!(loser.archived);
        assert_eq!(loser.metadata["superseded_by"], serde_json::json!(new));
        assert!(loser.metadata["superseded_similarity"].as_f64().unwrap() > 0.85);
        // Nothing was deleted; the content is still there to restore.
        assert_eq!(loser.content, "the db path is X");
    }

    #[test]
    fn middle_band_records_a_link_without_touching_either_row() {
        let store = Store::open(":memory:").unwrap();
        let a = add(&store, "first", &vec_at(0.0));
        let b = add(&store, "second", &vec_at(0.5)); // cos 0.5 ~ 0.878

        let r = run_slice(&store, &cfg(0.95, 0.80)).unwrap();
        assert_eq!(r.archived, 0);
        assert!(r.linked > 0);
        assert!(!store.get(&h(), &a).unwrap().unwrap().archived);
        assert!(!store.get(&h(), &b).unwrap().unwrap().archived);

        let links = open_links(&store, &h(), 10).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].model, "test-model");
    }

    #[test]
    fn links_are_canonical_and_idempotent() {
        let store = Store::open(":memory:").unwrap();
        add(&store, "first", &vec_at(0.0));
        add(&store, "second", &vec_at(0.5));

        for _ in 0..3 {
            store.meta_set(CURSOR_KEY, "0").unwrap();
            run_slice(&store, &cfg(0.95, 0.80)).unwrap();
        }
        // Seen from both sides, three times over: still exactly one row.
        assert_eq!(store.links(&h(), None, 100).unwrap().len(), 1);
    }

    #[test]
    fn dismissed_pairs_never_resurface() {
        let store = Store::open(":memory:").unwrap();
        let a = add(&store, "first", &vec_at(0.0));
        let b = add(&store, "second", &vec_at(0.5));
        run_slice(&store, &cfg(0.95, 0.80)).unwrap();
        assert!(store.set_link_status(H, &a, &b, "dismissed").unwrap());

        store.meta_set(CURSOR_KEY, "0").unwrap();
        run_slice(&store, &cfg(0.95, 0.80)).unwrap();
        assert!(open_links(&store, &h(), 10).unwrap().is_empty());
    }

    #[test]
    fn a_model_change_resets_the_cursor_and_discards_stale_scores() {
        let store = Store::open(":memory:").unwrap();
        add(&store, "first", &vec_at(0.0));
        add(&store, "second", &vec_at(0.5));
        run_slice(&store, &cfg(0.95, 0.80)).unwrap();
        assert_eq!(store.links(&h(), None, 100).unwrap().len(), 1);

        let mut other = cfg(0.95, 0.80);
        other.model = "another-space".into();
        let r = run_slice(&store, &other).unwrap();
        assert!(r.reset);
        assert_eq!(
            store.links(&h(), None, 100).unwrap()[0].model,
            "another-space"
        );
    }

    #[test]
    fn the_cursor_advances_and_wraps_instead_of_sweeping() {
        let store = Store::open(":memory:").unwrap();
        for i in 0..5 {
            add(&store, &format!("row {i}"), &vec_at(i as f32));
        }
        let mut c = cfg(0.95, 0.99);
        c.slice_rows = 2;

        assert_eq!(run_slice(&store, &c).unwrap().scanned, 2);
        assert_eq!(run_slice(&store, &c).unwrap().scanned, 2);
        assert_eq!(run_slice(&store, &c).unwrap().scanned, 1);
        let wrap = run_slice(&store, &c).unwrap();
        assert!(wrap.wrapped);
        assert_eq!(store.meta_get(CURSOR_KEY).unwrap().unwrap(), "0");
    }

    #[test]
    fn unrelated_memories_are_left_completely_alone() {
        let store = Store::open(":memory:").unwrap();
        let a = add(&store, "first", &vec_at(0.0));
        let b = add(&store, "second", &vec_at(1.5)); // near-orthogonal

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.archived, 0);
        assert_eq!(r.linked, 0);
        assert!(store.links(&h(), None, 10).unwrap().is_empty());
        assert!(!store.get(&h(), &a).unwrap().unwrap().archived);
        assert!(!store.get(&h(), &b).unwrap().unwrap().archived);
    }

    #[test]
    fn a_three_way_cluster_collapses_to_one_survivor() {
        let store = Store::open(":memory:").unwrap();
        let mut ids = Vec::new();
        for i in 0..3 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            ids.push(add(
                &store,
                &format!("same fact {i}"),
                &vec_at(i as f32 * 0.01),
            ));
        }
        run_slice(&store, &cfg(0.85, 0.75)).unwrap();

        let alive: Vec<_> = ids
            .iter()
            .filter(|id| !store.get(&h(), id).unwrap().unwrap().archived)
            .collect();
        assert_eq!(alive.len(), 1, "cluster should collapse to a single row");
        assert_eq!(alive[0], &ids[2], "the newest is the survivor");
    }

    #[test]
    fn deleting_a_memory_takes_its_links_with_it() {
        let store = Store::open(":memory:").unwrap();
        let a = add(&store, "first", &vec_at(0.0));
        add(&store, "second", &vec_at(0.5));
        run_slice(&store, &cfg(0.95, 0.80)).unwrap();
        assert_eq!(store.links(&h(), None, 10).unwrap().len(), 1);

        assert!(store.delete(H, &a).unwrap());
        assert!(store.links(&h(), None, 10).unwrap().is_empty());
    }

    // ---------------- scopes ---------------------------------------

    const PA: &str = "project-a";

    fn add_in(store: &Store, scope: &str, content: &str, embedding: &[f32]) -> String {
        store
            .create(
                scope,
                content,
                "insights",
                &[],
                serde_json::json!({}),
                Some(embedding),
            )
            .unwrap()
            .id
    }

    fn every_scope() -> Vec<String> {
        vec![H.to_string(), PA.to_string()]
    }

    #[test]
    fn the_sweep_never_links_or_archives_across_scopes() {
        let store = Store::open(":memory:").unwrap();
        let theirs = add_in(&store, PA, "the db path is X", &vec_at(0.0));
        std::thread::sleep(std::time::Duration::from_millis(10));
        let mine = add_in(&store, H, "the db path is X", &vec_at(0.0));
        // And a link-band neighbour across the boundary.
        add_in(&store, PA, "something near", &vec_at(0.6)); // cos ~0.825: link band

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.scanned, 3, "the keyless worker walks every scope");
        assert_eq!(r.archived, 0);
        assert!(!store.get(&h(), &mine).unwrap().unwrap().archived);
        assert!(
            !store
                .get(&[PA.to_string()], &theirs)
                .unwrap()
                .unwrap()
                .archived
        );
        // Only the within-project-a pair may be linked.
        for l in store.links(&every_scope(), None, 10).unwrap() {
            assert!(l.a_id != mine && l.b_id != mine, "cross-scope link {l:?}");
        }
    }

    #[test]
    fn the_dirty_queue_judges_a_row_only_against_its_own_scope() {
        let store = Store::open(":memory:").unwrap();
        let mine = add_in(&store, H, "the db path is X", &vec_at(0.0));
        std::thread::sleep(std::time::Duration::from_millis(10));
        let theirs = add_in(&store, PA, "the db path is X", &vec_at(0.0));
        store.meta_set(CURSOR_KEY, "9999").unwrap();
        store.meta_set(MODEL_KEY, "test-model").unwrap();
        store.enqueue_dirty(PA, &theirs).unwrap();

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.drained, 1);
        assert_eq!(r.archived, 0);
        assert_eq!(r.linked, 0);
        assert!(!store.get(&h(), &mine).unwrap().unwrap().archived);
        assert!(store.links(&every_scope(), None, 10).unwrap().is_empty());
    }

    #[test]
    fn a_non_default_scope_still_collapses_its_own_duplicates() {
        let store = Store::open(":memory:").unwrap();
        let old = add_in(&store, PA, "the db path is X", &vec_at(0.0));
        std::thread::sleep(std::time::Duration::from_millis(10));
        let home = add_in(&store, H, "the db path is X", &vec_at(0.0));
        std::thread::sleep(std::time::Duration::from_millis(10));
        let new = add_in(&store, PA, "the db path is X", &vec_at(0.01));

        let r = run_slice(&store, &cfg(0.85, 0.75)).unwrap();
        assert_eq!(r.archived, 1);
        let loser = store.get(&[PA.to_string()], &old).unwrap().unwrap();
        assert!(loser.archived);
        assert_eq!(loser.metadata["superseded_by"], serde_json::json!(new));
        assert!(!store.get(&h(), &home).unwrap().unwrap().archived);
    }

    fn dim_at(angle: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; crate::embedding::EMBEDDING_DIM];
        v[0] = angle.cos();
        v[1] = angle.sin();
        v
    }

    fn section_row(key: &str, v: Vec<f32>) -> crate::storage::RepoRow {
        crate::storage::RepoRow {
            section_key: key.into(),
            heading_path: "H".into(),
            kind: "section".into(),
            start_line: 1,
            end_line: 2,
            content: format!("text of {key}"),
            content_hash: format!("h-{key}"),
            embedding: Some(v),
            model: "test-model".into(),
        }
    }

    #[test]
    fn sections_link_to_memories_and_sections_but_nothing_is_archived() {
        use crate::storage::LeaseOp;
        let store = Store::open(":memory:").unwrap();
        let mem = add(&store, "a memory", &dim_at(0.0));
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        // Two pieces of one section (identical vectors), one twin section in
        // another file, one far section; all of them at or above the archive
        // band against the memory except the far one.
        store
            .repo_write_file(
                H,
                "r",
                "w",
                "a.md",
                &[
                    section_row("A#0", dim_at(0.0)),
                    section_row("A#0~1", dim_at(0.0)),
                ],
            )
            .unwrap();
        store
            .repo_write_file(H, "r", "w", "b.md", &[section_row("B#0", dim_at(0.01))])
            .unwrap();
        store
            .repo_write_file(H, "r", "w", "c.md", &[section_row("C#0", dim_at(1.5))])
            .unwrap();
        let ids: HashMap<String, i64> = store
            .repo_all()
            .unwrap()
            .into_iter()
            .map(|r| (format!("{}:{}", r.path, r.content), r.id))
            .collect();
        let node = |k: &str| section_node(ids[k]);
        let r = run_slice(&store, &cfg(0.85, 0.80)).unwrap();
        assert_eq!(r.archived, 0);
        assert_eq!(r.sections_scanned, 4);
        assert!(!store.get(&h(), &mem).unwrap().unwrap().archived);
        let a0 = node("a.md:text of A#0");
        let a1 = node("a.md:text of A#0~1");
        let linked = |x: &str| -> Vec<String> {
            let mut v: Vec<String> = store
                .repo_links_of(&h(), x, 10)
                .unwrap()
                .into_iter()
                .map(|(o, _)| o)
                .collect();
            v.sort();
            v
        };
        let b0 = node("b.md:text of B#0");
        let mut want = vec![b0.clone(), mem.clone()];
        want.sort();
        assert_eq!(linked(&a0), want, "no link to its own piece {a1}");
        assert!(linked(&node("c.md:text of C#0")).is_empty());
        // Idempotent: a second pass adds no rows.
        let before = store.repo_link_count(&h()).unwrap();
        store.meta_set(SECTION_CURSOR_KEY, "0").unwrap();
        run_slice(&store, &cfg(0.85, 0.80)).unwrap();
        assert_eq!(store.repo_link_count(&h()).unwrap(), before);
        // A model change discards section links too (and makes every
        // section pending; nothing reaches 2.0, so nothing is relinked).
        let mut other = cfg(0.85, 2.0);
        other.model = "other-model".into();
        other.slice_rows = 0;
        run_slice(&store, &other).unwrap();
        assert_eq!(store.repo_link_count(&h()).unwrap(), 0);
    }

    fn write_sections(store: &Store, vectors: &[(&str, Vec<f32>)]) {
        use crate::storage::LeaseOp;
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        for (path, v) in vectors {
            store
                .repo_write_file(
                    H,
                    "r",
                    "w",
                    path,
                    &[section_row(&format!("{path}#0"), v.clone())],
                )
                .unwrap();
        }
    }

    fn degree(store: &Store, node: &str) -> Vec<(String, f32)> {
        store.repo_links_of(&h(), node, 100).unwrap()
    }

    #[test]
    fn a_dense_neighbourhood_keeps_only_the_strongest_links_per_node() {
        let store = Store::open(":memory:").unwrap();
        // Nine sections on one arc, 0.01 rad apart: every pair is far above
        // 0.80, so without a cap each section links to all eight others.
        let vectors: Vec<(String, Vec<f32>)> = (0..9)
            .map(|i| (format!("f{i}.md"), dim_at(i as f32 * 0.01)))
            .collect();
        let refs: Vec<(&str, Vec<f32>)> = vectors
            .iter()
            .map(|(p, v)| (p.as_str(), v.clone()))
            .collect();
        write_sections(&store, &refs);
        let ids: Vec<i64> = store.repo_all().unwrap().iter().map(|r| r.id).collect();
        run_slice(&store, &cfg(0.85, 0.80)).unwrap();
        for id in &ids {
            let links = degree(&store, &section_node(*id));
            assert!(
                !links.is_empty() && links.len() <= SECTION_LINKS_MAX,
                "s:{id} has {} links: {links:?}",
                links.len()
            );
        }
        // The first section's nearest neighbour is the strongest link it has.
        let first = degree(&store, &section_node(ids[0]));
        assert_eq!(first[0].0, section_node(ids[1]), "{first:?}");
        // A second full pass changes nothing.
        let before = store.repo_link_count(&h()).unwrap();
        store.meta_set(SECTION_CURSOR_KEY, "0").unwrap();
        let r = run_slice(&store, &cfg(0.85, 0.80)).unwrap();
        assert_eq!(r.section_links, 0, "nothing rewritten");
        assert_eq!(store.repo_link_count(&h()).unwrap(), before);
    }

    #[test]
    fn links_left_by_the_uncapped_rule_are_cut_to_the_cap_on_upgrade() {
        let store = Store::open(":memory:").unwrap();
        let vectors: Vec<(String, Vec<f32>)> = (0..9)
            .map(|i| (format!("f{i}.md"), dim_at(i as f32 * 0.01)))
            .collect();
        let refs: Vec<(&str, Vec<f32>)> = vectors
            .iter()
            .map(|(p, v)| (p.as_str(), v.clone()))
            .collect();
        write_sections(&store, &refs);
        store.meta_set(MODEL_KEY, "test-model").unwrap();
        // As an older pass left them: every pair linked, eight per node.
        let ids: Vec<i64> = store.repo_all().unwrap().iter().map(|r| r.id).collect();
        for a in &ids {
            for b in &ids {
                if a < b {
                    store
                        .record_repo_link(
                            H,
                            &section_node(*a),
                            &section_node(*b),
                            0.99,
                            "test-model",
                        )
                        .unwrap();
                }
            }
        }
        assert_eq!(degree(&store, &section_node(ids[4])).len(), 8);
        run_slice(&store, &cfg(0.85, 0.80)).unwrap();
        for id in &ids {
            let n = degree(&store, &section_node(*id)).len();
            assert!(n <= SECTION_LINKS_MAX, "s:{id} kept {n}");
        }
    }

    #[test]
    fn pending_sections_are_linked_in_one_slice_and_only_changed_ones_again() {
        let store = Store::open(":memory:").unwrap();
        // 40 sections in pairs of near twins, each pair on its own axes.
        let twin = |pair: usize, eps: f32| {
            let mut v = vec![0.0f32; crate::embedding::EMBEDDING_DIM];
            v[2 * pair] = eps.cos();
            v[2 * pair + 1] = eps.sin();
            v
        };
        let vectors: Vec<(String, Vec<f32>)> = (0..40)
            .map(|i| (format!("f{i}.md"), twin(i / 2, (i % 2) as f32 * 0.01)))
            .collect();
        let refs: Vec<(&str, Vec<f32>)> = vectors
            .iter()
            .map(|(p, v)| (p.as_str(), v.clone()))
            .collect();
        write_sections(&store, &refs);
        // The memory budget is spent, the section budget is not: a slice
        // still links every pending section, not one.
        let mut c = cfg(0.85, 0.80);
        c.budget = Duration::ZERO;
        let r = run_slice(&store, &c).unwrap();
        assert_eq!(r.sections_scanned, 40);
        assert!(!r.sections_pending);
        assert_eq!(store.repo_link_count(&h()).unwrap(), 20);
        // One file re-embedded: the next slice relinks that section first.
        store
            .repo_write_file(
                H,
                "r",
                "w",
                "f0.md",
                &[section_row("f0.md#0", twin(1, 0.005))],
            )
            .unwrap();
        c.section_budget = Duration::ZERO;
        let r = run_slice(&store, &c).unwrap();
        assert_eq!(r.sections_scanned, 1, "{r:?}");
        let f0 = store
            .repo_all()
            .unwrap()
            .into_iter()
            .find(|r| r.path == "f0.md")
            .unwrap();
        let links = degree(&store, &section_node(f0.id));
        assert_eq!(links.len(), 2, "now near the f2/f3 pair: {links:?}");
    }

    /// A file-backed store at the size of the production one: 20,500 repo
    /// sections in 3 scopes and 4 memories, vectors in clusters of 11 so a
    /// section has about 10 neighbours at 0.80, as measured there.
    fn production_scale_store(path: &std::path::Path) -> Store {
        use crate::storage::LeaseOp;
        let _ = std::fs::remove_file(path);
        let store = Store::open(path.to_str().unwrap()).unwrap();
        let mut seed = 0x2545_f491_u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 2001) as f32 / 1000.0 - 1.0
        };
        let dim = crate::embedding::EMBEDDING_DIM;
        let unit = |v: Vec<f32>| {
            let mut v = v;
            crate::embedding::normalize(&mut v);
            v
        };
        let mut centre = Vec::new();
        let mut cluster = |i: usize, rnd: &mut dyn FnMut() -> f32| -> Vec<f32> {
            if i.is_multiple_of(11) {
                centre = (0..dim).map(|_| rnd()).collect();
                let n = centre.iter().map(|x| x * x).sum::<f32>().sqrt();
                for x in &mut centre {
                    *x /= n;
                }
            }
            // Noise of norm about 0.45: members meet at about 0.83.
            centre
                .iter()
                .map(|c| c + rnd() * 0.45 * (3.0 / dim as f32).sqrt())
                .collect()
        };
        for i in 0..4 {
            let v = unit(cluster(i * 11, &mut rnd));
            add(&store, &format!("memory {i}"), &v);
        }
        let scopes = ["home", "team-a", "team-b"];
        let mut i = 0usize;
        for (k, scope) in scopes.iter().enumerate() {
            store.repo_lease(scope, "r", "w", LeaseOp::Acquire).unwrap();
            let per = if k == 0 { 6_900 } else { 6_800 };
            for f in 0..per / 10 {
                let rows: Vec<_> = (0..10)
                    .map(|j| {
                        i += 1;
                        section_row(&format!("S{f}#{j}"), unit(cluster(i, &mut rnd)))
                    })
                    .collect();
                store
                    .repo_write_file(scope, "r", "w", &format!("f{f}.md"), &rows)
                    .unwrap();
            }
        }
        store
    }

    /// Cost of linking repo sections at production size, file-backed.
    /// `cargo test --release -- --ignored section_link_cost_at_production_scale --nocapture`.
    #[test]
    #[ignore = "benchmark: run by hand with --release -- --ignored"]
    fn section_link_cost_at_production_scale() {
        // On a real disk, not tmpfs: commits pay their fsync as on the host.
        let dir = std::env::var("M4_BENCH_DIR")
            .map_or_else(|_| std::env::temp_dir(), std::path::PathBuf::from);
        let path = dir.join(format!("m4-linkcost-{}.db", std::process::id()));
        let t = Instant::now();
        let store = production_scale_store(&path);
        println!("built in {:.1} s", t.elapsed().as_secs_f64());
        store.meta_set(MODEL_KEY, "test-model").unwrap();
        store.repo_vectors_all().unwrap();
        // A full sweep of every pending section, as after an upgrade or a
        // first index: first without any link reaching the threshold (the
        // compute alone), then for real.
        for (label, link) in [("compute only", 2.0f32), ("links at 0.80", 0.80)] {
            store.clear_repo_links().unwrap();
            let mut c = cfg(0.85, link);
            c.section_budget = Duration::from_secs(1);
            let (t, mut slices, mut scanned) = (Instant::now(), 0, 0);
            loop {
                let r = run_slice(&store, &c).unwrap();
                slices += 1;
                scanned += r.sections_scanned;
                if !r.sections_pending {
                    break;
                }
            }
            let s = t.elapsed().as_secs_f64();
            let all: Vec<String> = ["home", "team-a", "team-b"].map(String::from).to_vec();
            println!(
                "{label}: {scanned} sections in {slices} slices, {s:.1} s, {:.2} ms per section, {} links",
                s * 1000.0 / scanned as f64,
                store.repo_link_count(&all).unwrap()
            );
        }
        // Nothing pending: one refresh slice, as every tick runs from then on.
        let mut c = cfg(0.85, 0.80);
        c.budget = Duration::from_millis(100);
        let t = Instant::now();
        let r = run_slice(&store, &c).unwrap();
        println!(
            "refresh slice: {} sections, {} links written, {:.1} ms",
            r.sections_scanned,
            r.section_links,
            t.elapsed().as_secs_f64() * 1000.0
        );
        // Full refresh passes: links written per pass (0 = settled).
        c.budget = Duration::from_mins(10);
        for pass in 1..=3 {
            store.meta_set(SECTION_CURSOR_KEY, "0").unwrap();
            let r = run_slice(&store, &c).unwrap();
            let all: Vec<String> = ["home", "team-a", "team-b"].map(String::from).to_vec();
            println!(
                "refresh pass {pass}: {} sections, {} links written, {} links",
                r.sections_scanned,
                r.section_links,
                store.repo_link_count(&all).unwrap()
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Cost of the section part of one slice at the size of a real store
    /// (about 7,600 sections and a few hundred memories). Run with
    /// `cargo test --release -- --ignored section_slice_cost --nocapture`.
    #[test]
    #[ignore = "benchmark: run by hand with --release -- --ignored"]
    fn section_slice_cost() {
        use crate::storage::LeaseOp;
        let (sections, memories, slice) = (7_600usize, 300usize, 25u32);
        let store = Store::open(":memory:").unwrap();
        let mut seed = 0x2545_f491_u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 2000) as f32 / 1000.0 - 1.0
        };
        let mut vector = || {
            let mut v: Vec<f32> = (0..crate::embedding::EMBEDDING_DIM)
                .map(|_| rnd())
                .collect();
            crate::embedding::normalize(&mut v);
            v
        };
        for i in 0..memories {
            add(&store, &format!("memory {i}"), &vector());
        }
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        for f in 0..sections / 10 {
            let rows: Vec<_> = (0..10)
                .map(|k| section_row(&format!("S{f}#{k}"), vector()))
                .collect();
            store
                .repo_write_file(H, "r", "w", &format!("f{f}.md"), &rows)
                .unwrap();
        }
        let mut c = cfg(0.85, 0.80);
        c.slice_rows = slice;
        c.budget = Duration::from_mins(10);
        store.meta_set(MODEL_KEY, "test-model").unwrap();
        // Warm the repo vector set, as a running server has it.
        store.repo_vectors_all().unwrap();
        let t = Instant::now();
        let r = run_slice(&store, &c).unwrap();
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        println!(
            "section slice: {} sections x ({sections} sections + {memories} memories): {ms:.1} ms, {:.2} ms per section",
            r.sections_scanned,
            ms / r.sections_scanned as f64
        );
        assert_eq!(r.sections_scanned, slice as usize);
    }
}
