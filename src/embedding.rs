//! Embedding providers. Chunking lives in `Embedder`, above the provider
//! trait, so every provider gets it (docs/DECISIONS.md, Foundations).

use anyhow::{Context, Result};
use async_trait::async_trait;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

pub const EMBEDDING_DIM: usize = 768;
pub const CHUNK_MAX_CHARS: usize = 6000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedKind {
    Document,
    Query,
}

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// One vector per input, `EMBEDDING_DIM` long. Model-specific handling per
    /// kind (task prefixes) belongs here; `Embedder` normalizes.
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>>;
}

/// Outcome of the most recent embed attempt, exposed via /health so clients
/// can check the provider without spending their own call budget first.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct EmbedStatus {
    /// None until the first embed attempt after startup.
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Unix seconds of the last embed attempt.
    pub at: Option<u64>,
}

/// Provider-neutral wrapper: chunking, averaging, normalization.
pub struct Embedder {
    provider: Box<dyn EmbeddingProvider>,
    status: Mutex<EmbedStatus>,
}

impl std::fmt::Debug for Embedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Embedder")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Embedder {
    pub fn new(provider: Box<dyn EmbeddingProvider>) -> Self {
        Self {
            provider,
            status: Mutex::new(EmbedStatus::default()),
        }
    }

    /// Long content is chunked, embedded in one provider call, averaged and
    /// L2-normalized.
    pub async fn embed_document(&self, content: &str) -> Result<Vec<f32>> {
        let chunks = chunk_text(content, CHUNK_MAX_CHARS);
        let result = self
            .provider
            .embed(&chunks, EmbedKind::Document)
            .await
            .and_then(|vectors| {
                validate_provider_output(&vectors, chunks.len())?;
                Ok(vectors)
            });
        self.record(&result);
        let vectors = result?;

        let mut avg = vec![0.0f32; EMBEDDING_DIM];
        for v in &vectors {
            for (a, x) in avg.iter_mut().zip(v.iter()) {
                *a += x;
            }
        }
        let n = vectors.len() as f32;
        for a in &mut avg {
            *a /= n;
        }
        normalize(&mut avg);
        Ok(avg)
    }

    /// One normalized vector per text, no chunking: the repo indexer cuts its
    /// own pieces under the provider's limit.
    pub async fn embed_pieces(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let result = self
            .provider
            .embed(texts, EmbedKind::Document)
            .await
            .and_then(|vectors| {
                validate_provider_output(&vectors, texts.len())?;
                Ok(vectors)
            });
        self.record(&result);
        let mut vectors = result?;
        for v in &mut vectors {
            normalize(v);
        }
        Ok(vectors)
    }

    /// Queries are never chunked.
    pub async fn embed_query(&self, query: &str) -> Result<Vec<f32>> {
        let texts = [query.to_string()];
        let result = self
            .provider
            .embed(&texts, EmbedKind::Query)
            .await
            .and_then(|vectors| {
                validate_provider_output(&vectors, 1)?;
                Ok(vectors)
            });
        self.record(&result);
        let vectors = result?;
        let mut v = vectors
            .into_iter()
            .next()
            .context("provider returned no vector")?;
        normalize(&mut v);
        Ok(v)
    }

    pub fn last_status(&self) -> EmbedStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// One tiny live embed. It costs a real API request, so call it only on
    /// explicit request (`/health?probe=1`), never from a periodic healthcheck.
    pub async fn probe(&self) -> EmbedStatus {
        let _ = self.embed_query("mem0ri4n embedding probe").await;
        self.last_status()
    }

    fn record<T>(&self, result: &Result<T>) {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .ok();
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = EmbedStatus {
            ok: Some(result.is_ok()),
            error: result.as_ref().err().map(|e| format!("{e:#}")),
            at,
        };
    }
}

