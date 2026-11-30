//! Wiring and I/O: the Mumble connection loop (with reconnects), the HTTP
//! server, and graceful shutdown.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use mvid_mumble::{Client, ClientConfig, ClientEvent, ClientHandle, Identity};
use rand::{Rng, RngExt};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::core::{Core, CoreConfig};
use crate::enforce::{enforce_removal, sweep_rooms};
use crate::request::ChannelPolicy;
use crate::rooms::{LiveKitRooms, RoomControl};
use crate::shared::Shared;
use crate::token::TokenMinter;
use crate::webhook::{WebhookState, router};

/// Common name of the bridge's generated client certificate.
pub const CERT_COMMON_NAME: &str = "mvid-bridge";

/// A connection that stayed up this long resets the reconnect backoff.
const STABLE_CONNECTION: Duration = Duration::from_secs(30);

/// How often every participant of this server's LiveKit rooms is checked
/// against the Mumble mirror (also right after each ServerSync).
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(120);

/// Exponential reconnect backoff with jitter.
#[derive(Debug, Clone)]
pub struct Backoff {
    min: Duration,
    max: Duration,
    attempt: u32,
}

impl Backoff {
    /// Delays grow from `min` to `max`.
    pub fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max,
            attempt: 0,
        }
    }

    /// The default 1 s .. 60 s backoff.
    pub fn standard() -> Self {
        Self::new(Duration::from_secs(1), Duration::from_secs(60))
    }

    /// Next delay: `min * 2^attempt` capped at `max`, scaled by a random
    /// factor in `[0.75, 1.25)` and clamped to `[min, max]`.
    pub fn next_delay(&mut self, rng: &mut impl Rng) -> Duration {
        let base = self
            .min
            .saturating_mul(1u32 << self.attempt.min(16))
            .min(self.max);
        self.attempt = self.attempt.saturating_add(1);
        let factor: f64 = rng.random_range(0.75..1.25);
        base.mul_f64(factor).clamp(self.min, self.max)
    }

    /// Back to `min` after a stable connection.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// Loads the bridge's client identity, generating and saving it on first use.
pub fn load_or_create_identity(cfg: &Config) -> anyhow::Result<Identity> {
    let cert = &cfg.mumble.cert_path;
    let key = cfg.mumble.key_path();
    Identity::load_or_generate(cert, &key, CERT_COMMON_NAME).with_context(|| {
        format!(
            "loading/creating certificate {} / {}",
            cert.display(),
            key.display()
        )
    })
}

/// Builds the Mumble client configuration.
pub fn client_config(cfg: &Config, identity: Identity) -> ClientConfig {
    let m = &cfg.mumble;
    let mut cc = ClientConfig::new(m.host.clone(), m.port, m.username.clone(), identity);
    cc.password = m.password.as_ref().map(|p| p.expose().to_string());
    cc.server_pin = m.server_pin();
    cc.accept_invalid_server_cert = m.accept_invalid_cert;
    cc.client_type_bot = true;
    cc.version = format!("mvid-bridge {}", env!("CARGO_PKG_VERSION"));
    cc
}

/// Runs the bridge until `shutdown` is cancelled. Errors only on fatal setup
/// problems (bad certificate, cannot bind the HTTP port).
pub async fn run(cfg: Config, shutdown: CancellationToken) -> anyhow::Result<()> {
    run_with_rooms(cfg, None, shutdown).await
}

