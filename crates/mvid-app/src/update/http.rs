//! HTTPS for the app updater: one `reqwest` client with a host allowlist for
//! every request and redirect, size caps, and a streamed, hashed download.
//! No cookies, no auth, a fixed User-Agent (`mvid-app/<version>`).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

/// Largest API answer (release JSON).
pub const API_MAX: u64 = 1 << 20;
/// Largest `SHA256SUMS`.
pub const SUMS_MAX: u64 = 64 << 10;
/// Largest app asset.
pub const ASSET_MAX: u64 = 512 << 20;

pub const ACCEPT_JSON: &str = "application/vnd.github+json";
pub const ACCEPT_BINARY: &str = "application/octet-stream";

/// Hosts requests and redirects may go to (HTTPS, port 443).
pub const ALLOWED_HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const MAX_REDIRECTS: usize = 5;
/// Whole-request limit for the small fetches (API, `SHA256SUMS`).
const SMALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Progress events at most this often.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// Why a request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The URL (or a redirect) is not on the allowlist.
    NotAllowed(String),
    Status(u16),
    TooLarge,
    /// Not the size GitHub announced.
    WrongSize,
    Cancelled,
    Network(String),
    File(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl FetchError {
    /// Short text for the settings window / banner.
    pub fn user_message(&self) -> String {
        match self {
            FetchError::NotAllowed(u) => format!("Refused to download from {u}."),
            FetchError::Status(403 | 429) => {
                "GitHub limits update checks right now; try again later.".into()
            }
            FetchError::Status(s) => format!("GitHub answered with HTTP status {s}."),
            FetchError::TooLarge => "The download is larger than expected.".into(),
            FetchError::WrongSize => "The download is incomplete or has the wrong size.".into(),
            FetchError::Cancelled => "Cancelled.".into(),
            FetchError::Network(e) => format!("Could not reach GitHub ({e})."),
            FetchError::File(e) => format!("Could not save the download ({e})."),
        }
    }
}

fn net(e: reqwest::Error) -> FetchError {
    // Without the URL (it may be long); the error kind is what helps.
    let e = e.without_url();
    let kind = if e.is_timeout() {
        "timed out".to_string()
    } else if e.is_connect() {
        "no connection".to_string()
    } else if e.is_redirect() {
        "redirect refused".to_string()
    } else {
        e.to_string()
    };
    FetchError::Network(kind)
}

/// Whether a request or redirect may go to `url`: HTTPS on port 443 to one
/// of [`ALLOWED_HOSTS`], no user info. With `allow_loopback`, also plain
/// HTTP to `127.0.0.1` / `localhost` (tests, debug override).
pub fn allowed_url(url: &reqwest::Url, allow_loopback: bool) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let host = url.host_str().unwrap_or("");
    if url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && ALLOWED_HOSTS.contains(&host)
    {
        return true;
    }
    allow_loopback
        && matches!(url.scheme(), "http" | "https")
        && matches!(host, "127.0.0.1" | "localhost")
}

/// The updater's client.
pub fn client(allow_loopback: bool) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(concat!("mvid-app/", env!("CARGO_PKG_VERSION")))
        .https_only(!allow_loopback)
        .redirect(reqwest::redirect::Policy::custom(move |a| {
            if a.previous().len() >= MAX_REDIRECTS {
                a.error("too many redirects")
            } else if allowed_url(a.url(), allow_loopback) {
                a.follow()
            } else {
                a.stop()
            }
        }))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .build()
}

async fn send(
    client: &reqwest::Client,
    url: &str,
    accept: &str,
    allow_loopback: bool,
    timeout: Option<Duration>,
) -> Result<reqwest::Response, FetchError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| FetchError::NotAllowed(url.into()))?;
    if !allowed_url(&parsed, allow_loopback) {
        return Err(FetchError::NotAllowed(url.into()));
    }
    let mut req = client
        .get(parsed)
        .header(reqwest::header::ACCEPT, accept)
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(t) = timeout {
        req = req.timeout(t);
    }
    let resp = req.send().await.map_err(net)?;
    let status = resp.status();
    if status.is_redirection() {
        // A redirect the policy stopped (host not allowed).
        let to = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("?")
            .to_string();
        return Err(FetchError::NotAllowed(to));
    }
    if !status.is_success() {
        return Err(FetchError::Status(status.as_u16()));
    }
    Ok(resp)
}

