//! Minimal HTTP/1.1 request parsing and response heads for the firmware's server.
//!
//! The firmware serves three kinds of request: the embedded UI (static, gzip),
//! `/api/*` (passed to `Node::handle_http`) and `/api/ws` (WebSocket telemetry).
//! Requests are small, so the whole head is read into a buffer and parsed here;
//! bodies are read by `Content-Length` (no chunked uploads).

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Largest request head accepted.
pub const MAX_HEAD: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Request {
    pub method: String,
    /// Path including any query string.
    pub path: String,
    pub content_length: usize,
    /// `Upgrade: websocket` with a key.
    pub ws_key: Option<String>,
    pub accepts_gzip: bool,
    /// Bytes of the head, including the blank line.
    pub head_len: usize,
    /// `Host`, `Origin` and `Content-Type`, as sent (for [`check`]).
    pub host: Option<String>,
    pub origin: Option<String>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadError {
    /// Need more bytes.
    Incomplete,
    TooLarge,
    Malformed,
}

/// Parse a request head from the start of `buf`.
pub fn parse_head(buf: &[u8]) -> Result<Request, HeadError> {
    let end = match find(buf, b"\r\n\r\n") {
        Some(i) => i + 4,
        None if buf.len() >= MAX_HEAD => return Err(HeadError::TooLarge),
        None => return Err(HeadError::Incomplete),
    };
    let head = core::str::from_utf8(&buf[..end]).map_err(|_| HeadError::Malformed)?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().ok_or(HeadError::Malformed)?.split(' ');
    let method = first.next().filter(|m| !m.is_empty()).ok_or(HeadError::Malformed)?;
    let path = first.next().filter(|p| p.starts_with('/')).ok_or(HeadError::Malformed)?;
    if !first.next().is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err(HeadError::Malformed);
    }
    let mut r = Request {
        method: method.to_string(),
        path: path.to_string(),
        head_len: end,
        ..Default::default()
    };
    let mut upgrade = false;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let v = v.trim();
        if k.eq_ignore_ascii_case("content-length") {
            r.content_length = v.parse().map_err(|_| HeadError::Malformed)?;
        } else if k.eq_ignore_ascii_case("upgrade") {
            upgrade = v.eq_ignore_ascii_case("websocket");
        } else if k.eq_ignore_ascii_case("sec-websocket-key") {
            r.ws_key = Some(v.to_string());
        } else if k.eq_ignore_ascii_case("accept-encoding") {
            r.accepts_gzip = v.split(',').any(|e| e.trim().starts_with("gzip"));
        } else if k.eq_ignore_ascii_case("host") {
            r.host = Some(v.to_string());
        } else if k.eq_ignore_ascii_case("origin") {
            r.origin = Some(v.to_string());
        } else if k.eq_ignore_ascii_case("content-type") {
            r.content_type = Some(v.to_string());
        }
    }
    if !upgrade {
        r.ws_key = None;
    }
    Ok(r)
}

/// Why [`check`] refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `Host` isn't one of the device's own names or an IP address (DNS rebinding).
    Host,
    /// `Origin` is another site's (cross-site request forgery).
    Origin,
    /// A state-changing request without the content type it needs (a cross-site form or
    /// a no-preflight `fetch` can only send text/plain, form data or nothing).
    ContentType,
}

impl Refusal {
    pub fn status(self) -> u16 {
        match self {
            Refusal::Host | Refusal::Origin => 403,
            Refusal::ContentType => 415,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Refusal::Host => "unknown Host: use the device's IP address or its .local name",
            Refusal::Origin => "cross-origin request refused",
            Refusal::ContentType => "state-changing requests need Content-Type: application/json",
        }
    }
}

/// DNS suffixes that only exist on a LAN (no attacker can own `coffee.lan`), on top of `.local`.
const LOCAL_SUFFIXES: [&str; 6] = ["local", "lan", "home", "home.arpa", "localdomain", "internal"];

