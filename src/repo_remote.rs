//! Remote repo indexing: the server's `/repo-index/` store API and
//! the client `IndexStore` that talks to it.
//!
//! Roles are configuration: whoever can embed does, and the server is where
//! the rows live. A client on another machine cuts, hashes and embeds with
//! the same code as a local run (`crate::repo_index`) and uploads rows here.
//!
//! Endpoints and status codes: docs/DECISIONS.md. A marker without a
//! fingerprint clears the stored one, so a client that sends none leaves
//! nothing stale to compare.

use crate::auth::Principal;
use crate::embedding::EMBEDDING_DIM;
use crate::repo_index::{IndexState, IndexStore};
use crate::server::AppState;
use crate::storage::{
    now_ms, FileMeta, LeaseLost, LeaseOp, LeaseOutcome, RepoHash, RepoLease, RepoRow,
};
use anyhow::{bail, Context, Result};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Largest request body: one file's rows. A fresh row is at most about 4 KB
/// of base64 vector plus 3000 chars of content. 64 full-budget sections plus
/// the file row measure 477 KB (`wire_size_of_a_64_section_file_fits`), but
/// one large markdown file (660 KB, 203 headings) needed 2.4 MB.
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

pub fn encode_vector(v: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(v.len() * 4);
    for f in v {
        bytes.extend_from_slice(&f.to_le_bytes());
    }
    B64.encode(bytes)
}

pub fn decode_vector(s: &str) -> Result<Vec<f32>> {
    let bytes = B64.decode(s.trim()).context("vector is not valid base64")?;
    anyhow::ensure!(
        bytes.len().is_multiple_of(4),
        "vector byte length {} is not a multiple of 4",
        bytes.len()
    );
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireRow {
    pub key: String,
    pub heading_path: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
    pub content: String,
    pub content_hash: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<String>,
}

impl WireRow {
    pub fn from_row(r: &RepoRow) -> WireRow {
        WireRow {
            key: r.section_key.clone(),
            heading_path: r.heading_path.clone(),
            kind: r.kind.clone(),
            start_line: r.start_line,
            end_line: r.end_line,
            content: r.content.clone(),
            content_hash: r.content_hash.clone(),
            model: r.model.clone(),
            vector: r.embedding.as_deref().map(encode_vector),
        }
    }
}

/// Repo names go into `meta` keys (`repo_index:<scope>:<repo>:...`).
pub(crate) fn valid_repo(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_path(p: &str) -> bool {
    !p.is_empty() && p.len() <= 4096 && !p.contains('\0')
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"error": msg.into()}))).into_response()
}

fn lease_json(l: &RepoLease) -> Value {
    json!({"holder": l.holder, "expires_in_ms": l.expires_at_ms.saturating_sub(now_ms())})
}

/// Resolve the key and the scope; `write` asks for write access.
#[expect(
    clippy::result_large_err,
    reason = "the Err is the ready HTTP response; boxing it buys nothing here"
)]
fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    scope: Option<&str>,
    write: bool,
) -> Result<(Principal, String), Response> {
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(p) = state.keys.resolve(key).cloned() else {
        return Err(err(
            StatusCode::UNAUTHORIZED,
            "unauthorized: missing or invalid x-api-key",
        ));
    };
    let default = p.default_reads().remove(0);
    let scope = scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&default)
        .to_string();
    if write && p.write_scope.is_none() {
        return Err(refuse_read_only(key, &scope));
    }
    let allowed = if write {
        p.write_scope.as_deref() == Some(scope.as_str())
    } else {
        p.read_scopes.contains(&scope)
    };
    if !allowed {
        let what = if write { "write" } else { "read" };
        tracing::warn!(key = %crate::auth::hash_key(key)[..8], %scope, what, "repo-index request refused: scope not granted");
        return Err(err(
            StatusCode::FORBIDDEN,
            format!("this key does not {what} scope '{scope}'"),
        ));
    }
    Ok((p, scope))
}

fn refuse_read_only(key: &str, scope: &str) -> Response {
    tracing::warn!(key = %crate::auth::hash_key(key)[..8], %scope, "repo-index write refused: read-only key");
    err(
        StatusCode::FORBIDDEN,
        "this key is read-only (no w= in the key map): it cannot write the repo index",
    )
}

