//! Where the controller keeps the settings ([`ConfigStore`]) and secrets
//! ([`TokenStore`]).
//!
//! The companion app keeps everything in `config.toml` ([`FileConfigStore`],
//! no token store), exactly as before these traits existed. A host that
//! embeds the controller can keep the settings in its own settings store
//! and the secrets (the TURN password) in its keychain: with a
//! [`TokenStore`], secrets are taken out of the [`Config`] before it is
//! saved and put back when it is loaded ([`load_config`]).

use std::path::PathBuf;

use crate::config::Config;

/// Keeps the settings. `save` is called on the controller's task after every
/// change, so it should be quick (a small file or an in-memory store that
/// persists later).
pub trait ConfigStore: Send + Sync + 'static {
    /// The saved settings; `Ok(None)` when nothing was saved yet.
    fn load(&self) -> Result<Option<Config>, String>;
    /// Save `cfg` (replaces what was saved).
    fn save(&self, cfg: &Config) -> Result<(), String>;
}

/// Keeps secrets by name ([`TURN_CREDENTIAL`]).
pub trait TokenStore: Send + Sync + 'static {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    /// `None` deletes the secret.
    fn set(&self, key: &str, value: Option<&str>) -> Result<(), String>;
}

/// The TURN password (`Config::turn.credential`).
pub const TURN_CREDENTIAL: &str = "turn.credential";

/// The settings file (`config.toml`), as the companion app keeps it.
#[derive(Clone, Debug)]
pub struct FileConfigStore {
    pub path: PathBuf,
}

impl FileConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl ConfigStore for FileConfigStore {
    /// Creates the file with defaults when it is missing (as the app does).
    fn load(&self) -> Result<Option<Config>, String> {
        Config::load_or_create(&self.path)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    fn save(&self, cfg: &Config) -> Result<(), String> {
        cfg.save(&self.path).map_err(|e| e.to_string())
    }
}

/// Save `cfg` to `store`; with `tokens`, its secrets go there instead and
/// the copy saved in `store` has them blanked.
pub fn save_config(
    cfg: &Config,
    store: &dyn ConfigStore,
    tokens: Option<&dyn TokenStore>,
) -> Result<(), String> {
    let Some(tokens) = tokens else {
        return store.save(cfg);
    };
    let mut public = cfg.clone();
    let secret = public
        .turn
        .as_mut()
        .map(|t| std::mem::take(&mut t.credential))
        .filter(|c| !c.is_empty());
    tokens.set(TURN_CREDENTIAL, secret.as_deref())?;
    store.save(&public)
}

/// Load the settings from `store` (defaults when nothing was saved), with
/// the secrets from `tokens` put back. A secret that cannot be read is
/// left blank (and logged), the rest still loads.
pub fn load_config(
    store: &dyn ConfigStore,
    tokens: Option<&dyn TokenStore>,
) -> Result<Config, String> {
    let mut cfg = store.load()?.unwrap_or_default().sanitized();
    if let Some(tokens) = tokens
        && let Some(turn) = cfg.turn.as_mut()
    {
        match tokens.get(TURN_CREDENTIAL) {
            Ok(Some(c)) => turn.credential = c,
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "TURN password not readable"),
        }
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;
    use crate::config::TurnConfig;

    #[derive(Default)]
    struct Mem {
        cfg: Mutex<Option<Config>>,
        secrets: Mutex<HashMap<String, String>>,
    }

    impl ConfigStore for Mem {
        fn load(&self) -> Result<Option<Config>, String> {
            Ok(self.cfg.lock().unwrap().clone())
        }
        fn save(&self, cfg: &Config) -> Result<(), String> {
            *self.cfg.lock().unwrap() = Some(cfg.clone());
            Ok(())
        }
    }

    impl TokenStore for Mem {
        fn get(&self, key: &str) -> Result<Option<String>, String> {
            Ok(self.secrets.lock().unwrap().get(key).cloned())
        }
        fn set(&self, key: &str, value: Option<&str>) -> Result<(), String> {
            let mut s = self.secrets.lock().unwrap();
            match value {
                Some(v) => s.insert(key.into(), v.into()),
                None => s.remove(key),
            };
            Ok(())
        }
    }

    fn with_turn() -> Config {
        Config {
            turn: Some(TurnConfig {
                urls: vec!["turn:turn.example.org:3478".into()],
                username: "u".into(),
                credential: "secret".into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn secrets_go_to_the_token_store() {
        let m = Mem::default();
        let cfg = with_turn();
        save_config(&cfg, &m, Some(&m)).unwrap();
        let saved = m.cfg.lock().unwrap().clone().unwrap();
        assert_eq!(saved.turn.as_ref().unwrap().credential, "");
        assert_eq!(m.get(TURN_CREDENTIAL).unwrap().as_deref(), Some("secret"));
        assert_eq!(load_config(&m, Some(&m)).unwrap(), cfg);

        // TURN removed: the secret goes too.
        save_config(&Config::default(), &m, Some(&m)).unwrap();
        assert_eq!(m.get(TURN_CREDENTIAL).unwrap(), None);
    }

    #[test]
    fn without_token_store_everything_stays_in_the_config() {
        let m = Mem::default();
        let cfg = with_turn();
        save_config(&cfg, &m, None).unwrap();
        assert_eq!(m.cfg.lock().unwrap().clone().unwrap(), cfg);
        assert_eq!(load_config(&m, None).unwrap(), cfg);
        assert_eq!(
            load_config(&Mem::default(), None).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn file_store_is_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mvid").join("config.toml");
        let f = FileConfigStore::new(&path);
        assert_eq!(f.load().unwrap(), Some(Config::default()), "created");
        let cfg = with_turn();
        f.save(&cfg).unwrap();
        assert_eq!(Config::load_or_create(&path).unwrap(), cfg);
    }
}
