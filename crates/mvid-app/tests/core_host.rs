//! The controller embedded by a host (`core::spawn_with`): video goes to
//! the host's own frame sink, every new view model to its observer, and
//! settings and secrets to its stores. Builds without the `gui` and
//! `updater` features too.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use livekit::webrtc::prelude::VideoBuffer;
use mvid_app::config::{Config, TurnConfig};
use mvid_app::core::{self, CoreOptions, HostOptions, UiCommand, ViewModel};
use mvid_app::media::{FrameSink, TileKey};
use mvid_app::store::{ConfigStore, TURN_CREDENTIAL, TokenStore};
use mvid_proto::StreamKind;
use parking_lot::Mutex;

#[derive(Default)]
struct Sink {
    frames: AtomicUsize,
}

impl FrameSink for Sink {
    fn on_frame(&self, _tile: TileKey, _buffer: &dyn VideoBuffer) {
        self.frames.fetch_add(1, Ordering::Relaxed);
    }
    fn on_end(&self, _tile: TileKey) {}
}

#[derive(Default)]
struct Stores {
    cfg: Mutex<Option<Config>>,
    secrets: Mutex<HashMap<String, String>>,
}

impl ConfigStore for Stores {
    fn load(&self) -> Result<Option<Config>, String> {
        Ok(self.cfg.lock().clone())
    }
    fn save(&self, cfg: &Config) -> Result<(), String> {
        *self.cfg.lock() = Some(cfg.clone());
        Ok(())
    }
}

impl TokenStore for Stores {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        Ok(self.secrets.lock().get(key).cloned())
    }
    fn set(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        let mut s = self.secrets.lock();
        match value {
            Some(v) => s.insert(key.into(), v.into()),
            None => s.remove(key),
        };
        Ok(())
    }
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_sink_observer_and_stores() {
    let sink = Arc::new(Sink::default());
    let stores = Arc::new(Stores::default());
    let views: Arc<Mutex<Vec<ViewModel>>> = Arc::default();
    let seen = views.clone();
    let app = core::spawn_with(
        CoreOptions {
            launch: None,
            forwarded: None,
            config: Config {
                ice_servers: Vec::new(),
                ..Default::default()
            },
            config_path: None,
            discovery_dir: None,
            test_pattern: true,
            test_tone: false,
            share_on_start: true,
            log_stats: false,
            headless: false,
            updates: None,
        },
        HostOptions {
            frame_sink: Some(sink.clone()),
            on_view: Some(Arc::new(move |vm: &ViewModel| seen.lock().push(vm.clone()))),
            config_store: Some(stores.clone()),
            token_store: Some(stores.clone()),
            autostart: false,
        },
    );
    assert!(app.shared.frame_store.is_none(), "no default store");
    assert!(
        app.shared
            .frames
            .get(TileKey::local(StreamKind::Screen))
            .is_none()
    );

    // The local preview of the test pattern share goes to the host's sink.
    wait_until("preview frames in the host sink", || {
        sink.frames.load(Ordering::Relaxed) > 0
    })
    .await;
    wait_until("observer saw the share", || {
        views.lock().last().is_some_and(|vm| vm.sharing_screen)
    })
    .await;
    {
        let vm = views.lock().last().cloned().unwrap();
        assert_eq!(vm.settings_unsaved, None, "a store saves the settings");
        assert_eq!(vm.autostart, None, "the host manages starting");
        assert!(!vm.update.enabled_in_run);
    }

    // Settings go to the config store, the TURN password to the token store.
    let turn = TurnConfig {
        urls: vec!["turn:turn.example.org:3478".into()],
        username: "u".into(),
        credential: "secret".into(),
    };
    app.cmd
        .send(UiCommand::SetNetwork {
            ice_servers: vec!["stun:stun.example.org:3478".into()],
            turn: Some(turn.clone()),
        })
        .unwrap();
    wait_until("settings saved", || stores.cfg.lock().is_some()).await;
    let saved = stores.cfg.lock().clone().unwrap();
    assert_eq!(saved.ice_servers, vec!["stun:stun.example.org:3478"]);
    assert_eq!(saved.turn.as_ref().map(|t| t.credential.as_str()), Some(""));
    assert_eq!(
        stores.get(TURN_CREDENTIAL).unwrap().as_deref(),
        Some("secret")
    );
    let loaded = mvid_app::store::load_config(stores.as_ref(), Some(stores.as_ref())).unwrap();
    assert_eq!(loaded.turn, Some(turn));
    wait_until("observer saw the new settings", || {
        views
            .lock()
            .last()
            .is_some_and(|vm| vm.config.turn.is_some())
    })
    .await;

    app.cmd.send(UiCommand::Quit).unwrap();
    tokio::time::timeout(Duration::from_secs(5), app.task)
        .await
        .expect("controller stops")
        .unwrap();
}
