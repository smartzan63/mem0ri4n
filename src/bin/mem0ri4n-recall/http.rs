//! The MCP `tools/call` the Python hooks make with `urllib` (recall.py
//! `call`), with the same body bytes, timeouts and result unwrapping, and the
//! exception text the tools hook logs (`TypeName: message`).
//!
//! `http://` goes over a blocking std `TcpStream`: one request per process,
//! `Connection: close`, 5 s per socket operation like urllib's `timeout=5`.
//! `https://` goes through `ureq` (rustls). Neither reads the macOS system
//! proxy, which urllib does.

use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::pyjson::{dumps, loads, loads_bytes, Val};
use crate::pystr::strip;

const TIMEOUT: Duration = Duration::from_secs(5);

/// The socket timeout left before `limit`, capped at `TIMEOUT`. Every
/// socket operation of one call takes it again, so a call ends near its
/// wall deadline instead of after up to 5 s per operation.
fn budget(limit: Option<Instant>) -> Result<Duration, PyErr> {
    let Some(limit) = limit else {
        return Ok(TIMEOUT);
    };
    let left = limit.saturating_duration_since(Instant::now());
    if left < Duration::from_millis(1) {
        return Err(url_error("timed out"));
    }
    Ok(left.min(TIMEOUT))
}

/// getaddrinfo's text for a service it cannot resolve.
#[cfg(target_os = "linux")]
const BAD_SERVICE: &str = "Servname not supported for ai_socktype";
#[cfg(not(target_os = "linux"))]
const BAD_SERVICE: &str = "nodename nor servname provided, or not known";

#[derive(Debug)]
pub struct PyErr {
    pub ty: &'static str,
    pub msg: String,
}

impl PyErr {
    pub fn new(ty: &'static str, msg: impl Into<String>) -> Self {
        PyErr {
            ty,
            msg: msg.into(),
        }
    }
}

impl fmt::Display for PyErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.ty, self.msg)
    }
}

fn url_error(reason: impl fmt::Display) -> PyErr {
    PyErr::new("URLError", format!("<urlopen error {reason}>"))
}

fn strerror(code: i32) -> String {
    // SAFETY: strerror returns a pointer to a static or thread-local string.
    unsafe { std::ffi::CStr::from_ptr(libc::strerror(code)) }
        .to_string_lossy()
        .into_owned()
}

/// `str(OSError)` as Python prints it.
fn os_text(e: &std::io::Error) -> String {
    if matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) {
        return "timed out".to_string();
    }
    match e.raw_os_error() {
        Some(code) => format!("[Errno {code}] {}", strerror(code)),
        None => e.to_string(),
    }
}

/// The exception class Python raises for an `OSError` outside urllib's wrapper.
fn os_exception(e: &std::io::Error) -> PyErr {
    let ty = match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "TimeoutError",
        std::io::ErrorKind::ConnectionReset => "ConnectionResetError",
        std::io::ErrorKind::ConnectionAborted => "ConnectionAbortedError",
        std::io::ErrorKind::BrokenPipe => "BrokenPipeError",
        std::io::ErrorKind::ConnectionRefused => "ConnectionRefusedError",
        _ => "OSError",
    };
    PyErr::new(ty, os_text(e))
}

/// `getaddrinfo` failures as socket.gaierror prints them.
fn gai_text(e: &std::io::Error) -> String {
    let msg = e.to_string();
    let msg = msg
        .strip_prefix("failed to lookup address information: ")
        .unwrap_or(&msg)
        .to_string();
    let code = if msg.contains("nodename nor servname") {
        Some(8)
    } else if msg.contains("Name or service not known") {
        Some(-2)
    } else if msg.contains("Temporary failure in name resolution") {
        Some(-3)
    } else if msg.contains("Servname not supported") {
        Some(-8)
    } else {
        None
    };
    match code {
        Some(c) => format!("[Errno {c}] {msg}"),
        None => msg,
    }
}

struct Target {
    scheme: String,
    host_header: String,
    host: String,
    port: u16,
    selector: String,
}

