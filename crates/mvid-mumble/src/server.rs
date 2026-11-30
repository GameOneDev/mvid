//! Server-side helpers (used by `mvid-devserver`).
//!
//! There is no server logic here, only the pieces a minimal server needs:
//! a TLS accept wrapper that frames the stream with [`MumbleCodec`] and reports
//! the client's certificate hash. For blob (description/comment) handling see
//! [`crate::description`]; for TLS config see [`crate::tls::server_config`].

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::codec::Framed;

use crate::codec::MumbleCodec;
use crate::error::{Error, Result};
use crate::tls::peer_cert_hash;

/// A TLS-accepted, framed client connection.
pub struct AcceptedClient<S> {
    /// Framed stream of [`crate::Message`]s.
    pub framed: Framed<TlsStream<S>, MumbleCodec>,
    /// Lowercase hex SHA-1 of the client's certificate, if it presented one.
    /// This is what Mumble reports as the user's hash.
    pub cert_hash: Option<String>,
}

impl<S> std::fmt::Debug for AcceptedClient<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcceptedClient")
            .field("cert_hash", &self.cert_hash)
            .finish_non_exhaustive()
    }
}

/// Performs the TLS handshake on an accepted socket (bounded by `timeout`) and
/// wraps it in a [`MumbleCodec`] frame stream.
///
/// Build the acceptor with `TlsAcceptor::from(tls::server_config(&identity)?)`.
pub async fn accept<S>(
    acceptor: &TlsAcceptor,
    stream: S,
    timeout: Duration,
) -> Result<AcceptedClient<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let tls = tokio::time::timeout(timeout, acceptor.accept(stream))
        .await
        .map_err(|_| Error::Timeout("TLS handshake"))??;
    let cert_hash = peer_cert_hash(tls.get_ref().1);
    Ok(AcceptedClient {
        framed: Framed::new(tls, MumbleCodec::new()),
        cert_hash,
    })
}
