//! Bridge configuration: a TOML file plus environment overrides for secrets.
//!
//! ```toml
//! [mumble]
//! host = "mumble.example.org"
//! port = 64738
//! username = "mvid-bridge"
//! # password = "…"                 # or MVID_MUMBLE_PASSWORD
//! cert_path = "/var/lib/mvid-bridge/cert.pem"  # generated on first run
//! # key_path = "/var/lib/mvid-bridge/key.pem"  # default: derived from cert_path
//! server_cert_sha1 = "0123…"       # pin the Murmur certificate (recommended)
//! accept_invalid_cert = false      # development only
//!
//! [livekit]
//! public_url = "wss://sfu.example.org"   # sent to clients
//! api_url = "https://sfu.example.org"    # RoomService; default derived from public_url
//! api_key = "APIxxxx"                    # or MVID_LIVEKIT_API_KEY
//! # api_secret = "…"                     # or MVID_LIVEKIT_API_SECRET
//! token_ttl_secs = 120
//! webhook_listen = "0.0.0.0:8090"
//!
//! [bridge]
//! # server_key = "myserver"              # default: pin prefix, else own cert hash prefix
//! announce_interval_secs = 60
//! # allowed_channels = [0, 12, "Gaming"] # ids or exact names; default: all
//! require_cert = true                    # refuse users without a client certificate
//! token_requests_per_minute = 10
//! pacer_rate = 2.0                       # must not exceed Murmur's pluginmessagelimit
//! pacer_burst = 8.0                      # must not exceed Murmur's pluginmessageburst
//! ```
//!
//! Relative paths are resolved against the directory containing the config
//! file.

use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

/// Environment variable overriding `livekit.api_key`.
pub const ENV_LIVEKIT_API_KEY: &str = "MVID_LIVEKIT_API_KEY";
/// Environment variable overriding `livekit.api_secret`.
pub const ENV_LIVEKIT_API_SECRET: &str = "MVID_LIVEKIT_API_SECRET";
/// Environment variable overriding `mumble.password`.
pub const ENV_MUMBLE_PASSWORD: &str = "MVID_MUMBLE_PASSWORD";

/// Errors while loading or validating the configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The file could not be read.
    #[error("cannot read config file {path}: {source}")]
    Read {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The file is not valid TOML or does not match the schema.
    #[error("invalid config: {0}")]
    Parse(#[from] toml::de::Error),
    /// A value is missing or out of range.
    #[error("invalid config value `{field}`: {msg}")]
    Invalid {
        /// Dotted field name, e.g. `livekit.api_key`.
        field: &'static str,
        /// What is wrong.
        msg: String,
    },
}

fn invalid(field: &'static str, msg: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        field,
        msg: msg.into(),
    }
}

/// A string that never shows up in `Debug` output or logs.
#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret value.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// The secret value. Do not log it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// True if the secret is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("<empty>")
        } else {
            f.write_str("<redacted>")
        }
    }
}

/// The whole configuration file.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Mumble connection settings.
    #[serde(default)]
    pub mumble: MumbleConfig,
    /// LiveKit settings.
    #[serde(default)]
    pub livekit: LiveKitConfig,
    /// Bridge behaviour.
    #[serde(default)]
    pub bridge: BridgeConfig,
}

/// `[mumble]` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct MumbleConfig {
    /// Murmur host name or IP literal. Required.
    pub host: String,
    /// Murmur port.
    pub port: u16,
    /// Bot user name.
    pub username: String,
    /// Server password (env `MVID_MUMBLE_PASSWORD` overrides).
    pub password: Option<Secret>,
    /// Client certificate (PEM). Generated and saved on first run.
    pub cert_path: PathBuf,
    /// Private key (PEM). Default: derived from `cert_path`
    /// (`cert.pem` → `key.pem`, `x-cert.pem` → `x-key.pem`, else `<cert>.key`).
    pub key_path: Option<PathBuf>,
    /// SHA-1 of the Murmur certificate to pin (hex, colons allowed).
    pub server_cert_sha1: Option<String>,
    /// Accept any server certificate when no pin is set (development only).
    pub accept_invalid_cert: bool,
}

