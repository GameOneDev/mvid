//! Channel-follow enforcement: LiveKit room membership must match the user's
//! current Mumble channel.
//!
//! Two paths remove participants:
//! * Mumble side: a user moves or leaves ([`removals_for_user`]).
//! * LiveKit side: a `participant_joined` webhook is checked against the
//!   Mumble mirror ([`check_participant`]); this also catches cached tokens.
//! * A periodic sweep ([`sweep_rooms`]) lists the server's rooms in LiveKit and
//!   checks every participant, covering bridge restarts and lost webhooks.
//!
//! Removals are carried out by [`enforce_removal`], which re-checks the
//! participant against the current mirror before every attempt (a user may
//! have legitimately returned to the room meanwhile) and keeps the pair in the
//! tracker until LiveKit confirms the removal.

use std::sync::Arc;
use std::time::Instant;

use mvid_mumble::State;
use mvid_proto::identity::{
    parse_participant_identity, parse_room_name, participant_identity, room_name,
};
use tracing::{debug, error, info};

use crate::request::ChannelPolicy;
use crate::rooms::{
    REMOVAL_RETRY_DELAYS, Removal, RoomControl, RoomControlError, RoomTracker, execute_removal,
};
use crate::shared::Shared;

/// Outcome of checking a participant against the Mumble mirror.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The participant matches its Mumble user and channel.
    Allow,
    /// The participant must be removed.
    Remove(&'static str),
    /// Not an mvid room; leave it alone.
    Ignore,
    /// The Mumble mirror is not available (bridge reconnecting); check again
    /// after the next sync.
    Defer,
}

/// Checks whether `identity` may be in `room`.
///
/// `state` is the synced Mumble mirror, or `None` while disconnected.
pub fn check_participant(
    state: Option<&State>,
    server_key: &str,
    policy: &ChannelPolicy,
    room: &str,
    identity: &str,
) -> Verdict {
    let Some((key, channel_id)) = parse_room_name(room) else {
        return Verdict::Ignore;
    };
    if key != server_key {
        // Several bridges (one per Murmur) may share one LiveKit server, and
        // LiveKit sends every webhook to every configured URL: rooms with
        // another key belong to another bridge.
        return Verdict::Ignore;
    }
    let Some((session, hash)) = parse_participant_identity(identity) else {
        return Verdict::Remove("identity is not an mvid identity");
    };
    if policy.require_cert() && hash.is_empty() {
        return Verdict::Remove("a client certificate is required");
    }
    let Some(state) = state.filter(|s| s.synced) else {
        return Verdict::Defer;
    };
    if state.session == Some(session) {
        return Verdict::Remove("identity claims the bridge's own session");
    }
    let Some(user) = state.user(session) else {
        return Verdict::Remove("session is not connected to Mumble");
    };
    let user_hash = user.hash.as_deref().unwrap_or("");
    if !user_hash.eq_ignore_ascii_case(&hash) {
        return Verdict::Remove("certificate hash does not match the Mumble session");
    }
    if user.channel_id != channel_id {
        return Verdict::Remove("user is not in this room's Mumble channel");
    }
    if !policy.allows(state, channel_id) {
        return Verdict::Remove("channel is not allowed");
    }
    Verdict::Allow
}

/// After a Mumble user changed channel (`current_channel = Some`) or left
/// (`None`): the tracked rooms it must be removed from. The pairs are taken
/// out of the tracker.
///
/// `previous_channel`'s room is always included for a mover (even if no
/// token or webhook was seen, e.g. after a bridge restart), so a user who
/// joined with a token issued by an earlier bridge run is still removed.
pub fn removals_for_user(
    tracker: &mut RoomTracker,
    server_key: &str,
    session: u32,
    cert_hash: &str,
    current_channel: Option<u32>,
    previous_channel: Option<u32>,
) -> Vec<Removal> {
    let identity = participant_identity(session, cert_hash);
    let keep_room = current_channel.map(|c| room_name(server_key, c));
    let keep = keep_room.as_deref().map(|r| (identity.as_str(), r));
    let mut out: Vec<Removal> = tracker
        .take_session_except(session, keep)
        .into_iter()
        .map(|(identity, room)| Removal {
            room,
            identity,
            reason: if current_channel.is_some() {
                "user changed Mumble channel"
            } else {
                "user left Mumble"
            },
        })
        .collect();
    if let Some(prev) = previous_channel {
        let prev_room = room_name(server_key, prev);
        if Some(&prev_room) != keep_room.as_ref()
            && !out
                .iter()
                .any(|r| r.room == prev_room && r.identity == identity)
        {
            out.push(Removal {
                room: prev_room,
                identity,
                reason: "user changed Mumble channel",
            });
        }
    }
    out
}

