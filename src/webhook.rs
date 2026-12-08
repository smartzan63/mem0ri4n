//! Team indexing trigger: `POST /hooks/push`. A GitHub or GitLab push
//! webhook (or a person with the secret) asks the server to fetch its repo
//! checkouts and index them in-process, from the same repos config
//! `index-repos` reads (`crate::repo_batch`). Behaviour: docs/indexing.md,
//! "Push webhook on a team server".

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::embedding::Embedder;
use crate::server::AppState;
use crate::storage::Store;

const FETCH_TIMEOUT: Duration = Duration::from_mins(2);

/// What one run indexes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    All,
    Repos(BTreeSet<String>),
}

impl Target {
    fn merge(self, other: Target) -> Target {
        match (self, other) {
            (Target::Repos(mut a), Target::Repos(b)) => {
                a.extend(b);
                Target::Repos(a)
            }
            _ => Target::All,
        }
    }
}

/// The single-flight state: at most one run, at most one queued.
#[derive(Debug, Default)]
pub struct Flight {
    running: bool,
    pending: Option<Target>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ask {
    /// Nothing ran: the caller starts a run for this target.
    Start(Target),
    /// A run is going: the target joins the one queued run.
    Queued,
}

impl Flight {
    pub fn ask(&mut self, t: Target) -> Ask {
        if self.running {
            self.pending = Some(match self.pending.take() {
                Some(p) => p.merge(t),
                None => t,
            });
            Ask::Queued
        } else {
            self.running = true;
            Ask::Start(t)
        }
    }

    /// A run ended: the queued target to run next, or `None` (now idle).
    pub fn finish(&mut self) -> Option<Target> {
        let next = self.pending.take();
        self.running = next.is_some();
        next
    }
}

#[derive(Default)]
struct Status {
    started: u64,
    finished: u64,
    last_target: Option<String>,
    last_started_ms: Option<u128>,
    last_took_ms: Option<u128>,
    last_report: Option<Value>,
}

impl std::fmt::Debug for Webhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Webhook").finish_non_exhaustive()
    }
}

pub struct Webhook {
    secret: String,
    config: PathBuf,
    model: String,
    doc_prefix_chars: usize,
    doc_prefix: String,
    flight: Mutex<Flight>,
    status: Mutex<Status>,
}

