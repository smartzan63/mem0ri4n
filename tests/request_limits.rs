//! Request size limits and input validation at the HTTP edge: what a client
//! (or anyone who can reach the port) can make the server read or store.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking; helpers outside #[test] functions too"
)]

mod common;

use common::{axis, key_spec, serve, state, MODEL};
use mem0ri4n::auth::KeyMap;
use mem0ri4n::repo_remote::{encode_vector, MAX_BODY_BYTES};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const KEY: &str = "writer-key";

async fn srv() -> common::Srv {
    let keys = KeyMap::parse(&key_spec(&[(KEY, "w=me")])).unwrap();
    serve(state(keys, 0.0, 0.0)).await
}

/// Send raw request bytes and read the status line, or None when the server
/// says nothing within `wait`.
async fn raw_status(base: &str, head: &str, body: &[u8], wait: Duration) -> Option<u16> {
    let addr = base.trim_start_matches("http://");
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(head.as_bytes()).await.unwrap();
    // The server may answer and close before the whole body is written.
    let _ = s.write_all(body).await;
    let mut buf = vec![0u8; 512];
    match tokio::time::timeout(wait, s.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => {
            let line = String::from_utf8_lossy(&buf[..n]).to_string();
            line.split_whitespace().nth(1).and_then(|c| c.parse().ok())
        }
        _ => None,
    }
}

#[tokio::test]
async fn a_chunked_repo_index_body_over_the_cap_is_refused() {
    let s = srv().await;
    let addr = s.base.trim_start_matches("http://").to_string();
    let mut tcp = TcpStream::connect(&addr).await.unwrap();
    let head = format!(
        "POST /repo-index/file HTTP/1.1\r\nHost: {addr}\r\nx-api-key: {KEY}\r\n\
         Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
    );
    tcp.write_all(head.as_bytes()).await.unwrap();
    // No Content-Length, so only the streaming cap can stop it.
    let chunk = vec![b' '; 1 << 20];
    let frame = [format!("{:x}\r\n", chunk.len()).as_bytes(), &chunk, b"\r\n"].concat();
    for _ in 0..(MAX_BODY_BYTES >> 20) + 2 {
        if tcp.write_all(&frame).await.is_err() {
            break;
        }
    }
    let _ = tcp.write_all(b"0\r\n\r\n").await;
    let mut buf = vec![0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(10), tcp.read(&mut buf))
        .await
        .expect("no answer")
        .unwrap();
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(text.starts_with("HTTP/1.1 413"), "{text}");
}

#[tokio::test]
async fn a_declared_length_over_the_cap_is_refused_before_the_body_arrives() {
    let s = srv().await;
    let head = format!(
        "POST /repo-index/file HTTP/1.1\r\nHost: x\r\nx-api-key: {KEY}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY_BYTES + 1
    );
    let st = raw_status(&s.base, &head, b"{", Duration::from_secs(5)).await;
    assert_eq!(st, Some(413));
}

/// A request without a valid key should be turned away before the server
/// buffers its body: otherwise anyone who reaches the port can make it hold
/// up to `MAX_BODY_BYTES` per connection.
#[tokio::test]
async fn an_unauthenticated_repo_index_write_is_refused_before_its_body_is_read() {
    let s = srv().await;
    for key in ["", "x-api-key: wrong\r\n"] {
        let head = format!(
            "POST /repo-index/file HTTP/1.1\r\nHost: x\r\n{key}\
             Content-Type: application/json\r\nContent-Length: 1000000\r\n\r\n"
        );
        // Only the first bytes of the declared megabyte are ever sent.
        let st = raw_status(&s.base, &head, b"{\"repo\":", Duration::from_secs(2)).await;
        assert_eq!(st, Some(401), "{key:?}");
    }
}

#[tokio::test]
async fn an_mcp_body_over_the_default_limit_is_refused_and_writes_nothing() {
    // Pins the 2 MiB cap on /mcp.
    let s = srv().await;
    let big = "x".repeat(3 << 20);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "memory", "arguments": {"operation": "create", "content": big, "category": "insights"}}});
    let (st, _) = s.post_json("/mcp", Some(KEY), &body).await;
    assert_eq!(st, 413);
    let list = s
        .tool(Some(KEY), "memory", json!({"operation": "list"}))
        .await
        .ok();
    assert_eq!(list["count"], json!(0), "{list}");
}

