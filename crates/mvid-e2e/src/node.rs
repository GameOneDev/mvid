//! A simulated Mumble client with the mvid plugin loaded: a real
//! [`mvid_mumble::Client`] connection, the [`ClientApi`] adapter, the plugin's
//! [`Callbacks`] and its production [`Worker`] (IPC listener, transport,
//! timers), wired up the way `exports.rs` does it in `mumble_init`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use mvid_devserver::DevServerHandle;
use mvid_mumble::{Client, ClientConfig, ClientHandle, Identity};
use mvid_plugin::callbacks::Callbacks;
use mvid_plugin::core::CoreConfig;
use mvid_plugin::worker::{Worker, WorkerConfig};
use mvid_proto::launch::LaunchTarget;
use tokio::task::JoinHandle;

use crate::mumble_api::{ClientApi, PumpOptions, pump};

/// What `mumble_shutdown` waits for the worker (same as `exports.rs`).
pub const SHUTDOWN_WAIT: Duration = Duration::from_millis(900);

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// Options for [`PluginNode::start`].
#[derive(Debug, Clone)]
pub struct NodeOptions {
    /// Plugin core configuration (production defaults unless overridden).
    pub core: CoreConfig,
    /// Callback pump options.
    pub pump: PumpOptions,
    /// Discovery file directory (`None`: disabled).
    pub discovery_dir: Option<PathBuf>,
    /// Client certificate (`None`: a fresh one).
    pub identity: Option<Identity>,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            core: CoreConfig {
                // Like exports.rs: distinct per instance.
                seed: 1 + COUNTER.fetch_add(1, Ordering::SeqCst) * 7919,
                initial_state_seq: 1000,
                ..CoreConfig::default()
            },
            pump: PumpOptions::default(),
            discovery_dir: None,
            identity: None,
        }
    }
}

/// A unique, valid IPC socket user part for this process.
pub fn unique_socket_user(name: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let name: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    format!("e2e{}{name}{n}", std::process::id())
}

/// A simulated Mumble client running the plugin.
pub struct PluginNode {
    /// Mumble user name.
    pub name: String,
    /// Certificate hash (`getUserHash` of this user).
    pub hash: String,
    /// The API adapter (model, recorded logs and sends).
    pub api: ClientApi,
    /// The Mumble connection.
    pub handle: ClientHandle,
    worker: Option<Worker>,
    callbacks: Option<Arc<Callbacks<ClientApi>>>,
    pump: Option<JoinHandle<()>>,
    target: Option<LaunchTarget>,
}

impl PluginNode {
    /// Connect `name` to `server` (pinned) and load the plugin.
    pub async fn start(server: &DevServerHandle, name: &str, opts: NodeOptions) -> Self {
        let identity = match opts.identity {
            Some(i) => i,
            None => Identity::generate(name, &[]).expect("client certificate"),
        };
        let hash = identity.hash();
        let mut cc = ClientConfig::new("127.0.0.1", server.port(), name, identity);
        cc.server_pin = Some(server.cert_sha1().to_owned());
        cc.client_type_bot = false;
        cc.version = "Mumble 1.5.857 (mvid-e2e)".into();
        let (handle, events) = Client::connect(cc).await.expect("connect to devserver");
        let api = ClientApi::new(handle.clone(), server.cert_sha1());

        // mumble_init: worker first, then callbacks, then catch up.
        let wcfg = WorkerConfig {
            core: opts.core,
            socket_user: unique_socket_user(name),
            max_instances: 1,
            auth_timeout: Duration::from_secs(5),
            app_path: None,
            discovery_dir: opts.discovery_dir,
        };
        let wapi = api.clone();
        let worker = tokio::task::spawn_blocking(move || Worker::spawn(wapi, wcfg))
            .await
            .expect("join")
            .expect("worker spawn");
        let target = worker.launch_target().cloned();
        let callbacks = Arc::new(Callbacks::new(api.clone(), worker.input_sender()));
        callbacks.check_already_synced();
        let pump = tokio::spawn(pump(api.clone(), callbacks.clone(), events, opts.pump));
        Self {
            name: name.to_owned(),
            hash,
            api,
            handle,
            worker: Some(worker),
            callbacks: Some(callbacks),
            pump: Some(pump),
            target,
        }
    }

    /// The plugin's IPC endpoint and token (what it would pass to the app).
    pub fn launch_target(&self) -> LaunchTarget {
        self.target.clone().expect("IPC socket bound")
    }

    /// Our Mumble session, once synchronized.
    pub fn session(&self) -> Option<u32> {
        self.handle.session()
    }

    /// Wait until synchronized; returns the session.
    pub async fn synced(&self, timeout: Duration) -> u32 {
        crate::wait_until(timeout, "node synchronized", || {
            let m = self.api.model();
            (m.synced).then_some(m.local).flatten()
        })
        .await
    }

    /// Move ourselves into `channel` (as the user would in Mumble).
    pub async fn join_channel(&self, channel: u32) {
        self.handle
            .join_channel(channel)
            .await
            .expect("join channel");
    }

    /// Chat-log lines the plugin posted.
    pub fn logs(&self) -> Vec<String> {
        self.api.logs()
    }

    /// `mumble_shutdown`: disable the API, stop the worker within
    /// [`SHUTDOWN_WAIT`]. Returns whether the worker stopped in time.
    pub async fn unload_plugin(&mut self) -> bool {
        self.api.set_enabled(false);
        self.callbacks.take();
        let Some(mut worker) = self.worker.take() else {
            return true;
        };
        tokio::task::spawn_blocking(move || worker.shutdown(SHUTDOWN_WAIT))
            .await
            .unwrap_or(false)
    }

    /// Unload the plugin and disconnect from the server.
    pub async fn shutdown(mut self) -> bool {
        let stopped = self.unload_plugin().await;
        self.handle.disconnect().await;
        if let Some(p) = self.pump.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), p).await;
        }
        stopped
    }
}

impl Drop for PluginNode {
    fn drop(&mut self) {
        self.api.set_enabled(false);
        if let Some(p) = self.pump.take() {
            p.abort();
        }
        // Worker::drop shuts the worker down (bounded); do it off the runtime
        // thread to avoid blocking a runtime worker for long.
        if let Some(w) = self.worker.take() {
            std::thread::spawn(move || drop(w));
        }
    }
}