/// Map a store error: a lost lease or a stale keep is 409, anything else 500.
fn store_err(e: &anyhow::Error) -> Response {
    if let Some(l) = e.downcast_ref::<LeaseLost>() {
        return err(StatusCode::CONFLICT, l.to_string());
    }
    if let Some(s) = e.downcast_ref::<crate::storage::StaleKeep>() {
        return err(StatusCode::CONFLICT, s.to_string());
    }
    tracing::error!(error = %format!("{e:#}"), "repo-index store error");
    err(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

#[derive(Debug, Deserialize)]
pub struct RepoQuery {
    repo: String,
    scope: Option<String>,
}

pub async fn get_state(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RepoQuery>,
) -> Response {
    let (_, scope) = match authorize(&state, &headers, q.scope.as_deref(), false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !valid_repo(&q.repo) {
        return err(
            StatusCode::BAD_REQUEST,
            "repo must be 1-128 chars of [A-Za-z0-9._-]",
        );
    }
    let fingerprint = match state.store.repo_fingerprint(&scope, &q.repo) {
        Ok(f) => f,
        Err(e) => return store_err(&e),
    };
    let progress = match state.store.repo_progress(&scope, &q.repo) {
        Ok(p) => p,
        Err(e) => return store_err(&e),
    };
    match state.store.repo_state(&scope, &q.repo) {
        Ok((commit, dirty, lease)) => {
            let lease = lease
                .filter(|l| l.expires_at_ms > now_ms())
                .map(|l| lease_json(&l));
            Json(json!({
                "scope": scope, "repo": q.repo, "commit": commit, "dirty": dirty,
                "model": state.embedding_model, "dim": EMBEDDING_DIM,
                "fingerprint": fingerprint, "lease": lease, "progress": progress,
            }))
            .into_response()
        }
        Err(e) => store_err(&e),
    }
}

pub async fn get_hashes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<RepoQuery>,
) -> Response {
    let (_, scope) = match authorize(&state, &headers, q.scope.as_deref(), false) {
        Ok(v) => v,
        Err(r) => return r,
    };
    if !valid_repo(&q.repo) {
        return err(
            StatusCode::BAD_REQUEST,
            "repo must be 1-128 chars of [A-Za-z0-9._-]",
        );
    }
    match state.store.repo_hashes(&scope, &q.repo) {
        Ok(rows) => {
            let rows: Vec<[String; 4]> = rows
                .into_iter()
                .map(|h| [h.path, h.section_key, h.content_hash, h.model])
                .collect();
            Json(json!({"rows": rows})).into_response()
        }
        Err(e) => store_err(&e),
    }
}

/// Fields every write request carries.
#[derive(Deserialize)]
struct WriteHead {
    repo: String,
    scope: Option<String>,
    holder: String,
}

/// Read a JSON write body under the size cap, authorize it, validate the
/// repo and holder. Returns (scope, head, body). The error response is
/// boxed: a `Response` is large and every success path would carry its size.
async fn write_body<T: serde::de::DeserializeOwned>(
    state: &AppState,
    headers: &HeaderMap,
    body: axum::body::Body,
) -> Result<(String, WriteHead, T), Box<Response>> {
    let too_large = || {
        err(StatusCode::PAYLOAD_TOO_LARGE, format!("request body larger than {MAX_BODY_BYTES} bytes; one request carries one file's rows"))
    };
    let declared = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > MAX_BODY_BYTES) {
        return Err(Box::new(too_large()));
    }
    // The scope is in the body, but an unknown key is refused before the
    // body is read, so it cannot make the server buffer MAX_BODY_BYTES.
    // A read-only key is refused here too, so a body that does not parse
    // cannot turn its 403 into a 400.
    let (p, default) = authorize(state, headers, None, false).map_err(Box::new)?;
    if p.write_scope.is_none() {
        let key = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        return Err(Box::new(refuse_read_only(key, &default)));
    }
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| Box::new(too_large()))?;
    let head: WriteHead = serde_json::from_slice(&bytes).map_err(|e| {
        Box::new(err(
            StatusCode::BAD_REQUEST,
            format!("bad request body: {e}"),
        ))
    })?;
    let (_, scope) = authorize(state, headers, head.scope.as_deref(), true).map_err(Box::new)?;
    if !valid_repo(&head.repo) {
        return Err(Box::new(err(
            StatusCode::BAD_REQUEST,
            "repo must be 1-128 chars of [A-Za-z0-9._-]",
        )));
    }
    if head.holder.is_empty() || head.holder.len() > 128 {
        return Err(Box::new(err(
            StatusCode::BAD_REQUEST,
            "holder must be 1-128 chars",
        )));
    }
    let full: T = serde_json::from_slice(&bytes).map_err(|e| {
        Box::new(err(
            StatusCode::BAD_REQUEST,
            format!("bad request body: {e}"),
        ))
    })?;
    Ok((scope, head, full))
}

