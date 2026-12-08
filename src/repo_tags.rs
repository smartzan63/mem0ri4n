//! Derived tags for repo sections. A section whose file has
//! frontmatter `tags` carries those (author tags, written by the indexer).
//! Every other section gets tags here, after each indexing run, so it can
//! join the console's tag graph next to the memories:
//!
//! 1. Borrowed: the tags of the most similar live memories of the same scope,
//!    when the cosine reaches `BORROW_MIN`.
//! 2. Otherwise typical words, from the repo's word vocabulary only: the
//!    `VOCAB_MAX` words found in at least `VOCAB_MIN_FILES` files and in at
//!    most half of them, ranked by `uses per file x ln(all files / files)`:
//!    a topic is said often where it is said at all, a filler word ("added",
//!    "default") is said once in many files. Files, not sections, so one
//!    long file cannot make a word.
//!    The section takes the vocabulary words with the highest tf-idf within
//!    its repo, at most `TAGS_MAX`; a word scoring under half the best one
//!    is dropped, unless that leaves fewer than `TAGS_MIN`. A section with
//!    no vocabulary word gets no tags. Before the vocabulary, every rare
//!    word could become a tag (11k distinct tags on a 20k-section store).
//!    A word joins the vocabulary only if the repo's prose writes it in
//!    lowercase more often than capitalized in mid-sentence
//!    (`common_words`). People's names are written capitalized, so they
//!    stay out of the shared tag list without a name list. Lowercase in a
//!    code span, a path, a link target or an address is no evidence, since
//!    handles and file names carry names in lowercase. Product names and
//!    acronyms written only capitalized are lost too; that is the price.
//!
//! Never path or folder tags: the input is the section text only, not its
//! path and not its heading path (a file without an h1 takes its title from
//! the file name). Derived tags are marked in `repo_sections.tags_derived`
//! and recomputed when the section's text changes, and all word tags of a
//! repo when its vocabulary changes (stored in `meta`, compared at the end
//! of each run that has pending sections, and on the first run after an
//! upgrade). They are not recomputed when memories change later.
//!
//! It runs on the machine that holds the store, at the end of every run
//! (`repo_set_marker` of a local run and the server's `/repo-index/marker`),
//! so local and remote indexing get the same tags. The store lock is held
//! only to read the input and to write the result, never while computing.

use crate::search::cosine;
use crate::storage::{Store, TAGS_FROM_MEMORIES, TAGS_FROM_WORDS};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// A memory lends its tags to a section at or above this cosine: the
/// console's similarity-edge threshold (`CONSOLE_EDGE_MIN`, 0.74 in the
/// nomic-embed-text space), the level the console already treats as
/// "related". The memory link band (0.80) is for near-duplicates and would
/// lend almost nothing; the random-pair mean in this space is about 0.62.
pub const BORROW_MIN: f32 = crate::server::CONSOLE_EDGE_MIN;
/// The most similar memories a section borrows from.
const BORROW_FROM: usize = 3;
pub const TAGS_MIN: usize = 3;
pub const TAGS_MAX: usize = 5;
/// Words a repo's vocabulary holds at most.
pub const VOCAB_MAX: usize = 100;
/// Files a word must be found in to join the vocabulary.
pub const VOCAB_MIN_FILES: usize = 3;
/// Changes when the rule changes, so stored word tags are redone.
const VOCAB_RULE: &str = "vocab-v3";

/// Common English words and markdown noise that never make a topic.
const STOPWORDS: &[&str] = &[
    "about", "above", "after", "again", "against", "all", "also", "always", "and", "any", "are",
    "because", "been", "before", "being", "below", "between", "both", "but", "can", "cannot",
    "could", "did", "does", "doing", "done", "down", "during", "each", "else", "even", "every",
    "few", "for", "from", "further", "get", "gets", "had", "has", "have", "having", "her", "here",
    "hers", "him", "his", "how", "http", "https", "into", "its", "itself", "just", "last", "less",
    "like", "made", "make", "many", "may", "more", "most", "much", "must", "never", "new", "next",
    "nor", "not", "now", "off", "once", "one", "only", "other", "our", "out", "over", "own",
    "same", "see", "she", "should", "since", "some", "still", "such", "than", "that", "the",
    "their", "them", "then", "there", "these", "they", "this", "those", "through", "too", "two",
    "under", "until", "upon", "use", "used", "uses", "using", "very", "was", "way", "were", "what",
    "when", "where", "which", "while", "who", "whom", "why", "will", "with", "within", "without",
    "would", "www", "yes", "yet", "you", "your",
];