/// GET a small document, at most `cap` bytes.
pub async fn fetch_small(
    client: &reqwest::Client,
    url: &str,
    accept: &str,
    cap: u64,
    allow_loopback: bool,
) -> Result<Vec<u8>, FetchError> {
    let mut resp = send(client, url, accept, allow_loopback, Some(SMALL_TIMEOUT)).await?;
    if resp.content_length().is_some_and(|n| n > cap) {
        return Err(FetchError::TooLarge);
    }
    let mut out = Vec::new();
    while let Some(c) = resp.chunk().await.map_err(net)? {
        if out.len() as u64 + c.len() as u64 > cap {
            return Err(FetchError::TooLarge);
        }
        out.extend_from_slice(&c);
    }
    Ok(out)
}

/// Download `url` into the new file `dest` (must not exist), exactly `size`
/// bytes; returns the SHA-256. `progress(done, total)` at most 10 times a
/// second. Stops when `cancel` is set. The file is removed on failure.
pub async fn download(
    client: &reqwest::Client,
    url: &str,
    size: u64,
    dest: &Path,
    allow_loopback: bool,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> Result<[u8; 32], FetchError> {
    if size == 0 || size > ASSET_MAX {
        return Err(FetchError::TooLarge);
    }
    let r = download_inner(
        client,
        url,
        size,
        dest,
        allow_loopback,
        cancel,
        &mut progress,
    )
    .await;
    if r.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    r
}

async fn download_inner(
    client: &reqwest::Client,
    url: &str,
    size: u64,
    dest: &Path,
    allow_loopback: bool,
    cancel: &AtomicBool,
    progress: &mut impl FnMut(u64, u64),
) -> Result<[u8; 32], FetchError> {
    let mut resp = send(client, url, ACCEPT_BINARY, allow_loopback, None).await?;
    if resp.content_length().is_some_and(|n| n != size) {
        return Err(FetchError::WrongSize);
    }
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .await
        .map_err(|e| FetchError::File(e.to_string()))?;
    let mut hash = Sha256::new();
    let mut done = 0u64;
    let mut last = Instant::now();
    progress(0, size);
    while let Some(c) = resp.chunk().await.map_err(net)? {
        if cancel.load(Ordering::SeqCst) {
            return Err(FetchError::Cancelled);
        }
        done += c.len() as u64;
        if done > size {
            return Err(FetchError::WrongSize);
        }
        hash.update(&c);
        file.write_all(&c)
            .await
            .map_err(|e| FetchError::File(e.to_string()))?;
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            progress(done, size);
        }
    }
    if done != size {
        return Err(FetchError::WrongSize);
    }
    file.flush()
        .await
        .map_err(|e| FetchError::File(e.to_string()))?;
    file.sync_all()
        .await
        .map_err(|e| FetchError::File(e.to_string()))?;
    progress(done, size);
    Ok(hash.finalize().into())
}

/// SHA-256 of a byte slice (tests, local fixtures).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(u: &str, lo: bool) -> bool {
        allowed_url(&reqwest::Url::parse(u).unwrap(), lo)
    }

    #[test]
    fn allowlist() {
        assert!(ok("https://api.github.com/repos/x", false));
        assert!(ok(
            "https://github.com/GameOneDev/mvid/releases/download/v1/x",
            false
        ));
        assert!(ok(
            "https://release-assets.githubusercontent.com/x?sig=1",
            false
        ));
        assert!(ok("https://objects.githubusercontent.com/x", false));
        assert!(ok("https://github.com:443/x", false));
        assert!(!ok("http://github.com/x", false));
        assert!(!ok("https://github.com:8443/x", false));
        assert!(!ok("https://evil.example/x", false));
        assert!(!ok("https://github.com.evil.example/x", false));
        assert!(!ok("https://user:pw@github.com/x", false));
        assert!(!ok("http://127.0.0.1:8080/x", false));
        assert!(ok("http://127.0.0.1:8080/x", true));
        assert!(ok("http://localhost:8080/x", true));
        assert!(!ok("http://10.0.0.1/x", true));
        assert!(!ok("file:///etc/passwd", true));
    }

    #[test]
    fn messages() {
        assert!(
            FetchError::Status(403)
                .user_message()
                .contains("try again later")
        );
        assert!(FetchError::Status(500).user_message().contains("500"));
        assert_eq!(sha256(b"").len(), 32);
    }
}