#[derive(Deserialize)]
struct LeaseBody {
    op: String,
}

pub async fn post_lease(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let (scope, head, b) = match write_body::<LeaseBody>(&state, &headers, body).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let op = match b.op.as_str() {
        "acquire" => LeaseOp::Acquire,
        "renew" => LeaseOp::Renew,
        "release" => LeaseOp::Release,
        other => {
            return err(
                StatusCode::BAD_REQUEST,
                format!("op must be acquire|renew|release, got {other:?}"),
            )
        }
    };
    match state.store.repo_lease(&scope, &head.repo, &head.holder, op) {
        Ok(LeaseOutcome::Held(l)) => {
            tracing::info!(%scope, repo = %head.repo, holder = %head.holder, op = %b.op, "repo-index lease");
            match l {
                Some(l) => Json(lease_json(&l)).into_response(),
                None => Json(json!({"holder": Value::Null, "expires_in_ms": 0})).into_response(),
            }
        }
        Ok(LeaseOutcome::Busy(l)) => {
            tracing::info!(%scope, repo = %head.repo, holder = %head.holder, op = %b.op, held_by = %l.holder, "repo-index lease busy");
            let mut v = lease_json(&l);
            v["error"] = json!(format!("lease held by {}", l.holder));
            (StatusCode::CONFLICT, Json(v)).into_response()
        }
        Err(e) => store_err(&e),
    }
}

#[derive(Deserialize)]
struct FileBody {
    path: String,
    rows: Vec<WireRow>,
    /// Absent: the stored frontmatter stays.
    #[serde(default)]
    meta: Option<FileMeta>,
}

pub async fn post_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let (scope, head, b) = match write_body::<FileBody>(&state, &headers, body).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if !valid_path(&b.path) {
        return err(
            StatusCode::BAD_REQUEST,
            "path must be 1-4096 bytes without NUL",
        );
    }
    let mut rows = Vec::with_capacity(b.rows.len());
    let mut fresh = 0usize;
    for r in b.rows {
        if r.model != state.embedding_model {
            tracing::warn!(%scope, repo = %head.repo, path = %b.path, row_model = %r.model, server_model = %state.embedding_model, "repo-index rows refused: model mismatch");
            return err(
                StatusCode::CONFLICT,
                format!(
                    "row {:?} was embedded with model '{}' but this server embeds with '{}'; \
                     vectors from different models must not be mixed",
                    r.key, r.model, state.embedding_model
                ),
            );
        }
        let embedding = match r.vector.as_deref().map(decode_vector).transpose() {
            Ok(v) => v,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("row {:?}: {e:#}", r.key)),
        };
        if let Some(v) = &embedding {
            if v.len() != EMBEDDING_DIM {
                return err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!(
                        "row {:?} has a {}-dim vector; this server stores {EMBEDDING_DIM}",
                        r.key,
                        v.len()
                    ),
                );
            }
            fresh += 1;
        }
        rows.push(RepoRow {
            section_key: r.key,
            heading_path: r.heading_path,
            kind: r.kind,
            start_line: r.start_line,
            end_line: r.end_line,
            content: r.content,
            content_hash: r.content_hash,
            embedding,
            model: r.model,
        });
    }
    match state.store.repo_write_file_meta(
        &scope,
        &head.repo,
        &head.holder,
        &b.path,
        &rows,
        b.meta.as_ref(),
    ) {
        Ok(deleted) => {
            tracing::info!(%scope, repo = %head.repo, holder = %head.holder, path = %b.path, rows = rows.len(), fresh, deleted, "repo-index file written");
            Json(json!({"deleted": deleted})).into_response()
        }
        Err(e) => store_err(&e),
    }
}