/// urllib `Request` + http.client `_get_hostport`.
fn parse_url(url: &str) -> Result<Target, PyErr> {
    // urllib.parse.unwrap
    let mut full = strip(url).to_string();
    if full.starts_with('<') && full.ends_with('>') && full.len() >= 2 {
        full = strip(&full[1..full.len() - 1]).to_string();
    }
    if let Some(rest) = full.strip_prefix("URL:") {
        full = strip(rest).to_string();
    }
    // _splittag
    if let Some(i) = full.rfind('#') {
        full.truncate(i);
    }
    // _splittype: ([^/:]+):(.*)
    let scheme_end = full.find([':', '/']);
    let (scheme, rest) = match scheme_end {
        Some(i) if i > 0 && full.as_bytes()[i] == b':' => {
            (full[..i].to_lowercase(), &full[i + 1..])
        }
        _ => {
            return Err(PyErr::new(
                "ValueError",
                format!("unknown url type: '{full}'"),
            ))
        }
    };
    if scheme != "http" && scheme != "https" {
        return Err(url_error(format!("unknown url type: {scheme}")));
    }
    // _splithost: //([^/#?]*)(.*)
    let (netloc, mut path) = match rest.strip_prefix("//") {
        Some(r) => {
            let end = r.find(['/', '#', '?']).unwrap_or(r.len());
            (r[..end].to_string(), r[end..].to_string())
        }
        None => (String::new(), rest.to_string()),
    };
    if !path.is_empty() && !path.starts_with('/') {
        path.insert(0, '/');
    }
    if netloc.is_empty() {
        return Err(url_error("no host given"));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (mut host, port) = match (netloc.rfind(':'), netloc.rfind(']')) {
        (Some(i), j) if j.is_none_or(|j| i > j) => {
            let p = &netloc[i + 1..];
            let port = if p.is_empty() {
                default_port
            } else if !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(PyErr::new("InvalidURL", format!("nonnumeric port: '{p}'")));
            } else {
                // A port past 65535 reaches getaddrinfo in Python and fails there.
                p.parse::<u16>()
                    .map_err(|_| url_error(gai_text(&std::io::Error::other(BAD_SERVICE))))?
            };
            (netloc[..i].to_string(), port)
        }
        _ => (netloc.clone(), default_port),
    };
    if host.starts_with('[') && host.ends_with(']') && host.len() >= 2 {
        host = host[1..host.len() - 1].to_string();
    }
    let selector = if path.is_empty() {
        "/".to_string()
    } else {
        path
    };
    Ok(Target {
        scheme,
        host_header: netloc,
        host,
        port,
        selector,
    })
}

/// http.client's `_is_illegal_header_value`, plus its latin-1 encoding.
fn header_bytes(value: &str) -> Result<Vec<u8>, PyErr> {
    let cs: Vec<char> = value.chars().collect();
    for (i, &c) in cs.iter().enumerate() {
        let next = cs.get(i + 1).copied();
        let bad = (c == '\n' && !matches!(next, Some(' ' | '\t')))
            || (c == '\r' && !matches!(next, Some(' ' | '\t' | '\n')));
        if bad {
            return Err(PyErr::new("ValueError", "Invalid header value"));
        }
    }
    cs.iter()
        .map(|&c| {
            u8::try_from(c as u32)
                .map_err(|_| PyErr::new("UnicodeEncodeError", "'latin-1' codec can't encode"))
        })
        .collect()
}

#[expect(
    clippy::expect_used,
    reason = "the loop above runs at least once, since an empty address list returns early"
)]
fn connect(t: &Target, limit: Option<Instant>) -> Result<TcpStream, PyErr> {
    let addrs: Vec<SocketAddr> = (t.host.as_str(), t.port)
        .to_socket_addrs()
        .map_err(|e| url_error(gai_text(&e)))?
        .collect();
    if addrs.is_empty() {
        return Err(url_error("getaddrinfo returns an empty list"));
    }
    let mut first_err = None;
    for a in &addrs {
        match TcpStream::connect_timeout(a, budget(limit)?) {
            Ok(s) => return Ok(s),
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    Err(url_error(os_text(
        &first_err.expect("one address was tried"),
    )))
}

/// The reader of one response: every read first shortens the socket
/// timeout to what is left of the wall deadline.
struct Timed {
    stream: TcpStream,
    limit: Option<Instant>,
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.limit.is_some() {
            let t = budget(self.limit)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))?;
            self.stream.set_read_timeout(Some(t))?;
        }
        self.stream.read(buf)
    }
}

