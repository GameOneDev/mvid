//! mvid's settings and secrets inside Swimble ([`ConfigStore`] and
//! [`TokenStore`] of `mvid_app::store`).
//!
//! * Settings: the same TOML the companion app writes to `config.toml`, kept
//!   in the plugin's `swimble.storage` under [`CONFIG_KEY`]. Without the
//!   storage capability they go to `swimble.settings` (key
//!   [`SETTINGS_KEY`], the TOML as a JSON string), which needs none.
//! * Secrets (the TURN password): `swimble.settings` secrets, i.e. Swimble's
//!   Keychain, under `mvid.<name>`. Only used when Swimble granted
//!   `SWIMBLE_CAP_SECRETS`; otherwise the password stays with the settings,
//!   as in the companion app.

use mvid_app::config::Config;
use mvid_app::store::{ConfigStore, TokenStore};

use crate::ffi::{SWIMBLE_DENIED, SWIMBLE_UNSUPPORTED};
use crate::host::{HostApi, HostError, HostResult};

pub const CONFIG_KEY: &str = "config.toml";
pub const SETTINGS_KEY: &str = "mvid.config";
const SECRET_PREFIX: &str = "mvid.";

/// The storage calls the stores need (the host, or a test double).
pub trait KvHost: Send + Sync + 'static {
    fn kv_get(&self, key: &str) -> HostResult<Option<Vec<u8>>>;
    fn kv_set(&self, key: &str, value: &[u8]) -> HostResult<()>;
    fn settings_get(&self, key: &str) -> HostResult<String>;
    fn settings_set(&self, key: &str, json: &str) -> HostResult<()>;
    fn get_secret(&self, key: &str) -> HostResult<Option<String>>;
    fn set_secret(&self, key: &str, value: &str) -> HostResult<()>;
}

impl KvHost for HostApi {
    fn kv_get(&self, key: &str) -> HostResult<Option<Vec<u8>>> {
        HostApi::kv_get(self, key)
    }
    fn kv_set(&self, key: &str, value: &[u8]) -> HostResult<()> {
        HostApi::kv_set(self, key, value)
    }
    fn settings_get(&self, key: &str) -> HostResult<String> {
        HostApi::settings_get(self, key)
    }
    fn settings_set(&self, key: &str, json: &str) -> HostResult<()> {
        HostApi::settings_set(self, key, json)
    }
    fn get_secret(&self, key: &str) -> HostResult<Option<String>> {
        HostApi::get_secret(self, key)
    }
    fn set_secret(&self, key: &str, value: &str) -> HostResult<()> {
        HostApi::set_secret(self, key, value)
    }
}

fn no_storage(e: HostError) -> bool {
    matches!(e.0, SWIMBLE_DENIED | SWIMBLE_UNSUPPORTED)
}

fn parse(text: &str) -> Result<Config, String> {
    toml::from_str::<Config>(text).map_err(|e| format!("invalid saved settings: {e}"))
}

/// Settings in Swimble's per-plugin storage.
pub struct SwimbleConfigStore<H: KvHost> {
    pub host: H,
}

impl<H: KvHost> ConfigStore for SwimbleConfigStore<H> {
    fn load(&self) -> Result<Option<Config>, String> {
        match self.host.kv_get(CONFIG_KEY) {
            Ok(Some(bytes)) => return parse(&String::from_utf8_lossy(&bytes)).map(Some),
            Ok(None) => {}
            Err(e) if no_storage(e) => {}
            Err(e) => return Err(format!("Swimble storage: {e}")),
        }
        // Not in storage (or no storage): the settings fallback.
        match self.host.settings_get(SETTINGS_KEY) {
            Ok(json) => match serde_json::from_str::<serde_json::Value>(&json) {
                Ok(serde_json::Value::String(text)) => parse(&text).map(Some),
                _ => Ok(None),
            },
            Err(_) => Ok(None),
        }
    }