/// Lowercase words of 3 to 30 characters with at least one letter, without
/// stopwords. Anything that is not a letter or digit separates words.
pub fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| (3..=30).contains(&w.chars().count()))
        .filter(|w| w.chars().any(char::is_alphabetic))
        .map(str::to_lowercase)
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .collect()
}

/// Prose words of `text` as (word, its first letter is uppercase,
/// the word opens a sentence or a line). Fenced code blocks, inline code
/// spans and headings are skipped. A whitespace chunk counts only when,
/// without surrounding punctuation and a possessive `'s`, it is one plain
/// word: `people/x.md`, `x@host`, `[X](x.md)`, `@x` and `snake_case` give
/// nothing.
fn prose_words(text: &str) -> Vec<(String, bool, bool)> {
    let mut out = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || trimmed.starts_with('#') {
            continue;
        }
        let mut opens = true;
        for (i, part) in line.split('`').enumerate() {
            if i % 2 == 1 {
                opens = false;
                continue;
            }
            for chunk in part.split_whitespace() {
                let core = chunk.trim_matches(|c: char| {
                    matches!(
                        c,
                        '(' | ')'
                            | '"'
                            | '\''
                            | ','
                            | '.'
                            | ';'
                            | ':'
                            | '!'
                            | '?'
                            | '*'
                            | '_'
                            | '\u{2018}'
                            | '\u{2019}'
                            | '\u{201c}'
                            | '\u{201d}'
                    )
                });
                let core = core
                    .strip_suffix("'s")
                    .or_else(|| core.strip_suffix("\u{2019}s"))
                    .unwrap_or(core);
                let plain = (3..=30).contains(&core.chars().count())
                    && core.chars().all(char::is_alphanumeric)
                    && core.chars().any(char::is_alphabetic);
                if plain {
                    let upper = core.chars().next().is_some_and(char::is_uppercase);
                    out.push((core.to_lowercase(), upper, opens));
                }
                if chunk.chars().any(char::is_alphanumeric) {
                    opens = matches!(
                        chunk
                            .trim_end_matches(['"', ')', '*', '\u{201d}', '\''])
                            .chars()
                            .last(),
                        Some('.' | '!' | '?' | ':')
                    );
                } else if chunk == "|" {
                    opens = true;
                }
            }
        }
    }
    out
}

/// Words the repo's prose writes in lowercase more often than capitalized
/// in mid-sentence. A capital that opens a sentence or a line says nothing.
fn common_words(sections: &[(String, String)]) -> BTreeSet<String> {
    // (lowercase, capitalized in mid-sentence) per word.
    let mut case: HashMap<String, (usize, usize)> = HashMap::new();
    for (_, text) in sections {
        for (w, upper, opens) in prose_words(text) {
            let e = case.entry(w).or_default();
            if !upper {
                e.0 += 1;
            } else if !opens {
                e.1 += 1;
            }
        }
    }
    case.into_iter()
        .filter(|(_, (lower, capital))| lower > capital)
        .map(|(w, _)| w)
        .collect()
}

/// A repo's word vocabulary from its `(path, text)` sections, sorted.
pub fn vocabulary(sections: &[(String, String)]) -> BTreeSet<String> {
    let common = common_words(sections);
    rank_vocabulary(sections, |w| common.contains(w))
}

fn rank_vocabulary(sections: &[(String, String)], keep: impl Fn(&str) -> bool) -> BTreeSet<String> {
    let mut per_file: HashMap<&str, HashMap<String, usize>> = HashMap::new();
    for (path, text) in sections {
        let counts = per_file.entry(path).or_default();
        for w in words(text) {
            *counts.entry(w).or_default() += 1;
        }
    }
    let files = per_file.len();
    // (files, uses) per word.
    let mut seen: HashMap<&str, (usize, usize)> = HashMap::new();
    for counts in per_file.values() {
        for (w, n) in counts {
            let e = seen.entry(w.as_str()).or_default();
            e.0 += 1;
            e.1 += n;
        }
    }
    let mut ranked: Vec<(f64, &str)> = seen
        .into_iter()
        .filter(|(w, (d, _))| *d >= VOCAB_MIN_FILES && *d * 2 <= files && keep(w))
        .map(|(w, (d, uses))| (uses as f64 / d as f64 * (files as f64 / d as f64).ln(), w))
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    ranked
        .into_iter()
        .take(VOCAB_MAX)
        .map(|(_, w)| w.to_string())
        .collect()
}