/// Outcome of one [`attempt_removal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    /// LiveKit removed the participant (or it was already gone).
    Removed,
    /// The participant is allowed in the room now (e.g. the user came back to
    /// the channel); nothing was done.
    NotNeeded,
    /// The Mumble mirror is not available; the pair stays tracked and is
    /// reconciled after the next sync.
    Deferred,
    /// The RoomService call failed; worth retrying.
    Failed,
}

/// Re-checks `r` against the current Mumble mirror and, if the participant is
/// still not allowed, asks LiveKit to remove it.
///
/// The tracker keeps the pair (as joined) until the removal succeeds, so a
/// failed removal is found again by reconciliation and the room sweep.
pub async fn attempt_removal(shared: &Shared, rooms: &dyn RoomControl, r: &Removal) -> Attempt {
    let verdict = shared.with_state(|st| {
        check_participant(
            st,
            shared.server_key(),
            shared.policy(),
            &r.room,
            &r.identity,
        )
    });
    match verdict {
        Verdict::Allow | Verdict::Ignore => {
            debug!(room = %r.room, identity = %r.identity, reason = r.reason, "removal no longer needed");
            Attempt::NotNeeded
        }
        Verdict::Defer => {
            shared
                .tracker()
                .joined(&r.identity, &r.room, Instant::now());
            debug!(room = %r.room, identity = %r.identity, "Mumble not synced; removal deferred");
            Attempt::Deferred
        }
        Verdict::Remove(_) => match execute_removal(rooms, r).await {
            Ok(()) => {
                shared.tracker().left(&r.identity, &r.room);
                Attempt::Removed
            }
            Err(_) => Attempt::Failed,
        },
    }
}

/// Retries a removal whose first [`attempt_removal`] failed, after each of
/// [`REMOVAL_RETRY_DELAYS`]. Each retry re-checks the mirror first. If all
/// retries fail, the pair is kept tracked as joined so the next reconciliation
/// or sweep tries again. Returns the last outcome.
pub async fn retry_removal(shared: &Shared, rooms: &dyn RoomControl, r: &Removal) -> Attempt {
    for delay in REMOVAL_RETRY_DELAYS {
        tokio::time::sleep(delay).await;
        let outcome = attempt_removal(shared, rooms, r).await;
        if outcome != Attempt::Failed {
            return outcome;
        }
    }
    error!(room = %r.room, identity = %r.identity, "giving up removing participant for now; the room sweep will try again");
    shared
        .tracker()
        .joined(&r.identity, &r.room, Instant::now());
    Attempt::Failed
}

/// [`attempt_removal`], then [`retry_removal`] if it failed. Meant to run in
/// its own task.
pub async fn enforce_removal(
    shared: Arc<Shared>,
    rooms: Arc<dyn RoomControl>,
    r: Removal,
) -> Attempt {
    match attempt_removal(&shared, rooms.as_ref(), &r).await {
        Attempt::Failed => retry_removal(&shared, rooms.as_ref(), &r).await,
        other => other,
    }
}

