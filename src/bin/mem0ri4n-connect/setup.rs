//! The connect step: a one-time page on 127.0.0.1 where the user picks the
//! mode and pastes the keys. Each key is checked with a read-only call to its
//! server before anything is saved; the keys go to the connect file (mode
//! 600) and never through the agent's chat, arguments or output.
//!
//! The flow follows the setup form of the rembr Claude Code plugin (MIT):
//! a random one-time route, an exact Host check against DNS rebinding, a
//! loopback-only Origin, a read-only check, then a private file.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::config::{self, Mode};
use crate::rpc;

const MAX_BODY: usize = 16 * 1024;

pub struct Outcome {
    pub saved: bool,
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn url_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

pub fn parse_form(body: &str) -> BTreeMap<String, String> {
    body.split('&')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            Some((url_decode(k)?, url_decode(v)?))
        })
        .collect()
}

/// An MCP endpoint the page accepts: http or https, a host, no user info or
/// fragment, a path ending in `/mcp` (catches a pasted console link).
pub fn valid_endpoint(url: &str) -> bool {
    if url != url.trim() || url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if scheme != "http" && scheme != "https" {
        return false;
    }
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    !authority.is_empty()
        && !authority.contains('@')
        && !url.contains('#')
        && path
            .split('?')
            .next()
            .unwrap_or("")
            .trim_end_matches('/')
            .ends_with("/mcp")
}

fn valid_key(key: &str) -> bool {
    key.len() >= 4 && key == key.trim() && !key.chars().any(|c| c.is_control() || c == ' ')
}

/// The server's console for a `/mcp` endpoint, for the "get a key" link.
pub fn console_url(endpoint: &str) -> Option<String> {
    let base = endpoint.trim_end_matches('/').strip_suffix("/mcp")?;
    Some(format!("{base}/console"))
}

fn origin_ok(origin: Option<&str>, port: u16) -> bool {
    match origin {
        None | Some("null") => true,
        Some(o) => o == format!("http://127.0.0.1:{port}"),
    }
}

/// The values the page saves, from the posted form and what is on file.
/// Errors are shown on the page.
pub fn decide(
    form: &BTreeMap<String, String>,
    existing: &BTreeMap<String, String>,
    verify: &dyn Fn(&str, &str) -> Result<(), String>,
) -> Result<BTreeMap<String, String>, String> {
    let mode = form
        .get("mode")
        .and_then(|m| Mode::parse(m))
        .ok_or("Pick a mode.")?;
    let mut out = existing.clone();
    out.insert("MEM0RI4N_MODE".into(), mode.as_str().into());
    let sides = [
        (
            config::Side::Personal,
            "url",
            "key",
            "MEM0RI4N_URL",
            "MEM0RI4N_KEY",
            "personal",
        ),
        (
            config::Side::Team,
            "team_url",
            "team_key",
            "MEM0RI4N_TEAM_URL",
            "MEM0RI4N_TEAM_KEY",
            "team",
        ),
    ];
    for (side, url_f, key_f, url_k, key_k, name) in sides {
        if !mode.includes(side) {
            continue;
        }
        let url = form
            .get(url_f)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if !valid_endpoint(&url) {
            return Err(format!(
                "Enter the {name} MCP endpoint as http(s)://host:port/mcp."
            ));
        }
        let typed = form.get(key_f).map_or("", String::as_str);
        // An empty key field keeps the saved key, but only for the same URL.
        let key = if typed.is_empty() && existing.get(url_k) == Some(&url) {
            existing.get(key_k).cloned().unwrap_or_default()
        } else {
            typed.to_string()
        };
        if !valid_key(&key) {
            return Err(format!(
                "Paste the {name} API key, without spaces or line breaks."
            ));
        }
        verify(&url, &key)
            .map_err(|e| format!("The {name} server did not accept the key: {e}."))?;
        out.insert(url_k.into(), url);
        out.insert(key_k.into(), key);
    }
    if mode.includes(config::Side::Team) {
        let label = form.get("team_label").map_or("", |s| s.trim());
        let label = if label.is_empty() { "team" } else { label };
        if label.len() > 32
            || !label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        {
            return Err("The team label takes letters, digits, - _ and . (at most 32).".into());
        }
        out.insert("MEM0RI4N_TEAM_LABEL".into(), label.into());
    }
    Ok(out)
}

