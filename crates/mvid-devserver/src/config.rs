//! Server configuration (TOML file and/or CLI flags, or built in code).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::error::{DevServerError, Result};

/// Configuration of a [`crate::DevServer`].
///
/// Every field has a default (see [`DevServerConfig::default`]), so a TOML file
/// only needs the keys it changes:
///
/// ```toml
/// bind = "127.0.0.1:64738"
/// channels = ["Lobby", "Room A", "Room A/Breakout", "Room B"]
/// root_description = "mvid:v1;h=0123456789abcdef0123456789abcdef01234567"
/// welcome_text = "Hello!"
/// plugin_message_limit = 4
/// plugin_message_burst = 15
/// cert_dir = "/tmp/mvid-devserver"
/// username_regex = '[-=\w\[\]\{\}\(\)\@\|\.]+'
/// session_allocation = "lowest-free"
/// ```
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DevServerConfig {
    /// TCP address to listen on. Port 0 picks an ephemeral port.
    pub bind: SocketAddr,
    /// Name of the root channel (id 0).
    pub root_name: String,
    /// Sub-channels, created in order with ids 1, 2, ... A `/` in a name
    /// creates a nested channel (`"Room A/Breakout"` is a child of `"Room A"`,
    /// which must be listed earlier).
    pub channels: Vec<String>,
    /// Description of the root channel. Sent inline if shorter than 128 UTF-16
    /// units, otherwise only its hash is sent (clients must `RequestBlob` it),
    /// exactly like Murmur.
    pub root_description: String,
    /// Welcome text sent in `ServerSync` and `ServerConfig`.
    pub welcome_text: String,
    /// Server password; `None` means none is required.
    pub password: Option<String>,
    /// Plugin messages per second per client (Murmur `pluginmessagelimit`,
    /// clamped to >= 1).
    pub plugin_message_limit: u32,
    /// Plugin message burst per client (Murmur `pluginmessageburst`, clamped
    /// to >= 1).
    pub plugin_message_burst: u32,
    /// Directory holding the persistent server certificate (`cert.pem`,
    /// `key.pem`); created on first start. `None` generates an in-memory
    /// certificate (a new hash every start).
    pub cert_dir: Option<PathBuf>,
    /// Channel new users are placed in (by name or path); `None` = root.
    pub default_channel: Option<String>,
    /// Disconnect clients that send nothing for this many seconds (Murmur's
    /// `timeout`, default 30).
    pub idle_timeout_secs: u64,
    /// Maximum number of connected users (`Reject{ServerFull}` beyond).
    pub max_users: u32,
    /// Maximum text message length in bytes.
    pub message_length: u32,
    /// Maximum length of text messages containing images.
    pub image_message_length: u32,
    /// Maximum audio bandwidth per user advertised in `ServerSync`.
    pub max_bandwidth: u32,
    /// Regular expression a user name must match in full (Murmur's
    /// `username` setting); default [`MURMUR_USERNAME_REGEX`]. Names must
    /// also be non-empty and at most 128 characters.
    pub username_regex: String,
    /// How session ids are handed out; see [`SessionAllocation`].
    pub session_allocation: SessionAllocation,
}

/// Murmur's default `username` regular expression (`Meta.cpp`): letters,
/// digits, `_` and `-=[]{}()@|.`; no spaces.
pub const MURMUR_USERNAME_REGEX: &str = r"[-=\w\[\]\{\}\(\)\@\|\.]+";

/// Session id allocation strategy.
///
/// Murmur reuses the session ids of users who left, so anything keyed by
/// session (trust, transport state, rate limiters) must be cleared on
/// `UserRemove`. Either strategy reuses ids; they differ in how soon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionAllocation {
    /// Like Murmur's `qqIds`: a FIFO queue of free ids, initially 1..=4999
    /// (or up to `max_users` if larger); a released id goes to the back, so it
    /// is reused only after the rest of the pool was handed out. (Murmur takes
    /// the id at TCP accept rather than after `Authenticate`, so rejected
    /// connections shift its numbering slightly.)
    #[default]
    Murmur,
    /// Always the lowest free id, so a released id is handed out again to the
    /// very next user. Use this in tests that must exercise session reuse.
    LowestFree,
}