impl Webhook {
    pub fn new(
        secret: String,
        config: PathBuf,
        model: String,
        doc_prefix_chars: usize,
        doc_prefix: String,
    ) -> Self {
        Webhook {
            secret,
            config,
            model,
            doc_prefix_chars,
            doc_prefix,
            flight: Mutex::new(Flight::default()),
            status: Mutex::new(Status::default()),
        }
    }
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |b: u8| k.iter().map(|x| x ^ b).collect::<Vec<u8>>();
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Which header proved the secret, or `None` when none did.
pub fn verify(secret: &str, headers: &HeaderMap, body: &[u8]) -> Option<&'static str> {
    let header = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    if let Some(sig) = header("x-hub-signature-256") {
        let want = format!("sha256={}", hex(&hmac_sha256(secret.as_bytes(), body)));
        return ct_eq(sig.trim().as_bytes(), want.as_bytes()).then_some("github");
    }
    if let Some(token) = header("x-gitlab-token") {
        return ct_eq(token.as_bytes(), secret.as_bytes()).then_some("gitlab");
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Run(Target),
    /// Answered 200, nothing runs; the reason goes into the answer.
    Ignore(String),
}

/// What a verified request asks for.
pub fn decide(headers: &HeaderMap, body: &[u8]) -> Decision {
    let header = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    if let Some(ev) = header("x-github-event") {
        if ev != "push" {
            return Decision::Ignore(format!("github event {ev:?} is not a push"));
        }
    }
    if let Some(ev) = header("x-gitlab-event") {
        if ev != "Push Hook" {
            return Decision::Ignore(format!("gitlab event {ev:?} is not a push"));
        }
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Decision::Run(Target::All);
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Decision::Ignore("body is not JSON".into());
    };
    let repo = v.get("repository").filter(|r| r.is_object());
    let project = v.get("project").filter(|p| p.is_object());
    let default_branch = project
        .and_then(|p| p.get("default_branch"))
        .or_else(|| repo.and_then(|r| r.get("default_branch")))
        .and_then(Value::as_str);
    if let (Some(r), Some(d)) = (v.get("ref").and_then(Value::as_str), default_branch) {
        if r != format!("refs/heads/{d}") {
            return Decision::Ignore(format!("push to {r}, not the default branch {d}"));
        }
    }
    let name = project
        .and_then(|p| p.get("path"))
        .or_else(|| repo.and_then(|r| r.get("name")))
        .and_then(Value::as_str);
    match name {
        Some(n) => Decision::Run(Target::Repos(BTreeSet::from([n.to_string()]))),
        None => Decision::Run(Target::All),
    }
}

fn target_label(t: &Target) -> String {
    match t {
        Target::All => "all".into(),
        Target::Repos(r) => r.iter().cloned().collect::<Vec<_>>().join(","),
    }
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// `git fetch` with a wall timeout, so a hung remote cannot hold the single
/// flight forever.
fn fetch(path: &std::path::Path) -> Result<(), String> {
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["fetch", "--prune", "--quiet", "origin"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start git: {e}"))?;
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => return Ok(()),
            Ok(Some(st)) => {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    use std::io::Read;
                    let _ = e.read_to_string(&mut err);
                }
                return Err(format!("git fetch exited {st}: {}", err.trim()));
            }
            Ok(None) if t0.elapsed() > FETCH_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git fetch timed out after {FETCH_TIMEOUT:?}"));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("git fetch wait failed: {e}")),
        }
    }
}

async fn run_once(hook: &Webhook, store: &Store, embedder: &Embedder, target: &Target) -> Value {
    use crate::repo_batch::{load_config, run_batch, BatchOptions, Trigger};
    use crate::repo_index::{IndexStore, LocalStore, SelfPolicy};
    let entries = match load_config(&hook.config) {
        Ok(e) => e,
        Err(e) => {
            tracing::error!(config = %hook.config.display(), error = %format!("{e:#}"), "webhook: cannot read the repos config");
            return json!({"error": format!("{e:#}")});
        }
    };
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|e| match target {
            Target::All => true,
            Target::Repos(names) => names.contains(&e.name),
        })
        .collect();
    let mut fetch_errors = Vec::new();
    for e in &entries {
        match fetch(&e.path) {
            Ok(()) => {
                tracing::info!(repo = %e.label(), path = %e.path.display(), "webhook: fetched");
            }
            Err(err) => {
                tracing::error!(repo = %e.label(), path = %e.path.display(), error = %err, "webhook: fetch failed, indexing what is there");
                fetch_errors.push(json!({"repo": e.label(), "error": err}));
            }
        }
    }
    let opts = BatchOptions {
        model: hook.model.clone(),
        doc_prefix_chars: hook.doc_prefix_chars,
        doc_prefix: hook.doc_prefix.clone(),
        trigger: Trigger::Manual,
        allow_rewind: false,
        remote: true,
        check_only: false,
        policy: SelfPolicy::All,
    };
    let report = run_batch(&entries, embedder, &opts, |e| {
        Ok(Box::new(LocalStore::new(store, &e.scope, &e.name)) as Box<dyn IndexStore>)
    })
    .await;
    let mut v = serde_json::to_value(&report).unwrap_or(Value::Null);
    if !fetch_errors.is_empty() {
        v["fetch_errors"] = Value::Array(fetch_errors);
    }
    v
}

