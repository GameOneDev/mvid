//! The server: listener, accept loop and the control handle.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use mvid_mumble::tokio_rustls::TlsAcceptor;
use mvid_mumble::{Identity, tls};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use crate::config::DevServerConfig;
use crate::conn;
use crate::error::Result;
use crate::state::{ChannelSnapshot, Shared, UserSnapshot};

/// Common name of the server certificate.
pub const CERT_COMMON_NAME: &str = "mvid-devserver";

/// Entry point: see [`DevServer::start`].
#[derive(Debug)]
pub struct DevServer;

/// Handle to a running server. Dropping it stops the server (without waiting);
/// call [`DevServerHandle::shutdown`] to stop and wait.
pub struct DevServerHandle {
    shared: Arc<Shared>,
    local_addr: SocketAddr,
    cert_sha1: String,
    shutdown: CancellationToken,
    tracker: TaskTracker,
    accept_task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for DevServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevServerHandle")
            .field("local_addr", &self.local_addr)
            .field("cert_sha1", &self.cert_sha1)
            .finish_non_exhaustive()
    }
}

/// Loads the server identity from `dir` (`cert.pem` + `key.pem`) or generates
/// and saves a new one (with `localhost`/`127.0.0.1`/`::1` SANs) if neither
/// file exists.
pub fn load_or_create_identity(dir: &Path) -> Result<Identity> {
    let (cert, key) = Identity::paths_in_dir(dir);
    match (cert.exists(), key.exists()) {
        (false, false) => {
            let id = generate_identity()?;
            id.save(&cert, &key)?;
            info!(path = %cert.display(), hash = %id.hash(), "generated new server certificate");
            Ok(id)
        }
        // load_or_generate loads, or reports the half-present identity.
        _ => Ok(Identity::load_or_generate(&cert, &key, CERT_COMMON_NAME)?),
    }
}

/// Generates a fresh in-memory server identity.
pub fn generate_identity() -> Result<Identity> {
    Ok(Identity::generate(
        CERT_COMMON_NAME,
        &["localhost".into(), "127.0.0.1".into(), "::1".into()],
    )?)
}

impl DevServer {
    /// Starts a server with the identity implied by `config.cert_dir`
    /// (persistent) or a fresh in-memory one. Returns once the listener is
    /// bound. Must be called within a tokio runtime.
    pub async fn start(config: DevServerConfig) -> Result<DevServerHandle> {
        let identity = match &config.cert_dir {
            Some(dir) => load_or_create_identity(dir)?,
            None => generate_identity()?,
        };
        Self::start_with_identity(config, identity).await
    }

    /// Starts a server presenting `identity` (ignores `config.cert_dir`).
    pub async fn start_with_identity(
        config: DevServerConfig,
        identity: Identity,
    ) -> Result<DevServerHandle> {
        let shared = Arc::new(Shared::new(config)?);
        let acceptor = TlsAcceptor::from(tls::server_config(&identity)?);
        let listener = TcpListener::bind(shared.cfg.bind).await?;
        let local_addr = listener.local_addr()?;
        let cert_sha1 = identity.hash();
        let shutdown = CancellationToken::new();
        let tracker = TaskTracker::new();
        info!(addr = %local_addr, cert_sha1 = %cert_sha1, "mvid-devserver listening");

        let accept_task = tokio::spawn(accept_loop(
            listener,
            acceptor,
            shared.clone(),
            shutdown.clone(),
            tracker.clone(),
        ));
        Ok(DevServerHandle {
            shared,
            local_addr,
            cert_sha1,
            shutdown,
            tracker,
            accept_task: Some(accept_task),
        })
    }
}

async fn accept_loop(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    shared: Arc<Shared>,
    shutdown: CancellationToken,
    tracker: TaskTracker,
) {
    loop {
        let accepted = tokio::select! {
            () = shutdown.cancelled() => break,
            r = listener.accept() => r,
        };
        match accepted {
            Ok((tcp, peer)) => {
                debug!(%peer, "TCP connection");
                tracker.spawn(conn::serve(
                    shared.clone(),
                    acceptor.clone(),
                    tcp,
                    peer,
                    shutdown.clone(),
                ));
            }
            Err(e) => {
                // e.g. EMFILE: back off briefly instead of spinning.
                warn!(error = %e, "accept failed");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
    debug!("accept loop stopped");
}

impl DevServerHandle {
    /// The bound address (useful with port 0).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The bound port.
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Lowercase hex SHA-1 of the server certificate (what clients pin).
    pub fn cert_sha1(&self) -> &str {
        &self.cert_sha1
    }

    /// A `mumble://` URL for this server (with `127.0.0.1` substituted for an
    /// unspecified bind address).
    pub fn mumble_url(&self) -> String {
        let ip = match self.local_addr.ip() {
            ip if ip.is_unspecified() => std::net::IpAddr::from([127, 0, 0, 1]),
            ip => ip,
        };
        let host = if ip.is_ipv6() {
            format!("[{ip}]")
        } else {
            ip.to_string()
        };
        format!("mumble://{host}:{}/", self.local_addr.port())
    }

    /// The configuration the server runs with.
    pub fn config(&self) -> &DevServerConfig {
        &self.shared.cfg
    }

    /// Replaces a channel's description and broadcasts the change (inline if
    /// shorter than 128 UTF-16 units, otherwise as `description_hash`).
    pub fn set_channel_description(&self, channel_id: u32, text: &str) -> Result<()> {
        self.shared.lock().set_channel_description(channel_id, text)
    }

    /// Snapshot of the connected (authenticated) users, ordered by session.
    pub fn users(&self) -> Vec<UserSnapshot> {
        self.shared.lock().users()
    }

    /// Snapshot of the channel tree, ordered by id.
    pub fn channels(&self) -> Vec<ChannelSnapshot> {
        self.shared.lock().channels()
    }

    /// Kicks a user (it receives `UserRemove` with `reason`). Returns `false`
    /// if no such session is connected.
    pub fn kick(&self, session: u32, reason: Option<&str>) -> bool {
        self.shared.lock().kick(session, reason)
    }

    /// Stops accepting, closes every connection and waits for all connection
    /// tasks to finish.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(t) = self.accept_task.take() {
            let _ = t.await;
        }
        self.tracker.close();
        self.tracker.wait().await;
        info!(addr = %self.local_addr, "mvid-devserver stopped");
    }
}

impl Drop for DevServerHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}