#[tokio::test]
async fn console_sign_in_refuses_a_valid_key_that_is_not_cookie_safe() {
    // A key holding ';' or a space would write extra cookie attributes.
    let bad = "abc; Path=/; Domain=evil";
    let keys = KeyMap::parse(&key_spec(&[(bad, "w=me"), (KEY, "w=me")])).unwrap();
    let s = serve(state(keys, 0.0, 0.0)).await;
    let resp = s
        .http
        .post(format!("{}/console/login", s.base))
        .form(&[("key", bad)])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    assert!(resp.headers().get("set-cookie").is_none());
    let (st, h, _) = s
        .get(
            &format!("/console?key={}", "abc%3B%20Path%3D%2F"),
            None,
            &[],
        )
        .await;
    // A key in the URL is never read: the sign-in form, no cookie.
    assert_eq!(st, 200);
    assert!(h.get("set-cookie").is_none());

    // Control: a plain key signs in with a strict, HttpOnly cookie.
    let resp = s
        .http
        .post(format!("{}/console/login", s.base))
        .form(&[("key", format!("  {KEY}  "))])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 303);
    let cookie = resp.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(
        cookie.starts_with(&format!("mem0ri4n_key={KEY};")),
        "{cookie}"
    );
    for attr in ["HttpOnly", "SameSite=Strict", "Path=/console"] {
        assert!(cookie.contains(attr), "{cookie}");
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "callers pass a json! literal built for this call"
)]
fn row(extra: Value) -> Value {
    let mut r = json!({
        "key": "s0", "heading_path": "Top", "kind": "section", "start_line": 1,
        "end_line": 2, "content": "body", "content_hash": "h", "model": MODEL,
        "vector": encode_vector(&axis(0)),
    });
    for (k, v) in extra.as_object().unwrap() {
        r[k] = v.clone();
    }
    r
}

#[tokio::test]
async fn repo_index_writes_reject_malformed_input_with_the_right_status() {
    let s = srv().await;
    let head = |extra: Value| {
        let mut b = json!({"repo": "r", "holder": "h"});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    let (st, t) = s
        .post_json(
            "/repo-index/lease",
            Some(KEY),
            &head(json!({"op": "acquire"})),
        )
        .await;
    assert_eq!(st, 200, "{t}");

    let cases: Vec<(&str, &str, Value, u16)> = vec![
        (
            "bad repo",
            "/repo-index/lease",
            json!({"repo": "../x", "op": "acquire"}),
            400,
        ),
        (
            "long repo",
            "/repo-index/lease",
            json!({"repo": "r".repeat(129), "op": "acquire"}),
            400,
        ),
        (
            "empty holder",
            "/repo-index/lease",
            json!({"holder": "", "op": "acquire"}),
            400,
        ),
        (
            "long holder",
            "/repo-index/lease",
            json!({"holder": "h".repeat(129), "op": "acquire"}),
            400,
        ),
        ("bad op", "/repo-index/lease", json!({"op": "steal"}), 400),
        ("missing field", "/repo-index/lease", json!({}), 400),
        (
            "empty path",
            "/repo-index/file",
            json!({"path": "", "rows": []}),
            400,
        ),
        (
            "NUL path",
            "/repo-index/file",
            json!({"path": "a\u{0}b", "rows": []}),
            400,
        ),
        (
            "other model",
            "/repo-index/file",
            json!({"path": "a.md", "rows": [row(json!({"model": "other"}))]}),
            409,
        ),
        (
            "bad base64",
            "/repo-index/file",
            json!({"path": "a.md", "rows": [row(json!({"vector": "%%%"}))]}),
            400,
        ),
        (
            "odd bytes",
            "/repo-index/file",
            json!({"path": "a.md", "rows": [row(json!({"vector": "AAA="}))]}),
            400,
        ),
        (
            "wrong dim",
            "/repo-index/file",
            json!({"path": "a.md", "rows": [row(json!({"vector": encode_vector(&[1.0, 0.0])}))]}),
            422,
        ),
        (
            "keep without a stored row",
            "/repo-index/file",
            json!({"path": "a.md", "rows": [row(json!({"vector": null}))]}),
            409,
        ),
        (
            "empty delete path",
            "/repo-index/delete",
            json!({"path": ""}),
            400,
        ),
        (
            "empty rename target",
            "/repo-index/rename",
            json!({"from": "a.md", "to": ""}),
            400,
        ),
        (
            "non-hex commit",
            "/repo-index/marker",
            json!({"commit": "main", "dirty": []}),
            400,
        ),
        (
            "long commit",
            "/repo-index/marker",
            json!({"commit": "a".repeat(65), "dirty": []}),
            400,
        ),
        (
            "wrong holder",
            "/repo-index/file",
            json!({"holder": "other", "path": "a.md", "rows": [row(json!({}))]}),
            409,
        ),
    ];
    for (what, path, extra, want) in cases {
        let (st, t) = s.post_json(path, Some(KEY), &head(extra)).await;
        assert_eq!(st, want, "{what}: {t}");
        assert!(
            serde_json::from_str::<Value>(&t).is_ok_and(|v| v["error"].is_string()),
            "{what}: {t}"
        );
    }
    // Not JSON at all.
    let resp = s
        .http
        .post(format!("{}/repo-index/file", s.base))
        .header("x-api-key", KEY)
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);

    // None of that stored anything.
    let (_, _, body) = s.get("/repo-index/hashes?repo=r", Some(KEY), &[]).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["rows"],
        json!([]),
        "{body}"
    );
    // Bad query strings on the reads.
    assert_eq!(
        s.get("/repo-index/state?repo=a/b", Some(KEY), &[]).await.0,
        400
    );
    assert_eq!(
        s.get("/repo-index/hashes?repo=", Some(KEY), &[]).await.0,
        400
    );
}

