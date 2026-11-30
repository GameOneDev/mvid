//! Crate-wide error type.

use std::io;

use crate::codec::CodecError;

/// Convenient result alias for this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors produced by this crate.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Underlying socket or file-system I/O failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// TLS configuration or handshake error.
    #[error("TLS error: {0}")]
    Tls(#[from] rustls::Error),
    /// Framing error (oversized frame, broken stream).
    #[error("codec error: {0}")]
    Codec(#[from] CodecError),
    /// A protobuf payload could not be decoded.
    #[error("protobuf decode error for message type {ty}: {source}")]
    Decode {
        /// Mumble TCP message type id.
        ty: u16,
        /// The prost error.
        #[source]
        source: prost::DecodeError,
    },
    /// Certificate generation failed.
    #[error("certificate generation error: {0}")]
    CertGen(#[from] rcgen::Error),
    /// A PEM file could not be parsed.
    #[error("PEM error: {0}")]
    Pem(String),
    /// The host name is not a valid DNS name or IP address for TLS.
    #[error("invalid server name: {0}")]
    InvalidServerName(String),
    /// The caller passed an argument that violates a protocol limit.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// An operation did not complete in time.
    #[error("timed out: {0}")]
    Timeout(&'static str),
    /// The connection is closed; the handle can no longer send.
    #[error("connection closed")]
    Closed,
}
