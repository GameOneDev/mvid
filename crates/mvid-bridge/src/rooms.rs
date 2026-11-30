//! LiveKit room control and the bridge's view of who may be in which room.
//!
//! * [`RoomControl`] abstracts the RoomService calls the bridge needs, so
//!   it can be mocked in tests. [`LiveKitRooms`] is the real implementation.
//! * [`RoomTracker`] remembers which (identity, room) pairs may be live: from
//!   tokens we issued and from `participant_joined` / `participant_left`
//!   webhooks. It decides which rooms to kick a user from when they move.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use livekit_api::services::room::RoomClient;
use livekit_api::services::{ServerError, ServerErrorCode, ServiceError};

/// Result of a failed RoomService call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RoomControlError {
    /// The room or participant does not exist (already gone).
    #[error("not found")]
    NotFound,
    /// Anything else (network, auth, server error).
    #[error("{0}")]
    Other(String),
}

/// The LiveKit operations the bridge performs.
#[async_trait]
pub trait RoomControl: Send + Sync + 'static {
    /// Removes `identity` from `room`.
    async fn remove_participant(&self, room: &str, identity: &str) -> Result<(), RoomControlError>;

    /// Every participant of every mvid room of `server_key`
    /// (`mvid-<server_key>-ch<N>`), as (room, identity) pairs.
    async fn list_participants(
        &self,
        server_key: &str,
    ) -> Result<Vec<(String, String)>, RoomControlError>;
}

fn is_own_room(room: &str, server_key: &str) -> bool {
    mvid_proto::identity::parse_room_name(room).is_some_and(|(k, _)| k == server_key)
}

/// [`RoomControl`] backed by LiveKit's RoomService (Twirp over HTTP).
#[derive(Debug)]
pub struct LiveKitRooms {
    client: RoomClient,
}

impl LiveKitRooms {
    /// `api_url` is the http(s) base URL of the LiveKit server.
    pub fn new(api_url: &str, api_key: &str, api_secret: &str) -> Self {
        Self {
            client: RoomClient::with_api_key(api_url, api_key, api_secret)
                .with_failover(false)
                .with_request_timeout(Duration::from_secs(5)),
        }
    }
}

fn classify(e: ServiceError) -> RoomControlError {
    match &e {
        ServiceError::Twirp(ServerError::Twirp(code))
            if code.code == ServerErrorCode::NOT_FOUND =>
        {
            RoomControlError::NotFound
        }
        _ => RoomControlError::Other(e.to_string()),
    }
}

#[async_trait]
impl RoomControl for LiveKitRooms {
    async fn remove_participant(&self, room: &str, identity: &str) -> Result<(), RoomControlError> {
        self.client
            .remove_participant(room, identity)
            .await
            .map_err(classify)
    }

    async fn list_participants(
        &self,
        server_key: &str,
    ) -> Result<Vec<(String, String)>, RoomControlError> {
        let all = self.client.list_rooms(Vec::new()).await.map_err(classify)?;
        let mut out = Vec::new();
        for room in all.into_iter().filter(|r| is_own_room(&r.name, server_key)) {
            match self.client.list_participants(&room.name).await {
                Ok(ps) => out.extend(ps.into_iter().map(|p| (room.name.clone(), p.identity))),
                // Closed between the two calls.
                Err(e) if classify_is_not_found(&e) => {}
                Err(e) => return Err(classify(e)),
            }
        }
        Ok(out)
    }
}

fn classify_is_not_found(e: &ServiceError) -> bool {
    matches!(e, ServiceError::Twirp(ServerError::Twirp(code)) if code.code == ServerErrorCode::NOT_FOUND)
}

/// One participant to remove from one room.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Removal {
    /// LiveKit room name.
    pub room: String,
    /// Participant identity.
    pub identity: String,
    /// Why (for logs).
    pub reason: &'static str,
}