impl Default for DevServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], mvid_mumble::DEFAULT_PORT)),
            root_name: "Root".into(),
            channels: vec!["Lobby".into(), "Room A".into(), "Room B".into()],
            root_description: String::new(),
            welcome_text: "Welcome to mvid-devserver.".into(),
            password: None,
            plugin_message_limit: 4,
            plugin_message_burst: 15,
            cert_dir: None,
            default_channel: None,
            idle_timeout_secs: 30,
            max_users: 100,
            message_length: 5000,
            image_message_length: 131_072,
            max_bandwidth: 558_000,
            username_regex: MURMUR_USERNAME_REGEX.into(),
            session_allocation: SessionAllocation::Murmur,
        }
    }
}

impl DevServerConfig {
    /// Defaults suitable for tests: ephemeral port on 127.0.0.1, in-memory
    /// certificate.
    pub fn for_tests() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..Self::default()
        }
    }

    /// Parses a TOML document.
    pub fn from_toml_str(s: &str) -> Result<Self> {
        toml::from_str(s).map_err(|e| DevServerError::Config(format!("invalid TOML config: {e}")))
    }

    /// Reads and parses a TOML file.
    pub fn from_toml_file(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| DevServerError::Config(format!("cannot read {}: {e}", path.display())))?;
        Self::from_toml_str(&text)
    }

    /// Compiles [`DevServerConfig::username_regex`], anchored at both ends.
    pub(crate) fn username_matcher(&self) -> Result<regex::Regex> {
        regex::Regex::new(&format!("^(?:{})$", self.username_regex)).map_err(|e| {
            DevServerError::Config(format!(
                "invalid username_regex {:?}: {e}",
                self.username_regex
            ))
        })
    }

    /// The idle timeout as a [`Duration`] (at least one second).
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_timeout_secs.max(1))
    }

    /// Builds the channel tree described by `root_name` and `channels`.
    pub(crate) fn build_channels(&self) -> Result<Vec<ChannelSpec>> {
        let mut out = vec![ChannelSpec {
            id: 0,
            parent: None,
            name: self.root_name.clone(),
            path: String::new(),
            description: self.root_description.clone(),
        }];
        for (i, raw) in self.channels.iter().enumerate() {
            let parts: Vec<&str> = raw.split('/').map(str::trim).collect();
            if parts.iter().any(|p| p.is_empty()) {
                return Err(DevServerError::Config(format!(
                    "invalid channel name {raw:?}"
                )));
            }
            let path = parts.join("/");
            if out.iter().any(|c| c.path == path) {
                return Err(DevServerError::Config(format!(
                    "duplicate channel {path:?}"
                )));
            }
            let parent_path = parts[..parts.len() - 1].join("/");
            let parent = out
                .iter()
                .find(|c| c.path == parent_path)
                .map(|c| c.id)
                .ok_or_else(|| {
                    DevServerError::Config(format!(
                        "parent of channel {raw:?} must be listed before it"
                    ))
                })?;
            let id = u32::try_from(i + 1)
                .map_err(|_| DevServerError::Config("too many channels".into()))?;
            out.push(ChannelSpec {
                id,
                parent: Some(parent),
                name: parts[parts.len() - 1].to_owned(),
                path,
                description: String::new(),
            });
        }
        Ok(out)
    }

    /// Resolves [`DevServerConfig::default_channel`] against the tree.
    pub(crate) fn resolve_default_channel(&self, channels: &[ChannelSpec]) -> Result<u32> {
        let Some(name) = self.default_channel.as_deref() else {
            return Ok(0);
        };
        let wanted = name.split('/').map(str::trim).collect::<Vec<_>>().join("/");
        channels
            .iter()
            .find(|c| c.path == wanted || (c.id == 0 && wanted == c.name))
            .or_else(|| channels.iter().find(|c| c.name == wanted))
            .map(|c| c.id)
            .ok_or_else(|| {
                DevServerError::Config(format!("default channel {name:?} does not exist"))
            })
    }
}