/// `host` (a `Host` header value or the host part of an `Origin`) names this device: an IP
/// literal, `name` itself, or `name` under a LAN-only suffix (`coffee.local`, `coffee.lan`...).
/// A port is ignored.
pub fn host_is_ours(host: &str, name: &str) -> bool {
    let h = if let Some(rest) = host.strip_prefix('[') {
        // [v6]:port
        return rest.split(']').next().is_some_and(|a| !a.is_empty() && a.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.'));
    } else {
        host.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map_or(host, |(h, _)| h)
    };
    let h = h.strip_suffix('.').unwrap_or(h);
    let octets: Vec<&str> = h.split('.').collect();
    if octets.len() == 4 && octets.iter().all(|o| !o.is_empty() && o.len() <= 3 && o.parse::<u8>().is_ok()) {
        return true;
    }
    if h.eq_ignore_ascii_case(name) {
        return true;
    }
    let (hb, nb) = (h.as_bytes(), name.as_bytes());
    hb.len() > nb.len() + 1
        && hb[..nb.len()].eq_ignore_ascii_case(nb)
        && hb[nb.len()] == b'.'
        && LOCAL_SUFFIXES.iter().any(|s| hb[nb.len() + 1..].eq_ignore_ascii_case(s.as_bytes()))
}

/// The API has no authentication: anyone on the LAN can use it (see the firmware README). What
/// this stops is *other web pages* using it through a LAN user's browser:
///
/// - `Host` must be the device's (an IP literal or `name`/`name.local`/...), or absent: a page
///   on an attacker's domain re-pointed at the device's address (DNS rebinding) is refused;
/// - `Origin`, when present, must be the same host as `Host` (browsers send it on every
///   cross-origin request and on POST/PUT/DELETE, so a cross-site page is refused, including
///   its WebSocket);
/// - POST/PUT/PATCH/DELETE need `Content-Type: application/json` (`/api/ota`: none or
///   `application/octet-stream`), which no cross-site form and no preflight-free `fetch` can
///   send. There is no CORS header, so a cross-origin read is blocked by the browser too.
pub fn check(req: &Request, name: &str) -> Result<(), Refusal> {
    if let Some(h) = &req.host
        && !host_is_ours(h, name)
    {
        return Err(Refusal::Host);
    }
    if let Some(o) = &req.origin {
        let origin_host = o.split_once("://").map(|(_, h)| h.trim_end_matches('/'));
        match (origin_host, &req.host) {
            (Some(oh), Some(h)) if oh.eq_ignore_ascii_case(h) => {}
            _ => return Err(Refusal::Origin),
        }
    }
    if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
        let media = req.content_type.as_deref().map(|c| c.split(';').next().unwrap_or("").trim());
        let path = req.path.split('?').next().unwrap_or("");
        let ok = match media {
            Some(m) if m.eq_ignore_ascii_case("application/json") => true,
            Some(m) if path == "/api/ota" => m.eq_ignore_ascii_case("application/octet-stream"),
            None => path == "/api/ota",
            _ => false,
        };
        if !ok {
            return Err(Refusal::ContentType);
        }
    }
    Ok(())
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        101 => "Switching Protocols",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        403 => "Forbidden",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// A response head. `extra` lines must each end in `\r\n`.
pub fn response_head(status: u16, content_type: &str, len: usize, extra: &str) -> Vec<u8> {
    let mut s = String::new();
    use core::fmt::Write;
    let _ = write!(
        s,
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\n\
         Connection: close\r\n{extra}\r\n",
        reason(status)
    );
    s.into_bytes()
}

/// Content type and cache policy for an embedded UI file (hashed bundles are immutable).
pub fn static_meta(path: &str) -> (&'static str, &'static str) {
    let ct = if path.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if path.ends_with(".js") {
        "application/javascript"
    } else if path.ends_with(".wasm") {
        "application/wasm"
    } else if path.ends_with(".css") {
        "text/css"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    };
    let cache = if path.ends_with(".html") {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    };
    (ct, cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_get() {
        let r = parse_head(b"GET /api/status?x=1 HTTP/1.1\r\nHost: coffee.local\r\nAccept-Encoding: br, gzip\r\n\r\nrest").unwrap();
        assert_eq!(r.method, "GET");
        assert_eq!(r.path, "/api/status?x=1");
        assert!(r.accepts_gzip);
        assert_eq!(r.ws_key, None);
        assert_eq!(r.head_len, 79); // 30 + 20 + 27 + 2
    }

    #[test]
    fn parses_post_and_ws() {
        let r = parse_head(b"PUT /api/config HTTP/1.1\r\ncontent-length: 12\r\n\r\n").unwrap();
        assert_eq!(r.content_length, 12);
        let w = parse_head(b"GET /api/ws HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap();
        assert_eq!(w.ws_key.as_deref(), Some("dGhlIHNhbXBsZSBub25jZQ=="));
        // a key without the upgrade header doesn't count
        let n = parse_head(b"GET /api/ws HTTP/1.1\r\nSec-WebSocket-Key: abc\r\n\r\n").unwrap();
        assert_eq!(n.ws_key, None);
    }

    #[test]
    fn rejects_bad_heads() {
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\n"), Err(HeadError::Incomplete));
        assert_eq!(parse_head(b"GARBAGE\r\n\r\n"), Err(HeadError::Malformed));
        assert_eq!(parse_head(b"GET nope HTTP/1.1\r\n\r\n"), Err(HeadError::Malformed));
        assert_eq!(
            parse_head(b"POST /x HTTP/1.1\r\nContent-Length: lots\r\n\r\n"),
            Err(HeadError::Malformed)
        );
        assert_eq!(parse_head(&[b'a'; MAX_HEAD]), Err(HeadError::TooLarge));
    }

    fn req(head: &str) -> Request {
        parse_head(alloc::format!("{head}\r\n\r\n").as_bytes()).unwrap()
    }

    #[test]
    fn hosts() {
        for ok in ["coffee.local", "COFFEE.LOCAL", "coffee.local.", "coffee", "coffee.lan:80", "192.168.1.40", "192.168.1.40:8080", "coffee.home.arpa", "[fe80::1]:80"] {
            assert!(host_is_ours(ok, "coffee"), "{ok}");
        }
        for bad in ["evil.com", "cöffee.local", "coffee.lö", "coffee.evil.com", "coffee.local.evil.com", "192.168.1.400", "1.2.3", "coffeee.local", "evil.com:80", "[]", "localhost"] {
            assert!(!host_is_ours(bad, "coffee"), "{bad}");
        }
    }

    #[test]
    fn same_origin_ui_requests_pass() {
        // what the bundled UI sends (gloo-net `.json()` sets the content type)
        let r = req("POST /api/command HTTP/1.1\r\nHost: coffee.local\r\nOrigin: http://coffee.local\r\nContent-Type: application/json\r\nContent-Length: 2");
        assert_eq!(check(&r, "coffee"), Ok(()));
        let r = req("PUT /api/profile HTTP/1.1\r\nHost: 10.0.0.9\r\nOrigin: http://10.0.0.9\r\nContent-Type: application/json; charset=utf-8");
        assert_eq!(check(&r, "coffee"), Ok(()));
        assert_eq!(check(&req("GET /api/ws HTTP/1.1\r\nHost: coffee.local\r\nOrigin: http://coffee.local"), "coffee"), Ok(()));
        // same-origin GETs usually carry no Origin; curl sends neither Origin nor (with -0) Host
        assert_eq!(check(&req("GET /api/status HTTP/1.1\r\nHost: coffee.local"), "coffee"), Ok(()));
        assert_eq!(check(&req("GET / HTTP/1.0"), "coffee"), Ok(()));
        // the CLI's OTA upload: no content type at all, or octet-stream
        assert_eq!(check(&req("POST /api/ota HTTP/1.1\r\nHost: 10.0.0.9\r\nContent-Length: 9"), "coffee"), Ok(()));
        assert_eq!(check(&req("POST /api/ota HTTP/1.1\r\nHost: 10.0.0.9\r\nContent-Type: application/octet-stream"), "coffee"), Ok(()));
    }

    #[test]
    fn cross_site_requests_are_refused() {
        // a page elsewhere POSTing a "simple" request (text/plain, no preflight)
        let r = req("POST /api/command HTTP/1.1\r\nHost: coffee.local\r\nOrigin: https://evil.example\r\nContent-Type: text/plain");
        assert_eq!(check(&r, "coffee"), Err(Refusal::Origin));
        // same, with the Origin stripped somehow: the content type still stops it
        let r = req("POST /api/command HTTP/1.1\r\nHost: coffee.local\r\nContent-Type: text/plain");
        assert_eq!(check(&r, "coffee"), Err(Refusal::ContentType));
        let r = req("POST /api/command HTTP/1.1\r\nHost: coffee.local");
        assert_eq!(check(&r, "coffee"), Err(Refusal::ContentType));
        let r = req("POST /api/ota HTTP/1.1\r\nHost: coffee.local\r\nContent-Type: multipart/form-data; boundary=x");
        assert_eq!(check(&r, "coffee"), Err(Refusal::ContentType));
        // DNS rebinding: the attacker's name now resolves to the device
        let r = req("GET /api/status HTTP/1.1\r\nHost: rebind.evil.example");
        assert_eq!(check(&r, "coffee"), Err(Refusal::Host));
        // a cross-site WebSocket
        let r = req("GET /api/ws HTTP/1.1\r\nHost: coffee.local\r\nOrigin: http://evil.example");
        assert_eq!(check(&r, "coffee"), Err(Refusal::Origin));
        // sandboxed iframes and file:// pages send Origin: null
        let r = req("POST /api/command HTTP/1.1\r\nHost: coffee.local\r\nOrigin: null\r\nContent-Type: application/json");
        assert_eq!(check(&r, "coffee"), Err(Refusal::Origin));
        // same host name, other port: another origin
        let r = req("POST /api/command HTTP/1.1\r\nHost: coffee.local\r\nOrigin: http://coffee.local:8080\r\nContent-Type: application/json");
        assert_eq!(check(&r, "coffee"), Err(Refusal::Origin));
        assert_eq!(Refusal::ContentType.status(), 415);
    }

    #[test]
    fn response_heads() {
        let h = response_head(200, "application/json", 5, "Cache-Control: no-store\r\n");
        let s = core::str::from_utf8(&h).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("Content-Length: 5\r\n"));
        assert!(s.ends_with("Cache-Control: no-store\r\n\r\n"));
        assert_eq!(static_meta("/a.wasm"), ("application/wasm", "public, max-age=31536000, immutable"));
        assert_eq!(static_meta("/index.html").1, "no-cache");
    }
}