/// Performs a removal, treating "not found" as success. Never panics; errors
/// are logged and returned.
pub async fn execute_removal(rooms: &dyn RoomControl, r: &Removal) -> Result<(), RoomControlError> {
    match rooms.remove_participant(&r.room, &r.identity).await {
        Ok(()) => {
            tracing::info!(room = %r.room, identity = %r.identity, reason = r.reason, "removed participant from LiveKit room");
            Ok(())
        }
        Err(RoomControlError::NotFound) => {
            tracing::debug!(room = %r.room, identity = %r.identity, reason = r.reason, "participant not in room (nothing to remove)");
            Ok(())
        }
        Err(e) => {
            tracing::warn!(room = %r.room, identity = %r.identity, reason = r.reason, error = %e, "failed to remove participant");
            Err(e)
        }
    }
}

/// Delays between removal retries after transient failures (see
/// [`crate::enforce::retry_removal`]).
pub const REMOVAL_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(20),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Presence {
    /// Seen in a `participant_joined` webhook (vs. only issued a token).
    joined: bool,
    updated: Instant,
}

/// (identity, room) pairs that may be live in LiveKit.
#[derive(Debug, Default)]
pub struct RoomTracker {
    entries: HashMap<String, HashMap<String, Presence>>,
}

impl RoomTracker {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// We issued a token for `identity` in `room`.
    pub fn token_issued(&mut self, identity: &str, room: &str, now: Instant) {
        let rooms = self.entries.entry(identity.to_string()).or_default();
        rooms
            .entry(room.to_string())
            .and_modify(|p| p.updated = now)
            .or_insert(Presence {
                joined: false,
                updated: now,
            });
    }

    /// Webhook: `identity` joined `room`.
    pub fn joined(&mut self, identity: &str, room: &str, now: Instant) {
        self.entries
            .entry(identity.to_string())
            .or_default()
            .insert(
                room.to_string(),
                Presence {
                    joined: true,
                    updated: now,
                },
            );
    }

    /// Webhook: `identity` left `room` (or we removed it).
    pub fn left(&mut self, identity: &str, room: &str) {
        if let Some(rooms) = self.entries.get_mut(identity) {
            rooms.remove(room);
            if rooms.is_empty() {
                self.entries.remove(identity);
            }
        }
    }

    /// Webhook: `room` was closed.
    pub fn room_finished(&mut self, room: &str) {
        self.entries.retain(|_, rooms| {
            rooms.remove(room);
            !rooms.is_empty()
        });
    }

    /// Removes and returns every tracked pair belonging to Mumble `session`
    /// except `keep` (the user's current identity and room, if any).
    ///
    /// Pairs with the same session but a different certificate hash belong to
    /// an earlier user of a reused session id and are always returned.
    pub fn take_session_except(
        &mut self,
        session: u32,
        keep: Option<(&str, &str)>,
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        self.entries.retain(|identity, rooms| {
            let owned = mvid_proto::identity::parse_participant_identity(identity)
                .is_some_and(|(s, _)| s == session);
            if !owned {
                return true;
            }
            rooms.retain(|room, _| {
                let kept = keep.is_some_and(|(ki, kr)| ki == identity && kr == room);
                if !kept {
                    out.push((identity.clone(), room.clone()));
                }
                kept
            });
            !rooms.is_empty()
        });
        out.sort();
        out
    }

    /// All pairs seen joined (for reconciliation after a Mumble reconnect).
    pub fn joined_pairs(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self
            .entries
            .iter()
            .flat_map(|(i, rooms)| {
                rooms
                    .iter()
                    .filter(|(_, p)| p.joined)
                    .map(move |(r, _)| (i.clone(), r.clone()))
            })
            .collect();
        v.sort();
        v
    }