/// Lists this server's rooms and their participants in LiveKit, brings the
/// tracker in line with that listing, and returns the participants that are
/// not allowed where they are. Returns no removals while Mumble is not synced
/// (the listed pairs are still tracked for the next reconciliation).
pub async fn sweep_rooms(
    shared: &Shared,
    rooms: &dyn RoomControl,
) -> Result<Vec<Removal>, RoomControlError> {
    let listed_at = Instant::now();
    let live = rooms.list_participants(shared.server_key()).await?;
    shared
        .tracker()
        .sync_listing(shared.server_key(), &live, listed_at);
    let removals: Vec<Removal> = shared.with_state(|st| {
        live.iter()
            .filter_map(|(room, identity)| {
                match check_participant(st, shared.server_key(), shared.policy(), room, identity) {
                    Verdict::Remove(reason) => Some(Removal {
                        room: room.clone(),
                        identity: identity.clone(),
                        reason,
                    }),
                    _ => None,
                }
            })
            .collect()
    });
    info!(
        participants = live.len(),
        removals = removals.len(),
        "swept LiveKit rooms"
    );
    Ok(removals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ChannelRef;
    use crate::request::tests::state_with;
    use std::time::Instant;

    const H: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn verdicts() {
        let st = state_with(&[(5, "Alice", 7, Some(H)), (6, "Bob", 0, None)]);
        let p = ChannelPolicy::default();
        let room7 = room_name("key", 7);
        let alice = participant_identity(5, H);
        assert_eq!(
            check_participant(Some(&st), "key", &p, &room7, &alice),
            Verdict::Allow
        );
        // Uppercase hash in identity still matches.
        assert_eq!(
            check_participant(
                Some(&st),
                "key",
                &p,
                &room7,
                &format!("s5-{}", H.to_uppercase())
            ),
            Verdict::Allow
        );
        // Wrong channel.
        assert!(matches!(
            check_participant(Some(&st), "key", &p, &room_name("key", 0), &alice),
            Verdict::Remove(_)
        ));
        // Wrong hash (reused session).
        assert!(matches!(
            check_participant(Some(&st), "key", &p, &room7, &participant_identity(5, "ff")),
            Verdict::Remove(_)
        ));
        // No-cert user: removed while certificates are required (the
        // default), allowed otherwise.
        let bob = participant_identity(6, "");
        let room0 = room_name("key", 0);
        assert!(matches!(
            check_participant(Some(&st), "key", &p, &room0, &bob),
            Verdict::Remove(_)
        ));
        let lax = ChannelPolicy::default().with_require_cert(false);
        assert_eq!(
            check_participant(Some(&st), "key", &lax, &room0, &bob),
            Verdict::Allow
        );
        // Another bridge's room (shared LiveKit server): left alone.
        assert_eq!(
            check_participant(Some(&st), "key", &p, &room_name("other", 7), &alice),
            Verdict::Ignore
        );
        // Unknown session, bridge's own session, junk identity.
        for (room, id) in [
            (room7.clone(), participant_identity(99, H)),
            (room_name("key", 0), participant_identity(1, "")),
            (room7.clone(), "egress-bot".to_string()),
        ] {
            assert!(
                matches!(
                    check_participant(Some(&st), "key", &p, &room, &id),
                    Verdict::Remove(_)
                ),
                "{room} {id}"
            );
            assert!(matches!(
                check_participant(Some(&st), "key", &lax, &room, &id),
                Verdict::Remove(_)
            ));
        }
        // Not our naming scheme at all.
        assert_eq!(
            check_participant(Some(&st), "key", &p, "lobby", &alice),
            Verdict::Ignore
        );
        // Not synced.
        assert_eq!(
            check_participant(None, "key", &p, &room7, &alice),
            Verdict::Defer
        );
        let mut unsynced = st.clone();
        unsynced.synced = false;
        assert_eq!(
            check_participant(Some(&unsynced), "key", &p, &room7, &alice),
            Verdict::Defer
        );
        // Disallowed channel.
        let only_root = ChannelPolicy::new(Some(vec![ChannelRef::Id(0)]));
        assert!(matches!(
            check_participant(Some(&st), "key", &only_root, &room7, &alice),
            Verdict::Remove(_)
        ));
    }

    #[test]
    fn removals_on_move_and_leave() {
        let t0 = Instant::now();
        let mut t = RoomTracker::new();
        let id = participant_identity(5, H);
        t.joined(&id, &room_name("key", 7), t0);
        t.token_issued(&id, &room_name("key", 9), t0);

        // Moved 7 -> 9: removed from 7, kept in 9.
        let r = removals_for_user(&mut t, "key", 5, H, Some(9), Some(7));
        assert_eq!(
            r.iter()
                .map(|r| (r.room.as_str(), r.identity.as_str()))
                .collect::<Vec<_>>(),
            vec![(room_name("key", 7).as_str(), id.as_str())]
        );
        assert!(t.contains(&id, &room_name("key", 9)));

        // Untracked previous room is still removed.
        let r = removals_for_user(&mut t, "key", 5, H, Some(0), Some(3));
        let rooms: Vec<&str> = r.iter().map(|r| r.room.as_str()).collect();
        assert_eq!(
            rooms,
            vec![room_name("key", 9).as_str(), room_name("key", 3).as_str()]
        );

        // Leaving removes everything.
        t.joined(&id, &room_name("key", 0), t0);
        let r = removals_for_user(&mut t, "key", 5, H, None, None);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].reason, "user left Mumble");
        assert!(t.is_empty());
    }

    fn shared_with(st: State) -> (Arc<Shared>, Arc<std::sync::RwLock<State>>) {
        let shared = Arc::new(Shared::new("key", ChannelPolicy::default()));
        let mirror = Arc::new(std::sync::RwLock::new(st));
        shared.set_mirror(Some(mirror.clone()));
        (shared, mirror)
    }

    fn failing(count: Option<usize>) -> Arc<RecordingRooms> {
        Arc::new(RecordingRooms::failing(
            RoomControlError::Other("503".into()),
            count,
        ))
    }

    use crate::rooms::RecordingRooms;

    /// Regression: a delayed retry must not kick a user who came back to the
    /// room meanwhile.
    #[tokio::test(start_paused = true)]
    async fn retries_recheck_the_mirror() {
        let (shared, mirror) = shared_with(state_with(&[(5, "Alice", 9, Some(H))]));
        let rooms = failing(None);
        let r = Removal {
            room: room_name("key", 7),
            identity: participant_identity(5, H),
            reason: "user changed Mumble channel",
        };
        let task = tokio::spawn(enforce_removal(shared.clone(), rooms.clone(), r));
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert_eq!(rooms.calls().len(), 2); // first attempt + 1 s retry
        // Alice moves back to channel 7 before the 5 s retry.
        mirror
            .write()
            .unwrap()
            .users
            .get_mut(&5)
            .unwrap()
            .channel_id = 7;
        assert_eq!(task.await.unwrap(), Attempt::NotNeeded);
        assert_eq!(rooms.calls().len(), 2);
    }

    /// Regression: a failed removal must leave the pair tracked so that
    /// reconciliation and the sweep try again.
    #[tokio::test(start_paused = true)]
    async fn failed_removal_stays_tracked_and_success_untracks() {
        let (shared, _) = shared_with(state_with(&[(5, "Alice", 9, Some(H))]));
        let id = participant_identity(5, H);
        let room7 = room_name("key", 7);
        shared.tracker().joined(&id, &room7, Instant::now());
        let r = Removal {
            room: room7.clone(),
            identity: id.clone(),
            reason: "test",
        };
        let rooms = failing(None);
        assert_eq!(
            enforce_removal(shared.clone(), rooms.clone(), r.clone()).await,
            Attempt::Failed
        );
        assert_eq!(rooms.calls().len(), 1 + REMOVAL_RETRY_DELAYS.len());
        assert!(
            shared
                .tracker()
                .joined_pairs()
                .contains(&(id.clone(), room7.clone()))
        );

        // Succeeds on the second attempt: untracked.
        let rooms = failing(Some(1));
        assert_eq!(
            enforce_removal(shared.clone(), rooms.clone(), r).await,
            Attempt::Removed
        );
        assert_eq!(rooms.calls().len(), 2);
        assert!(!shared.tracker().contains(&id, &room7));
    }

    #[tokio::test]
    async fn deferred_while_disconnected() {
        let shared = Shared::new("key", ChannelPolicy::default());
        let rooms = RecordingRooms::default();
        let r = Removal {
            room: room_name("key", 7),
            identity: participant_identity(5, H),
            reason: "test",
        };
        assert_eq!(
            attempt_removal(&shared, &rooms, &r).await,
            Attempt::Deferred
        );
        assert!(rooms.calls().is_empty());
        assert!(shared.tracker().contains(&r.identity, &r.room));
    }

    /// Regression: participants that joined before a bridge restart (or whose
    /// webhooks were lost) are found by listing the rooms.
    #[tokio::test]
    async fn sweep_finds_participants_unknown_to_the_tracker() {
        let (shared, _) = shared_with(state_with(&[(5, "Alice", 7, Some(H))]));
        let rooms = RecordingRooms::default();
        let alice = participant_identity(5, H);
        let bob = participant_identity(6, H); // left Mumble while we were down
        rooms.set_live(vec![
            (room_name("key", 7), alice.clone()),
            (room_name("key", 7), bob.clone()),
            (room_name("other", 7), participant_identity(9, H)),
        ]);
        let removals = sweep_rooms(&shared, &rooms).await.unwrap();
        assert_eq!(
            removals
                .iter()
                .map(|r| (r.room.as_str(), r.identity.as_str()))
                .collect::<Vec<_>>(),
            vec![(room_name("key", 7).as_str(), bob.as_str())]
        );
        assert!(shared.tracker().contains(&alice, &room_name("key", 7)));
        assert!(shared.tracker().contains(&bob, &room_name("key", 7)));
        for r in &removals {
            assert_eq!(attempt_removal(&shared, &rooms, r).await, Attempt::Removed);
        }
        assert!(!shared.tracker().contains(&bob, &room_name("key", 7)));
        assert!(sweep_rooms(&shared, &rooms).await.unwrap().is_empty());
    }
}
