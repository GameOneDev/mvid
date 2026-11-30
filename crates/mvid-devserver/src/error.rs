//! Error type of the dev server library.

/// Result alias.
pub type Result<T, E = DevServerError> = std::result::Result<T, E>;

/// Errors returned by the dev server API.
#[derive(Debug, thiserror::Error)]
pub enum DevServerError {
    /// The configuration is invalid.
    #[error("configuration error: {0}")]
    Config(String),
    /// Binding the listener or another socket operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Certificate or TLS setup failed.
    #[error(transparent)]
    Mumble(#[from] mvid_mumble::Error),
    /// The referenced channel does not exist.
    #[error("no channel with id {0}")]
    NoSuchChannel(u32),
}