    fn save(&self, cfg: &Config) -> Result<(), String> {
        let text = toml::to_string_pretty(cfg).map_err(|e| e.to_string())?;
        match self.host.kv_set(CONFIG_KEY, text.as_bytes()) {
            Ok(()) => Ok(()),
            Err(e) if no_storage(e) => {
                let json = serde_json::Value::String(text).to_string();
                self.host
                    .settings_set(SETTINGS_KEY, &json)
                    .map_err(|e| format!("Swimble settings: {e}"))
            }
            Err(e) => Err(format!("Swimble storage: {e}")),
        }
    }
}

/// Secrets in Swimble's Keychain.
pub struct SwimbleTokenStore<H: KvHost> {
    pub host: H,
}

impl<H: KvHost> TokenStore for SwimbleTokenStore<H> {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        self.host
            .get_secret(&format!("{SECRET_PREFIX}{key}"))
            .map_err(|e| format!("Swimble keychain: {e}"))
    }

    fn set(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        // An empty value deletes the secret.
        self.host
            .set_secret(&format!("{SECRET_PREFIX}{key}"), value.unwrap_or(""))
            .map_err(|e| format!("Swimble keychain: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mvid_app::config::TurnConfig;
    use mvid_app::store::{TURN_CREDENTIAL, load_config, save_config};
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[derive(Default)]
    struct Mem {
        kv: Mutex<HashMap<String, Vec<u8>>>,
        settings: Mutex<HashMap<String, String>>,
        secrets: Mutex<HashMap<String, String>>,
        no_storage: bool,
    }

    impl KvHost for Arc<Mem> {
        fn kv_get(&self, key: &str) -> HostResult<Option<Vec<u8>>> {
            if self.no_storage {
                return Err(HostError(SWIMBLE_DENIED));
            }
            Ok(self.kv.lock().get(key).cloned())
        }
        fn kv_set(&self, key: &str, value: &[u8]) -> HostResult<()> {
            if self.no_storage {
                return Err(HostError(SWIMBLE_DENIED));
            }
            self.kv.lock().insert(key.into(), value.into());
            Ok(())
        }
        fn settings_get(&self, key: &str) -> HostResult<String> {
            self.settings
                .lock()
                .get(key)
                .cloned()
                .ok_or(HostError(crate::ffi::SWIMBLE_NOT_FOUND))
        }
        fn settings_set(&self, key: &str, json: &str) -> HostResult<()> {
            self.settings.lock().insert(key.into(), json.into());
            Ok(())
        }
        fn get_secret(&self, key: &str) -> HostResult<Option<String>> {
            Ok(self.secrets.lock().get(key).cloned())
        }
        fn set_secret(&self, key: &str, value: &str) -> HostResult<()> {
            let mut s = self.secrets.lock();
            if value.is_empty() {
                s.remove(key);
            } else {
                s.insert(key.into(), value.into());
            }
            Ok(())
        }
    }

    fn cfg() -> Config {
        Config {
            turn: Some(TurnConfig {
                urls: vec!["turn:t.example:3478".into()],
                username: "u".into(),
                credential: "pw".into(),
            }),
            p2p_max_viewers: 3,
            ..Default::default()
        }
    }

    #[test]
    fn config_in_storage_password_in_keychain() {
        let m = Arc::new(Mem::default());
        let store = SwimbleConfigStore { host: m.clone() };
        let tokens = SwimbleTokenStore { host: m.clone() };
        assert_eq!(store.load().unwrap(), None);
        save_config(&cfg(), &store, Some(&tokens)).unwrap();
        let saved = String::from_utf8(m.kv.lock()[CONFIG_KEY].clone()).unwrap();
        assert!(!saved.contains("pw"), "{saved}");
        assert!(saved.contains("p2p_max_viewers = 3"), "{saved}");
        assert_eq!(
            m.secrets.lock().get(&format!("mvid.{TURN_CREDENTIAL}")),
            Some(&"pw".to_string())
        );
        assert_eq!(load_config(&store, Some(&tokens)).unwrap(), cfg());
    }

    #[test]
    fn without_storage_settings_hold_the_config() {
        let m = Arc::new(Mem {
            no_storage: true,
            ..Default::default()
        });
        let store = SwimbleConfigStore { host: m.clone() };
        store.save(&cfg()).unwrap();
        assert!(m.settings.lock().contains_key(SETTINGS_KEY));
        assert_eq!(store.load().unwrap(), Some(cfg()));
    }
}