/// [`run`] with an explicit [`RoomControl`] instead of LiveKit's RoomService
/// (`None`: [`LiveKitRooms`] at `livekit.api_url`). Lets end-to-end tests run
/// the real bridge without a LiveKit server.
pub async fn run_with_rooms(
    cfg: Config,
    rooms: Option<Arc<dyn RoomControl>>,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    mvid_mumble::tls::install_default_crypto_provider();
    for w in cfg.validate()? {
        warn!("{w}");
    }
    let identity = load_or_create_identity(&cfg)?;
    let own_hash = identity.hash();
    let server_key = cfg.server_key(&own_hash);
    info!(
        cert_hash = %own_hash,
        tag = %mvid_proto::tag::format_tag(&own_hash),
        server_key = %server_key,
        "bridge identity"
    );

    let shared = Arc::new(Shared::new(
        server_key,
        ChannelPolicy::new(cfg.bridge.allowed_channels.clone())
            .with_require_cert(cfg.bridge.require_cert),
    ));
    let api_url = cfg.livekit.api_url();
    let rooms: Arc<dyn RoomControl> = match rooms {
        Some(r) => r,
        None => Arc::new(LiveKitRooms::new(
            &api_url,
            &cfg.livekit.api_key,
            cfg.livekit.api_secret.expose(),
        )),
    };
    let minter = TokenMinter::new(
        cfg.livekit.api_key.clone(),
        cfg.livekit.api_secret.clone(),
        cfg.livekit.token_ttl(),
    );

    let listener = tokio::net::TcpListener::bind(cfg.livekit.webhook_listen)
        .await
        .with_context(|| format!("binding webhook listener on {}", cfg.livekit.webhook_listen))?;
    let http_addr = listener.local_addr().unwrap_or(cfg.livekit.webhook_listen);
    info!(addr = %http_addr, livekit_api = %api_url, "HTTP server listening (POST /livekit/webhook, GET /healthz)");
    let app = router(Arc::new(WebhookState::new(
        &cfg.livekit.api_key,
        cfg.livekit.api_secret.expose(),
        shared.clone(),
        rooms.clone(),
    )));
    let http_shutdown = shutdown.clone();
    let http = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { http_shutdown.cancelled().await })
            .await
    });

    let sweep_now = Arc::new(Notify::new());
    let sweeper = tokio::spawn(sweep_loop(
        shared.clone(),
        rooms.clone(),
        sweep_now.clone(),
        shutdown.clone(),
    ));

    let core = Core::new(
        CoreConfig::from_config(&cfg),
        shared.clone(),
        minter,
        Instant::now(),
    );
    mumble_loop(
        client_config(&cfg, identity),
        core,
        shared,
        rooms,
        sweep_now,
        shutdown.clone(),
    )
    .await;

    // Make sure the HTTP server stops even if the loop ended on its own.
    shutdown.cancel();
    if tokio::time::timeout(Duration::from_secs(10), sweeper)
        .await
        .is_err()
    {
        warn!("room sweep did not stop within 10 s");
    }
    match tokio::time::timeout(Duration::from_secs(10), http).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => warn!(error = %e, "HTTP server error"),
        Ok(Err(e)) => warn!(error = %e, "HTTP server task failed"),
        Err(_) => warn!("HTTP server did not stop within 10 s"),
    }
    info!("bridge stopped");
    Ok(())
}

/// Lists this server's LiveKit rooms every [`SWEEP_INTERVAL`] (and whenever
/// `trigger` fires, i.e. after each ServerSync) and removes participants that
/// do not match the Mumble mirror. This covers participants that joined
/// before a bridge restart and webhooks that never arrived.
async fn sweep_loop(
    shared: Arc<Shared>,
    rooms: Arc<dyn RoomControl>,
    trigger: Arc<Notify>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = trigger.notified() => {}
            _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
        }
        if !shared.with_state(|st| st.is_some()) {
            continue;
        }
        let result = tokio::select! {
            _ = shutdown.cancelled() => return,
            r = sweep_rooms(&shared, rooms.as_ref()) => r,
        };
        match result {
            Ok(removals) => {
                for r in removals {
                    tokio::spawn(enforce_removal(shared.clone(), rooms.clone(), r));
                }
            }
            Err(e) => warn!(error = %e, "cannot list LiveKit rooms for the membership sweep"),
        }
    }
}

/// Why a connection ended.
enum ConnectionEnd {
    Shutdown,
    Lost,
}

/// Connects, serves, and reconnects with backoff until shutdown.
async fn mumble_loop(
    cc: ClientConfig,
    mut core: Core,
    shared: Arc<Shared>,
    rooms: Arc<dyn RoomControl>,
    sweep_now: Arc<Notify>,
    shutdown: CancellationToken,
) {
    let mut backoff = Backoff::standard();
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        info!(host = %cc.host, port = cc.port, user = %cc.username, "connecting to Mumble");
        let connected = tokio::select! {
            r = Client::connect(cc.clone()) => r,
            _ = shutdown.cancelled() => return,
        };
        match connected {
            Ok((handle, events)) => {
                let started = Instant::now();
                shared.set_mirror(Some(handle.shared_state()));
                let io = Io {
                    handle: &handle,
                    shared: &shared,
                    rooms: &rooms,
                    sweep_now: &sweep_now,
                };
                let end = serve_connection(&mut core, &io, events, &shutdown).await;
                shared.set_mirror(None);
                core.on_disconnected(Instant::now());
                if matches!(end, ConnectionEnd::Shutdown) {
                    return;
                }
                if started.elapsed() >= STABLE_CONNECTION {
                    backoff.reset();
                }
            }
            Err(e) => warn!(error = %e, "cannot connect to Mumble"),
        }
        let delay = backoff.next_delay(&mut rand::rng());
        info!(
            delay_ms = delay.as_millis() as u64,
            "reconnecting to Mumble after delay"
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.cancelled() => return,
        }
    }
}