    /// Applies a RoomService listing of `server_key`'s rooms taken at
    /// `listed_at`: listed pairs are tracked as joined; joined pairs in those
    /// rooms that are not listed and were not updated since `listed_at` are
    /// dropped (their `participant_left` webhook was lost). Token-only
    /// entries and other keys' rooms are left alone.
    pub fn sync_listing(
        &mut self,
        server_key: &str,
        live: &[(String, String)],
        listed_at: Instant,
    ) {
        let listed: HashSet<(&str, &str)> =
            live.iter().map(|(r, i)| (r.as_str(), i.as_str())).collect();
        self.entries.retain(|identity, rooms| {
            rooms.retain(|room, p| {
                !(p.joined
                    && p.updated < listed_at
                    && is_own_room(room, server_key)
                    && !listed.contains(&(room.as_str(), identity.as_str())))
            });
            !rooms.is_empty()
        });
        for (room, identity) in live {
            let p = self
                .entries
                .entry(identity.clone())
                .or_default()
                .entry(room.clone())
                .or_insert(Presence {
                    joined: true,
                    updated: listed_at,
                });
            p.joined = true;
        }
    }

    /// Whether the pair is tracked.
    pub fn contains(&self, identity: &str, room: &str) -> bool {
        self.entries
            .get(identity)
            .is_some_and(|r| r.contains_key(room))
    }

    /// Forgets token-only entries older than `max_age` (the token expired
    /// without being used, so it can no longer join).
    pub fn prune(&mut self, now: Instant, max_age: Duration) {
        self.entries.retain(|_, rooms| {
            rooms.retain(|_, p| p.joined || now.saturating_duration_since(p.updated) < max_age);
            !rooms.is_empty()
        });
    }

    /// Number of distinct rooms with at least one tracked participant.
    pub fn room_count(&self) -> usize {
        self.entries
            .values()
            .flat_map(|r| r.keys())
            .collect::<HashSet<_>>()
            .len()
    }

    /// Number of tracked (identity, room) pairs.
    pub fn len(&self) -> usize {
        self.entries.values().map(HashMap::len).sum()
    }

    /// True if nothing is tracked.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A [`RoomControl`] that records calls; for tests (also used by this crate's
/// integration tests).
#[derive(Debug, Default)]
pub struct RecordingRooms {
    calls: std::sync::Mutex<Vec<(String, String)>>,
    live: std::sync::Mutex<Vec<(String, String)>>,
    /// If set, removals fail with this error.
    pub fail_with: Option<RoomControlError>,
    /// With `fail_with`: only the first this-many removals fail (all of them
    /// if `None`).
    pub fail_count: Option<usize>,
}

impl RecordingRooms {
    /// Removals fail with `err`: the first `count` of them, or all if `None`.
    pub fn failing(err: RoomControlError, count: Option<usize>) -> Self {
        Self {
            fail_with: Some(err),
            fail_count: count,
            ..Default::default()
        }
    }

    /// Removal calls made so far, as (room, identity).
    pub fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Sets what [`RoomControl::list_participants`] reports, as
    /// (room, identity) pairs (successful removals take pairs out).
    pub fn set_live(&self, live: Vec<(String, String)>) {
        *self.live.lock().unwrap_or_else(|e| e.into_inner()) = live;
    }
}

#[async_trait]
impl RoomControl for RecordingRooms {
    async fn remove_participant(&self, room: &str, identity: &str) -> Result<(), RoomControlError> {
        let n = {
            let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
            calls.push((room.to_string(), identity.to_string()));
            calls.len()
        };
        match &self.fail_with {
            Some(e) if self.fail_count.is_none_or(|c| n <= c) => Err(e.clone()),
            _ => {
                self.live
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|(r, i)| !(r == room && i == identity));
                Ok(())
            }
        }
    }