#[derive(Deserialize)]
struct DeleteBody {
    path: String,
}

pub async fn post_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let (scope, head, b) = match write_body::<DeleteBody>(&state, &headers, body).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if !valid_path(&b.path) {
        return err(
            StatusCode::BAD_REQUEST,
            "path must be 1-4096 bytes without NUL",
        );
    }
    match state
        .store
        .repo_write_file(&scope, &head.repo, &head.holder, &b.path, &[])
    {
        Ok(deleted) => {
            tracing::info!(%scope, repo = %head.repo, holder = %head.holder, path = %b.path, deleted, "repo-index file deleted");
            Json(json!({"deleted": deleted})).into_response()
        }
        Err(e) => store_err(&e),
    }
}

#[derive(Deserialize)]
struct RenameBody {
    from: String,
    to: String,
}

pub async fn post_rename(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let (scope, head, b) = match write_body::<RenameBody>(&state, &headers, body).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if !valid_path(&b.from) || !valid_path(&b.to) {
        return err(
            StatusCode::BAD_REQUEST,
            "from/to must be 1-4096 bytes without NUL",
        );
    }
    match state
        .store
        .repo_rename_file(&scope, &head.repo, &head.holder, &b.from, &b.to)
    {
        Ok(moved) => {
            tracing::info!(%scope, repo = %head.repo, holder = %head.holder, from = %b.from, to = %b.to, moved, "repo-index file renamed");
            Json(json!({"moved": moved})).into_response()
        }
        Err(e) => store_err(&e),
    }
}

#[derive(Deserialize)]
struct MarkerBody {
    commit: String,
    #[serde(default)]
    dirty: Vec<String>,
    #[serde(default)]
    fingerprint: Option<String>,
    #[serde(default)]
    bump: bool,
}

pub async fn post_marker(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let (scope, head, b) = match write_body::<MarkerBody>(&state, &headers, body).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if b.commit.is_empty()
        || b.commit.len() > 64
        || !b.commit.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return err(StatusCode::BAD_REQUEST, "commit must be a hex commit id");
    }
    if b.fingerprint
        .as_deref()
        .is_some_and(|f| f.is_empty() || f.len() > 128 || !f.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return err(
            StatusCode::BAD_REQUEST,
            "fingerprint must be 1-128 hex chars",
        );
    }
    match state.store.repo_set_marker(
        &scope,
        &head.repo,
        &head.holder,
        &b.commit,
        &b.dirty,
        b.fingerprint.as_deref(),
        b.bump,
    ) {
        Ok(()) => {
            tracing::info!(%scope, repo = %head.repo, holder = %head.holder, commit = %b.commit, dirty = ?b.dirty, fingerprint = ?b.fingerprint, bump = b.bump, "repo-index marker set");
            // A remote run ends with the marker and has no budget, so the
            // marker is its "current" record. Skips and errors on the client
            // are not recorded here.
            let progress = crate::domain::IndexProgress {
                time_ms: now_ms(),
                outcome: "current".into(),
                marker: Some(b.commit.clone()),
                target: Some(b.commit.clone()),
                pending: Some(0),
                by: "remote".into(),
                ..Default::default()
            };
            if let Err(e) = state.store.set_repo_progress(&scope, &head.repo, &progress) {
                tracing::warn!(%scope, repo = %head.repo, commit = %b.commit, error = %format!("{e:#}"), "recording the remote run's progress failed");
            }
            // The server holds the memories, so it derives the section tags
            // (crate::repo_tags). A failure is logged; the marker stands.
            let (store, repo) = (std::sync::Arc::clone(&state.store), head.repo.clone());
            let derived = tokio::task::spawn_blocking(move || {
                crate::repo_tags::fill_derived_tags(&store, &scope, &repo)
            })
            .await;
            match derived {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    tracing::warn!(repo = %head.repo, error = %format!("{e:#}"), "deriving section tags failed");
                }
                Err(e) => {
                    tracing::warn!(repo = %head.repo, error = %e, "deriving section tags panicked");
                }
            }
            Json(json!({"ok": true})).into_response()
        }
        Err(e) => store_err(&e),
    }
}