impl Default for MumbleConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: mvid_mumble::DEFAULT_PORT,
            username: "mvid-bridge".into(),
            password: None,
            cert_path: PathBuf::from("mvid-bridge-cert.pem"),
            key_path: None,
            server_cert_sha1: None,
            accept_invalid_cert: false,
        }
    }
}

impl MumbleConfig {
    /// The private key path (explicit or derived from `cert_path`).
    pub fn key_path(&self) -> PathBuf {
        self.key_path
            .clone()
            .unwrap_or_else(|| default_key_path(&self.cert_path))
    }

    /// The normalized server pin, if configured and valid.
    pub fn server_pin(&self) -> Option<String> {
        self.server_cert_sha1
            .as_deref()
            .and_then(|s| mvid_mumble::cert::normalize_sha1_hex(s).ok())
    }
}

/// Derives the key path from a certificate path.
pub fn default_key_path(cert: &Path) -> PathBuf {
    let name = cert
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let key_name = if let Some(prefix) = name.strip_suffix("cert.pem") {
        format!("{prefix}key.pem")
    } else if name.is_empty() {
        "key.pem".to_string()
    } else {
        format!("{name}.key")
    };
    cert.with_file_name(key_name)
}

/// `[livekit]` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LiveKitConfig {
    /// WebSocket URL clients connect to (`wss://…`). Required.
    pub public_url: String,
    /// HTTP(S) base URL for the RoomService API. Default: `public_url` with
    /// `wss` → `https` / `ws` → `http`.
    pub api_url: Option<String>,
    /// API key (env `MVID_LIVEKIT_API_KEY` overrides). Required.
    pub api_key: String,
    /// API secret (env `MVID_LIVEKIT_API_SECRET` overrides). Required.
    pub api_secret: Secret,
    /// Lifetime of minted join tokens.
    pub token_ttl_secs: u64,
    /// Address of the webhook / health HTTP server.
    pub webhook_listen: SocketAddr,
}

impl Default for LiveKitConfig {
    fn default() -> Self {
        Self {
            public_url: String::new(),
            api_url: None,
            api_key: String::new(),
            api_secret: Secret::default(),
            token_ttl_secs: 120,
            webhook_listen: SocketAddr::from(([0, 0, 0, 0], 8090)),
        }
    }
}

impl LiveKitConfig {
    /// The RoomService base URL (explicit or derived from `public_url`).
    pub fn api_url(&self) -> String {
        if let Some(u) = self.api_url.as_deref().filter(|u| !u.is_empty()) {
            return u.trim_end_matches('/').to_string();
        }
        let u = self.public_url.trim_end_matches('/');
        if let Some(rest) = u.strip_prefix("wss://") {
            format!("https://{rest}")
        } else if let Some(rest) = u.strip_prefix("ws://") {
            format!("http://{rest}")
        } else {
            u.to_string()
        }
    }

    /// Token lifetime as a [`Duration`].
    pub fn token_ttl(&self) -> Duration {
        Duration::from_secs(self.token_ttl_secs)
    }
}

/// An entry of `bridge.allowed_channels`: a channel id or an exact name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum ChannelRef {
    /// Channel id (root is 0).
    Id(u32),
    /// Exact channel name.
    Name(String),
}

/// Murmur's built-in `pluginmessagelimit` (messages per second per user).
pub const MURMUR_DEFAULT_PLUGIN_MESSAGE_LIMIT: f64 = 4.0;
/// Murmur's built-in `pluginmessageburst`.
pub const MURMUR_DEFAULT_PLUGIN_MESSAGE_BURST: f64 = 15.0;