fn validate_provider_output(vectors: &[Vec<f32>], expected: usize) -> Result<()> {
    anyhow::ensure!(
        vectors.len() == expected,
        "embedding provider returned {} vectors for {} texts",
        vectors.len(),
        expected
    );
    for (i, v) in vectors.iter().enumerate() {
        anyhow::ensure!(
            v.len() == EMBEDDING_DIM,
            "embedding provider returned vector {} with dimension {} (expected {})",
            i,
            v.len(),
            EMBEDDING_DIM
        );
    }
    Ok(())
}

/// Chunks of at most `max_chars`, split at paragraph boundaries where
/// possible. Sizes count chars, not bytes, so a multi-byte character is never
/// cut. Never returns an empty vec.
pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;

    for para in text.split("\n\n") {
        let para_chars = para.chars().count();
        let sep_chars = if current_chars == 0 { 0 } else { 2 };

        if current_chars + sep_chars + para_chars <= max_chars {
            if sep_chars > 0 {
                current.push_str("\n\n");
            }
            current.push_str(para);
            current_chars += sep_chars + para_chars;
            continue;
        }

        if current_chars > 0 {
            chunks.push(std::mem::take(&mut current));
            // current_chars is unconditionally reassigned below.
        }

        if para_chars <= max_chars {
            current.push_str(para);
            current_chars = para_chars;
        } else {
            let mut piece = String::new();
            let mut piece_chars = 0usize;
            for ch in para.chars() {
                piece.push(ch);
                piece_chars += 1;
                if piece_chars == max_chars {
                    chunks.push(std::mem::take(&mut piece));
                    piece_chars = 0;
                }
            }
            // Remainder becomes the open chunk so following paragraphs can pack in.
            current = piece;
            current_chars = piece_chars;
        }
    }

    if current_chars > 0 {
        chunks.push(current);
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

/// L2-normalize in place. A zero vector is left unchanged.
pub fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Always adds the nomic-embed-text task prefixes: retrieval quality depends
/// on them.
#[derive(Debug)]
pub struct OllamaProvider {
    pub base_url: String,
    pub model: String,
    client: reqwest::Client,
}

impl OllamaProvider {
    pub fn new(base_url: String, model: String) -> Self {
        Self {
            base_url,
            model,
            client: reqwest::Client::new(),
        }
    }
}

#[derive(serde::Deserialize)]
struct OllamaEmbedResponse {
    embeddings: Vec<Vec<f32>>,
}

#[async_trait]
impl EmbeddingProvider for OllamaProvider {
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
        let prefix = match kind {
            EmbedKind::Document => "search_document: ",
            EmbedKind::Query => "search_query: ",
        };
        let input: Vec<String> = texts.iter().map(|t| format!("{prefix}{t}")).collect();
        let url = format!("{}/api/embed", self.base_url.trim_end_matches('/'));

        let response = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "model": self.model, "input": input }))
            .send()
            .await
            .with_context(|| format!("POST {url} failed (is ollama running?)"))?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(500).collect();
            anyhow::bail!("ollama embed request to {url} failed with {status}: {snippet}");
        }

        let parsed: OllamaEmbedResponse = response
            .json()
            .await
            .with_context(|| format!("failed to parse ollama /api/embed response from {url}"))?;
        Ok(parsed.embeddings)
    }
}

/// Task prefixes are off by default: they are model-specific and wrong for
/// most cloud models. A local nomic-embed-text needs them (`with_prefixes`),
/// and its retrieval quality drops silently without them.
pub struct OpenAiCompatProvider {
    pub base_url: String,
    pub model: String,
    api_key: Option<String>,
    doc_prefix: String,
    query_prefix: String,
    client: reqwest::Client,
}

// Hand-written so `{:?}` never prints the API key.
impl std::fmt::Debug for OpenAiCompatProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatProvider")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("doc_prefix", &self.doc_prefix)
            .field("query_prefix", &self.query_prefix)
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatProvider {
    pub fn new(base_url: String, model: String, api_key: Option<String>) -> Self {
        Self {
            base_url,
            model,
            api_key,
            doc_prefix: String::new(),
            query_prefix: String::new(),
            client: reqwest::Client::new(),
        }
    }

    /// Prefixes are used verbatim, so they carry their own separator
    /// (`"search_document: "`). Empty disables.
    #[must_use]
    pub fn with_prefixes(mut self, doc_prefix: String, query_prefix: String) -> Self {
        self.doc_prefix = doc_prefix;
        self.query_prefix = query_prefix;
        self
    }
}

