//! User configuration (`<config dir>/mvid/config.toml`).
//!
//! The file is created with defaults on first start. Unknown keys are ignored
//! and missing keys take their defaults, so old files keep working.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::settings::{Codec, Quality, ScreenContent, VideoSettings, preset};
use mvid_proto::StreamKind;

/// Default public STUN server used for P2P ICE.
pub const DEFAULT_STUN: &str = "stun:stun.l.google.com:19302";
/// Upper bound of the "Most direct viewers" setting.
pub const P2P_MAX_VIEWERS_LIMIT: usize = 16;
/// Upper bound of the "Relay to at most" setting.
pub const P2P_RELAY_CAPACITY_LIMIT: usize = mvid_proto::relay::RELAY_CAPACITY_LIMIT as usize;

/// Optional TURN relay for P2P sessions (e.g. a coturn server).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(default)]
pub struct TurnConfig {
    /// `turn:` / `turns:` URLs.
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

/// One ICE server entry handed to libwebrtc.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

/// Persistent app configuration.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// STUN servers (or TURN without credentials) used for P2P sessions.
    pub ice_servers: Vec<String>,
    /// Optional TURN relay for P2P sessions.
    pub turn: Option<TurnConfig>,
    /// Maximum number of simultaneous P2P viewers we serve as a sharer.
    pub p2p_max_viewers: usize,
    /// Pass P2P streams we watch on to other viewers ("Help relay streams
    /// to others"), so the sharer does not send everyone their own copy.
    pub p2p_relay: bool,
    /// Most viewers we relay to (all streams together), `0..=8`.
    pub p2p_relay_capacity: usize,
    /// The user answered "Help others watch this stream?" (or changed the
    /// relay setting), so the question is not shown again.
    pub p2p_relay_asked: bool,
    /// Video quality settings (the `[video]` table; see [`VideoSettings`]).
    /// Replaces the old top-level `screen_fps`, `camera_fps` and
    /// `prefer_codec` keys, which are migrated on load.
    pub video: VideoSettings,
    /// Camera device index (as enumerated by the OS backend); used when
    /// `camera_id` is empty or no longer found.
    pub camera_device: u32,
    /// Stable camera id (macOS unique id, Windows symbolic link) chosen in
    /// the settings; empty = by index.
    pub camera_id: String,
    /// Log level chosen in the settings (`error`, `warn`, `info`, `debug`,
    /// `trace`); empty = default. `RUST_LOG` overrides it.
    pub log_level: String,
    /// Bridge certificate hashes trusted on every server.
    pub trusted_bridges: Vec<String>,
    /// Bridges pinned per server: Mumble server hash -> bridge certificate hash.
    /// Written by the "trust this bridge" dialog.
    pub pinned_bridges: BTreeMap<String, String>,
    /// "Always allow" direct (P2P) connections. They reveal your IP address
    /// to the other person (and their network), so without this the app
    /// asks before the first direct connection on each server; headless
    /// runs refuse them.
    ///
    /// Deliberately not read from the old `p2p_notice_acknowledged` key:
    /// that only dismissed a notice shown after the address had already
    /// been sent, so it is not consent. Old files still load (the old key
    /// is ignored like any unknown key, also next to this one) and are
    /// asked again.
    pub p2p_consent: bool,
    /// "Check for mvid updates automatically": ask GitHub at start and every
    /// few hours. Off: mvid never contacts GitHub by itself ("Check now"
    /// still works).
    pub auto_update: bool,
    /// The update version whose banner the user dismissed (empty: none).
    pub update_dismissed: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ice_servers: vec![DEFAULT_STUN.to_string()],
            turn: None,
            p2p_max_viewers: 4,
            p2p_relay: false,
            p2p_relay_capacity: 2,
            p2p_relay_asked: false,
            video: VideoSettings::default(),
            camera_device: 0,
            camera_id: String::new(),
            log_level: String::new(),
            trusted_bridges: Vec::new(),
            pinned_bridges: BTreeMap::new(),
            p2p_consent: false,
            auto_update: true,
            update_dismissed: String::new(),
        }
    }
}

/// Keys of older config files, read only for [`Config::migrate_legacy`].
#[derive(Deserialize, Default)]
#[serde(default)]
struct Legacy {
    video: Option<toml::Value>,
    screen_fps: Option<u32>,
    camera_fps: Option<u32>,
    prefer_codec: Option<String>,
}

/// Log levels offered in the settings.
pub const LOG_LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];

/// A known log level (lowercase), or empty for the default.
pub fn normalize_log_level(s: &str) -> String {
    let l = s.trim().to_ascii_lowercase();
    if LOG_LEVELS.contains(&l.as_str()) {
        l
    } else {
        String::new()
    }
}

