//! One JSON-RPC POST to a mem0ri4n `/mcp` endpoint.

use std::time::Duration;

use serde_json::Value;

pub fn post(url: &str, key: &str, body: &Value, timeout: Duration) -> Result<Value, String> {
    // No redirects: ureq would resend the custom `x-api-key` header to
    // whatever host a redirect names.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .build()
        .into();
    let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    match agent
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("x-api-key", key)
        .send(&bytes[..])
    {
        Ok(resp) if resp.status().is_redirection() => Err(format!(
            "HTTP {}: the server redirects; use the final URL",
            resp.status().as_u16()
        )),
        Ok(mut resp) => {
            let text = resp
                .body_mut()
                .read_to_string()
                .map_err(|e| format!("reading the answer failed: {e}"))?;
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            serde_json::from_str(&text).map_err(|e| format!("the answer is not JSON: {e}"))
        }
        Err(ureq::Error::StatusCode(401)) => Err("HTTP 401: the server refused the key".into()),
        Err(ureq::Error::StatusCode(code)) => Err(format!("HTTP {code}")),
        Err(ureq::Error::Timeout(_)) => Err("timed out".into()),
        Err(e) => Err(format!("cannot reach the server: {e}")),
    }
}

/// The read-only check the connect page runs: `memory list limit 1`.
pub fn verify(url: &str, key: &str) -> Result<(), String> {
    let req = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "memory", "arguments": {"operation": "list", "limit": 1}}
    });
    let answer = post(url, key, &req, Duration::from_secs(15))?;
    match answer.get("result") {
        Some(r) if r.get("isError").and_then(Value::as_bool) != Some(true) => Ok(()),
        Some(_) => Err("the server answered the check with a tool error".into()),
        None => Err("the server did not answer the check".into()),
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

    #[test]
    fn a_redirect_is_not_followed_with_the_key() {
        let (from, target) = redirect_pair();
        let err = post(&from, "k", &serde_json::json!({}), Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("302"), "{err}");
        assert!(
            target.accept().is_err(),
            "the redirect target was contacted"
        );
    }
}