/// One channel of the initial tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChannelSpec {
    pub id: u32,
    pub parent: Option<u32>,
    pub name: String,
    /// `/`-joined names below root (empty for root).
    pub path: String,
    pub description: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tree() {
        let cfg = DevServerConfig::default();
        let ch = cfg.build_channels().unwrap();
        let names: Vec<_> = ch
            .iter()
            .map(|c| (c.id, c.parent, c.name.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                (0, None, "Root"),
                (1, Some(0), "Lobby"),
                (2, Some(0), "Room A"),
                (3, Some(0), "Room B")
            ]
        );
        assert_eq!(cfg.resolve_default_channel(&ch).unwrap(), 0);
    }

    #[test]
    fn nested_channels_and_default() {
        let cfg = DevServerConfig {
            channels: vec!["A".into(), "A / B".into(), "C".into()],
            default_channel: Some("A/B".into()),
            ..Default::default()
        };
        let ch = cfg.build_channels().unwrap();
        assert_eq!(ch[2].parent, Some(1));
        assert_eq!(ch[2].name, "B");
        assert_eq!(cfg.resolve_default_channel(&ch).unwrap(), 2);
        let cfg2 = DevServerConfig {
            default_channel: Some("C".into()),
            ..cfg.clone()
        };
        assert_eq!(cfg2.resolve_default_channel(&ch).unwrap(), 3);
        let cfg3 = DevServerConfig {
            default_channel: Some("Nope".into()),
            ..cfg
        };
        assert!(cfg3.resolve_default_channel(&ch).is_err());
    }

    #[test]
    fn invalid_trees() {
        for chans in [vec!["X/Y"], vec!["A", "A"], vec!["A//B"], vec![""]] {
            let cfg = DevServerConfig {
                channels: chans.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            };
            assert!(cfg.build_channels().is_err(), "{chans:?}");
        }
    }

    #[test]
    fn username_regex() {
        let cfg = DevServerConfig::default();
        let re = cfg.username_matcher().unwrap();
        for ok in [
            "alice",
            "mvid-bridge",
            "[bot]",
            "a.b@c|d",
            "x=y{z}(w)",
            "Ålice_1",
        ] {
            assert!(re.is_match(ok), "{ok:?}");
        }
        for bad in ["", "mvid bridge", "a!b", "x/y", "a:b", "#c", "a+b"] {
            assert!(!re.is_match(bad), "{bad:?}");
        }
        let bad = DevServerConfig {
            username_regex: "(".into(),
            ..cfg
        };
        assert!(bad.username_matcher().is_err());
    }

    #[test]
    fn toml_partial() {
        let cfg = DevServerConfig::from_toml_str(
            r#"
            bind = "0.0.0.0:1234"
            channels = ["One"]
            plugin_message_limit = 1
            plugin_message_burst = 1
            password = "pw"
            session_allocation = "lowest-free"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.bind.port(), 1234);
        assert_eq!(cfg.channels, vec!["One".to_string()]);
        assert_eq!(cfg.plugin_message_limit, 1);
        assert_eq!(cfg.password.as_deref(), Some("pw"));
        assert_eq!(cfg.root_name, "Root");
        assert_eq!(cfg.session_allocation, SessionAllocation::LowestFree);
        assert_eq!(cfg.username_regex, MURMUR_USERNAME_REGEX);
        assert!(DevServerConfig::from_toml_str("nonsense_key = 1").is_err());
        assert!(DevServerConfig::from_toml_str("session_allocation = \"random\"").is_err());
    }
}