fn read_line(r: &mut impl BufRead) -> Result<String, PyErr> {
    let mut buf = Vec::new();
    r.read_until(b'\n', &mut buf)
        .map_err(|e| os_exception(&e))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn http_post(
    t: &Target,
    body: &[u8],
    key: Option<&str>,
    limit: Option<Instant>,
) -> Result<Vec<u8>, PyErr> {
    let mut req = Vec::new();
    req.extend_from_slice(format!("POST {} HTTP/1.1\r\n", t.selector).as_bytes());
    req.extend_from_slice(b"Accept-Encoding: identity\r\n");
    req.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    req.extend_from_slice(b"Host: ");
    req.extend_from_slice(&header_bytes(&t.host_header)?);
    req.extend_from_slice(b"\r\nUser-Agent: mem0ri4n-recall\r\nContent-Type: application/json\r\n");
    if let Some(k) = key {
        req.extend_from_slice(b"X-Api-Key: ");
        req.extend_from_slice(&header_bytes(k)?);
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"Connection: close\r\n\r\n");
    req.extend_from_slice(body);

    let mut stream = connect(t, limit)?;
    stream
        .set_read_timeout(Some(budget(limit)?))
        .map_err(|e| url_error(os_text(&e)))?;
    stream
        .set_write_timeout(Some(budget(limit)?))
        .map_err(|e| url_error(os_text(&e)))?;
    stream.write_all(&req).map_err(|e| url_error(os_text(&e)))?;

    let mut r = BufReader::new(Timed { stream, limit });
    loop {
        let line = read_line(&mut r)?;
        if line.is_empty() {
            return Err(PyErr::new(
                "RemoteDisconnected",
                "Remote end closed connection without response",
            ));
        }
        let status = line.trim_end_matches(['\r', '\n']);
        let mut parts = status.splitn(3, ' ');
        let version = parts.next().unwrap_or("");
        let code = parts.next().and_then(|c| c.parse::<u16>().ok());
        let reason = parts.next().unwrap_or("").trim().to_string();
        let Some(code) = code.filter(|_| version.starts_with("HTTP/")) else {
            return Err(PyErr::new("BadStatusLine", format!("{status:?}")));
        };
        let mut headers = Vec::new();
        loop {
            let h = read_line(&mut r)?;
            let h = h.trim_end_matches(['\r', '\n']).to_string();
            if h.is_empty() {
                break;
            }
            headers.push(h);
        }
        if code == 100 {
            continue;
        }
        let header = |name: &str| {
            headers.iter().find_map(|h| {
                let (k, v) = h.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| v.trim().to_string())
            })
        };
        if !(200..300).contains(&code) {
            return Err(PyErr::new(
                "HTTPError",
                format!("HTTP Error {code}: {reason}"),
            ));
        }
        if code == 204 || code == 304 {
            return Ok(Vec::new());
        }
        if header("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
            return read_chunked(&mut r);
        }
        if let Some(len) = header("Content-Length").and_then(|v| v.parse::<usize>().ok()) {
            let mut body = vec![0u8; len];
            let mut got = 0;
            while got < len {
                match r.read(&mut body[got..]) {
                    Ok(0) => {
                        return Err(PyErr::new(
                            "IncompleteRead",
                            format!(
                                "IncompleteRead({got} bytes read, {} more expected)",
                                len - got
                            ),
                        ))
                    }
                    Ok(n) => got += n,
                    Err(e) => return Err(os_exception(&e)),
                }
            }
            return Ok(body);
        }
        break;
    }
    let mut body = Vec::new();
    r.read_to_end(&mut body).map_err(|e| os_exception(&e))?;
    Ok(body)
}

fn read_chunked(r: &mut impl BufRead) -> Result<Vec<u8>, PyErr> {
    let mut body = Vec::new();
    loop {
        let line = read_line(r)?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| {
            PyErr::new(
                "IncompleteRead",
                format!("IncompleteRead({} bytes read)", body.len()),
            )
        })?;
        if size == 0 {
            // Trailers up to the blank line; a short read here is harmless.
            while let Ok(t) = read_line(r) {
                if t.trim().is_empty() {
                    break;
                }
            }
            return Ok(body);
        }
        let start = body.len();
        body.resize(start + size, 0);
        r.read_exact(&mut body[start..]).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                PyErr::new(
                    "IncompleteRead",
                    format!("IncompleteRead({start} bytes read)"),
                )
            } else {
                os_exception(&e)
            }
        })?;
        read_line(r)?;
    }
}

fn https_post(
    url: &str,
    body: &[u8],
    key: Option<&str>,
    limit: Option<Instant>,
) -> Result<Vec<u8>, PyErr> {
    let mut cfg = ureq::Agent::config_builder()
        .timeout_connect(Some(TIMEOUT))
        .timeout_send_request(Some(TIMEOUT))
        .timeout_recv_response(Some(TIMEOUT))
        .timeout_recv_body(Some(TIMEOUT))
        // Never resend `x-api-key` to a host a redirect names; the plain
        // http path follows no redirects either.
        .max_redirects(0);
    if limit.is_some() {
        cfg = cfg.timeout_global(Some(budget(limit)?));
    }
    let agent: ureq::Agent = cfg.build().into();
    let mut req = agent.post(url).header("Content-Type", "application/json");
    if let Some(k) = key {
        req = req.header("x-api-key", k);
    }
    match req.send(body) {
        Ok(resp) if resp.status().is_redirection() => {
            let s = resp.status();
            Err(PyErr::new(
                "HTTPError",
                format!(
                    "HTTP Error {}: {}",
                    s.as_u16(),
                    s.canonical_reason().unwrap_or("")
                ),
            ))
        }
        Ok(mut resp) => resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| PyErr::new("OSError", e.to_string())),
        Err(ureq::Error::StatusCode(code)) => {
            let reason = ureq::http::StatusCode::from_u16(code)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("");
            Err(PyErr::new(
                "HTTPError",
                format!("HTTP Error {code}: {reason}"),
            ))
        }
        Err(ureq::Error::Timeout(_)) => Err(url_error("timed out")),
        Err(ureq::Error::Io(e)) => Err(url_error(os_text(&e))),
        Err(e) => Err(url_error(e)),
    }
}

