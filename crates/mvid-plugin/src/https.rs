//! A minimal blocking HTTPS GET client for the update check
//! (docs/design/auto-update.md §3.4).
//!
//! `std::net` + `rustls` (ring provider, compiled-in webpki roots), HTTP/1.1,
//! one request per connection (`Connection: close`). Everything is bounded by
//! one deadline: connect uses the time left, and every socket read and write
//! (also those inside the TLS handshake and record decoding) goes through
//! [`DeadlineStream`], which sets the time left before each one and fails
//! once it is gone, so a peer that drips bytes cannot stretch it. No proxy,
//! no cookies, no process-wide state (`rustls` gets its provider explicitly;
//! nothing is installed as a default).
//!
//! Production only talks to `api.github.com` on port 443; tests pass a
//! [`ClientCfg`] with their own roots, host and address.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The only host production requests (and redirects) may go to.
pub const API_HOST: &str = "api.github.com";
/// Largest response body accepted (the release JSON is a few KiB).
pub const MAX_BODY: usize = 1 << 20;
/// Largest response head (status line + headers).
const MAX_HEAD: usize = 64 << 10;
/// The fixed User-Agent (no version, no identifiers).
const USER_AGENT: &str = "mvid-plugin";

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpError {
    #[error("bad URL: {0}")]
    Url(String),
    #[error("host not allowed: {0}")]
    Host(String),
    #[error("timed out")]
    Timeout,
    #[error("network: {0}")]
    Io(String),
    #[error("TLS: {0}")]
    Tls(String),
    #[error("HTTP status {0}")]
    Status(u16),
    #[error("response too large")]
    TooLarge,
    #[error("malformed response: {0}")]
    Malformed(&'static str),
    /// More bytes are needed (internal to the read loop).
    #[error("incomplete response")]
    Incomplete,
    #[error("redirect not followed: {0}")]
    Redirect(String),
}

/// A parsed response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Client settings.
#[derive(Clone)]
pub struct ClientCfg {
    pub tls: Arc<rustls::ClientConfig>,
    /// Hosts requests and redirects may go to.
    pub allowed_hosts: Vec<String>,
    /// Port every URL must use (443 in production).
    pub port: u16,
    /// Connect here instead of resolving the host (tests).
    pub connect_to: Option<SocketAddr>,
    pub max_body: usize,
}

impl ClientCfg {
    /// `api.github.com:443`, webpki roots.
    pub fn production() -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Self {
            tls: Arc::new(tls_config(roots)),
            allowed_hosts: vec![API_HOST.into()],
            port: 443,
            connect_to: None,
            max_body: MAX_BODY,
        }
    }
}

/// A client config with the ring provider and the given roots. Never touches
/// the process-wide default provider.
pub fn tls_config(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// GET `url` (production settings) before `deadline`; the body of a 200.
pub fn get(url: &str, deadline: Instant) -> Result<Vec<u8>, HttpError> {
    get_with(url, &ClientCfg::production(), deadline)
}

/// GET with explicit settings. Follows one redirect to an allowed host.
pub fn get_with(url: &str, cfg: &ClientCfg, deadline: Instant) -> Result<Vec<u8>, HttpError> {
    let mut url = url.to_string();
    for hop in 0..2 {
        let resp = request(&url, cfg, deadline)?;
        match resp.status {
            200 => return Ok(resp.body),
            301 | 302 | 303 | 307 | 308 if hop == 0 => {
                let loc = resp
                    .header("location")
                    .ok_or(HttpError::Malformed("redirect without Location"))?;
                let (host, port, _) = parse_url(loc)?;
                if port != cfg.port || !cfg.allowed_hosts.contains(&host) {
                    return Err(HttpError::Redirect(loc.to_string()));
                }
                url = loc.to_string();
            }
            s => return Err(HttpError::Status(s)),
        }
    }
    Err(HttpError::Redirect("too many redirects".into()))
}

/// `https://host[:port]/path` → (host, port, path). No userinfo.
pub fn parse_url(url: &str) -> Result<(String, u16, String), HttpError> {
    let bad = || HttpError::Url(url.to_string());
    let rest = url.strip_prefix("https://").ok_or_else(bad)?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains(['@', '?', '#', ' ', '[']) {
        return Err(bad());
    }
    if path.chars().any(|c| c.is_ascii_control() || c == ' ') {
        return Err(bad());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| bad())?),
        None => (authority, 443),
    };
    if host.is_empty() {
        return Err(bad());
    }
    let path = path.split('#').next().unwrap_or("/");
    Ok((host.to_ascii_lowercase(), port, path.to_string()))
}

