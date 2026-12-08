//! Shared harness for the HTTP behaviour tests: a real router over an
//! in-memory store, an offline embedding provider, and a listener bound
//! inside this suite's port range.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]
#![allow(
    dead_code,
    reason = "each test crate uses a different part of this shared helper module"
)]

use async_trait::async_trait;
use mem0ri4n::auth::{hash_key, KeyMap};
use mem0ri4n::embedding::{EmbedKind, Embedder, EmbeddingProvider, EMBEDDING_DIM};
use mem0ri4n::server::{router, AppState};
use mem0ri4n::storage::Store;
use serde_json::{json, Value};
use std::sync::Arc;

/// Ports the suite may listen on. A test holds its listener for its whole
/// run, so parallel tests never race for one port.
pub const PORTS: std::ops::RangeInclusive<u16> = 3600..=3619;

pub const MODEL: &str = "fixed-test-model";

/// Vector picked from the text: `axisN` puts the vector on axis N, anything
/// else lands on axis 0. Equal markers mean cosine 1.0, different ones 0.0.
pub struct MarkerProvider;

pub fn axis(i: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; EMBEDDING_DIM];
    v[i] = 1.0;
    v
}

pub fn axis_of(text: &str) -> usize {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .find_map(|w| w.strip_prefix("axis").and_then(|n| n.parse().ok()))
        .filter(|n: &usize| *n < EMBEDDING_DIM)
        .unwrap_or(0)
}

#[async_trait]
impl EmbeddingProvider for MarkerProvider {
    async fn embed(&self, texts: &[String], _kind: EmbedKind) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| axis(axis_of(t))).collect())
    }
}

/// `MEM0RI4N_KEYS` for `(key, fields)` pairs, e.g. `("k", "w=me:r=me,team")`.
pub fn key_spec(entries: &[(&str, &str)]) -> String {
    entries
        .iter()
        .map(|(k, f)| format!("{}:{f}", hash_key(k)))
        .collect::<Vec<_>>()
        .join(";")
}

pub fn state(keys: KeyMap, dedup: f32, link: f32) -> AppState {
    AppState {
        store: Arc::new(Store::open(":memory:").unwrap()),
        embedder: Arc::new(Embedder::new(Box::new(MarkerProvider))),
        keys: Arc::new(keys),
        dedup_threshold: dedup,
        link_threshold: link,
        embedding_provider: "fixed-test".into(),
        embedding_model: MODEL.into(),
        console_building: Arc::default(),
        console_origins: Arc::default(),
        webhook: None,
    }
}

/// Bind the first free port of `PORTS`.
pub async fn bind() -> (tokio::net::TcpListener, u16) {
    for port in PORTS {
        if let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            return (l, port);
        }
    }
    panic!("no free port in {PORTS:?}");
}

pub struct Srv {
    pub base: String,
    pub state: AppState,
    pub http: reqwest::Client,
}

/// Serve `state` on a port of `PORTS` until the test's runtime ends.
pub async fn serve(state: AppState) -> Srv {
    let (listener, port) = bind().await;
    let app = router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Srv {
        base: format!("http://127.0.0.1:{port}"),
        state,
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
    }
}

/// Outcome of one MCP `tools/call`.
#[derive(Debug)]
pub enum Tool {
    Ok(Value),
    Err(String),
    /// Not a tool result at all: the HTTP status and body.
    Http(u16, String),
}

impl Tool {
    pub fn ok(self) -> Value {
        match self {
            Tool::Ok(v) => v,
            other => panic!("expected a tool result, got {other:?}"),
        }
    }
    pub fn err(self) -> String {
        match self {
            Tool::Err(m) => m,
            other => panic!("expected a tool error, got {other:?}"),
        }
    }
}

impl Srv {
    pub async fn tool(&self, key: Option<&str>, name: &str, args: Value) -> Tool {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let mut req = self.http.post(format!("{}/mcp", self.base)).json(&body);
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        if status != 200 {
            return Tool::Http(status, text);
        }
        let v: Value = serde_json::from_str(&text).unwrap();
        let result = &v["result"];
        let msg = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if result["isError"] == json!(true) {
            Tool::Err(msg)
        } else {
            Tool::Ok(serde_json::from_str(&msg).unwrap())
        }
    }

    pub async fn create(&self, key: &str, content: &str, tags: &[&str]) -> String {
        self.tool(
            Some(key),
            "memory",
            json!({"operation": "create", "content": content, "category": "insights", "tags": tags}),
        )
        .await
        .ok()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// GET with an optional `x-api-key` and extra headers: (status, headers, body).
    pub async fn get(
        &self,
        path: &str,
        key: Option<&str>,
        headers: &[(&str, &str)],
    ) -> (u16, reqwest::header::HeaderMap, String) {
        let mut req = self.http.get(format!("{}{path}", self.base));
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        for (n, v) in headers {
            req = req.header(*n, *v);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let h = resp.headers().clone();
        (status, h, resp.text().await.unwrap())
    }

    pub async fn post_json(&self, path: &str, key: Option<&str>, body: &Value) -> (u16, String) {
        let mut req = self.http.post(format!("{}{path}", self.base)).json(body);
        if let Some(k) = key {
            req = req.header("x-api-key", k);
        }
        let resp = req.send().await.unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    }

    /// Index one file into `scope` through `/repo-index/` as `key`, the way a
    /// remote index client does: lease, file rows, marker, release.
    pub async fn upload_file(&self, key: &str, scope: &str, repo: &str, path: &str, content: &str) {
        let holder = format!("{key}-holder");
        let head = json!({"repo": repo, "scope": scope, "holder": holder});
        let with = |extra: Value| {
            let mut b = head.clone();
            for (k, v) in extra.as_object().unwrap() {
                b[k] = v.clone();
            }
            b
        };
        let (s, t) = self
            .post_json(
                "/repo-index/lease",
                Some(key),
                &with(json!({"op": "acquire"})),
            )
            .await;
        assert_eq!(s, 200, "lease: {t}");
        let row = json!({
            "key": "s0", "heading_path": "Top", "kind": "section",
            "start_line": 1, "end_line": 3, "content": content,
            "content_hash": format!("h-{content}"), "model": MODEL,
            "vector": mem0ri4n::repo_remote::encode_vector(&axis(axis_of(content))),
        });
        let meta = json!({"description": content, "tags": ["zebra-tag"], "type": "note"});
        let (s, t) = self
            .post_json(
                "/repo-index/file",
                Some(key),
                &with(json!({"path": path, "rows": [row], "meta": meta})),
            )
            .await;
        assert_eq!(s, 200, "file: {t}");
        let (s, t) = self
            .post_json(
                "/repo-index/marker",
                Some(key),
                &with(json!({"commit": "c1", "dirty": [], "bump": true})),
            )
            .await;
        assert_eq!(s, 200, "marker: {t}");
        let (s, t) = self
            .post_json(
                "/repo-index/lease",
                Some(key),
                &with(json!({"op": "release"})),
            )
            .await;
        assert_eq!(s, 200, "release: {t}");
    }
}

/// Whether any of `markers` occurs anywhere in `text`.
pub fn leaks(text: &str, markers: &[&str]) -> Vec<String> {
    markers
        .iter()
        .filter(|m| text.contains(**m))
        .map(std::string::ToString::to_string)
        .collect()
}
