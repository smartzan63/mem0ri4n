#![forbid(unsafe_code)]

pub mod auth;
pub mod detail;
pub mod domain;
pub mod embedding;
pub mod maintenance;
pub mod okf_check;
pub mod okf_index;
pub mod repo_batch;
pub mod repo_index;
pub mod repo_remote;
pub mod repo_tags;
pub mod search;
pub mod server;
pub mod storage;
pub mod team_switch;
pub mod webhook;

use anyhow::Result;

/// Re-embed every memory with the current provider after a model change
/// (docs/DECISIONS.md, "Reembed subcommand"). `updated_at` stays; a re-run
/// after a failure is safe.
pub async fn reembed_all(store: &storage::Store, embedder: &embedding::Embedder) -> Result<usize> {
    // Stored similarities were measured in the old space. Drop them here: the
    // worker's model stamp catches a provider switch, but not a re-run of the
    // same model over changed content.
    let dropped = store.clear_links()?;
    if dropped > 0 {
        tracing::info!(dropped, "discarded pair links measured in the old space");
    }
    // Archived rows too: they can be unarchived and must not come back with
    // a vector from the old space.
    let mut memories = Vec::new();
    for scope in store.scopes()? {
        memories.extend(store.list(&[scope], None, None, u32::MAX, 0, true)?);
    }
    let total = memories.len();
    for (i, m) in memories.iter().enumerate() {
        let vector = embedder.embed_document(&m.content).await?;
        anyhow::ensure!(
            store.set_embedding(&m.scope, &m.id, &vector)?,
            "memory {} vanished mid-run",
            m.id
        );
        tracing::info!(id = %m.id, n = i + 1, total, "reembedded");
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use crate::storage::DEFAULT_SCOPE as H;

    fn h() -> Vec<String> {
        vec![H.to_string()]
    }

    use crate::embedding::{EmbedKind, Embedder, EmbeddingProvider, EMBEDDING_DIM};
    use crate::storage::Store;
    use anyhow::Result;
    use async_trait::async_trait;

    #[test]
    fn scaffold_compiles() {
        assert!(crate::domain::is_valid_category("insights"));
    }

    /// Different content lengths give different vectors.
    struct FakeProvider;

    #[async_trait]
    impl EmbeddingProvider for FakeProvider {
        async fn embed(&self, texts: &[String], _kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|t| {
                    let mut v = vec![0.0f32; EMBEDDING_DIM];
                    v[0] = 1.0 + t.len() as f32;
                    v[1] = 1.0;
                    v
                })
                .collect())
        }
    }

    #[tokio::test]
    async fn reembed_all_rewrites_every_vector_and_keeps_updated_at() {
        let store = Store::open(":memory:").unwrap();
        let old = vec![9.0f32; EMBEDDING_DIM];
        let a = store
            .create(
                H,
                "short",
                "insights",
                &[],
                serde_json::json!({}),
                Some(&old),
            )
            .unwrap();
        let b = store
            .create(
                H,
                "a longer memory content",
                "projects",
                &[],
                serde_json::json!({}),
                Some(&old),
            )
            .unwrap();

        let embedder = Embedder::new(Box::new(FakeProvider));
        let n = crate::reembed_all(&store, &embedder).await.unwrap();
        assert_eq!(n, 2);

        let all = crate::storage::Store::all_embeddings(&store, &h()).unwrap();
        assert_eq!(all.len(), 2);
        for (id, v) in &all {
            assert_eq!(v.len(), EMBEDDING_DIM);
            // The old vector was all 9s and not normalized.
            let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1e-4, "vector for {id} not normalized");
            assert_ne!(v[2], 9.0);
        }
        assert_ne!(all[0].1, all[1].1);

        for m in [&a, &b] {
            let after = store.get(&h(), &m.id).unwrap().unwrap();
            assert_eq!(after.updated_at, m.updated_at);
        }
    }
}