/// The runner thread: runs `first`, then whatever was queued meanwhile,
/// until the queue is empty. Its own runtime, because the batch future
/// holds non-`Send` store handles.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the elapsed milliseconds of one run fit u64 by many orders of magnitude"
)]
fn spawn_runner(hook: Arc<Webhook>, store: Arc<Store>, embedder: Arc<Embedder>, first: Target) {
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                tracing::error!(error = %e, "webhook: no runtime for the index run");
                hook.flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .finish();
                return;
            }
        };
        let mut target = first;
        loop {
            let label = target_label(&target);
            let n = {
                let mut s = hook
                    .status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                s.started += 1;
                s.last_target = Some(label.clone());
                s.last_started_ms = Some(now_ms());
                s.started
            };
            tracing::info!(run = n, target = %label, "webhook: index run start");
            let t0 = Instant::now();
            let report = rt.block_on(run_once(&hook, &store, &embedder, &target));
            let took = t0.elapsed().as_millis();
            tracing::info!(run = n, target = %label, took_ms = took as u64, report = %report, "webhook: index run end");
            {
                let mut s = hook
                    .status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                s.finished += 1;
                s.last_took_ms = Some(took);
                s.last_report = Some(report);
            }
            match hook
                .flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finish()
            {
                Some(next) => target = next,
                None => break,
            }
        }
    });
}

fn webhook_of(state: &AppState) -> Option<Arc<Webhook>> {
    state.webhook.clone()
}

/// Largest `/hooks/push` body. The GitHub signature is an HMAC over the
/// whole body, so it cannot be checked before the body is read; this cap is
/// what bounds an unauthenticated sender. Same as axum's default limit.
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "bad or missing secret"})),
    )
        .into_response()
}

pub async fn post_push(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let Some(hook) = webhook_of(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Without a GitHub signature the only credential is the GitLab token,
    // which does not depend on the body: refuse before reading it.
    if headers.get("x-hub-signature-256").is_none() && verify(&hook.secret, &headers, b"").is_none()
    {
        tracing::warn!("webhook: refused, bad or missing secret");
        return unauthorized();
    }
    let too_large = || {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"error": format!("request body larger than {MAX_BODY_BYTES} bytes")})),
        )
            .into_response()
    };
    let declared = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > MAX_BODY_BYTES) {
        return too_large();
    }
    let Ok(body) = axum::body::to_bytes(body, MAX_BODY_BYTES).await else {
        return too_large();
    };
    let Some(via) = verify(&hook.secret, &headers, &body) else {
        tracing::warn!(
            bytes = body.len(),
            "webhook: refused, bad or missing secret"
        );
        return unauthorized();
    };
    let target = match decide(&headers, &body) {
        Decision::Ignore(why) => {
            tracing::info!(via, reason = %why, "webhook: ignored");
            return (StatusCode::OK, Json(json!({"ignored": why}))).into_response();
        }
        Decision::Run(t) => t,
    };
    if let Target::Repos(names) = &target {
        let known: Vec<String> = crate::repo_batch::load_config(&hook.config)
            .map(|es| es.into_iter().map(|e| e.name).collect())
            .unwrap_or_default();
        if !names.iter().any(|n| known.contains(n)) {
            tracing::info!(via, repos = ?names, configured = ?known, "webhook: no configured repo by that name");
            return (
                StatusCode::OK,
                Json(json!({"ignored": format!("no configured repo named {}", target_label(&target))})),
            )
                .into_response();
        }
    }
    let label = target_label(&target);
    let ask = hook
        .flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .ask(target);
    let queued = match ask {
        Ask::Start(t) => {
            spawn_runner(hook.clone(), state.store.clone(), state.embedder.clone(), t);
            false
        }
        Ask::Queued => true,
    };
    tracing::info!(via, target = %label, queued, "webhook: accepted");
    (
        StatusCode::ACCEPTED,
        Json(json!({"accepted": label, "queued": queued})),
    )
        .into_response()
}