fn remaining(deadline: Instant) -> Result<Duration, HttpError> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(HttpError::Timeout)
    } else {
        Ok(left)
    }
}

fn io_err(e: std::io::Error) -> HttpError {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => HttpError::Timeout,
        std::io::ErrorKind::InvalidData => HttpError::Tls(e.to_string()),
        _ => HttpError::Io(e.to_string()),
    }
}

fn connect(
    host: &str,
    port: u16,
    cfg: &ClientCfg,
    deadline: Instant,
) -> Result<TcpStream, HttpError> {
    let addrs: Vec<SocketAddr> = match cfg.connect_to {
        Some(a) => vec![a],
        // DNS has no timeout; the caller runs this on a helper thread.
        None => (host, port).to_socket_addrs().map_err(io_err)?.collect(),
    };
    let mut last = HttpError::Io("no address".into());
    for a in addrs {
        match TcpStream::connect_timeout(&a, remaining(deadline)?) {
            Ok(s) => return Ok(s),
            Err(e) => last = io_err(e),
        }
    }
    Err(last)
}

/// A socket whose every read and write must finish before `deadline`: the
/// timeout is set to the time left before each call (rustls may make many
/// socket reads for one `read` of plaintext or the handshake), and once the
/// deadline passed the call fails with `TimedOut` without touching the
/// socket.
pub struct DeadlineStream {
    sock: TcpStream,
    deadline: Instant,
}

impl DeadlineStream {
    pub fn new(sock: TcpStream, deadline: Instant) -> Self {
        Self { sock, deadline }
    }

    fn left(&self) -> std::io::Result<Duration> {
        remaining(self.deadline)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline passed"))
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.left()?;
        self.sock.set_read_timeout(Some(left))?;
        self.sock.read(buf)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = self.left()?;
        self.sock.set_write_timeout(Some(left))?;
        self.sock.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sock.flush()
    }
}