/// The `tracing` filter for a log level setting (empty = default).
pub fn log_filter(level: &str) -> String {
    match normalize_log_level(level).as_str() {
        "" | "info" => "info,libwebrtc=error,livekit=warn".into(),
        "debug" => "debug,libwebrtc=warn,livekit=info".into(),
        "trace" => "trace,libwebrtc=info,livekit=debug".into(),
        l => format!("{l},libwebrtc=error,livekit=warn"),
    }
}

/// Errors while loading or saving the configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid config at {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("cannot serialize config: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("no per-user config directory on this system")]
    NoConfigDir,
}

impl Config {
    /// Default location: `<config dir>/mvid/config.toml`.
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        dirs::config_dir()
            .map(|d| d.join("mvid").join("config.toml"))
            .ok_or(ConfigError::NoConfigDir)
    }

    /// Load the file at `path`, creating it with defaults when it is missing.
    pub fn load_or_create(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let parse_err = |source| ConfigError::Parse {
                    path: path.to_path_buf(),
                    source,
                };
                let mut cfg: Config = toml::from_str(&text).map_err(parse_err)?;
                let legacy: Legacy = toml::from_str(&text).map_err(parse_err)?;
                cfg.migrate_legacy(&legacy);
                Ok(cfg.sanitized())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Config::default();
                cfg.save(path)?;
                tracing::info!(path = %path.display(), "created default config");
                Ok(cfg)
            }
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Write the configuration atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let io = |source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let text = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(io)?;
        std::fs::rename(&tmp, path).map_err(io)?;
        Ok(())
    }

    /// How many viewers we relay to (0 when relaying is off).
    pub fn relay_capacity(&self) -> usize {
        if self.p2p_relay {
            self.p2p_relay_capacity.min(P2P_RELAY_CAPACITY_LIMIT)
        } else {
            0
        }
    }

    /// Clamp values into sane ranges and normalize hashes.
    pub fn sanitized(mut self) -> Self {
        self.p2p_max_viewers = self.p2p_max_viewers.clamp(1, P2P_MAX_VIEWERS_LIMIT);
        self.p2p_relay_capacity = self.p2p_relay_capacity.min(P2P_RELAY_CAPACITY_LIMIT);
        self.video = self.video.sanitized();
        self.log_level = normalize_log_level(&self.log_level);
        for h in &mut self.trusted_bridges {
            *h = h.trim().to_ascii_lowercase();
        }
        self.trusted_bridges.retain(|h| !h.is_empty());
        self.pinned_bridges = std::mem::take(&mut self.pinned_bridges)
            .into_iter()
            .map(|(k, v)| (k, v.trim().to_ascii_lowercase()))
            .filter(|(_, v)| !v.is_empty())
            .collect();
        self.ice_servers.retain(|s| !s.trim().is_empty());
        self
    }

    /// Carry the old top-level keys (`screen_fps`, `camera_fps`,
    /// `prefer_codec`) over into `[video]` when a file has no `[video]` yet.
    /// Values that differ from the old defaults (15 fps, 30 fps, vp8) make
    /// that stream Custom; old default files get the new Auto presets.
    fn migrate_legacy(&mut self, old: &Legacy) {
        if old.video.is_some() {
            return;
        }
        let codec = old
            .prefer_codec
            .as_deref()
            .and_then(Codec::from_name)
            .filter(|c| *c != Codec::Vp8);
        let screen_fps = old.screen_fps.filter(|f| *f != 15);
        if codec.is_some() || screen_fps.is_some() {
            let mut p = preset(StreamKind::Screen, Quality::Auto, ScreenContent::Text);
            if let Some(f) = screen_fps {
                p.max_fps = f;
            }
            if let Some(c) = codec {
                p.codecs.retain(|x| *x != c);
                p.codecs.insert(0, c);
            }
            tracing::info!("migrated old screen_fps / prefer_codec into [video.screen]");
            self.video.set_params(StreamKind::Screen, p);
        }
        if let Some(f) = old.camera_fps.filter(|f| *f != 30) {
            let mut p = preset(StreamKind::Camera, Quality::Auto, ScreenContent::Text);
            p.max_fps = f;
            tracing::info!("migrated old camera_fps into [video.camera]");
            self.video.set_params(StreamKind::Camera, p);
        }
    }

    /// ICE servers for P2P peer connections (STUN list plus optional TURN).
    pub fn ice_servers(&self) -> Vec<IceServerConfig> {
        let mut v = Vec::new();
        if !self.ice_servers.is_empty() {
            v.push(IceServerConfig {
                urls: self.ice_servers.clone(),
                username: String::new(),
                credential: String::new(),
            });
        }
        if let Some(t) = &self.turn
            && !t.urls.is_empty()
        {
            v.push(IceServerConfig {
                urls: t.urls.clone(),
                username: t.username.clone(),
                credential: t.credential.clone(),
            });
        }
        v
    }

    /// Bridge hash pinned for `server_hash`, if any.
    pub fn pinned_bridge(&self, server_hash: &str) -> Option<&str> {
        self.pinned_bridges.get(server_hash).map(String::as_str)
    }

    /// Pin `bridge_hash` for `server_hash` (replaces an earlier pin).
    pub fn pin_bridge(&mut self, server_hash: &str, bridge_hash: &str) {
        self.pinned_bridges
            .insert(server_hash.to_string(), bridge_hash.to_ascii_lowercase());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_default_when_missing_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        let cfg = Config::load_or_create(&path).unwrap();
        assert_eq!(cfg, Config::default());
        assert!(path.exists());

        let mut cfg2 = cfg.clone();
        cfg2.pin_bridge("srv", "ABCDEF");
        cfg2.turn = Some(TurnConfig {
            urls: vec!["turn:turn.example.org:3478".into()],
            username: "u".into(),
            credential: "p".into(),
        });
        cfg2.save(&path).unwrap();
        let back = Config::load_or_create(&path).unwrap();
        assert_eq!(back, cfg2);
        assert_eq!(back.pinned_bridge("srv"), Some("abcdef"));
        assert_eq!(back.ice_servers().len(), 2);
    }

    #[test]
    fn update_settings_default_on_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // A file from before the updater existed.
        std::fs::write(&path, "p2p_max_viewers = 3\n").unwrap();
        let cfg = Config::load_or_create(&path).unwrap();
        assert!(cfg.auto_update);
        assert_eq!(cfg.update_dismissed, "");
        let cfg2 = Config {
            auto_update: false,
            update_dismissed: "0.3.0".into(),
            ..cfg
        };
        cfg2.save(&path).unwrap();
        let back = Config::load_or_create(&path).unwrap();
        assert!(!back.auto_update);
        assert_eq!(back.update_dismissed, "0.3.0");
    }

    #[test]
    fn relay_settings_are_clamped_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "p2p_relay = false\np2p_relay_capacity = 99\n").unwrap();
        let cfg = Config::load_or_create(&path).unwrap();
        assert!(!cfg.p2p_relay);
        assert_eq!(cfg.p2p_relay_capacity, P2P_RELAY_CAPACITY_LIMIT);
        assert_eq!(cfg.relay_capacity(), 0, "off means no relaying");
        let cfg2 = Config {
            p2p_relay: true,
            p2p_relay_capacity: 3,
            ..cfg
        };
        cfg2.save(&path).unwrap();
        let back = Config::load_or_create(&path).unwrap();
        assert_eq!(back.relay_capacity(), 3);
        assert_eq!(Config::default().relay_capacity(), 0);
    }

    #[test]
    fn partial_file_uses_defaults_and_sanitizes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "p2p_max_viewers = 100\nprefer_codec = \"XYZ\"\ntrusted_bridges = [\" AB \", \"\"]\n\
             log_level = \"LOUD\"\n[video.screen]\nquality = \"custom\"\n\
             [video.screen.custom]\nmax_fps = 0\ncodecs = []\n",
        )
        .unwrap();
        let cfg = Config::load_or_create(&path).unwrap();
        assert_eq!(cfg.p2p_max_viewers, 16);
        // Relay settings missing from the file take their defaults.
        assert!(!cfg.p2p_relay, "relaying is off until the user agrees");
        assert!(!cfg.p2p_relay_asked);
        assert_eq!(cfg.p2p_relay_capacity, 2);
        assert_eq!(cfg.relay_capacity(), 0);
        let screen = cfg.video.effective(StreamKind::Screen);
        assert_eq!(screen.max_fps, 1);
        assert_eq!(screen.codecs, vec![Codec::Vp8]);
        assert_eq!(cfg.video.camera, VideoSettings::default().camera);
        assert_eq!(cfg.log_level, "");
        assert_eq!(cfg.trusted_bridges, vec!["ab".to_string()]);
        assert_eq!(cfg.ice_servers, vec![DEFAULT_STUN.to_string()]);
    }

    #[test]
    fn old_notice_key_is_not_consent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Dismissing the old after-the-fact notice is not consent.
        std::fs::write(&path, "p2p_notice_acknowledged = true\n").unwrap();
        let cfg = Config::load_or_create(&path).unwrap();
        assert!(!cfg.p2p_consent);
        assert!(!Config::default().p2p_consent);
        // An old file (every field was written) plus the new key, as the
        // log hint tells headless users to add: loads, and the new key counts.
        std::fs::write(
            &path,
            "p2p_notice_acknowledged = false\np2p_consent = true\n\
             trusted_bridges = [\"ab\"]\n",
        )
        .unwrap();
        let cfg = Config::load_or_create(&path).unwrap();
        assert!(cfg.p2p_consent);
        assert_eq!(cfg.trusted_bridges, vec!["ab".to_string()]);
        std::fs::write(
            &path,
            "p2p_consent = true\np2p_notice_acknowledged = true\n",
        )
        .unwrap();
        assert!(Config::load_or_create(&path).unwrap().p2p_consent);
        // Saved under the new name only.
        cfg.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("p2p_consent = true"), "{text}");
        assert!(!text.contains("p2p_notice_acknowledged"));
    }

    /// Files from before the `[video]` table: the old keys keep their
    /// meaning (as Custom values); an old default file gets Auto.
    #[test]
    fn old_files_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Every field was written by old versions, with these defaults.
        let old_default = "ice_servers = [\"stun:stun.l.google.com:19302\"]\n\
             p2p_max_viewers = 4\nprefer_codec = \"vp8\"\nscreen_fps = 15\n\
             camera_device = 0\ncamera_fps = 30\ntrusted_bridges = []\n\
             p2p_consent = true\n\n[pinned_bridges]\n";
        std::fs::write(&path, old_default).unwrap();
        let cfg = Config::load_or_create(&path).unwrap();
        assert_eq!(cfg.video, VideoSettings::default());
        assert!(cfg.p2p_consent);

        std::fs::write(
            &path,
            "prefer_codec = \"H264\"\nscreen_fps = 5\ncamera_fps = 20\n",
        )
        .unwrap();
        let cfg = Config::load_or_create(&path).unwrap();
        assert_eq!(cfg.video.screen.quality, Quality::Custom);
        let s = cfg.video.effective(StreamKind::Screen);
        assert_eq!(s.max_fps, 5);
        assert_eq!(s.codecs, vec![Codec::H264, Codec::Vp9, Codec::Vp8]);
        assert_eq!(cfg.video.camera.quality, Quality::Custom);
        assert_eq!(cfg.video.effective(StreamKind::Camera).max_fps, 20);

        // Saved in the new form only; loading it again changes nothing
        // (the [video] table wins over any old key left in the file).
        cfg.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("screen_fps"), "{text}");
        assert!(text.contains("[video.screen]"), "{text}");
        let mut with_old = text.clone();
        with_old.insert_str(0, "screen_fps = 60\n");
        std::fs::write(&path, with_old).unwrap();
        assert_eq!(Config::load_or_create(&path).unwrap(), cfg);
    }

    /// "Keep screen awake while watching": on unless the file says off
    /// (also in files written before the setting existed), and saved.
    #[test]
    fn keep_screen_awake_defaults_on_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[video]\nshow_stats_all = true\n").unwrap();
        let mut cfg = Config::load_or_create(&path).unwrap();
        assert!(cfg.video.keep_screen_awake);
        assert!(cfg.video.show_stats_all);
        cfg.video.keep_screen_awake = false;
        cfg.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("keep_screen_awake = false"), "{text}");
        assert!(
            !Config::load_or_create(&path)
                .unwrap()
                .video
                .keep_screen_awake
        );
    }

    /// "Share computer audio": on unless the file says off (also in files
    /// written before the setting existed), and saved.
    #[test]
    fn gpu_codec_defaults_to_h264_and_persists() {
        use crate::settings::GpuCodec;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[video]\ngpu_encode = true\n").unwrap();
        let mut cfg = Config::load_or_create(&path).unwrap();
        assert_eq!(cfg.video.gpu_codec, GpuCodec::H264);
        cfg.video.gpu_codec = GpuCodec::Av1;
        cfg.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("gpu_codec = \"av1\""), "{text}");
        assert_eq!(
            Config::load_or_create(&path).unwrap().video.gpu_codec,
            GpuCodec::Av1
        );
        assert_eq!(GpuCodec::Av1.codec(), crate::settings::Codec::Av1);
    }

    #[test]
    fn share_audio_defaults_on_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[video]\nkeep_screen_awake = false\n").unwrap();
        let mut cfg = Config::load_or_create(&path).unwrap();
        assert!(cfg.video.share_audio);
        cfg.video.share_audio = false;
        cfg.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("share_audio = false"), "{text}");
        assert!(!Config::load_or_create(&path).unwrap().video.share_audio);
    }

    #[test]
    fn log_filters() {
        assert_eq!(normalize_log_level(" DEBUG "), "debug");
        assert_eq!(normalize_log_level("loud"), "");
        assert_eq!(log_filter(""), "info,libwebrtc=error,livekit=warn");
        assert!(log_filter("debug").starts_with("debug,"));
        assert!(log_filter("warn").starts_with("warn,"));
    }

    #[test]
    fn invalid_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "p2p_max_viewers = \"many\"").unwrap();
        assert!(matches!(
            Config::load_or_create(&path),
            Err(ConfigError::Parse { .. })
        ));
    }
}
