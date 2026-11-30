//! How `mvid-plugin` starts or addresses `mvid-app`.
//!
//! * CLI: `mvid-app --ipc <name> --token <token> [--watch <session>:<kind>]`
//! * URL: `mvid://open?ipc=<name>&token=<token>` and
//!   `mvid://watch?ipc=<name>&token=<token>&session=<n>&kind=screen|camera`
//!
//! URLs are used for clickable links in the Mumble chat log (the app registers
//! the `mvid` scheme) and on macOS for launching via LaunchServices
//! (`open "mvid://…"`), which makes the app its own TCC-responsible process.

use crate::StreamKind;

pub const URL_SCHEME: &str = "mvid";

/// Base name of the plugin's IPC socket. Instance `n` (for `mumble
/// --multiple`) appends `-<n>` when `n > 0`. The `interprocess` crate maps a
/// namespaced name to `/tmp/<name>`-style sockets / `\\.\pipe\<name>`.
pub fn ipc_socket_name(user: &str, instance: u32) -> String {
    let user: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    if instance == 0 {
        format!("mvid-plugin-{user}.sock")
    } else {
        format!("mvid-plugin-{user}-{instance}.sock")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchTarget {
    pub ipc: String,
    pub token: String,
    /// Optionally start watching this session's stream right away.
    pub watch: Option<(u32, StreamKind)>,
}

impl LaunchTarget {
    pub fn to_url(&self) -> String {
        match self.watch {
            None => format!(
                "{URL_SCHEME}://open?ipc={}&token={}",
                enc(&self.ipc),
                enc(&self.token)
            ),
            Some((s, k)) => format!(
                "{URL_SCHEME}://watch?ipc={}&token={}&session={s}&kind={}",
                enc(&self.ipc),
                enc(&self.token),
                k.as_str()
            ),
        }
    }

    pub fn to_args(&self) -> Vec<String> {
        let mut v = vec![
            "--ipc".into(),
            self.ipc.clone(),
            "--token".into(),
            self.token.clone(),
        ];
        if let Some((s, k)) = self.watch {
            v.push("--watch".into());
            v.push(format!("{s}:{}", k.as_str()));
        }
        v
    }

    /// Parse `mvid://open?…` / `mvid://watch?…`.
    pub fn parse_url(url: &str) -> Option<Self> {
        let rest = url.strip_prefix(URL_SCHEME)?.strip_prefix("://")?;
        let (action, query) = rest.split_once('?').unwrap_or((rest, ""));
        let action = action.trim_end_matches('/');
        let mut ipc = None;
        let mut token = None;
        let mut session = None;
        let mut kind = None;
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = dec(v)?;
            match k {
                "ipc" => ipc = Some(v),
                "token" => token = Some(v),
                "session" => session = v.parse::<u32>().ok(),
                "kind" => kind = StreamKind::parse(&v),
                _ => {}
            }
        }
        let watch = match action {
            "open" => None,
            "watch" => Some((session?, kind.unwrap_or(StreamKind::Screen))),
            _ => return None,
        };
        Some(Self {
            ipc: ipc?,
            token: token?,
            watch,
        })
    }

    /// Parse CLI args (`--ipc`, `--token`, `--watch`, or a single `mvid://` URL
    /// argument as delivered by OS URL handlers on Windows/Linux).
    pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Option<Self> {
        let mut ipc = None;
        let mut token = None;
        let mut watch = None;
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            if a.starts_with(&format!("{URL_SCHEME}://")) {
                return Self::parse_url(&a);
            }
            match a.as_str() {
                "--ipc" => ipc = it.next(),
                "--token" => token = it.next(),
                "--watch" => {
                    watch = it.next().and_then(|w| {
                        let (s, k) = w.split_once(':').unwrap_or((&w, "screen"));
                        Some((s.parse().ok()?, StreamKind::parse(k)?))
                    })
                }
                _ => {}
            }
        }
        Some(Self {
            ipc: ipc?,
            token: token?,
            watch,
        })
    }
}

fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

fn dec(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
                out.push(u8::from_str_radix(h, 16).ok()?);
                i += 3;
            }
            b'%' => return None,
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_roundtrip() {
        for watch in [None, Some((42, StreamKind::Camera))] {
            let t = LaunchTarget {
                ipc: "mvid-plugin-bob.sock".into(),
                token: "a b/c&d".into(),
                watch,
            };
            let url = t.to_url();
            assert_eq!(LaunchTarget::parse_url(&url), Some(t.clone()));
            assert_eq!(LaunchTarget::parse_args(t.to_args()), Some(t.clone()));
            assert_eq!(
                LaunchTarget::parse_args(vec!["mvid-app".into(), url]),
                Some(t)
            );
        }
    }

    #[test]
    fn rejects_bad() {
        assert!(LaunchTarget::parse_url("http://open?ipc=a&token=b").is_none());
        assert!(LaunchTarget::parse_url("mvid://open?ipc=a").is_none());
        assert!(LaunchTarget::parse_url("mvid://nuke?ipc=a&token=b").is_none());
        assert!(LaunchTarget::parse_url("mvid://open?ipc=a&token=%zz").is_none());
        assert!(LaunchTarget::parse_url("mvid://open?ipc=a&token=%4").is_none());
    }

    #[test]
    fn socket_name_sanitized() {
        assert_eq!(ipc_socket_name("bob", 0), "mvid-plugin-bob.sock");
        assert_eq!(ipc_socket_name("b/o b", 2), "mvid-plugin-bob-2.sock");
    }
}