#[derive(serde::Deserialize)]
struct OpenAiEmbedResponse {
    data: Vec<OpenAiEmbedItem>,
}

#[derive(serde::Deserialize)]
struct OpenAiEmbedItem {
    // Google's OpenAI-compat layer omits `index`; fall back to response order.
    #[serde(default)]
    index: Option<usize>,
    embedding: Vec<f32>,
}

#[async_trait]
impl EmbeddingProvider for OpenAiCompatProvider {
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
        let prefix = match kind {
            EmbedKind::Document => self.doc_prefix.as_str(),
            EmbedKind::Query => self.query_prefix.as_str(),
        };
        let prefixed: Option<Vec<String>> = if prefix.is_empty() {
            None
        } else {
            Some(texts.iter().map(|t| format!("{prefix}{t}")).collect())
        };
        let input: &[String] = prefixed.as_deref().unwrap_or(texts);

        let url = format!("{}/embeddings", self.base_url.trim_end_matches('/'));
        let mut request = self.client.post(&url).json(&serde_json::json!({
            "model": self.model,
            "input": input,
            "dimensions": EMBEDDING_DIM,
        }));
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }

        let response = request
            .send()
            .await
            .with_context(|| format!("POST {url} failed (is the embedding server reachable?)"))?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(500).collect();
            anyhow::bail!("embeddings request to {url} failed with {status}: {snippet}");
        }

        let parsed: OpenAiEmbedResponse = response
            .json()
            .await
            .with_context(|| format!("failed to parse embeddings response from {url}"))?;
        // The API does not promise input order.
        let mut items: Vec<(usize, OpenAiEmbedItem)> =
            parsed.data.into_iter().enumerate().collect();
        items.sort_by_key(|(pos, item)| item.index.unwrap_or(*pos));
        Ok(items.into_iter().map(|(_, i)| i.embedding).collect())
    }
}