fn request(url: &str, cfg: &ClientCfg, deadline: Instant) -> Result<Response, HttpError> {
    let (host, port, path) = parse_url(url)?;
    if port != cfg.port || !cfg.allowed_hosts.contains(&host) {
        return Err(HttpError::Host(host));
    }
    let sock = connect(&host, port, cfg, deadline)?;
    let _ = sock.set_nodelay(true);
    let name = rustls::pki_types::ServerName::try_from(host.clone())
        .map_err(|_| HttpError::Url(url.to_string()))?;
    let conn = rustls::ClientConnection::new(Arc::clone(&cfg.tls), name)
        .map_err(|e| HttpError::Tls(e.to_string()))?;
    let mut tls = rustls::StreamOwned::new(conn, DeadlineStream::new(sock, deadline));
    let host_header = if port == 443 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: {USER_AGENT}\r\n\
         Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n\
         Connection: close\r\n\r\n"
    );
    tls.write_all(req.as_bytes()).map_err(io_err)?;
    tls.flush().map_err(io_err)?;

    let mut raw = Vec::with_capacity(8192);
    let mut buf = [0u8; 8192];
    loop {
        remaining(deadline)?;
        match tls.read(&mut buf) {
            Ok(0) => return parse_response(&raw, cfg.max_body, true),
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > cfg.max_body + MAX_HEAD {
                    return Err(HttpError::TooLarge);
                }
                match parse_response(&raw, cfg.max_body, false) {
                    Err(HttpError::Incomplete) => {}
                    other => return other,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // A peer that closes without close_notify: only acceptable when
            // the framing says the body is complete.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return match parse_response(&raw, cfg.max_body, false) {
                    Err(HttpError::Incomplete) => Err(HttpError::Malformed("truncated")),
                    other => other,
                };
            }
            Err(e) => return Err(io_err(e)),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Parse a raw HTTP/1.1 response. `eof`: the connection is closed (a body
/// without length ends here). [`HttpError::Incomplete`] when more is needed.
pub fn parse_response(raw: &[u8], max_body: usize, eof: bool) -> Result<Response, HttpError> {
    let incomplete = |eof: bool| {
        if eof {
            HttpError::Malformed("truncated")
        } else {
            HttpError::Incomplete
        }
    };
    let Some(head_end) = find(raw, b"\r\n\r\n") else {
        if raw.len() > MAX_HEAD {
            return Err(HttpError::TooLarge);
        }
        return Err(incomplete(eof));
    };
    let head = std::str::from_utf8(&raw[..head_end]).map_err(|_| HttpError::Malformed("head"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(HttpError::Malformed("status line"));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or(HttpError::Malformed("status"))?;
    let mut headers = Vec::new();
    for l in lines {
        let (k, v) = l.split_once(':').ok_or(HttpError::Malformed("header"))?;
        headers.push((k.trim().to_string(), v.trim().to_string()));
    }
    let get = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| v.as_str())
    };
    let rest = &raw[head_end + 4..];
    let body = if let Some(te) = get("transfer-encoding") {
        if !te.eq_ignore_ascii_case("chunked") {
            return Err(HttpError::Malformed("transfer-encoding"));
        }
        decode_chunked(rest, max_body, eof)?
    } else if let Some(cl) = get("content-length") {
        let n: usize = cl
            .parse()
            .map_err(|_| HttpError::Malformed("content-length"))?;
        if n > max_body {
            return Err(HttpError::TooLarge);
        }
        if rest.len() < n {
            return Err(incomplete(eof));
        }
        rest[..n].to_vec()
    } else if status == 204 || status == 304 {
        Vec::new()
    } else {
        if rest.len() > max_body {
            return Err(HttpError::TooLarge);
        }
        if !eof {
            return Err(HttpError::Incomplete);
        }
        rest.to_vec()
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}

fn decode_chunked(mut data: &[u8], max_body: usize, eof: bool) -> Result<Vec<u8>, HttpError> {
    let incomplete = || {
        if eof {
            HttpError::Malformed("truncated chunk")
        } else {
            HttpError::Incomplete
        }
    };
    let mut out = Vec::new();
    loop {
        let line_end = find(data, b"\r\n").ok_or_else(incomplete)?;
        let line =
            std::str::from_utf8(&data[..line_end]).map_err(|_| HttpError::Malformed("chunk"))?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(size_hex, 16).map_err(|_| HttpError::Malformed("chunk size"))?;
        data = &data[line_end + 2..];
        if size == 0 {
            // Trailers until an empty line.
            loop {
                let e = find(data, b"\r\n").ok_or_else(incomplete)?;
                if e == 0 {
                    return Ok(out);
                }
                data = &data[e + 2..];
            }
        }
        if out.len().saturating_add(size) > max_body {
            return Err(HttpError::TooLarge);
        }
        if data.len() < size + 2 {
            return Err(incomplete());
        }
        out.extend_from_slice(&data[..size]);
        if &data[size..size + 2] != b"\r\n" {
            return Err(HttpError::Malformed("chunk terminator"));
        }
        data = &data[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn urls() {
        assert_eq!(
            parse_url("https://api.github.com/repos/x/y?per_page=1").unwrap(),
            ("api.github.com".into(), 443, "/repos/x/y?per_page=1".into())
        );
        assert_eq!(
            parse_url("https://LocalHost:8443").unwrap(),
            ("localhost".into(), 8443, "/".into())
        );
        for bad in [
            "http://api.github.com/",
            "https://user@api.github.com/",
            "https:///x",
            "https://h:x/",
            "https://h/a b",
            "ftp://h/",
        ] {
            assert!(parse_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn content_length_and_incomplete() {
        let r = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX: y\r\n\r\nhello";
        let p = parse_response(r, 100, false).unwrap();
        assert_eq!(p.status, 200);
        assert_eq!(p.body, b"hello");
        assert_eq!(p.header("x"), Some("y"));
        assert_eq!(
            parse_response(&r[..r.len() - 1], 100, false),
            Err(HttpError::Incomplete)
        );
        assert_eq!(
            parse_response(&r[..r.len() - 1], 100, true),
            Err(HttpError::Malformed("truncated"))
        );
        assert_eq!(parse_response(r, 4, false), Err(HttpError::TooLarge));
        assert_eq!(
            parse_response(b"HTTP/1.1 200", 4, false),
            Err(HttpError::Incomplete)
        );
        assert!(parse_response(b"SSH-2.0\r\n\r\n", 4, true).is_err());
    }

    #[test]
    fn chunked() {
        let r = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                  5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nTrailer: x\r\n\r\n";
        assert_eq!(parse_response(r, 100, false).unwrap().body, b"hello world");
        assert_eq!(
            parse_response(&r[..r.len() - 2], 100, false),
            Err(HttpError::Incomplete)
        );
        assert_eq!(parse_response(r, 8, false), Err(HttpError::TooLarge));
        let bad = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n";
        assert!(matches!(
            parse_response(bad, 100, false),
            Err(HttpError::Malformed(_))
        ));
        let gz = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\n";
        assert!(parse_response(gz, 100, true).is_err());
    }

    #[test]
    fn read_to_eof_and_statuses() {
        let r = b"HTTP/1.1 200 OK\r\n\r\nabc";
        assert_eq!(parse_response(r, 100, false), Err(HttpError::Incomplete));
        assert_eq!(parse_response(r, 100, true).unwrap().body, b"abc");
        assert_eq!(parse_response(r, 2, true), Err(HttpError::TooLarge));
        let nf = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(parse_response(nf, 100, false).unwrap().status, 404);
        let redirect = b"HTTP/1.1 301 Moved\r\nLocation: https://api.github.com/x\r\nContent-Length: 0\r\n\r\n";
        let p = parse_response(redirect, 100, false).unwrap();
        assert_eq!(p.header("location"), Some("https://api.github.com/x"));
    }

    // ------------------------------------------------- local TLS server

    struct Server {
        addr: SocketAddr,
        roots: rustls::RootCertStore,
        handle: thread::JoinHandle<Vec<String>>,
    }

    /// A TLS server for `localhost` on 127.0.0.1 that answers the responses
    /// `make(port)` returns in order, one per connection (after `delay`), and
    /// returns the request heads it saw.
    fn tls_server(delay: Duration, make: impl FnOnce(u16) -> Vec<Vec<u8>>) -> Server {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert = ck.cert.der().clone();
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.clone()).unwrap();
        let cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
        );
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let responses = make(addr.port());
        let handle = thread::spawn(move || {
            let mut seen = Vec::new();
            for resp in responses {
                let Ok((s, _)) = l.accept() else { break };
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let conn = rustls::ServerConnection::new(cfg.clone()).unwrap();
                let mut tls = rustls::StreamOwned::new(conn, s);
                let mut req = Vec::new();
                let mut b = [0u8; 1024];
                while find(&req, b"\r\n\r\n").is_none() {
                    match tls.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&b[..n]),
                    }
                }
                seen.push(String::from_utf8_lossy(&req).into_owned());
                thread::sleep(delay);
                let _ = tls.write_all(&resp);
                tls.conn.send_close_notify();
                let _ = tls.flush();
            }
            seen
        });
        Server {
            addr,
            roots,
            handle,
        }
    }

    fn cfg_for(s: &Server) -> ClientCfg {
        ClientCfg {
            tls: Arc::new(tls_config(s.roots.clone())),
            allowed_hosts: vec!["localhost".into()],
            port: s.addr.port(),
            connect_to: Some(s.addr),
            max_body: 1024,
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn get_over_tls() {
        let s = tls_server(Duration::ZERO, |_| {
            vec![
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec(),
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n"
                    .to_vec(),
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
            ]
        });
        let cfg = cfg_for(&s);
        let url = format!(
            "https://localhost:{}/repos/x/releases/latest",
            s.addr.port()
        );
        assert_eq!(get_with(&url, &cfg, soon()).unwrap(), b"{}");
        assert_eq!(get_with(&url, &cfg, soon()).unwrap(), b"ok");
        assert_eq!(get_with(&url, &cfg, soon()), Err(HttpError::Status(404)));
        let seen = s.handle.join().unwrap();
        assert_eq!(seen.len(), 3);
        let req = &seen[0];
        assert!(
            req.starts_with("GET /repos/x/releases/latest HTTP/1.1\r\n"),
            "{req}"
        );
        assert!(req.contains("\r\nUser-Agent: mvid-plugin\r\n"));
        assert!(req.contains("\r\nConnection: close\r\n"));
        // Only the fixed headers: request line + 5 headers + blank line.
        assert_eq!(req.matches("\r\n").count(), 7, "{req}");
    }

    #[test]
    fn redirects_only_to_allowed_hosts() {
        let s = tls_server(Duration::ZERO, |port| {
            vec![
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: https://localhost:{port}/b\r\nContent-Length: 0\r\n\r\n"
                )
                .into_bytes(),
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nyes".to_vec(),
            ]
        });
        let cfg = cfg_for(&s);
        let url = format!("https://localhost:{}/a", s.addr.port());
        assert_eq!(get_with(&url, &cfg, soon()).unwrap(), b"yes");
        let seen = s.handle.join().unwrap();
        assert!(seen[1].starts_with("GET /b "));

        let s = tls_server(Duration::ZERO, |port| {
            vec![
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: https://evil.example:{port}/b\r\nContent-Length: 0\r\n\r\n"
                )
                .into_bytes(),
                "HTTP/1.1 301 Moved\r\nLocation: https://localhost:1/b\r\nContent-Length: 0\r\n\r\n"
                    .as_bytes()
                    .to_vec(),
            ]
        });
        let cfg = cfg_for(&s);
        let url = format!("https://localhost:{}/a", s.addr.port());
        for _ in 0..2 {
            assert!(matches!(
                get_with(&url, &cfg, soon()),
                Err(HttpError::Redirect(_))
            ));
        }
        s.handle.join().unwrap();
    }

    #[test]
    fn slow_server_hits_the_deadline() {
        let s = tls_server(Duration::from_millis(1500), |_| {
            vec![b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec()]
        });
        let cfg = cfg_for(&s);
        let url = format!("https://localhost:{}/", s.addr.port());
        let t = Instant::now();
        let r = get_with(&url, &cfg, Instant::now() + Duration::from_millis(300));
        assert_eq!(r, Err(HttpError::Timeout));
        assert!(t.elapsed() < Duration::from_millis(1200));
        let _ = s.handle.join();
    }

    /// A peer that drips a TLS record one byte at a time (each read
    /// succeeds well within any per-read timeout) is still cut off at the
    /// deadline.
    #[test]
    fn dripping_peer_hits_the_deadline() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut b = [0u8; 2048];
                let _ = s.read(&mut b);
                // A handshake record header announcing 16 KiB, then 1 byte
                // every 50 ms for up to 4 s.
                let _ = s.write_all(&[0x16, 0x03, 0x03, 0x40, 0x00]);
                for _ in 0..80 {
                    if s.write_all(&[0]).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        });
        let cfg = ClientCfg {
            tls: Arc::new(tls_config(rustls::RootCertStore::empty())),
            allowed_hosts: vec!["localhost".into()],
            port: addr.port(),
            connect_to: Some(addr),
            max_body: 1024,
        };
        let url = format!("https://localhost:{}/", addr.port());
        let t = Instant::now();
        let r = get_with(&url, &cfg, Instant::now() + Duration::from_millis(500));
        assert_eq!(r, Err(HttpError::Timeout));
        assert!(
            t.elapsed() < Duration::from_millis(1500),
            "{:?}",
            t.elapsed()
        );
        let _ = h.join();
    }

    #[test]
    fn untrusted_certificate_is_rejected() {
        let s = tls_server(Duration::ZERO, |_| {
            vec![b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec()]
        });
        let mut cfg = cfg_for(&s);
        // Production roots do not know the test certificate.
        cfg.tls = ClientCfg::production().tls;
        let url = format!("https://localhost:{}/", s.addr.port());
        assert!(matches!(
            get_with(&url, &cfg, soon()),
            Err(HttpError::Tls(_))
        ));
        let _ = s.handle.join();
    }

    #[test]
    fn plain_http_server_is_rejected() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });
        let cfg = ClientCfg {
            tls: Arc::new(tls_config(rustls::RootCertStore::empty())),
            allowed_hosts: vec!["localhost".into()],
            port: addr.port(),
            connect_to: Some(addr),
            max_body: 1024,
        };
        let url = format!("https://localhost:{}/", addr.port());
        assert!(get_with(&url, &cfg, soon()).is_err());
        // An http:// URL is refused before connecting.
        assert!(matches!(
            get_with(&format!("http://localhost:{}/", addr.port()), &cfg, soon()),
            Err(HttpError::Url(_))
        ));
        let _ = h.join();
    }

    #[test]
    fn production_refuses_other_hosts() {
        let cfg = ClientCfg::production();
        assert!(matches!(
            get_with("https://example.com/", &cfg, soon()),
            Err(HttpError::Host(_))
        ));
        assert!(matches!(
            get_with("https://api.github.com:8443/", &cfg, soon()),
            Err(HttpError::Host(_))
        ));
    }
}
