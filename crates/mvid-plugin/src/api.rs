//! The subset of the Mumble plugin API the plugin uses, as a safe trait.
//!
//! [`MumbleApi`] is implemented by [`crate::ffi_api::FfiApi`] (the real
//! function table Mumble hands us) and by [`crate::mock::MockApi`] (tests).
//! All plugin logic is written against the trait so it can be tested without
//! Mumble.
//!
//! # Threading
//!
//! Called from a Mumble main-thread callback, an API function runs inline.
//! Called from any other thread it is queued to the main thread and blocks up
//! to ~800 ms, then fails with [`ApiError::Code`]`(MUMBLE_EC_API_REQUEST_TIMEOUT)`
//! ([`ApiError::is_retryable`]). Connection functions fail with
//! `MUMBLE_EC_CONNECTION_UNSYNCHRONIZED` until the server sync completed.

use crate::ffi;

/// Mumble server-connection id.
pub type ConnectionId = i32;
/// Mumble user (session) id.
pub type UserId = u32;
/// Mumble channel id. The root channel is `0`.
pub type ChannelId = i32;

/// Root channel id.
pub const ROOT_CHANNEL: ChannelId = 0;

/// Error returned by a [`MumbleApi`] call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApiError {
    /// Mumble returned this `mumble_error_t`.
    #[error("Mumble API error {0} ({msg})", msg = error_message(*.0))]
    Code(i32),
    /// The API table was not registered or lacks this function.
    #[error("Mumble API function not available")]
    NotAvailable,
    /// The plugin is shutting down; no further API calls are made.
    #[error("plugin is shutting down")]
    ShuttingDown,
    /// An argument could not be passed to C (e.g. interior NUL byte).
    #[error("invalid argument: {0}")]
    InvalidArgument(&'static str),
}

impl ApiError {
    /// The call timed out waiting for Mumble's main thread; retry later.
    pub fn is_retryable(&self) -> bool {
        matches!(self, ApiError::Code(c) if *c == ffi::MUMBLE_EC_API_REQUEST_TIMEOUT)
    }

    /// The requested blob (e.g. a long channel description) is not synced yet.
    pub fn is_unsynchronized_blob(&self) -> bool {
        matches!(self, ApiError::Code(c) if *c == ffi::MUMBLE_EC_UNSYNCHRONIZED_BLOB)
    }

    /// The connection no longer exists (disconnected / replaced).
    pub fn is_connection_gone(&self) -> bool {
        matches!(
            self,
            ApiError::Code(c) if *c == ffi::MUMBLE_EC_CONNECTION_NOT_FOUND
                || *c == ffi::MUMBLE_EC_NO_ACTIVE_CONNECTION
        )
    }

    /// One of the given users does not exist (any more).
    pub fn is_user_not_found(&self) -> bool {
        matches!(self, ApiError::Code(c) if *c == ffi::MUMBLE_EC_USER_NOT_FOUND)
    }

    /// Convert a raw return code to `Result`.
    pub fn check(code: ffi::mumble_error_t) -> Result<(), ApiError> {
        if code == ffi::MUMBLE_EC_OK {
            Ok(())
        } else {
            Err(ApiError::Code(code))
        }
    }
}