/// What a connection's event loop acts on.
struct Io<'a> {
    handle: &'a ClientHandle,
    shared: &'a Arc<Shared>,
    rooms: &'a Arc<dyn RoomControl>,
    sweep_now: &'a Arc<Notify>,
}

/// Runs one connection: feeds events into the core, flushes packets and
/// removals, and services timers.
async fn serve_connection(
    core: &mut Core,
    io: &Io<'_>,
    mut events: mpsc::Receiver<ClientEvent>,
    shutdown: &CancellationToken,
) -> ConnectionEnd {
    let handle = io.handle;
    loop {
        let deadline = core.poll_timeout(Instant::now());
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                info!("shutting down: disconnecting from Mumble");
                flush(core, io).await;
                handle.disconnect().await;
                return ConnectionEnd::Shutdown;
            }
            ev = events.recv() => {
                let Some(ev) = ev else {
                    warn!("Mumble event stream ended");
                    return ConnectionEnd::Lost;
                };
                if handle_event(core, io, ev).await {
                    return ConnectionEnd::Lost;
                }
            }
            _ = tokio::time::sleep_until(deadline.into()) => {
                let now = Instant::now();
                handle.with_state(|st| core.handle_timeout(st.synced.then_some(st), now));
            }
        }
        flush(core, io).await;
    }
}

/// Applies one Mumble event. Returns true when the connection ended.
async fn handle_event(core: &mut Core, io: &Io<'_>, ev: ClientEvent) -> bool {
    let handle = io.handle;
    let now = Instant::now();
    match ev {
        ClientEvent::Connected => debug!("TLS connected; authenticating"),
        ClientEvent::Synced { session, .. } => {
            if let Err(e) = handle.set_self_mute_deaf(true, true).await {
                warn!(error = %e, "cannot set self mute/deaf");
            }
            info!(session, "authenticated; self-muted and deafened");
            handle.with_state(|st| core.on_synced(st, now));
            io.sweep_now.notify_one();
        }
        ClientEvent::UserUpdated {
            user,
            previous_channel,
            is_new,
        } => {
            core.on_user_updated(&user, previous_channel, is_new, now);
        }
        ClientEvent::UserRemoved { session, user, .. } => {
            core.on_user_removed(session, user.as_ref(), now);
        }
        ClientEvent::PluginData {
            sender,
            data_id,
            data,
            ..
        } => {
            handle.with_state(|st| core.on_plugin_data(st, sender, &data_id, &data, now));
        }
        ClientEvent::Rejected { reason, kind } => {
            error!(?kind, %reason, "Mumble server rejected the bridge");
        }
        ClientEvent::PermissionDenied(pd) => debug!(?pd, "permission denied"),
        ClientEvent::Disconnected { reason } => {
            warn!(%reason, "disconnected from Mumble");
            return true;
        }
        ClientEvent::ChannelUpdated { .. }
        | ClientEvent::ChannelRemoved { .. }
        | ClientEvent::TextMessage { .. } => {}
    }
    false
}

/// Sends whatever the pacer allows and starts removal tasks.
async fn flush(core: &mut Core, io: &Io<'_>) {
    let handle = io.handle;
    let now = Instant::now();
    while let Some(p) = core.poll_transmit(now) {
        let n = p.receivers.len();
        if let Err(e) = handle
            .send_plugin_data(p.receivers, p.data_id, p.data)
            .await
        {
            warn!(error = %e, data_id = p.data_id, receivers = n, "cannot send plugin data");
            break;
        }
    }
    for r in core.take_removals() {
        tokio::spawn(enforce_removal(io.shared.clone(), io.rooms.clone(), r));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn backoff_grows_with_jitter_and_resets() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let mut b = Backoff::standard();
        let delays: Vec<Duration> = (0..10).map(|_| b.next_delay(&mut rng)).collect();
        for d in &delays {
            assert!(
                *d >= Duration::from_secs(1) && *d <= Duration::from_secs(60),
                "{d:?}"
            );
        }
        // Roughly doubling: the 4th attempt (base 8 s) is within jitter bounds.
        assert!(delays[3] >= Duration::from_secs(6) && delays[3] < Duration::from_secs(10));
        // Capped.
        assert!(delays[9] >= Duration::from_secs(45));
        b.reset();
        assert!(b.next_delay(&mut rng) < Duration::from_millis(1250));
    }
}