pub async fn get_push(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(hook) = webhook_of(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if verify(&hook.secret, &headers, b"").is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (running, pending) = {
        let f = hook
            .flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (f.running, f.pending.as_ref().map(target_label))
    };
    let s = hook
        .status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Json(json!({
        "running": running,
        "pending": pending,
        "runs_started": s.started,
        "runs_finished": s.finished,
        "last_target": s.last_target,
        "last_started_ms": s.last_started_ms,
        "last_took_ms": s.last_took_ms,
        "last_report": s.last_report,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn hmac_matches_python_hmac() {
        // Oracle: python3 hmac.new(key, msg, hashlib.sha256).hexdigest()
        assert_eq!(
            hex(&hmac_sha256(
                b"test-secret",
                br#"{"ref":"refs/heads/main"}"#
            )),
            "b207d041ea2c868d2f0a04f9476df323457b51444dc832111123f3f753cffda5"
        );
        assert_eq!(
            hex(&hmac_sha256(&[b'k'; 100], b"")),
            "d46761768ee3c864fc76c08b3d73c8092853ae3fefa01b990963dfa2d56e7334"
        );
    }

    #[test]
    fn only_the_right_secret_passes() {
        let body = br#"{"ref":"refs/heads/main"}"#;
        let good = "sha256=b207d041ea2c868d2f0a04f9476df323457b51444dc832111123f3f753cffda5";
        let h = headers(&[("x-hub-signature-256", good)]);
        assert_eq!(verify("test-secret", &h, body), Some("github"));
        assert_eq!(verify("other-secret", &h, body), None);
        assert_eq!(verify("test-secret", &h, b"{}"), None, "body changed");
        let gl = headers(&[("x-gitlab-token", "test-secret")]);
        assert_eq!(verify("test-secret", &gl, body), Some("gitlab"));
        assert_eq!(verify("test-secre", &gl, body), None);
        assert_eq!(verify("test-secret", &HeaderMap::new(), body), None);
    }

    #[test]
    fn decide_runs_default_branch_pushes_only() {
        let gh = headers(&[("x-github-event", "push")]);
        let main = br#"{"ref":"refs/heads/main","repository":{"name":"team-docs","default_branch":"main"}}"#;
        assert_eq!(
            decide(&gh, main),
            Decision::Run(Target::Repos(BTreeSet::from(["team-docs".to_string()])))
        );
        let feature = br#"{"ref":"refs/heads/wip","repository":{"name":"team-docs","default_branch":"main"}}"#;
        assert!(matches!(decide(&gh, feature), Decision::Ignore(_)));
        let ping = headers(&[("x-github-event", "ping")]);
        assert!(matches!(decide(&ping, b"{}"), Decision::Ignore(_)));

        let gl = headers(&[("x-gitlab-event", "Push Hook")]);
        let glb =
            br#"{"ref":"refs/heads/trunk","project":{"path":"handbook","default_branch":"trunk"}}"#;
        assert_eq!(
            decide(&gl, glb),
            Decision::Run(Target::Repos(BTreeSet::from(["handbook".to_string()])))
        );
        let tag = headers(&[("x-gitlab-event", "Tag Push Hook")]);
        assert!(matches!(decide(&tag, glb), Decision::Ignore(_)));

        // By hand: no event header, empty body, every entry.
        assert_eq!(decide(&HeaderMap::new(), b""), Decision::Run(Target::All));
    }

    #[test]
    fn single_flight_queues_one_run_and_merges_targets() {
        let one = |n: &str| Target::Repos(BTreeSet::from([n.to_string()]));
        let mut f = Flight::default();
        assert_eq!(f.ask(one("a")), Ask::Start(one("a")));
        assert_eq!(f.ask(one("b")), Ask::Queued);
        assert_eq!(f.ask(one("c")), Ask::Queued);
        let next = f.finish().unwrap();
        assert_eq!(
            next,
            Target::Repos(BTreeSet::from(["b".to_string(), "c".to_string()]))
        );
        assert!(f.running, "the queued run is now the running one");
        assert_eq!(f.ask(Target::All), Ask::Queued);
        assert_eq!(f.ask(one("d")), Ask::Queued);
        assert_eq!(f.finish(), Some(Target::All));
        assert_eq!(f.finish(), None);
        assert!(!f.running);
        assert!(matches!(f.ask(one("e")), Ask::Start(_)));
    }
}