/// The typical words of one section: tf-idf against the repo's document
/// frequencies (`df`, over `docs` sections), only words of `vocab`.
/// Deterministic: ties go to the word that sorts first.
#[expect(
    clippy::implicit_hasher,
    reason = "internal helper, always called with the default hasher"
)]
pub fn typical_words(
    text: &str,
    df: &HashMap<String, usize>,
    docs: usize,
    vocab: &BTreeSet<String>,
) -> Vec<String> {
    let mut tf: HashMap<String, usize> = HashMap::new();
    for w in words(text).into_iter().filter(|w| vocab.contains(w)) {
        *tf.entry(w).or_default() += 1;
    }
    let mut scored: Vec<(f64, String)> = tf
        .into_iter()
        .map(|(w, n)| {
            let d = df.get(&w).copied().unwrap_or(1).max(1);
            (n as f64 * (1.0 + docs as f64 / d as f64).ln(), w)
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(TAGS_MAX);
    let best = scored.first().map_or(0.0, |s| s.0);
    scored
        .into_iter()
        .enumerate()
        .filter(|(i, (s, _))| *i < TAGS_MIN || *s >= best / 2.0)
        .map(|(_, (_, w))| w)
        .collect()
}

/// Tags of the `BORROW_FROM` most similar memories at or above `BORROW_MIN`,
/// weighted by similarity, at most `TAGS_MAX`. `memories` are (id, vector).
fn nearest_memories(vector: &[f32], memories: &[(String, Arc<[f32]>)]) -> Vec<(String, f32)> {
    let mut near: Vec<(String, f32)> = memories
        .iter()
        .map(|(id, v)| (id.clone(), cosine(vector, v)))
        .filter(|(_, s)| *s >= BORROW_MIN)
        .collect();
    near.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    near.truncate(BORROW_FROM);
    near
}

fn borrowed_tags(near: &[(String, f32)], tags_of: &HashMap<String, Vec<String>>) -> Vec<String> {
    let mut weight: HashMap<String, f32> = HashMap::new();
    for (id, s) in near {
        let mut seen = BTreeSet::new();
        for t in tags_of.get(id).into_iter().flatten() {
            let c = crate::server::canonical_tag(t);
            if !c.is_empty() && seen.insert(c.clone()) {
                *weight.entry(c).or_default() += s;
            }
        }
    }
    let mut ranked: Vec<(String, f32)> = weight.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.into_iter().take(TAGS_MAX).map(|(t, _)| t).collect()
}

/// Derive tags for every pending section of one repo. Returns rows written.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the elapsed milliseconds of one run fit u64 by many orders of magnitude"
)]
pub fn fill_derived_tags(store: &Store, scope: &str, repo: &str) -> Result<usize> {
    let started = std::time::Instant::now();
    let vocab_key = crate::storage::repo_meta_key(scope, repo, "word_vocab");
    let stored = store.meta_get(&vocab_key)?;
    let (mut texts, mut pending) = store.repo_tag_input(scope, repo)?;
    // A rule change must reach repos that got no new sections since.
    let rule_prefix = format!("{VOCAB_RULE}:");
    if pending.is_empty()
        && stored
            .as_deref()
            .is_some_and(|s| s.starts_with(&rule_prefix))
    {
        return Ok(0);
    }
    let vocab = vocabulary(&texts);
    let stamp = format!(
        "{VOCAB_RULE}:{}",
        vocab.iter().cloned().collect::<Vec<_>>().join(",")
    );
    if stored.as_deref() != Some(stamp.as_str()) {
        let reset = store.repo_reset_word_tags(scope, repo)?;
        store.meta_set(&vocab_key, &stamp)?;
        tracing::info!(%scope, %repo, words = vocab.len(), reset, "repo word vocabulary changed");
        if reset > 0 {
            (texts, pending) = store.repo_tag_input(scope, repo)?;
        }
    }
    if pending.is_empty() {
        return Ok(0);
    }
    let mut df: HashMap<String, usize> = HashMap::new();
    for (_, t) in &texts {
        for w in words(t).into_iter().collect::<BTreeSet<_>>() {
            *df.entry(w).or_default() += 1;
        }
    }
    let scopes = [scope.to_string()];
    let vectors: HashMap<i64, Arc<[f32]>> = store
        .repo_vectors(&scopes)?
        .into_iter()
        .filter(|r| r.repo == repo)
        .map(|r| (r.id, r.vector))
        .collect();
    let memories = store.all_embeddings(&scopes)?;
    let nears: Vec<Vec<(String, f32)>> = pending
        .iter()
        .map(|(id, _)| match vectors.get(id) {
            Some(v) if !memories.is_empty() => nearest_memories(v, &memories),
            _ => Vec::new(),
        })
        .collect();
    let lenders: Vec<String> = nears
        .iter()
        .flatten()
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let tags_of: HashMap<String, Vec<String>> = store
        .live_by_ids(&scopes, &lenders)?
        .into_iter()
        .map(|m| (m.id, m.tags))
        .collect();
    let mut out: Vec<(i64, Vec<String>, i64)> = Vec::with_capacity(pending.len());
    let (mut from_memories, mut from_words) = (0usize, 0usize);
    for ((id, text), near) in pending.iter().zip(&nears) {
        let borrowed = borrowed_tags(near, &tags_of);
        if borrowed.is_empty() {
            from_words += 1;
            out.push((
                *id,
                typical_words(text, &df, texts.len(), &vocab),
                TAGS_FROM_WORDS,
            ));
        } else {
            from_memories += 1;
            out.push((*id, borrowed, TAGS_FROM_MEMORIES));
        }
    }
    let written = store.repo_set_derived_tags(&out)?;
    tracing::info!(
        %scope, %repo, sections = texts.len(), pending = pending.len(), memories = memories.len(), vocabulary = vocab.len(),
        from_memories, from_words, written, ms = started.elapsed().as_millis() as u64,
        "repo section tags derived"
    );
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{FileMeta, LeaseOp, RepoRow, DEFAULT_SCOPE as H};

    #[test]
    fn typical_words_are_rare_in_the_repo_and_frequent_in_the_section() {
        let docs = [
            "the gateway routes traffic and the gateway restarts nightly",
            "traffic notes for the weekly report",
            "weekly report about the garden",
        ];
        let mut df: HashMap<String, usize> = HashMap::new();
        for d in docs {
            for w in words(d).into_iter().collect::<BTreeSet<_>>() {
                *df.entry(w).or_default() += 1;
            }
        }
        let all: BTreeSet<String> = df.keys().cloned().collect();
        let t = typical_words(docs[0], &df, docs.len(), &all);
        assert_eq!(t[0], "gateway", "{t:?}");
        assert!(!t.contains(&"the".to_string()), "stopword: {t:?}");
        assert!((TAGS_MIN..=TAGS_MAX).contains(&t.len()), "{t:?}");
        // Deterministic, words lowercase, digits-only dropped.
        assert_eq!(t, typical_words(docs[0], &df, docs.len(), &all));
        // Only vocabulary words.
        let only: BTreeSet<String> = ["traffic".to_string()].into();
        assert_eq!(typical_words(docs[0], &df, docs.len(), &only), ["traffic"]);
        assert_eq!(words("Alpha 2026 B2B x"), ["alpha", "b2b"]);
    }

    fn unit_mix(a: f32) -> Vec<f32> {
        let mut v = vec![0.0f32; crate::embedding::EMBEDDING_DIM];
        v[0] = a;
        v[1] = (1.0 - a * a).sqrt();
        v
    }

    #[test]
    fn a_section_borrows_from_a_close_memory_else_takes_its_own_words() {
        let store = Store::open(":memory:").unwrap();
        store
            .create(
                H,
                "about the solar inverter",
                "insights",
                &["Solar Power".to_string(), "inverter".to_string()],
                serde_json::json!({}),
                Some(&unit_mix(1.0)),
            )
            .unwrap();
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        let row = |key: &str, text: &str, v: Vec<f32>| RepoRow {
            section_key: key.into(),
            heading_path: "Some Heading".into(),
            kind: "section".into(),
            start_line: 1,
            end_line: 2,
            content: text.into(),
            content_hash: format!("h-{key}"),
            embedding: Some(v),
            model: "m".into(),
        };
        let none = FileMeta::default();
        // cos 0.9 to the memory: borrows. cos 0.0: its own words.
        store
            .repo_write_file_meta(
                H,
                "r",
                "w",
                "near.md",
                &[row("a#0", "panel output", unit_mix(0.9))],
                Some(&none),
            )
            .unwrap();
        store
            .repo_write_file_meta(
                H,
                "r",
                "w",
                "far.md",
                &[row("b#0", "compost compost worms garden", unit_mix(0.0))],
                Some(&none),
            )
            .unwrap();
        let tagged = FileMeta {
            tags: vec!["author-tag".into()],
            ..Default::default()
        };
        store
            .repo_write_file_meta(
                H,
                "r",
                "w",
                "own.md",
                &[row("c#0", "solar text", unit_mix(1.0))],
                Some(&tagged),
            )
            .unwrap();
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 2);
        assert_eq!(
            fill_derived_tags(&store, H, "r").unwrap(),
            0,
            "nothing pending"
        );
        let by_path: HashMap<String, (Vec<String>, i64)> = store
            .repo_by_ids(
                &[H.to_string()],
                &store
                    .repo_all()
                    .unwrap()
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<_>>(),
            )
            .unwrap()
            .into_iter()
            .map(|(r, t, s)| (r.path, (t, s)))
            .collect();
        assert_eq!(
            by_path["near.md"],
            (
                vec!["inverter".to_string(), "solar-power".to_string()],
                TAGS_FROM_MEMORIES
            )
        );
        // Three files make no vocabulary: no word is in three files and in
        // at most half of them.
        assert_eq!(by_path["far.md"], (vec![], TAGS_FROM_WORDS));
        assert_eq!(by_path["own.md"], (vec!["author-tag".to_string()], 0));
    }

    fn write_corpus(store: &Store, files: &[(String, String)]) {
        store.repo_lease(H, "r", "w", LeaseOp::Acquire).unwrap();
        for (i, (path, text)) in files.iter().enumerate() {
            let row = RepoRow {
                section_key: format!("k{i}#0"),
                heading_path: "H".into(),
                kind: "section".into(),
                start_line: 1,
                end_line: 2,
                content: text.clone(),
                content_hash: format!("h{i}"),
                embedding: Some(unit_mix(0.0)),
                model: "m".into(),
            };
            store
                .repo_write_file_meta(H, "r", "w", path, &[row], Some(&FileMeta::default()))
                .unwrap();
        }
    }

    fn distinct_tags(store: &Store) -> BTreeSet<String> {
        let ids: Vec<i64> = store.repo_all().unwrap().iter().map(|r| r.id).collect();
        store
            .repo_by_ids(&[H.to_string()], &ids)
            .unwrap()
            .into_iter()
            .flat_map(|(_, t, _)| t)
            .collect()
    }

    /// 20 files: each has its own rare word (a name, a one-off), five share
    /// "gateway", five "garden", and every one says "notes".
    fn topic_corpus() -> Vec<(String, String)> {
        (0..20)
            .map(|i| {
                let topic = match i % 4 {
                    0 => "gateway gateway routing",
                    1 => "garden garden compost",
                    _ => "",
                };
                (
                    format!("f{i}.md"),
                    format!("notes rareword{i} rareword{i} {topic}"),
                )
            })
            .collect()
    }

    #[test]
    fn word_tags_come_from_a_small_vocabulary_of_words_shared_by_several_files() {
        let store = Store::open(":memory:").unwrap();
        write_corpus(&store, &topic_corpus());
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 20);
        let tags = distinct_tags(&store);
        let want: BTreeSet<String> = ["compost", "garden", "gateway", "routing"]
            .map(String::from)
            .into();
        assert_eq!(tags, want, "no one-off word, no word of every file");
    }

    #[test]
    fn word_tags_of_the_old_rule_are_redone_once_after_an_upgrade() {
        let store = Store::open(":memory:").unwrap();
        write_corpus(&store, &topic_corpus());
        // As the old rule left them: every section tagged with its rare word.
        let rows: Vec<(i64, Vec<String>, i64)> = store
            .repo_all()
            .unwrap()
            .into_iter()
            .map(|r| (r.id, vec![format!("old-{}", r.id)], TAGS_FROM_WORDS))
            .collect();
        store.repo_set_derived_tags(&rows).unwrap();
        assert_eq!(distinct_tags(&store).len(), 20);
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 20);
        assert_eq!(distinct_tags(&store).len(), 4);
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 0, "once");
    }

    #[test]
    fn a_new_vocabulary_rule_redoes_a_repo_with_no_new_sections() {
        let store = Store::open(":memory:").unwrap();
        write_corpus(&store, &topic_corpus());
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 20);
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 0, "nothing new");
        let key = crate::storage::repo_meta_key(H, "r", "word_vocab");
        store.meta_set(&key, "vocab-old:compost,garden").unwrap();
        assert_eq!(
            fill_derived_tags(&store, H, "r").unwrap(),
            20,
            "rule changed"
        );
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 0, "once");
    }

    /// Ten notes. "Ostrava" and "Brovna" stand for people, "Melnik" for a
    /// name that only ever opens a sentence; "gateway" is a common word
    /// that opens some sentences and is lowercase elsewhere. The name in
    /// lowercase appears only in code, paths, links and addresses, and once
    /// in casual prose for "Brovna".
    fn people_corpus(name: &str) -> Vec<(String, String)> {
        let lower = name.to_lowercase();
        (0..10)
            .map(|i| {
                let text = match i {
                    0 => format!(
                        "# Gateway notes\nThe gateway restarts. I asked {name} about the gateway.\n\
                         See [{name}](people/{lower}.md) and `{lower}` or {lower}@example.org.\n\
                         Melnik approved it. Brovna checked it."
                    ),
                    1 => format!(
                        "Gateway logs rotate weekly. {name} reads the gateway logs.\n\
                         ```\nssh {lower}\n```\nMelnik agreed. Then Brovna left."
                    ),
                    2 => format!(
                        "- Gateway: the gateway proxy, owned by {name}'s team.\n\
                         Melnik: done. We met Brovna and the compost heap. Ask brovna."
                    ),
                    3 => format!("The gateway pings {name} on failure. Talk to Brovna today."),
                    _ => format!("compost note {i} for the garden, rareword{i}"),
                };
                (format!("f{i}.md"), text)
            })
            .collect()
    }

    #[test]
    fn prose_words_skip_code_paths_links_and_headings() {
        let got: Vec<(String, bool, bool)> = prose_words(
            "# Ostrava\nAsk Ostrava's team. See `ostrava`, people/ostrava.md, \
             [Ostrava](ostrava.md), x@ostrava.org, @ostrava.\n```\nostrava\n```\n| Gateway |",
        );
        let want = [
            ("ask", true, true),
            ("ostrava", true, false),
            ("team", false, false),
            ("see", true, true),
            ("gateway", true, true),
        ]
        .map(|(w, u, o)| (w.to_string(), u, o));
        assert_eq!(got, want);
    }

    #[test]
    fn a_name_written_only_capitalized_is_not_a_word_tag() {
        let names = people_corpus("Ostrava");
        let vocab = vocabulary(&names);
        assert!(vocab.contains("gateway"), "common word kept: {vocab:?}");
        for name in ["ostrava", "melnik", "brovna"] {
            assert!(!vocab.contains(name), "{name} leaked: {vocab:?}");
        }
        // Control: the same notes with the word written lowercase in prose
        // admit it, so the filter is what keeps the name out.
        let words_only = people_corpus("ostrava");
        assert!(vocabulary(&words_only).contains("ostrava"));
        // Unfiltered, all three names would have been vocabulary words.
        let all = rank_vocabulary(&names, |_| true);
        for name in ["ostrava", "melnik", "brovna", "gateway"] {
            assert!(all.contains(name), "{name}: {all:?}");
        }
        assert_eq!(all.len() - vocab.len(), 3, "{all:?} vs {vocab:?}");

        let store = Store::open(":memory:").unwrap();
        write_corpus(&store, &names);
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 10);
        let tags = distinct_tags(&store);
        assert!(tags.contains("gateway"), "{tags:?}");
        for name in ["ostrava", "melnik", "brovna"] {
            assert!(!tags.contains(name), "{name} leaked: {tags:?}");
        }
    }

    #[test]
    fn a_one_file_repo_gets_no_word_tags() {
        let store = Store::open(":memory:").unwrap();
        write_corpus(
            &store,
            &[("a.md".into(), "Ostrava runs the gateway gateway.".into())],
        );
        assert_eq!(fill_derived_tags(&store, H, "r").unwrap(), 1);
        assert!(distinct_tags(&store).is_empty());
    }
}