/// Human-readable text for a Mumble error code (mirrors `mumble_errorMessage`).
pub fn error_message(code: i32) -> &'static str {
    match code {
        ffi::MUMBLE_EC_INTERNAL_ERROR => "internal error",
        ffi::MUMBLE_EC_GENERIC_ERROR => "generic error",
        ffi::MUMBLE_EC_OK => "ok",
        ffi::MUMBLE_EC_POINTER_NOT_FOUND => "pointer not found",
        ffi::MUMBLE_EC_NO_ACTIVE_CONNECTION => "no active connection",
        ffi::MUMBLE_EC_USER_NOT_FOUND => "user not found",
        ffi::MUMBLE_EC_CHANNEL_NOT_FOUND => "channel not found",
        ffi::MUMBLE_EC_CONNECTION_NOT_FOUND => "connection not found",
        ffi::MUMBLE_EC_INVALID_PLUGIN_ID => "invalid plugin id",
        ffi::MUMBLE_EC_CONNECTION_UNSYNCHRONIZED => "connection not synchronized",
        ffi::MUMBLE_EC_INVALID_API_VERSION => "invalid API version",
        ffi::MUMBLE_EC_UNSYNCHRONIZED_BLOB => "blob not synchronized",
        ffi::MUMBLE_EC_DATA_TOO_BIG => "data too big",
        ffi::MUMBLE_EC_DATA_ID_TOO_LONG => "data id too long",
        ffi::MUMBLE_EC_API_REQUEST_TIMEOUT => "API request timed out",
        ffi::MUMBLE_EC_OPERATION_UNSUPPORTED_BY_SERVER => "unsupported by server",
        _ => "other error",
    }
}

/// The Mumble API functions mvid uses. See the module docs for threading.
///
/// Implementations must be cheap to clone and usable from any thread.
pub trait MumbleApi: Clone + Send + Sync + 'static {
    /// `getActiveServerConnection`.
    fn active_server_connection(&self) -> Result<ConnectionId, ApiError>;
    /// `isConnectionSynchronized`.
    fn is_connection_synchronized(&self, conn: ConnectionId) -> Result<bool, ApiError>;
    /// `getLocalUserID`.
    fn local_user_id(&self, conn: ConnectionId) -> Result<UserId, ApiError>;
    /// `getUserName`.
    fn user_name(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError>;
    /// `getUserHash`: lowercase hex SHA-1 of the user's certificate, or empty.
    fn user_hash(&self, conn: ConnectionId, user: UserId) -> Result<String, ApiError>;
    /// `getServerHash`.
    fn server_hash(&self, conn: ConnectionId) -> Result<String, ApiError>;
    /// `getChannelOfUser`.
    fn channel_of_user(&self, conn: ConnectionId, user: UserId) -> Result<ChannelId, ApiError>;
    /// `getUsersInChannel`.
    fn users_in_channel(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<Vec<UserId>, ApiError>;
    /// `getChannelName`.
    fn channel_name(&self, conn: ConnectionId, channel: ChannelId) -> Result<String, ApiError>;
    /// `getChannelDescription`. Fails with `MUMBLE_EC_UNSYNCHRONIZED_BLOB` for
    /// descriptions that were not sent inline and are not cached.
    fn channel_description(
        &self,
        conn: ConnectionId,
        channel: ChannelId,
    ) -> Result<String, ApiError>;
    /// `sendData`: one plugin message to all `receivers` (one rate-limit token).
    fn send_data(
        &self,
        conn: ConnectionId,
        receivers: &[UserId],
        data: &[u8],
        data_id: &str,
    ) -> Result<(), ApiError>;
    /// `log`: post a line to the local Mumble chat log. Mumble (1.4+)
    /// HTML-escapes the text and prefixes it with `<b>mvid:</b>`, so pass
    /// plain text.
    fn log(&self, message: &str) -> Result<(), ApiError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_codes() {
        assert!(ApiError::Code(ffi::MUMBLE_EC_API_REQUEST_TIMEOUT).is_retryable());
        assert!(!ApiError::Code(ffi::MUMBLE_EC_GENERIC_ERROR).is_retryable());
        assert!(ApiError::Code(ffi::MUMBLE_EC_UNSYNCHRONIZED_BLOB).is_unsynchronized_blob());
        assert_eq!(ApiError::check(ffi::MUMBLE_EC_OK), Ok(()));
        assert_eq!(
            ApiError::check(ffi::MUMBLE_EC_USER_NOT_FOUND),
            Err(ApiError::Code(ffi::MUMBLE_EC_USER_NOT_FOUND))
        );
        assert!(
            ApiError::Code(ffi::MUMBLE_EC_API_REQUEST_TIMEOUT)
                .to_string()
                .contains("timed out")
        );
    }
}