/// Result of probing one embed base URL.
#[derive(Clone, Debug, serde::Serialize)]
pub struct UrlProbe {
    pub url: String,
    pub ok: bool,
    pub ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The first URL that answers a real embed. A real embed with the indexer's
/// model and key proves auth and model, not only an open port. `total` is
/// longer than `connect` because a socket-activated helper accepts at once
/// but answers only after it has loaded the model.
pub async fn choose_embed_url(
    urls: &[String],
    model: &str,
    api_key: Option<String>,
    connect: std::time::Duration,
    total: std::time::Duration,
) -> Result<(usize, Vec<UrlProbe>)> {
    anyhow::ensure!(!urls.is_empty(), "no embed URL configured");
    let client = reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(total)
        .build()
        .context("building the probe HTTP client")?;
    let mut probes = Vec::new();
    for (i, url) in urls.iter().enumerate() {
        let mut provider =
            OpenAiCompatProvider::new(url.clone(), model.to_string(), api_key.clone());
        provider.client = client.clone();
        let t0 = std::time::Instant::now();
        let texts = ["mem0ri4n embed url probe".to_string()];
        let result = provider
            .embed(&texts, EmbedKind::Query)
            .await
            .and_then(|v| validate_provider_output(&v, 1));
        let ms = t0.elapsed().as_millis();
        let probe = UrlProbe {
            url: url.clone(),
            ok: result.is_ok(),
            ms,
            error: result.err().map(|e| format!("{e:#}")),
        };
        tracing::info!(url = %probe.url, ok = probe.ok, ms = u64::try_from(probe.ms).unwrap_or(u64::MAX), error = ?probe.error, "embed url probe");
        let ok = probe.ok;
        probes.push(probe);
        if ok {
            tracing::info!(url = %url, index = i, of = urls.len(), "embed url chosen");
            return Ok((i, probes));
        }
    }
    anyhow::bail!(
        "no embed URL answered a probe embed: {}",
        probes
            .iter()
            .map(|p| format!(
                "{} ({} ms): {}",
                p.url,
                p.ms,
                p.error.as_deref().unwrap_or("?")
            ))
            .collect::<Vec<_>>()
            .join("; ")
    )
}

/// Split a comma-separated `OPENAI_BASE_URL`.
pub fn split_url_list(spec: &str) -> Vec<String> {
    spec.split(',')
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn chunk_short_text_is_single_chunk() {
        let chunks = chunk_text("hello world", 6000);
        assert_eq!(chunks, vec!["hello world".to_string()]);
    }

    #[test]
    fn chunk_multi_paragraph_splits_on_paragraph_boundary() {
        // Two 5-char paragraphs, joined length 12 > max 8 -> split at "\n\n".
        let chunks = chunk_text("aaaaa\n\nbbbbb", 8);
        assert_eq!(chunks, vec!["aaaaa".to_string(), "bbbbb".to_string()]);
    }

    #[test]
    fn chunk_paragraphs_pack_greedily() {
        // First two paragraphs fit together (3+2+3=8), third overflows.
        let chunks = chunk_text("aaa\n\nbbb\n\nccc", 8);
        assert_eq!(chunks, vec!["aaa\n\nbbb".to_string(), "ccc".to_string()]);
    }

    #[test]
    fn chunk_oversized_single_paragraph_hard_splits() {
        let text = "x".repeat(25);
        let chunks = chunk_text(&text, 10);
        assert_eq!(chunks, vec!["x".repeat(10), "x".repeat(10), "x".repeat(5)]);
    }

    #[test]
    fn chunk_all_chunks_within_max() {
        let text = format!(
            "{}\n\n{}\n\n{}",
            "a".repeat(7),
            "b".repeat(30),
            "c".repeat(4)
        );
        let max = 10;
        let chunks = chunk_text(&text, max);
        assert!(!chunks.is_empty());
        for c in &chunks {
            assert!(c.chars().count() <= max, "chunk too long: {c:?}");
            assert!(!c.is_empty());
        }
    }

    #[test]
    fn chunk_empty_input_returns_one_empty_chunk() {
        assert_eq!(chunk_text("", 6000), vec![String::new()]);
    }

    #[test]
    fn chunk_cyrillic_splits_on_char_boundaries() {
        // 25 two-byte chars; byte-based splitting at 10 would panic mid-char.
        let text = "привет мир как дела абвгд".to_string();
        assert_eq!(text.chars().count(), 25);
        let chunks = chunk_text(&text, 10);
        for c in &chunks {
            assert!(c.chars().count() <= 10);
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn chunk_cyrillic_paragraphs_split_without_panic() {
        let text = format!("{}\n\n{}", "я".repeat(9), "ю".repeat(9));
        let chunks = chunk_text(&text, 10);
        assert_eq!(chunks, vec!["я".repeat(9), "ю".repeat(9)]);
    }

    #[test]
    fn normalize_known_vector_becomes_unit() {
        let mut v = vec![3.0f32, 4.0];
        normalize(&mut v);
        assert!((v[0] - 0.6).abs() < 1e-6);
        assert!((v[1] - 0.8).abs() < 1e-6);
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
    }

    #[test]
    fn normalize_zero_vector_unchanged() {
        let mut v = vec![0.0f32; 5];
        normalize(&mut v);
        assert_eq!(v, vec![0.0f32; 5]);
    }

    /// Records every call; for text index i returns a `dim`-long vector of
    /// zeros with position i set to 2.0.
    struct MockProvider {
        dim: usize,
        calls: Mutex<Vec<(Vec<String>, EmbedKind)>>,
    }

    impl MockProvider {
        fn new(dim: usize) -> Self {
            Self {
                dim,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl EmbeddingProvider for MockProvider {
        async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
            self.calls.lock().unwrap().push((texts.to_vec(), kind));
            Ok(texts
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    let mut v = vec![0.0f32; self.dim];
                    v[i % self.dim] = 2.0;
                    v
                })
                .collect())
        }
    }

    fn embedder_with_mock(dim: usize) -> (Embedder, std::sync::Arc<MockProvider>) {
        struct Shared(std::sync::Arc<MockProvider>);
        #[async_trait]
        impl EmbeddingProvider for Shared {
            async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
                self.0.embed(texts, kind).await
            }
        }
        let mock = std::sync::Arc::new(MockProvider::new(dim));
        (Embedder::new(Box::new(Shared(mock.clone()))), mock)
    }

    #[tokio::test]
    async fn embed_document_short_is_one_call_one_text() {
        let (embedder, mock) = embedder_with_mock(EMBEDDING_DIM);
        let result = embedder.embed_document("short doc").await.unwrap();
        assert_eq!(result.len(), EMBEDDING_DIM);

        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, vec!["short doc".to_string()]);
        assert_eq!(calls[0].1, EmbedKind::Document);
    }

    #[tokio::test]
    async fn embed_document_long_is_one_call_many_texts() {
        let (embedder, mock) = embedder_with_mock(EMBEDDING_DIM);
        let content = format!("{}\n\n{}", "a".repeat(4000), "b".repeat(4000));
        embedder.embed_document(&content).await.unwrap();

        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "all chunks must go in ONE provider call");
        assert_eq!(calls[0].0.len(), 2);
        assert_eq!(calls[0].1, EmbedKind::Document);
    }