/// `IndexStore` over a server's `/repo-index/` API. The key is held here
/// only; it is never logged or printed (`describe` shows the base URL).
pub struct RemoteStore {
    client: reqwest::Client,
    base: String,
    key: String,
    scope: String,
    repo: String,
    holder: String,
}

impl RemoteStore {
    pub fn new(base: &str, key: &str, scope: &str, repo: &str) -> Result<RemoteStore> {
        anyhow::ensure!(!key.is_empty(), "MEM0RI4N_INDEX_KEY is empty");
        anyhow::ensure!(
            valid_repo(repo),
            "repo name {repo:?} must be 1-128 chars of [A-Za-z0-9._-] for --remote"
        );
        // No redirects: reqwest strips only standard auth headers on a
        // cross-origin redirect and would resend `x-api-key`.
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_mins(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        Ok(RemoteStore {
            client,
            base: base.trim_end_matches('/').to_string(),
            key: key.to_string(),
            scope: scope.to_string(),
            repo: repo.to_string(),
            holder: format!("remote-{}", &id[..12]),
        })
    }

    async fn get(&self, what: &str) -> Result<Value> {
        let url = format!("{}/repo-index/{what}", self.base);
        let resp = self
            .client
            .get(&url)
            .header("x-api-key", &self.key)
            .query(&[("repo", self.repo.as_str()), ("scope", self.scope.as_str())])
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            bail!(
                "GET {url}: HTTP {status}: {}",
                body["error"].as_str().unwrap_or("(no error text)")
            );
        }
        Ok(body)
    }

    /// POST with the common head fields added; returns (status, body).
    async fn post(&self, what: &str, mut body: Value) -> Result<(StatusCode, Value)> {
        let url = format!("{}/repo-index/{what}", self.base);
        body["repo"] = json!(self.repo);
        body["scope"] = json!(self.scope);
        body["holder"] = json!(self.holder);
        let bytes = serde_json::to_vec(&body)?;
        if bytes.len() > MAX_BODY_BYTES {
            bail!(
                "POST {url}: request of {} bytes exceeds the server limit of {MAX_BODY_BYTES} ({})",
                bytes.len(),
                body["path"].as_str().unwrap_or("")
            );
        }
        let resp = self
            .client
            .post(&url)
            .header("x-api-key", &self.key)
            .header("content-type", "application/json")
            .body(bytes)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = StatusCode::from_u16(resp.status().as_u16())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        Ok((status, v))
    }

    async fn post_ok(&self, what: &str, body: Value) -> Result<Value> {
        let (status, v) = self.post(what, body).await?;
        if !status.is_success() {
            bail!(
                "POST {}/repo-index/{what}: HTTP {status}: {}",
                self.base,
                v["error"].as_str().unwrap_or("(no error text)")
            );
        }
        Ok(v)
    }
}

