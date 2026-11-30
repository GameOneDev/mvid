//! LiveKit join-token minting.
//!
//! A token lets one Mumble session join the LiveKit room of its current
//! channel, publish only camera, screen share and the screen share's computer
//! audio (never a microphone: voice stays in Mumble), subscribe, and never send
//! data packets. Identity and room naming come from
//! [`mvid_proto::identity`] so `mvid-app` can map participants back to Mumble
//! users.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use livekit_api::access_token::{AccessToken, AccessTokenError, Claims, VideoGrants};

use crate::config::Secret;

/// Track sources a participant may publish (`screen_share_audio`: the
/// computer audio of a screen share, docs/design/audio-streaming.md).
pub const PUBLISH_SOURCES: [&str; 3] = ["camera", "screen_share", "screen_share_audio"];

/// Who a token is for (taken from the bridge's Mumble state mirror, never from
/// the request itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSubject {
    /// Mumble session id (stamped by the server on the request).
    pub session: u32,
    /// Lowercase hex certificate hash; empty if the user has no certificate.
    pub cert_hash: String,
    /// Mumble display name.
    pub name: String,
    /// Channel the user is in right now.
    pub channel_id: u32,
}

impl TokenSubject {
    /// LiveKit participant identity for this subject.
    pub fn identity(&self) -> String {
        mvid_proto::identity::participant_identity(self.session, &self.cert_hash)
    }

    /// LiveKit room for this subject's channel.
    pub fn room(&self, server_key: &str) -> String {
        mvid_proto::identity::room_name(server_key, self.channel_id)
    }
}

/// A freshly minted token.
#[derive(Clone, PartialEq, Eq)]
pub struct MintedToken {
    /// The signed JWT.
    pub jwt: String,
    /// Room it grants access to.
    pub room: String,
    /// Participant identity it is bound to.
    pub identity: String,
    /// Expiry (Unix seconds).
    pub exp: u64,
}

impl std::fmt::Debug for MintedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MintedToken")
            .field("jwt", &"<redacted>")
            .field("room", &self.room)
            .field("identity", &self.identity)
            .field("exp", &self.exp)
            .finish()
    }
}

/// Signs LiveKit tokens with the API key/secret.
#[derive(Clone)]
pub struct TokenMinter {
    api_key: String,
    api_secret: Secret,
    ttl: Duration,
}

impl std::fmt::Debug for TokenMinter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenMinter")
            .field("api_key", &self.api_key)
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

/// The video grants of a bridge-issued token for `room`.
pub fn video_grants(room: &str) -> VideoGrants {
    VideoGrants {
        room_join: true,
        room: room.to_string(),
        can_publish: Some(true),
        can_subscribe: Some(true),
        can_publish_data: Some(false),
        can_publish_sources: PUBLISH_SOURCES.iter().map(|s| s.to_string()).collect(),
        can_update_own_metadata: Some(false),
        ..Default::default()
    }
}

impl TokenMinter {
    /// Creates a minter. `ttl` is the token lifetime.
    pub fn new(api_key: impl Into<String>, api_secret: Secret, ttl: Duration) -> Self {
        Self {
            api_key: api_key.into(),
            api_secret,
            ttl,
        }
    }

    /// Token lifetime.
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Mints a token for `subject` in its channel's room.
    pub fn mint(
        &self,
        server_key: &str,
        subject: &TokenSubject,
    ) -> Result<MintedToken, AccessTokenError> {
        let room = subject.room(server_key);
        let identity = subject.identity();
        let jwt = AccessToken::with_api_key(&self.api_key, self.api_secret.expose())
            .with_identity(&identity)
            .with_name(&subject.name)
            .with_ttl(self.ttl)
            .with_grants(video_grants(&room))
            .to_jwt()?;
        // Read back the exact expiry we signed (the library picks "now").
        let exp = Claims::from_unverified(&jwt)
            .map(|c| c.exp as u64)
            .unwrap_or_else(|_| unix_now() + self.ttl.as_secs());
        Ok(MintedToken {
            jwt,
            room,
            identity,
            exp,
        })
    }
}

/// Current Unix time in seconds (0 if the clock is before 1970).
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit_api::access_token::TokenVerifier;

    fn subject() -> TokenSubject {
        TokenSubject {
            session: 42,
            cert_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            name: "Alice".into(),
            channel_id: 7,
        }
    }

    #[test]
    fn claims_are_correct_and_verifiable() {
        let minter = TokenMinter::new(
            "APIkey",
            Secret::new("s3cret-s3cret-s3cret"),
            Duration::from_secs(120),
        );
        let t = minter.mint("abcdef0123456789", &subject()).unwrap();
        assert_eq!(t.room, "mvid-abcdef0123456789-ch7");
        assert_eq!(t.identity, "s42-0123456789abcdef0123456789abcdef01234567");

        let claims = TokenVerifier::with_api_key("APIkey", "s3cret-s3cret-s3cret")
            .verify(&t.jwt)
            .expect("signature verifies with the secret");
        assert_eq!(claims.iss, "APIkey");
        assert_eq!(claims.sub, t.identity);
        assert_eq!(claims.name, "Alice");
        assert_eq!(claims.exp as u64, t.exp);
        let now = unix_now();
        assert!(
            t.exp >= now + 115 && t.exp <= now + 125,
            "exp {} now {now}",
            t.exp
        );
        let v = &claims.video;
        assert!(v.room_join);
        assert_eq!(v.room, t.room);
        assert_eq!(v.can_publish, Some(true));
        assert_eq!(v.can_subscribe, Some(true));
        assert_eq!(v.can_publish_data, Some(false));
        assert_eq!(
            v.can_publish_sources,
            vec!["camera", "screen_share", "screen_share_audio"]
        );
        assert!(!v.room_admin && !v.room_create && !v.room_list && !v.hidden);

        // Wrong secret or wrong key: rejected.
        assert!(
            TokenVerifier::with_api_key("APIkey", "other")
                .verify(&t.jwt)
                .is_err()
        );
        assert!(
            TokenVerifier::with_api_key("other", "s3cret-s3cret-s3cret")
                .verify(&t.jwt)
                .is_err()
        );
    }

    #[test]
    fn no_cert_identity() {
        let mut s = subject();
        s.cert_hash.clear();
        let minter = TokenMinter::new("k", Secret::new("s"), Duration::from_secs(60));
        let t = minter.mint("key", &s).unwrap();
        assert_eq!(t.identity, "s42-nocert");
        assert!(!format!("{t:?}").contains(&t.jwt));
    }

    #[test]
    fn empty_secret_fails() {
        let minter = TokenMinter::new("k", Secret::default(), Duration::from_secs(60));
        assert!(minter.mint("key", &subject()).is_err());
    }
}