fn page(route: &str, existing: &BTreeMap<String, String>, message: &str) -> String {
    let get = |k: &str| html_escape(existing.get(k).map_or("", String::as_str));
    let mode = existing
        .get("MEM0RI4N_MODE")
        .and_then(|m| Mode::parse(m))
        .unwrap_or(Mode::Personal);
    let opt = |m: Mode, label: &str| {
        format!(
            "<option value=\"{}\"{}>{label}</option>",
            m.as_str(),
            if m == mode { " selected" } else { "" }
        )
    };
    let saved = |k: &str| {
        if existing.get(k).is_some_and(|v| !v.is_empty()) {
            " placeholder=\"saved: leave empty to keep it\""
        } else {
            ""
        }
    };
    let console = |k: &str| {
        existing
            .get(k)
            .and_then(|u| console_url(u))
            .map(|c| format!(" <a href=\"{}\" target=\"_blank\" rel=\"noreferrer\">Open that server's console</a>", html_escape(&c)))
            .unwrap_or_default()
    };
    let alert = if message.is_empty() {
        String::new()
    } else {
        format!(
            "<p role=\"alert\" class=\"alert\">{}</p>",
            html_escape(message)
        )
    };
    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Connect mem0ri4n</title>\
<style>body{{font:16px system-ui,sans-serif;max-width:32rem;margin:8vh auto;padding:1rem}}label{{display:block;margin:1rem 0 .3rem}}input,select{{box-sizing:border-box;width:100%;padding:.6rem}}fieldset{{margin-top:1.2rem}}button{{margin-top:1.2rem;padding:.7rem 1.2rem}}.alert{{color:#a00}}</style>\
<h1>Connect mem0ri4n</h1><p>Pick which servers this agent uses and paste their API keys. Each key is checked with a read-only call to its server, then saved in a private file on this machine. Keys never go into the chat.</p>{alert}\
<form method=\"post\" action=\"{route}\"><label for=\"mode\">Mode</label><select id=\"mode\" name=\"mode\">{p}{b}{t}</select>\
<fieldset><legend>Personal server (modes personal and both)</legend><label for=\"url\">MCP endpoint</label><input id=\"url\" name=\"url\" type=\"url\" value=\"{url}\" placeholder=\"http://127.0.0.1:3000/mcp\" maxlength=\"2048\"><label for=\"key\">API key</label><input id=\"key\" name=\"key\" type=\"password\" autocomplete=\"off\" maxlength=\"4096\"{ks}><small>{pc}</small></fieldset>\
<fieldset><legend>Team server (modes both and team, search only)</legend><label for=\"team_url\">MCP endpoint</label><input id=\"team_url\" name=\"team_url\" type=\"url\" value=\"{turl}\" maxlength=\"2048\"><label for=\"team_key\">API key (a read-only key: r= only, no w=)</label><input id=\"team_key\" name=\"team_key\" type=\"password\" autocomplete=\"off\" maxlength=\"4096\"{tks}><label for=\"team_label\">Label on team hits</label><input id=\"team_label\" name=\"team_label\" value=\"{label}\" placeholder=\"team\" maxlength=\"32\"><small>{tc}</small></fieldset>\
<button type=\"submit\">Check and save</button></form></html>",
        p = opt(Mode::Personal, "personal: my own server only"),
        b = opt(Mode::Both, "both: my server plus the team server"),
        t = opt(Mode::Team, "team: team server only (headless agents)"),
        url = get("MEM0RI4N_URL"),
        ks = saved("MEM0RI4N_KEY"),
        pc = console("MEM0RI4N_URL"),
        turl = get("MEM0RI4N_TEAM_URL"),
        tks = saved("MEM0RI4N_TEAM_KEY"),
        label = get("MEM0RI4N_TEAM_LABEL"),
        tc = console("MEM0RI4N_TEAM_URL"),
    )
}

fn send(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
Cache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'\r\n\
X-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if headers.len() > 64 {
            return None;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if len > MAX_BODY {
        return Some(Request {
            method,
            path,
            headers,
            body: vec![0; MAX_BODY + 1],
        });
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}

fn nonce() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn open_browser(url: &str) {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(cmd)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub fn run(path: &Path, no_browser: bool, timeout: Duration) -> Outcome {
    let listener = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("mem0ri4n connect: cannot open a local port: {e}");
            return Outcome { saved: false };
        }
    };
    let port = listener.local_addr().map_or(0, |a| a.port());
    let route = format!("/{}", nonce());
    let url = format!("http://127.0.0.1:{port}{route}");
    println!("Open the private local setup page: {url}");
    println!("It saves to {}", path.display());
    let _ = std::io::stdout().flush();
    if !no_browser {
        open_browser(&url);
    }
    let _ = listener.set_nonblocking(true);
    let deadline = Instant::now() + timeout;
    let host = format!("127.0.0.1:{port}");
    while Instant::now() < deadline {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(_) => continue,
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let Some(req) = read_request(&stream) else {
            continue;
        };
        if req.headers.get("host") != Some(&host) || req.path != route {
            send(&mut stream, "404 Not Found", "Not found");
            continue;
        }
        let existing = config::read_file(path);
        if req.method == "GET" {
            send(&mut stream, "200 OK", &page(&route, &existing, ""));
            continue;
        }
        if req.method != "POST" {
            send(&mut stream, "403 Forbidden", "Request rejected: method");
            continue;
        }
        if !origin_ok(req.headers.get("origin").map(String::as_str), port) {
            send(&mut stream, "403 Forbidden", "Request rejected: origin");
            continue;
        }
        let ctype = req
            .headers
            .get("content-type")
            .map(|c| c.split(';').next().unwrap_or("").trim().to_string());
        if ctype.as_deref() != Some("application/x-www-form-urlencoded") {
            send(
                &mut stream,
                "403 Forbidden",
                "Request rejected: content type",
            );
            continue;
        }
        if req.body.len() > MAX_BODY {
            send(&mut stream, "413 Payload Too Large", "Request too large");
            continue;
        }
        let form = parse_form(&String::from_utf8_lossy(&req.body));
        match decide(&form, &existing, &|u, k| rpc::verify(u, k)) {
            Err(msg) => {
                let mut shown = existing.clone();
                for (f, k) in [
                    ("url", "MEM0RI4N_URL"),
                    ("team_url", "MEM0RI4N_TEAM_URL"),
                    ("team_label", "MEM0RI4N_TEAM_LABEL"),
                    ("mode", "MEM0RI4N_MODE"),
                ] {
                    if let Some(v) = form.get(f) {
                        shown.insert(k.into(), v.clone());
                    }
                }
                send(&mut stream, "400 Bad Request", &page(&route, &shown, &msg));
            }
            Ok(values) => match config::write_file(path, &values) {
                Ok(()) => {
                    send(&mut stream, "200 OK", "<!doctype html><html lang=\"en\"><title>mem0ri4n connected</title><h1>mem0ri4n is connected</h1><p>Start a new agent session to use it. You can close this tab.</p></html>");
                    println!(
                        "mem0ri4n connection checked and saved (mode {}). Start a new session to use it.",
                        values.get("MEM0RI4N_MODE").map_or("personal", String::as_str)
                    );
                    return Outcome { saved: true };
                }
                Err(e) => send(
                    &mut stream,
                    "500 Internal Server Error",
                    &page(&route, &existing, &format!("Could not save the file: {e}")),
                ),
            },
        }
    }
    eprintln!("mem0ri4n connect: timed out, nothing saved. Run the connect step again when ready.");
    Outcome { saved: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn endpoint_rules() {
        assert!(valid_endpoint("http://127.0.0.1:3000/mcp"));
        assert!(valid_endpoint("https://mem.example.org/mcp/"));
        assert!(valid_endpoint("http://192.0.2.10:3000/mcp"));
        assert!(!valid_endpoint("http://127.0.0.1:3000/console"));
        assert!(!valid_endpoint("ftp://h/mcp"));
        assert!(!valid_endpoint("http://user:pw@h/mcp"));
        assert!(!valid_endpoint("http://h/mcp#x"));
        assert!(!valid_endpoint(" http://h/mcp"));
        assert!(!valid_endpoint("http:///mcp"));
    }

    #[test]
    fn form_decoding() {
        let f = parse_form("mode=both&url=http%3A%2F%2Fh%3A1%2Fmcp&key=a%2Bb+c");
        assert_eq!(f["url"], "http://h:1/mcp");
        assert_eq!(f["key"], "a+b c");
        assert_eq!(url_decode("%zz"), None);
    }

    #[test]
    fn console_link() {
        assert_eq!(
            console_url("http://h:3000/mcp").unwrap(),
            "http://h:3000/console"
        );
        assert_eq!(console_url("http://h/other"), None);
    }

    #[test]
    fn origin_rules() {
        assert!(origin_ok(None, 5));
        assert!(origin_ok(Some("null"), 5));
        assert!(origin_ok(Some("http://127.0.0.1:5"), 5));
        assert!(!origin_ok(Some("http://evil.example"), 5));
        assert!(!origin_ok(Some("http://127.0.0.1:6"), 5));
    }

    #[test]
    fn decide_checks_only_the_sides_in_the_mode() {
        let checked = std::cell::RefCell::new(Vec::new());
        let ok = |u: &str, k: &str| {
            checked.borrow_mut().push(format!("{u} {k}"));
            Ok(())
        };
        let out = decide(
            &form(&[
                ("mode", "team"),
                ("url", "bad"),
                ("team_url", "http://t/mcp"),
                ("team_key", "tkey1"),
                ("team_label", "acme"),
            ]),
            &BTreeMap::new(),
            &ok,
        )
        .unwrap();
        assert_eq!(checked.borrow().as_slice(), ["http://t/mcp tkey1"]);
        assert_eq!(out["MEM0RI4N_MODE"], "team");
        assert_eq!(out["MEM0RI4N_TEAM_LABEL"], "acme");
        assert!(!out.contains_key("MEM0RI4N_URL"));
    }

    #[test]
    fn decide_keeps_a_saved_key_only_for_the_same_url() {
        let existing = form(&[
            ("MEM0RI4N_URL", "http://p/mcp"),
            ("MEM0RI4N_KEY", "saved-key"),
        ]);
        let ok = |_: &str, _: &str| Ok(());
        let out = decide(
            &form(&[("mode", "personal"), ("url", "http://p/mcp"), ("key", "")]),
            &existing,
            &ok,
        )
        .unwrap();
        assert_eq!(out["MEM0RI4N_KEY"], "saved-key");
        let err = decide(
            &form(&[
                ("mode", "personal"),
                ("url", "http://other/mcp"),
                ("key", ""),
            ]),
            &existing,
            &ok,
        )
        .unwrap_err();
        assert!(err.contains("API key"), "{err}");
    }

    #[test]
    fn decide_reports_a_refused_key_and_saves_nothing() {
        let refuse = |_: &str, _: &str| Err("HTTP 401: the server refused the key".to_string());
        let err = decide(
            &form(&[
                ("mode", "personal"),
                ("url", "http://p/mcp"),
                ("key", "wrong-key"),
            ]),
            &BTreeMap::new(),
            &refuse,
        )
        .unwrap_err();
        assert!(err.contains("did not accept"), "{err}");
    }

    #[test]
    fn page_never_shows_a_key() {
        let existing = form(&[
            ("MEM0RI4N_URL", "http://p/mcp"),
            ("MEM0RI4N_KEY", "secret-key-xyz"),
        ]);
        let html = page("/r", &existing, "");
        assert!(!html.contains("secret-key-xyz"));
        assert!(html.contains("http://p/console"));
        assert!(html.contains("saved: leave empty"));
    }
}