/// Same property as the repo-index test above, for `/mcp` (axum's 2 MiB
/// default cap applies there).
#[tokio::test]
async fn an_unauthenticated_mcp_request_is_refused_before_its_body_is_read() {
    let s = srv().await;
    for key in ["", "x-api-key: wrong\r\n"] {
        let head = format!(
            "POST /mcp HTTP/1.1\r\nHost: x\r\n{key}\
             Content-Type: application/json\r\nContent-Length: 1000000\r\n\r\n"
        );
        let st = raw_status(&s.base, &head, b"{\"jsonrpc\":", Duration::from_secs(2)).await;
        assert_eq!(st, Some(401), "{key:?}");
    }
}

/// `/hooks/push` without any credential header, or with a wrong GitLab
/// token, is refused before its body is read. A GitHub signature covers the
/// body, so that case is bounded by the cap instead.
#[tokio::test]
async fn the_push_webhook_refuses_before_reading_and_caps_signed_bodies() {
    let mut st = state(
        KeyMap::parse(&key_spec(&[(KEY, "w=me")])).unwrap(),
        0.0,
        0.0,
    );
    st.webhook = Some(std::sync::Arc::new(mem0ri4n::webhook::Webhook::new(
        "test-secret".into(),
        "/nonexistent/repos.json".into(),
        MODEL.into(),
        0,
        String::new(),
    )));
    let s = serve(st).await;
    for cred in ["", "X-Gitlab-Token: wrong\r\n"] {
        let head = format!(
            "POST /hooks/push HTTP/1.1\r\nHost: x\r\n{cred}\
             Content-Type: application/json\r\nContent-Length: 1000000\r\n\r\n"
        );
        let st = raw_status(&s.base, &head, b"{\"ref\":", Duration::from_secs(2)).await;
        assert_eq!(st, Some(401), "{cred:?}");
    }
    let over = mem0ri4n::webhook::MAX_BODY_BYTES + 1;
    let head = format!(
        "POST /hooks/push HTTP/1.1\r\nHost: x\r\nX-Hub-Signature-256: sha256=00\r\n\
         Content-Type: application/json\r\nContent-Length: {over}\r\n\r\n"
    );
    let st = raw_status(&s.base, &head, b"{\"ref\":", Duration::from_secs(2)).await;
    assert_eq!(st, Some(413));
    // Valid credentials still get through: a signed body is read and
    // verified, a correct GitLab token passes the early check. Both events
    // are not pushes, so nothing runs.
    let push = |h: &[(&str, &str)], body: &'static str| {
        let mut r = s.http.post(format!("{}/hooks/push", s.base)).body(body);
        for (k, v) in h {
            r = r.header(*k, *v);
        }
        r.send()
    };
    let signed = [
        // Oracle: python3 hmac.new(b"test-secret", body, hashlib.sha256)
        (
            "x-hub-signature-256",
            "sha256=b207d041ea2c868d2f0a04f9476df323457b51444dc832111123f3f753cffda5",
        ),
        ("x-github-event", "ping"),
    ];
    let gitlab = [
        ("x-gitlab-token", "test-secret"),
        ("x-gitlab-event", "Tag Push Hook"),
    ];
    for (what, h) in [("github", &signed[..]), ("gitlab", &gitlab[..])] {
        let resp = push(h, r#"{"ref":"refs/heads/main"}"#).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{what}");
        let v: Value = resp.json().await.unwrap();
        assert!(v["ignored"].is_string(), "{what}: {v}");
    }
}

/// The console login form carries the key in its body, so the body cannot
/// wait for the key; it is capped small instead.
#[tokio::test]
async fn a_large_console_login_form_is_refused() {
    let s = srv().await;
    let resp = s
        .http
        .post(format!("{}/console/login", s.base))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("key={}", "x".repeat(64 * 1024)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 413);
    let resp = s
        .http
        .post(format!("{}/console/login", s.base))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("key={KEY}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 303);
}