    #[tokio::test]
    async fn embed_document_result_is_normalized_average() {
        let (embedder, _mock) = embedder_with_mock(EMBEDDING_DIM);
        let content = format!("{}\n\n{}", "a".repeat(4000), "b".repeat(4000));
        // Mock vectors: [2,0,...] and [0,2,...] -> average [1,1,0,...]
        // -> normalized [1/sqrt(2), 1/sqrt(2), 0, ...].
        let result = embedder.embed_document(&content).await.unwrap();
        let expected = 1.0f32 / 2.0f32.sqrt();
        assert!((result[0] - expected).abs() < 1e-6);
        assert!((result[1] - expected).abs() < 1e-6);
        assert!(result[2..].iter().all(|&x| x == 0.0));
        let norm: f32 = result.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5);
    }

    #[tokio::test]
    async fn embed_query_is_single_unchunked_query_kind() {
        let (embedder, mock) = embedder_with_mock(EMBEDDING_DIM);
        // Longer than CHUNK_MAX_CHARS to prove queries are never chunked.
        let query = "q".repeat(CHUNK_MAX_CHARS + 100);
        let result = embedder.embed_query(&query).await.unwrap();
        assert_eq!(result.len(), EMBEDDING_DIM);

        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0.len(), 1);
        assert_eq!(calls[0].0[0], query);
        assert_eq!(calls[0].1, EmbedKind::Query);
        // Normalized: [2,0,...] -> [1,0,...].
        assert!((result[0] - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn embed_document_wrong_dimension_errors() {
        let (embedder, _mock) = embedder_with_mock(3);
        let err = embedder.embed_document("doc").await.unwrap_err();
        assert!(err.to_string().contains("dimension"), "got: {err}");
    }

    #[tokio::test]
    async fn status_lifecycle_unknown_then_ok_then_error() {
        let (embedder, _mock) = embedder_with_mock(EMBEDDING_DIM);
        assert_eq!(embedder.last_status().ok, None, "unknown before first call");

        embedder.embed_query("hello").await.unwrap();
        let s = embedder.last_status();
        assert_eq!(s.ok, Some(true));
        assert!(s.error.is_none());
        assert!(s.at.is_some());

        // A wrong-dimension provider is a failure the status must reflect.
        let (bad, _mock) = embedder_with_mock(3);
        bad.embed_document("doc").await.unwrap_err();
        let s = bad.last_status();
        assert_eq!(s.ok, Some(false));
        assert!(s.error.unwrap().contains("dimension"));
    }

    #[tokio::test]
    async fn probe_runs_one_embed_and_returns_status() {
        let (embedder, mock) = embedder_with_mock(EMBEDDING_DIM);
        let s = embedder.probe().await;
        assert_eq!(s.ok, Some(true));
        assert_eq!(mock.calls.lock().unwrap().len(), 1);
    }

    /// Mock openai-compatible /embeddings endpoint: records the auth header
    /// and request body, answers with two fixed vectors in REVERSED index
    /// order to prove the provider re-sorts by index.
    #[expect(
        clippy::type_complexity,
        reason = "one-off test capture slot; an alias would hide what it holds"
    )]
    async fn spawn_mock_openai(
        seen: std::sync::Arc<Mutex<Option<(Option<String>, serde_json::Value)>>>,
    ) -> String {
        use axum::{routing::post, Json, Router};

        let app = Router::new().route(
            "/v1/embeddings",
            post(
                move |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| {
                    let seen = seen.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        *seen.lock().unwrap() = Some((auth, body));
                        let mut v0 = vec![0.0f32; EMBEDDING_DIM];
                        v0[0] = 1.0;
                        let mut v1 = vec![0.0f32; EMBEDDING_DIM];
                        v1[1] = 1.0;
                        Json(serde_json::json!({
                            "data": [
                                {"index": 1, "embedding": v1},
                                {"index": 0, "embedding": v0},
                            ]
                        }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn openai_compat_sends_bearer_and_dimensions_and_sorts_by_index() {
        let seen = std::sync::Arc::new(Mutex::new(None));
        let base = spawn_mock_openai(seen.clone()).await;

        let provider = OpenAiCompatProvider::new(
            base,
            "test-embed-model".to_string(),
            Some("sekret".to_string()),
        );
        let texts = ["first".to_string(), "second".to_string()];
        let vectors = provider.embed(&texts, EmbedKind::Document).await.unwrap();

        // Reordered by index despite the reversed response.
        assert_eq!(vectors.len(), 2);
        assert_eq!(vectors[0][0], 1.0);
        assert_eq!(vectors[1][1], 1.0);

        let (auth, body) = seen.lock().unwrap().clone().expect("request captured");
        assert_eq!(auth.as_deref(), Some("Bearer sekret"));
        assert_eq!(body["model"], "test-embed-model");
        assert_eq!(body["dimensions"], EMBEDDING_DIM);
        // No task prefixes on the input texts.
        assert_eq!(body["input"], serde_json::json!(["first", "second"]));
    }

    #[tokio::test]
    async fn openai_compat_applies_configured_task_prefixes() {
        let seen = std::sync::Arc::new(Mutex::new(None));
        let base = spawn_mock_openai(seen.clone()).await;

        let provider = OpenAiCompatProvider::new(base, "nomic-embed-text".to_string(), None)
            .with_prefixes(
                "search_document: ".to_string(),
                "search_query: ".to_string(),
            );

        provider
            .embed(&["first".to_string()], EmbedKind::Document)
            .await
            .unwrap();
        let (_, body) = seen.lock().unwrap().clone().expect("request captured");
        assert_eq!(body["input"], serde_json::json!(["search_document: first"]));

        provider
            .embed(&["first".to_string()], EmbedKind::Query)
            .await
            .unwrap();
        let (_, body) = seen.lock().unwrap().clone().expect("request captured");
        assert_eq!(body["input"], serde_json::json!(["search_query: first"]));
    }

    #[tokio::test]
    async fn openai_compat_accepts_response_without_index_in_order() {
        // Google's OpenAI-compat layer omits `index`; response order must win.
        use axum::{routing::post, Json, Router};
        let app = Router::new().route(
            "/v1/embeddings",
            post(|| async {
                let mut v0 = vec![0.0f32; EMBEDDING_DIM];
                let mut v1 = vec![0.0f32; EMBEDDING_DIM];
                v0[0] = 1.0;
                v1[1] = 1.0;
                Json(serde_json::json!({
                    "data": [
                        {"embedding": v0},
                        {"embedding": v1},
                    ]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = OpenAiCompatProvider::new(
            format!("http://{addr}/v1"),
            "gemini-embedding-001".to_string(),
            Some("sekret".to_string()),
        );
        let texts = ["first".to_string(), "second".to_string()];
        let vectors = provider.embed(&texts, EmbedKind::Document).await.unwrap();

        assert_eq!(vectors.len(), 2);
        assert_eq!(vectors[0][0], 1.0);
        assert_eq!(vectors[1][1], 1.0);
    }

    #[tokio::test]
    async fn openai_compat_omits_auth_header_without_key() {
        let seen = std::sync::Arc::new(Mutex::new(None));
        let base = spawn_mock_openai(seen.clone()).await;

        let provider = OpenAiCompatProvider::new(base, "test-embed-model".to_string(), None);
        provider
            .embed(&["only".to_string()], EmbedKind::Query)
            .await
            .unwrap();

        let (auth, _) = seen.lock().unwrap().clone().expect("request captured");
        assert_eq!(auth, None);
    }

    #[tokio::test]
    async fn openai_compat_http_error_is_reported_with_body() {
        use axum::{routing::post, Router};
        let app = Router::new().route(
            "/v1/embeddings",
            post(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "model exploded",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let provider = OpenAiCompatProvider::new(
            format!("http://{addr}/v1"),
            "test-embed-model".to_string(),
            None,
        );
        let err = provider
            .embed(&["boom".to_string()], EmbedKind::Document)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("500"), "got: {msg}");
        assert!(msg.contains("model exploded"), "got: {msg}");
    }

    #[tokio::test]
    #[ignore = "requires live ollama with nomic-embed-text"]
    async fn live_ollama_embeds_768_dim_finite_vector() {
        let provider = OllamaProvider::new(
            "http://localhost:11434".to_string(),
            "nomic-embed-text".to_string(),
        );
        let embedder = Embedder::new(Box::new(provider));
        let v = embedder
            .embed_document("the quick brown fox")
            .await
            .unwrap();
        assert_eq!(v.len(), 768);
        assert!(v.iter().all(|x| x.is_finite()));
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-3);
    }
    #[tokio::test]
    async fn choose_embed_url_skips_dead_and_unauthorized_urls() {
        use axum::{routing::post, Router};
        // Dead: bind a port, then drop the listener.
        let dead = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}/v1", l.local_addr().unwrap())
        };
        // 401: the helper is up but the key is wrong.
        let app = Router::new().route(
            "/v1/embeddings",
            post(|| async { (axum::http::StatusCode::UNAUTHORIZED, "Invalid API Key") }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unauthorized = format!("http://{}/v1", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let app = Router::new().route(
            "/v1/embeddings",
            post(|| async {
                let mut v = vec![0.0f32; EMBEDDING_DIM];
                v[0] = 1.0;
                axum::Json(serde_json::json!({"data": [{"index": 0, "embedding": v}]}))
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let good = format!("http://{}/v1", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let urls = vec![dead.clone(), unauthorized.clone(), good.clone()];
        let short = std::time::Duration::from_secs(2);
        let (i, probes) = choose_embed_url(&urls, "m", Some("k".into()), short, short)
            .await
            .unwrap();
        assert_eq!(i, 2);
        assert_eq!(probes.len(), 3);
        assert!(!probes[0].ok && !probes[1].ok && probes[2].ok);
        assert!(
            probes[1].error.as_deref().unwrap().contains("401"),
            "{:?}",
            probes[1]
        );

        // First URL up: chosen without probing the rest.
        let (i, probes) = choose_embed_url(&[good.clone(), dead.clone()], "m", None, short, short)
            .await
            .unwrap();
        assert_eq!((i, probes.len()), (0, 1));

        // None up: a clear error naming each URL.
        let err = choose_embed_url(
            &[dead.clone(), unauthorized.clone()],
            "m",
            None,
            short,
            short,
        )
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(&dead) && msg.contains(&unauthorized), "{msg}");
    }

    #[test]
    fn url_list_splits_on_commas() {
        assert_eq!(split_url_list("http://a/v1"), ["http://a/v1"]);
        assert_eq!(
            split_url_list(" http://a/v1 , http://b/v1,"),
            ["http://a/v1", "http://b/v1"]
        );
    }
}