/// `type(x).__name__` for the subscript errors below.
fn not_subscriptable(v: &Val) -> PyErr {
    PyErr::new(
        "TypeError",
        format!("'{}' object is not subscriptable", v.type_name()),
    )
}

/// `v[0]`.
fn index0(v: &Val) -> Result<Val, PyErr> {
    match v {
        Val::List(items) => items
            .first()
            .cloned()
            .ok_or_else(|| PyErr::new("IndexError", "list index out of range")),
        Val::Str(s) => s
            .chars()
            .next()
            .map(|c| Val::str(c.to_string()))
            .ok_or_else(|| PyErr::new("IndexError", "string index out of range")),
        Val::Obj(_) => Err(PyErr::new("KeyError", "0")),
        _ => Err(not_subscriptable(v)),
    }
}

/// `v[key]` for a str key.
fn subscript(v: &Val, key: &str) -> Result<Val, PyErr> {
    match v {
        Val::Obj(_) => v
            .get(key)
            .cloned()
            .ok_or_else(|| PyErr::new("KeyError", format!("'{key}'"))),
        Val::List(_) => Err(PyErr::new(
            "TypeError",
            "list indices must be integers or slices, not str",
        )),
        Val::Str(_) => Err(PyErr::new(
            "TypeError",
            "string indices must be integers, not 'str'",
        )),
        _ => Err(not_subscriptable(v)),
    }
}

/// `call(url, tool, args, timeout=5)` from recall.py.
pub fn call(url: &str, key: Option<&str>, tool: &str, args: Val) -> Result<Val, PyErr> {
    call_until(url, key, tool, args, None)
}

/// `call` that gives up at `limit`, a wall deadline for the whole call.
pub fn call_until(
    url: &str,
    key: Option<&str>,
    tool: &str,
    args: Val,
    limit: Option<Instant>,
) -> Result<Val, PyErr> {
    let body = dumps(
        &Val::obj(vec![
            ("jsonrpc", Val::str("2.0")),
            ("id", Val::Int(1)),
            ("method", Val::str("tools/call")),
            (
                "params",
                Val::obj(vec![("name", Val::str(tool)), ("arguments", args)]),
            ),
        ]),
        true,
    );
    let target = parse_url(url)?;
    let raw = if target.scheme == "https" {
        https_post(strip(url), body.as_bytes(), key, limit)?
    } else {
        http_post(&target, body.as_bytes(), key, limit)?
    };
    let payload = loads_bytes(&raw).map_err(|(ty, msg)| PyErr::new(ty, msg))?;
    if !matches!(payload, Val::Obj(_)) {
        return Err(PyErr::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", payload.type_name()),
        ));
    }
    let result = match payload.get("result") {
        Some(v) if v.truthy() => v.clone(),
        _ => Val::Obj(Vec::new()),
    };
    if !matches!(result, Val::Obj(_)) {
        return Err(PyErr::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", result.type_name()),
        ));
    }
    if result.getv("isError").truthy() {
        return Ok(Val::Obj(Vec::new()));
    }
    let content = subscript(&result, "content")?;
    let text = subscript(&index0(&content)?, "text")?;
    match text {
        Val::Str(s) => loads(&s).map_err(|e| PyErr::new("JSONDecodeError", e)),
        other => Err(PyErr::new(
            "TypeError",
            format!(
                "the JSON object must be str, bytes or bytearray, not {}",
                other.type_name()
            ),
        )),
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

    /// The ureq path (used for https) refuses a redirect; plain http is the
    /// URL here only because the test has no TLS server.
    #[test]
    fn a_redirect_is_not_followed_with_the_key() {
        let (from, target) = redirect_pair();
        let err = https_post(&from, b"{}", Some("k"), None).unwrap_err();
        assert_eq!(err.ty, "HTTPError");
        assert!(err.msg.contains("302"), "{}", err.msg);
        assert!(
            target.accept().is_err(),
            "the redirect target was contacted"
        );
    }
}