/// `[bridge]` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BridgeConfig {
    /// Stable per-server key used in room names. Default: first 16 hex digits
    /// of the pinned server certificate hash, else of the bridge's own
    /// certificate hash.
    pub server_key: Option<String>,
    /// How often to re-announce the bridge to everyone.
    pub announce_interval_secs: u64,
    /// Channels in which tokens are issued. Default: all channels.
    pub allowed_channels: Option<Vec<ChannelRef>>,
    /// Refuse tokens to users without a client certificate (default true).
    /// Their LiveKit identity would be `s<session>-nocert`, which cannot be
    /// told apart from an earlier certificate-less user of the same session
    /// id.
    pub require_cert: bool,
    /// Max token requests per session per minute. Client retransmissions of
    /// the same request are not counted.
    pub token_requests_per_minute: u32,
    /// Joiners arriving within this window get one combined announcement.
    pub join_batch_window_ms: u64,
    /// Outbound plugin messages per second. Must not exceed Murmur's
    /// `pluginmessagelimit` (built-in default 4; some packaged
    /// `mumble-server.ini` files set 1). Murmur drops the excess silently and
    /// the bridge gets no feedback, so set this from the server's value.
    pub pacer_rate: f64,
    /// Outbound burst size. Must not exceed Murmur's `pluginmessageburst`
    /// (built-in default 15; some packaged ini files set 5).
    pub pacer_burst: f64,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            server_key: None,
            announce_interval_secs: 60,
            allowed_channels: None,
            require_cert: true,
            token_requests_per_minute: 10,
            join_batch_window_ms: 2000,
            pacer_rate: 2.0,
            pacer_burst: 8.0,
        }
    }
}

impl BridgeConfig {
    /// Announce interval as a [`Duration`].
    pub fn announce_interval(&self) -> Duration {
        Duration::from_secs(self.announce_interval_secs)
    }

    /// Join batching window as a [`Duration`].
    pub fn join_batch_window(&self) -> Duration {
        Duration::from_millis(self.join_batch_window_ms)
    }
}

