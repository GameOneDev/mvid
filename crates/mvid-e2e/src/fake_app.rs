//! A scripted stand-in for `mvid-app` that talks to the plugin over the real
//! IPC socket (token handshake, JSON lines).

use std::time::Duration;

use interprocess::local_socket::GenericNamespaced;
use interprocess::local_socket::tokio::Stream;
use interprocess::local_socket::tokio::prelude::*;
use mvid_proto::Caps;
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, PluginToApp, decode_line, encode_line};
use mvid_proto::launch::LaunchTarget;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, WriteHalf};
use tokio::sync::mpsc;

/// Caps a fake app advertises by default.
pub fn default_caps() -> Caps {
    Caps {
        p2p: true,
        sfu: true,
        codecs: vec!["vp8".into()],
    }
}

/// A connected fake app.
pub struct FakeApp {
    writer: WriteHalf<Stream>,
    rx: mpsc::UnboundedReceiver<PluginToApp>,
    /// Everything received so far, in order.
    pub history: Vec<PluginToApp>,
    closed: bool,
}

impl FakeApp {
    /// Connect to the plugin at `target` and send `Hello` with its token.
    pub async fn connect(target: &LaunchTarget) -> std::io::Result<Self> {
        Self::connect_with(target, &target.token, default_caps()).await
    }

    /// Connect and authenticate with an explicit token / caps.
    pub async fn connect_with(
        target: &LaunchTarget,
        token: &str,
        caps: Caps,
    ) -> std::io::Result<Self> {
        let name = target.ipc.clone().to_ns_name::<GenericNamespaced>()?;
        let stream = Stream::connect(name).await?;
        let (r, w) = tokio::io::split(stream);
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut r = BufReader::new(r);
            let mut line = Vec::new();
            loop {
                line.clear();
                match r.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => match decode_line::<PluginToApp>(&line) {
                        Ok(m) => {
                            if tx.send(m).is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "fake app: undecodable line from plugin");
                            return;
                        }
                    },
                }
            }
        });
        let mut app = Self {
            writer: w,
            rx,
            history: Vec::new(),
            closed: false,
        };
        app.send(&AppToPlugin::Hello {
            ipc_version: IPC_VERSION,
            token: token.to_owned(),
            app_version: "mvid-e2e-fake".into(),
            caps,
        })
        .await;
        Ok(app)
    }

    /// Send one message.
    pub async fn send(&mut self, msg: &AppToPlugin) {
        self.writer
            .write_all(&encode_line(msg))
            .await
            .expect("write to plugin");
    }

    /// Next message within `timeout` (`None` on timeout or EOF).
    pub async fn recv(&mut self, timeout: Duration) -> Option<PluginToApp> {
        if self.closed {
            return None;
        }
        match tokio::time::timeout(timeout, self.rx.recv()).await {
            Ok(Some(m)) => {
                self.history.push(m.clone());
                Some(m)
            }
            Ok(None) => {
                self.closed = true;
                None
            }
            Err(_) => None,
        }
    }

    /// Whether the plugin closed the connection (after draining what it sent
    /// within `timeout`).
    pub async fn closed_within(&mut self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.closed {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            self.recv(left).await;
        }
        true
    }

    /// Receive until `f` returns `Some`, within `timeout`. Panics otherwise,
    /// listing what was received.
    pub async fn wait_for<T>(
        &mut self,
        timeout: Duration,
        what: &str,
        mut f: impl FnMut(&PluginToApp) -> Option<T>,
    ) -> T {
        let deadline = tokio::time::Instant::now() + timeout;
        let start = self.history.len();
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.recv(left).await {
                Some(m) => {
                    if let Some(t) = f(&m) {
                        return t;
                    }
                }
                None => panic!(
                    "fake app: no {what} within {timeout:?} (closed: {}); received meanwhile: {:#?}",
                    self.closed,
                    &self.history[start..]
                ),
            }
        }
    }

    /// Like [`Self::wait_for`], but first looks through what was already
    /// received.
    pub async fn seen_or_wait<T>(
        &mut self,
        timeout: Duration,
        what: &str,
        mut f: impl FnMut(&PluginToApp) -> Option<T>,
    ) -> T {
        if let Some(t) = self.history.iter().find_map(&mut f) {
            return t;
        }
        self.wait_for(timeout, what, f).await
    }
}
