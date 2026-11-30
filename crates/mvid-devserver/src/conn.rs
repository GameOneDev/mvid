//! One client connection: TLS accept, pre-authentication phase, message loop,
//! cleanup. Each connection has a reader (this task) and a writer task that
//! drains the user's outbox.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use mvid_mumble::tokio_rustls::TlsAcceptor;
use mvid_mumble::tokio_rustls::server::TlsStream;
use mvid_mumble::{FrameCodec, Message, RawFrame, msg::version_message, proto, server};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::state::{AuthOutcome, AuthRequest, OUTBOX_CAPACITY, Shared, pong};

/// Release string the server announces in `Version`.
pub const SERVER_RELEASE: &str = "mvid-devserver";

const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

type Sink = SplitSink<Framed<TlsStream<TcpStream>, FrameCodec>, RawFrame>;

/// Serves one accepted TCP connection until it ends. Never panics; errors are
/// logged.
pub(crate) async fn serve(
    shared: Arc<Shared>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    peer: SocketAddr,
    shutdown: CancellationToken,
) {
    if let Err(e) = tcp.set_nodelay(true) {
        debug!(%peer, error = %e, "set_nodelay failed");
    }
    let accepted = tokio::select! {
        r = server::accept(&acceptor, tcp, TLS_HANDSHAKE_TIMEOUT) => match r {
            Ok(a) => a,
            Err(e) => {
                info!(%peer, error = %e, "TLS handshake failed");
                return;
            }
        },
        () = shutdown.cancelled() => return,
    };
    let hash = accepted.cert_hash;
    debug!(%peer, hash = hash.as_deref().unwrap_or(""), "TLS established");

    // Raw frames so that one malformed protobuf does not kill the connection.
    let framed = accepted.framed.map_codec(|_| FrameCodec::new());
    let (sink, mut stream) = framed.split();
    let (tx, rx) = mpsc::channel::<Message>(OUTBOX_CAPACITY);
    let writer = tokio::spawn(writer_task(sink, rx, peer));
    let _ = tx.try_send(Message::Version(version_message(SERVER_RELEASE)));

    let idle = shared.cfg.idle_timeout();

    // ---- pre-authentication -------------------------------------------------
    let mut client_version: Option<proto::Version> = None;
    let auth = loop {
        let frame = tokio::select! {
            () = shutdown.cancelled() => break None,
            r = tokio::time::timeout(idle, stream.next()) => r,
        };
        let msg = match frame {
            Err(_) => {
                info!(%peer, "no Authenticate received in time");
                break None;
            }
            Ok(None) => break None,
            Ok(Some(Err(e))) => {
                debug!(%peer, error = %e, "read error before authentication");
                break None;
            }
            Ok(Some(Ok(raw))) => match raw.decode() {
                Ok(m) => m,
                Err(e) => {
                    warn!(%peer, error = %e, "malformed message before authentication, ignored");
                    continue;
                }
            },
        };
        match msg {
            Message::Version(v) => {
                debug!(%peer, release = v.release.as_deref().unwrap_or(""), os = v.os.as_deref().unwrap_or(""), "client version");
                client_version = Some(v);
            }
            Message::Ping(p) => {
                let _ = tx.try_send(pong(&p).into());
            }
            Message::Authenticate(a) => break Some(a),
            other => debug!(%peer, msg = %other.name(), "ignored before authentication"),
        }
    };
    let Some(auth) = auth else {
        finish(tx, writer).await;
        return;
    };

    let outcome = shared.lock().authenticate(
        &shared.cfg,
        shared.default_channel,
        AuthRequest {
            auth,
            hash: hash.clone(),
            version: client_version,
            outbox: tx.clone(),
            peer,
        },
    );
    let (session, name, kick) = match outcome {
        AuthOutcome::Accepted {
            session,
            name,
            kick,
        } => (session, name, kick),
        AuthOutcome::Rejected(r) => {
            info!(%peer, reason = r.reason.as_deref().unwrap_or(""), kind = ?r.r#type, "authentication rejected");
            let _ = tx.try_send(Message::Reject(r));
            finish(tx, writer).await;
            return;
        }
    };
    info!(session, name = %name, hash = hash.as_deref().unwrap_or(""), %peer, "user connected");

    // ---- authenticated ------------------------------------------------------
    let reason = loop {
        let frame = tokio::select! {
            biased;
            () = shutdown.cancelled() => break "server shutting down",
            () = kick.cancelled() => break "kicked",
            r = tokio::time::timeout(idle, stream.next()) => r,
        };
        match frame {
            Err(_) => break "idle timeout",
            Ok(None) => break "connection closed",
            Ok(Some(Err(e))) => {
                debug!(session, error = %e, "read error");
                break "read error";
            }
            Ok(Some(Ok(raw))) => match raw.decode() {
                Ok(msg) => shared.lock().handle_message(&shared.cfg, session, msg),
                Err(e) => warn!(session, error = %e, "malformed message ignored"),
            },
        }
    };
    shared.lock().remove_user(session);
    info!(session, name = %name, reason, "user disconnected");
    finish(tx, writer).await;
}

/// Drops our outbox sender and lets the writer flush what is queued and close
/// the TLS stream, bounded by [`WRITER_DRAIN_TIMEOUT`].
async fn finish(tx: mpsc::Sender<Message>, mut writer: JoinHandle<()>) {
    drop(tx);
    if tokio::time::timeout(WRITER_DRAIN_TIMEOUT, &mut writer)
        .await
        .is_err()
    {
        debug!("writer did not finish in time, aborting");
        writer.abort();
    }
}

/// Writes queued messages, batching whatever is ready before each flush.
/// Ends (closing the stream) when every outbox sender is gone.
async fn writer_task(mut sink: Sink, mut rx: mpsc::Receiver<Message>, peer: SocketAddr) {
    while let Some(msg) = rx.recv().await {
        if let Err(e) = sink.feed(RawFrame::from(&msg)).await {
            debug!(%peer, error = %e, "write failed");
            return;
        }
        while let Ok(msg) = rx.try_recv() {
            if let Err(e) = sink.feed(RawFrame::from(&msg)).await {
                debug!(%peer, error = %e, "write failed");
                return;
            }
        }
        if let Err(e) = sink.flush().await {
            debug!(%peer, error = %e, "flush failed");
            return;
        }
    }
    let _ = sink.close().await;
}