impl Config {
    /// Parses TOML text (no env overrides, no path resolution).
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(text)?)
    }

    /// Reads `path`, parses it, applies overrides from the process
    /// environment and resolves relative paths against the file's directory.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::load_with_env(path, |k| std::env::var(k).ok())
    }

    /// Like [`Config::load`] with an injectable environment lookup.
    pub fn load_with_env(
        path: &Path,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let mut cfg = Self::parse(&text)?;
        cfg.apply_env(env);
        if let Some(dir) = path.parent() {
            cfg.resolve_paths(dir);
        }
        Ok(cfg)
    }

    /// Applies secret overrides. Unset or empty variables are ignored.
    pub fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) {
        let get = |k: &str| env(k).filter(|v| !v.is_empty());
        if let Some(v) = get(ENV_LIVEKIT_API_KEY) {
            self.livekit.api_key = v;
        }
        if let Some(v) = get(ENV_LIVEKIT_API_SECRET) {
            self.livekit.api_secret = Secret::new(v);
        }
        if let Some(v) = get(ENV_MUMBLE_PASSWORD) {
            self.mumble.password = Some(Secret::new(v));
        }
    }

    /// Makes relative certificate paths relative to `base`.
    pub fn resolve_paths(&mut self, base: &Path) {
        let fix = |p: &Path| {
            if p.is_relative() {
                base.join(p)
            } else {
                p.to_path_buf()
            }
        };
        self.mumble.cert_path = fix(&self.mumble.cert_path);
        if let Some(k) = &self.mumble.key_path {
            self.mumble.key_path = Some(fix(k));
        }
    }

    /// Checks required fields and ranges. Returns non-fatal warnings.
    pub fn validate(&self) -> Result<Vec<String>, ConfigError> {
        let mut warnings = Vec::new();
        let m = &self.mumble;
        if m.host.trim().is_empty() {
            return Err(invalid("mumble.host", "is required"));
        }
        if m.username.trim().is_empty() {
            return Err(invalid("mumble.username", "must not be empty"));
        }
        if m.port == 0 {
            return Err(invalid("mumble.port", "must not be 0"));
        }
        match &m.server_cert_sha1 {
            Some(pin) => {
                mvid_mumble::cert::normalize_sha1_hex(pin)
                    .map_err(|e| invalid("mumble.server_cert_sha1", e.to_string()))?;
                if m.accept_invalid_cert {
                    warnings.push(
                        "mumble.accept_invalid_cert is ignored because server_cert_sha1 is set"
                            .into(),
                    );
                }
            }
            None if m.accept_invalid_cert => warnings.push(
                "mumble.accept_invalid_cert = true: the Murmur certificate is NOT verified \
                 (development only); set mumble.server_cert_sha1"
                    .into(),
            ),
            None => warnings.push(
                "mumble.server_cert_sha1 is not set: falling back to WebPKI verification \
                 (fails for Murmur's default self-signed certificate); pinning is recommended"
                    .into(),
            ),
        }

        let lk = &self.livekit;
        if lk.public_url.is_empty() {
            return Err(invalid("livekit.public_url", "is required"));
        }
        if lk.public_url.starts_with("ws://") {
            warnings.push("livekit.public_url uses ws:// (unencrypted); use wss://".into());
        } else if !lk.public_url.starts_with("wss://") {
            return Err(invalid(
                "livekit.public_url",
                "must start with wss:// (or ws:// for local testing)",
            ));
        }
        let api = lk.api_url();
        if !(api.starts_with("https://") || api.starts_with("http://")) {
            return Err(invalid(
                "livekit.api_url",
                format!("must be an http(s) URL, got {api:?}"),
            ));
        }
        if lk.api_key.is_empty() {
            return Err(invalid(
                "livekit.api_key",
                format!("is required (or set {ENV_LIVEKIT_API_KEY})"),
            ));
        }
        if lk.api_secret.is_empty() {
            return Err(invalid(
                "livekit.api_secret",
                format!("is required (or set {ENV_LIVEKIT_API_SECRET})"),
            ));
        }
        if !(10..=86_400).contains(&lk.token_ttl_secs) {
            return Err(invalid("livekit.token_ttl_secs", "must be 10..=86400"));
        }

        let b = &self.bridge;
        if let Some(k) = &b.server_key
            && !k.chars().any(|c| c.is_ascii_alphanumeric())
        {
            return Err(invalid(
                "bridge.server_key",
                "must contain ASCII letters or digits",
            ));
        }
        if b.announce_interval_secs < 10 {
            return Err(invalid("bridge.announce_interval_secs", "must be >= 10"));
        }
        if b.token_requests_per_minute == 0 {
            return Err(invalid("bridge.token_requests_per_minute", "must be >= 1"));
        }
        if b.join_batch_window_ms > 60_000 {
            return Err(invalid("bridge.join_batch_window_ms", "must be <= 60000"));
        }
        if !(b.pacer_rate.is_finite() && b.pacer_rate > 0.0) {
            return Err(invalid("bridge.pacer_rate", "must be > 0"));
        }
        if !(b.pacer_burst.is_finite() && b.pacer_burst >= 1.0) {
            return Err(invalid("bridge.pacer_burst", "must be >= 1"));
        }
        if b.pacer_rate > MURMUR_DEFAULT_PLUGIN_MESSAGE_LIMIT
            || b.pacer_burst > MURMUR_DEFAULT_PLUGIN_MESSAGE_BURST
        {
            warnings.push(format!(
                "bridge.pacer_rate/pacer_burst ({}/{}) exceed Murmur's built-in \
                 pluginmessagelimit/pluginmessageburst ({}/{}): unless mumble-server.ini \
                 raises them, Murmur silently drops the excess bridge messages",
                b.pacer_rate,
                b.pacer_burst,
                MURMUR_DEFAULT_PLUGIN_MESSAGE_LIMIT,
                MURMUR_DEFAULT_PLUGIN_MESSAGE_BURST
            ));
        }
        if !b.require_cert {
            warnings.push(
                "bridge.require_cert = false: certificate-less users share the identity \
                 s<session>-nocert, so a former user of a reused session id can rejoin \
                 that session's room"
                    .into(),
            );
        }
        if let Some(list) = &b.allowed_channels
            && list.is_empty()
        {
            warnings
                .push("bridge.allowed_channels is empty: no tokens will be issued at all".into());
        }
        Ok(warnings)
    }

    /// The room-name server key: `bridge.server_key`, else the first 16 hex
    /// digits of the pinned server certificate, else of `own_cert_hash`.
    /// The result contains only ASCII alphanumerics (as used in room names).
    pub fn server_key(&self, own_cert_hash: &str) -> String {
        let raw = self
            .bridge
            .server_key
            .clone()
            .or_else(|| self.mumble.server_pin())
            .unwrap_or_else(|| own_cert_hash.to_string());
        normalize_server_key(&raw)
    }
}