fn count(v: &Value, field: &str) -> usize {
    v[field]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

// Hand-written so `{:?}` never prints the key.
impl std::fmt::Debug for RemoteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteStore")
            .field("base", &self.base)
            .field("scope", &self.scope)
            .field("repo", &self.repo)
            .field("holder", &self.holder)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl IndexStore for RemoteStore {
    fn holder(&self) -> &str {
        &self.holder
    }
    fn describe(&self) -> String {
        self.base.clone()
    }
    async fn state(&self) -> Result<IndexState> {
        let v = self.get("state").await?;
        let dim = count(&v, "dim");
        anyhow::ensure!(
            dim == EMBEDDING_DIM,
            "the server stores {dim}-dim vectors; this client makes {EMBEDDING_DIM}"
        );
        let lease = v["lease"].as_object().map(|l| RepoLease {
            holder: l
                .get("holder")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            expires_at_ms: now_ms() + l.get("expires_in_ms").and_then(Value::as_u64).unwrap_or(0),
        });
        Ok(IndexState {
            commit: v["commit"].as_str().map(str::to_string),
            dirty: serde_json::from_value(v["dirty"].clone()).unwrap_or_default(),
            lease,
            model: v["model"].as_str().map(str::to_string),
            // An older server sends none: nothing is compared.
            fingerprint: v["fingerprint"].as_str().map(str::to_string),
            progress: serde_json::from_value(v["progress"].clone()).ok(),
        })
    }
    async fn hashes(&self) -> Result<Vec<RepoHash>> {
        let v = self.get("hashes").await?;
        let rows: Vec<[String; 4]> =
            serde_json::from_value(v["rows"].clone()).context("hashes: malformed rows")?;
        Ok(rows
            .into_iter()
            .map(|[path, section_key, content_hash, model]| RepoHash {
                path,
                section_key,
                content_hash,
                model,
            })
            .collect())
    }
    async fn lease(&self, op: LeaseOp) -> Result<LeaseOutcome> {
        let name = match op {
            LeaseOp::Acquire => "acquire",
            LeaseOp::Renew => "renew",
            LeaseOp::Release => "release",
        };
        let (status, v) = self.post("lease", json!({"op": name})).await?;
        let lease = |v: &Value| RepoLease {
            holder: v["holder"].as_str().unwrap_or("").to_string(),
            expires_at_ms: now_ms() + v["expires_in_ms"].as_u64().unwrap_or(0),
        };
        if status.is_success() {
            return Ok(LeaseOutcome::Held(v["holder"].as_str().map(|_| lease(&v))));
        }
        if status == StatusCode::CONFLICT && v["holder"].is_string() {
            return Ok(LeaseOutcome::Busy(lease(&v)));
        }
        bail!(
            "POST {}/repo-index/lease ({name}): HTTP {status}: {}",
            self.base,
            v["error"].as_str().unwrap_or("(no error text)")
        )
    }
    async fn write_file(&self, path: &str, rows: &[RepoRow], meta: &FileMeta) -> Result<usize> {
        let rows: Vec<WireRow> = rows.iter().map(WireRow::from_row).collect();
        Ok(count(
            &self
                .post_ok("file", json!({"path": path, "rows": rows, "meta": meta}))
                .await?,
            "deleted",
        ))
    }
    async fn delete_file(&self, path: &str) -> Result<usize> {
        Ok(count(
            &self.post_ok("delete", json!({"path": path})).await?,
            "deleted",
        ))
    }
    async fn rename_file(&self, from: &str, to: &str) -> Result<usize> {
        Ok(count(
            &self
                .post_ok("rename", json!({"from": from, "to": to}))
                .await?,
            "moved",
        ))
    }
    async fn set_marker(
        &self,
        commit: &str,
        dirty: &[String],
        fingerprint: Option<&str>,
        bump: bool,
    ) -> Result<()> {
        self.post_ok(
            "marker",
            json!({"commit": commit, "dirty": dirty, "fingerprint": fingerprint, "bump": bump}),
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers every request with a redirect to `target`,
    /// and a second listener that counts the connections it gets.
    fn redirect_pair() -> (String, std::net::TcpListener) {
        use std::io::{Read, Write};
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let to = format!("http://{}/stolen", target.local_addr().unwrap());
        let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let from = format!("http://{}/mcp", first.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in first.incoming().flatten() {
                // Read the whole request first: closing on unread bytes
                // resets the connection before the client sees the answer.
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n @ 1..) = s.read(&mut buf) {
                    req.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&req).to_ascii_lowercase();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text
                            .split("\r\n")
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if req.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let _ = write!(
                    s,
                    "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        });
        (from, target)
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_with_the_key() {
        let (from, target) = redirect_pair();
        let base = from.trim_end_matches("/mcp").to_string();
        let st = RemoteStore::new(&base, "k", "me", "repo").unwrap();
        let err = st.state().await.unwrap_err().to_string();
        assert!(err.contains("302"), "{err}");
        assert!(
            target.accept().is_err(),
            "the redirect target was contacted"
        );
    }
}