    async fn list_participants(
        &self,
        server_key: &str,
    ) -> Result<Vec<(String, String)>, RoomControlError> {
        Ok(self
            .live
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(r, _)| is_own_room(r, server_key))
            .cloned()
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_session_moves() {
        let t0 = Instant::now();
        let mut t = RoomTracker::new();
        t.token_issued("s5-aa", "mvid-k-ch1", t0);
        t.joined("s5-aa", "mvid-k-ch1", t0);
        t.token_issued("s5-aa", "mvid-k-ch2", t0);
        t.joined("s5-bb", "mvid-k-ch2", t0); // older user of session 5
        t.joined("s55-aa", "mvid-k-ch1", t0); // different session, same prefix digit
        assert_eq!(t.room_count(), 2);
        assert_eq!(t.len(), 4);

        let taken = t.take_session_except(5, Some(("s5-aa", "mvid-k-ch2")));
        assert_eq!(
            taken,
            vec![
                ("s5-aa".to_string(), "mvid-k-ch1".to_string()),
                ("s5-bb".to_string(), "mvid-k-ch2".to_string()),
            ]
        );
        assert!(t.contains("s5-aa", "mvid-k-ch2"));
        assert!(t.contains("s55-aa", "mvid-k-ch1"));
        assert_eq!(
            t.take_session_except(5, None),
            vec![("s5-aa".into(), "mvid-k-ch2".into())]
        );
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn tracker_prune_and_left() {
        let t0 = Instant::now();
        let mut t = RoomTracker::new();
        t.token_issued("s1-a", "r1", t0);
        t.joined("s2-a", "r1", t0);
        t.prune(t0 + Duration::from_secs(600), Duration::from_secs(300));
        assert!(!t.contains("s1-a", "r1"));
        assert!(t.contains("s2-a", "r1"));
        assert_eq!(t.joined_pairs(), vec![("s2-a".into(), "r1".into())]);
        t.left("s2-a", "r1");
        assert!(t.is_empty());
        t.joined("s3-a", "r2", t0);
        t.joined("s4-a", "r2", t0);
        t.room_finished("r2");
        assert!(t.is_empty());
    }

    #[test]
    fn token_issue_does_not_downgrade_joined() {
        let t0 = Instant::now();
        let mut t = RoomTracker::new();
        t.joined("s1-a", "r1", t0);
        t.token_issued("s1-a", "r1", t0);
        assert_eq!(t.joined_pairs().len(), 1);
    }

    #[tokio::test]
    async fn not_found_is_success() {
        let rooms = RecordingRooms {
            fail_with: Some(RoomControlError::NotFound),
            ..Default::default()
        };
        let r = Removal {
            room: "r".into(),
            identity: "i".into(),
            reason: "test",
        };
        assert!(execute_removal(&rooms, &r).await.is_ok());
        let rooms = RecordingRooms {
            fail_with: Some(RoomControlError::Other("boom".into())),
            ..Default::default()
        };
        assert!(execute_removal(&rooms, &r).await.is_err());
        assert_eq!(rooms.calls(), vec![("r".into(), "i".into())]);
    }

    #[test]
    fn sync_listing_tracks_live_and_drops_lost() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(10);
        let mut t = RoomTracker::new();
        t.joined("s1-a", "mvid-k-ch1", t0); // left; webhook lost
        t.joined("s2-a", "mvid-k-ch1", t1 + Duration::from_secs(1)); // joined after listing
        t.joined("s3-a", "mvid-other-ch1", t0); // another bridge's room
        t.token_issued("s4-a", "mvid-k-ch2", t0); // token only
        let live = vec![("mvid-k-ch2".to_string(), "s9-a".to_string())];
        t.sync_listing("k", &live, t1);
        assert!(!t.contains("s1-a", "mvid-k-ch1"));
        assert!(t.contains("s2-a", "mvid-k-ch1"));
        assert!(t.contains("s3-a", "mvid-other-ch1"));
        assert!(t.contains("s4-a", "mvid-k-ch2"));
        assert!(
            t.joined_pairs()
                .contains(&("s9-a".into(), "mvid-k-ch2".into()))
        );
    }
}