/// Reduces a server key to what [`mvid_proto::identity::room_name`] keeps:
/// at most 16 ASCII alphanumerics.
pub fn normalize_server_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const PIN: &str = "AB:CD:EF:01:23:45:67:89:ab:cd:ef:01:23:45:67:89:ab:cd:ef:01";

    fn full_toml() -> String {
        format!(
            r#"
[mumble]
host = "mumble.example.org"
port = 1234
username = "bridge"
password = "file-pw"
cert_path = "state/cert.pem"
server_cert_sha1 = "{PIN}"

[livekit]
public_url = "wss://sfu.example.org/"
api_key = "file-key"
api_secret = "file-secret"
token_ttl_secs = 300
webhook_listen = "127.0.0.1:9000"

[bridge]
announce_interval_secs = 60
allowed_channels = [0, 7, "Gaming"]
"#
        )
    }

    #[test]
    fn parses_full_file() {
        let cfg = Config::parse(&full_toml()).unwrap();
        assert_eq!(cfg.mumble.host, "mumble.example.org");
        assert_eq!(cfg.mumble.port, 1234);
        assert_eq!(cfg.mumble.password.as_ref().unwrap().expose(), "file-pw");
        assert_eq!(
            cfg.mumble.server_pin().as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(cfg.livekit.api_url(), "https://sfu.example.org");
        assert_eq!(cfg.livekit.token_ttl(), Duration::from_secs(300));
        assert_eq!(cfg.livekit.webhook_listen.port(), 9000);
        assert_eq!(
            cfg.bridge.allowed_channels,
            Some(vec![
                ChannelRef::Id(0),
                ChannelRef::Id(7),
                ChannelRef::Name("Gaming".into())
            ])
        );
        let warnings = cfg.validate().unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.server_key("ffff"), "abcdef0123456789");
    }

    #[test]
    fn defaults_apply() {
        let cfg = Config::parse(
            r#"
[mumble]
host = "h"
[livekit]
public_url = "ws://localhost:7880"
api_key = "k"
api_secret = "s"
"#,
        )
        .unwrap();
        assert_eq!(cfg.mumble.port, 64738);
        assert_eq!(cfg.mumble.username, "mvid-bridge");
        assert_eq!(cfg.livekit.token_ttl_secs, 120);
        assert_eq!(cfg.livekit.webhook_listen.to_string(), "0.0.0.0:8090");
        assert_eq!(cfg.livekit.api_url(), "http://localhost:7880");
        assert_eq!(cfg.bridge.announce_interval_secs, 60);
        assert_eq!(cfg.bridge.token_requests_per_minute, 10);
        assert!(cfg.bridge.require_cert);
        assert_eq!((cfg.bridge.pacer_rate, cfg.bridge.pacer_burst), (2.0, 8.0));
        assert!(cfg.bridge.allowed_channels.is_none());
        let w = cfg.validate().unwrap();
        // No pin + ws:// are warnings, not errors.
        assert_eq!(w.len(), 2, "{w:?}");
        // No pin and no explicit key: own cert hash prefix.
        assert_eq!(
            cfg.server_key("0123456789abcdef0123456789abcdef01234567"),
            "0123456789abcdef"
        );
    }

    #[test]
    fn env_overrides_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bridge.toml");
        std::fs::write(&path, full_toml()).unwrap();
        let env: HashMap<&str, &str> = [
            (ENV_LIVEKIT_API_KEY, "env-key"),
            (ENV_LIVEKIT_API_SECRET, "env-secret"),
            (ENV_MUMBLE_PASSWORD, "env-pw"),
        ]
        .into();
        let cfg = Config::load_with_env(&path, |k| env.get(k).map(|v| v.to_string())).unwrap();
        assert_eq!(cfg.livekit.api_key, "env-key");
        assert_eq!(cfg.livekit.api_secret.expose(), "env-secret");
        assert_eq!(cfg.mumble.password.as_ref().unwrap().expose(), "env-pw");
        // Relative cert path resolved against the config dir.
        assert_eq!(cfg.mumble.cert_path, dir.path().join("state/cert.pem"));
        assert_eq!(cfg.mumble.key_path(), dir.path().join("state/key.pem"));
    }

    #[test]
    fn empty_env_is_ignored() {
        let mut cfg = Config::parse(&full_toml()).unwrap();
        cfg.apply_env(|_| Some(String::new()));
        assert_eq!(cfg.livekit.api_key, "file-key");
        assert_eq!(cfg.livekit.api_secret.expose(), "file-secret");
    }

    #[test]
    fn secrets_are_redacted_in_debug() {
        let cfg = Config::parse(&full_toml()).unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("file-secret"));
        assert!(!dbg.contains("file-pw"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn rejects_bad_values() {
        assert!(Config::parse("[mumble]\nbogus = 1\n").is_err());
        let mut cfg = Config::parse(&full_toml()).unwrap();
        cfg.livekit.public_url = "https://x".into();
        assert!(cfg.validate().is_err());

        let mut cfg = Config::parse(&full_toml()).unwrap();
        cfg.livekit.api_secret = Secret::default();
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("MVID_LIVEKIT_API_SECRET"), "{err}");

        let mut cfg = Config::parse(&full_toml()).unwrap();
        cfg.mumble.server_cert_sha1 = Some("nothex".into());
        assert!(cfg.validate().is_err());

        let mut cfg = Config::parse(&full_toml()).unwrap();
        cfg.mumble.host.clear();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn pacing_above_murmur_defaults_and_no_cert_requirement_warn() {
        let mut cfg = Config::parse(&full_toml()).unwrap();
        assert!(cfg.validate().unwrap().is_empty());
        cfg.bridge.pacer_burst = 20.0;
        let w = cfg.validate().unwrap();
        assert!(w.iter().any(|w| w.contains("pluginmessageburst")), "{w:?}");
        cfg.bridge.pacer_burst = 4.0;
        cfg.bridge.pacer_rate = 1.0;
        cfg.bridge.require_cert = false;
        let w = cfg.validate().unwrap();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("require_cert"));
    }

    #[test]
    fn key_path_derivation() {
        assert_eq!(
            default_key_path(Path::new("/a/cert.pem")),
            PathBuf::from("/a/key.pem")
        );
        assert_eq!(
            default_key_path(Path::new("/a/bot-cert.pem")),
            PathBuf::from("/a/bot-key.pem")
        );
        assert_eq!(
            default_key_path(Path::new("/a/bot.pem")),
            PathBuf::from("/a/bot.pem.key")
        );
    }

    #[test]
    fn example_config_parses() {
        let mut cfg = Config::parse(include_str!("../mvid-bridge.example.toml")).unwrap();
        cfg.livekit.api_secret = Secret::new("s");
        cfg.validate().unwrap();
    }

    #[test]
    fn explicit_server_key_is_normalized() {
        let mut cfg = Config::parse(&full_toml()).unwrap();
        cfg.bridge.server_key = Some("My Server!-2024-extra-long".into());
        assert_eq!(cfg.server_key("x"), "MyServer2024extr");
    }
}
