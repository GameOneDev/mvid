//! A mirror of the server state (users and channels) built from `UserState`,
//! `UserRemove`, `ChannelState` and `ChannelRemove` messages.
//!
//! Mumble state messages are partial updates: every field is optional and only
//! present fields change. The `apply_*` methods implement exactly that, and
//! return what changed so callers can emit events.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::description::blob_hash;
use crate::proto;

/// A connected user as seen by us.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct User {
    /// Session id (unique per connection, reused after disconnect).
    pub session: u32,
    /// Display name.
    pub name: String,
    /// Channel the user is in.
    pub channel_id: u32,
    /// Registered user id, if registered.
    pub user_id: Option<u32>,
    /// Lowercase hex SHA-1 of the user's certificate, if they presented one.
    pub hash: Option<String>,
    /// Server-muted.
    pub mute: bool,
    /// Server-deafened.
    pub deaf: bool,
    /// Suppressed by the server (e.g. no speak permission).
    pub suppress: bool,
    /// Self-muted.
    pub self_mute: bool,
    /// Self-deafened.
    pub self_deaf: bool,
    /// Priority speaker.
    pub priority_speaker: bool,
    /// Currently recording.
    pub recording: bool,
    /// Comment text if received inline or via `RequestBlob`.
    pub comment: Option<String>,
    /// SHA-1 of the comment, if the server only sent the hash.
    pub comment_hash: Option<Vec<u8>>,
    /// Channels the user listens to (channel listeners).
    pub listening_channels: BTreeSet<u32>,
}

/// A channel as seen by us.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Channel {
    /// Channel id (root is 0).
    pub id: u32,
    /// Parent channel; `None` for the root.
    pub parent: Option<u32>,
    /// Channel name.
    pub name: String,
    /// Description, when sent inline (< 128 UTF-16 units) or fetched via
    /// `RequestBlob`. `None` if unknown or empty.
    pub description: Option<String>,
    /// SHA-1 of the description as sent by the server (or computed by us from
    /// an inline description). `None` if there is no description.
    pub description_hash: Option<Vec<u8>>,
    /// Temporary channel.
    pub temporary: bool,
    /// Sort position.
    pub position: i32,
    /// Max users (0 = server default).
    pub max_users: u32,
    /// Linked channels. Links are symmetric (as in Mumble's `Channel::link`):
    /// the mirror keeps both sides in sync even though Murmur announces an
    /// incremental link change on one channel only.
    pub links: BTreeSet<u32>,
}

impl Channel {
    /// True if the server announced a description that we do not have yet
    /// (only its hash), so a `RequestBlob` is needed.
    pub fn description_pending(&self) -> bool {
        self.description.is_none() && self.description_hash.is_some()
    }
}

/// Result of applying a `UserState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserChange {
    /// The user after the update.
    pub user: User,
    /// The user's previous channel, if this update moved an existing user.
    pub previous_channel: Option<u32>,
    /// True if this is the first time we see this session.
    pub is_new: bool,
}

/// Result of applying a `ChannelState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelChange {
    /// The channel after the update.
    pub channel: Channel,
    /// True if this is the first time we see this channel id.
    pub is_new: bool,
    /// True if this update changed the description text or hash.
    pub description_changed: bool,
}

/// Server-wide settings from `ServerConfig` / `ServerSync`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServerSettings {
    /// Max bandwidth per user in bits/s.
    pub max_bandwidth: Option<u32>,
    /// Whether HTML is allowed in text messages.
    pub allow_html: Option<bool>,
    /// Max text message length.
    pub message_length: Option<u32>,
    /// Max image message length.
    pub image_message_length: Option<u32>,
    /// Max users on the server.
    pub max_users: Option<u32>,
    /// Whether recording is allowed.
    pub recording_allowed: Option<bool>,
}

/// Mirror of the server state for one connection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// Our own session id, known after `ServerSync`.
    pub session: Option<u32>,
    /// True once `ServerSync` was received (initial state complete).
    pub synced: bool,
    /// Welcome text from `ServerSync` / `ServerConfig`.
    pub welcome_text: Option<String>,
    /// Our permissions in the root channel (from `ServerSync`).
    pub root_permissions: Option<u64>,
    /// Server settings.
    pub server: ServerSettings,
    /// Server version as `(major, minor, patch)` from its `Version` message.
    pub server_version: Option<(u16, u16, u16)>,
    /// Server release string.
    pub server_release: Option<String>,
    /// Last measured TCP ping round-trip time in milliseconds.
    pub last_rtt_ms: Option<f64>,
    /// Users by session.
    pub users: HashMap<u32, User>,
    /// Channels by id.
    pub channels: BTreeMap<u32, Channel>,
}

impl State {
    /// Our own user entry, if known.
    pub fn own_user(&self) -> Option<&User> {
        self.session.and_then(|s| self.users.get(&s))
    }

    /// The channel we are in, if known.
    pub fn own_channel(&self) -> Option<u32> {
        self.own_user().map(|u| u.channel_id)
    }

    /// A user by session.
    pub fn user(&self, session: u32) -> Option<&User> {
        self.users.get(&session)
    }

    /// A channel by id.
    pub fn channel(&self, id: u32) -> Option<&Channel> {
        self.channels.get(&id)
    }

    /// The root channel (id 0).
    pub fn root_channel(&self) -> Option<&Channel> {
        self.channels.get(&0)
    }

    /// Users currently in `channel_id`, sorted by session.
    pub fn users_in_channel(&self, channel_id: u32) -> Vec<&User> {
        let mut v: Vec<&User> = self
            .users
            .values()
            .filter(|u| u.channel_id == channel_id)
            .collect();
        v.sort_by_key(|u| u.session);
        v
    }

    /// Finds a user by exact name.
    pub fn user_by_name(&self, name: &str) -> Option<&User> {
        self.users.values().find(|u| u.name == name)
    }

    /// Applies a (partial) `UserState`. Returns `None` if the message carries no
    /// session and we don't know our own session yet (nothing to update).
    ///
    /// A `UserState` without `session` refers to ourselves (this is what clients
    /// send; servers always include it).
    pub fn apply_user_state(&mut self, us: &proto::UserState) -> Option<UserChange> {
        let session = us.session.or(self.session)?;
        let is_new = !self.users.contains_key(&session);
        let user = self.users.entry(session).or_insert_with(|| User {
            session,
            ..Default::default()
        });
        let old_channel = user.channel_id;

        if let Some(v) = &us.name {
            user.name.clone_from(v);
        }
        if let Some(v) = us.user_id {
            // Murmur sends user_id = u32::MAX (-1 as uint) when unregistering.
            user.user_id = (v != u32::MAX).then_some(v);
        }
        if let Some(v) = us.channel_id {
            user.channel_id = v;
        }
        if let Some(v) = us.mute {
            user.mute = v;
        }
        if let Some(v) = us.deaf {
            user.deaf = v;
        }
        if let Some(v) = us.suppress {
            user.suppress = v;
        }
        if let Some(v) = us.self_mute {
            user.self_mute = v;
        }
        if let Some(v) = us.self_deaf {
            user.self_deaf = v;
        }
        if let Some(v) = us.priority_speaker {
            user.priority_speaker = v;
        }
        if let Some(v) = us.recording {
            user.recording = v;
        }
        if let Some(v) = &us.hash {
            user.hash = (!v.is_empty()).then(|| v.to_ascii_lowercase());
        }
        apply_blob(
            &mut user.comment,
            &mut user.comment_hash,
            us.comment.as_deref(),
            us.comment_hash.as_deref(),
        );
        for c in &us.listening_channel_add {
            user.listening_channels.insert(*c);
        }
        for c in &us.listening_channel_remove {
            user.listening_channels.remove(c);
        }

        let previous_channel =
            (!is_new && us.channel_id.is_some() && old_channel != user.channel_id)
                .then_some(old_channel);
        Some(UserChange {
            user: user.clone(),
            previous_channel,
            is_new,
        })
    }

    /// Removes a user. Returns the last known state, if any.
    pub fn apply_user_remove(&mut self, session: u32) -> Option<User> {
        self.users.remove(&session)
    }

    /// Applies a (partial) `ChannelState`. Returns `None` if it has no
    /// `channel_id`.
    pub fn apply_channel_state(&mut self, cs: &proto::ChannelState) -> Option<ChannelChange> {
        let id = cs.channel_id?;
        let is_new = !self.channels.contains_key(&id);
        let ch = self.channels.entry(id).or_insert_with(|| Channel {
            id,
            ..Default::default()
        });
        let old_desc = (ch.description.clone(), ch.description_hash.clone());

        if let Some(v) = cs.parent {
            // The root has no parent; ignore a self-parent defensively.
            ch.parent = (v != id).then_some(v);
        }
        if let Some(v) = &cs.name {
            ch.name.clone_from(v);
        }
        if let Some(v) = cs.temporary {
            ch.temporary = v;
        }
        if let Some(v) = cs.position {
            ch.position = v;
        }
        if let Some(v) = cs.max_users {
            ch.max_users = v;
        }
        // `links` is the full list when present; otherwise apply deltas. An
        // empty repeated field is indistinguishable from "absent" on the wire,
        // so a full list is only applied when non-empty.
        let links_changed =
            !cs.links.is_empty() || !cs.links_add.is_empty() || !cs.links_remove.is_empty();
        if !cs.links.is_empty() {
            ch.links = cs.links.iter().copied().collect();
        }
        for l in &cs.links_add {
            ch.links.insert(*l);
        }
        for l in &cs.links_remove {
            ch.links.remove(l);
        }
        ch.links.remove(&id);
        apply_blob(
            &mut ch.description,
            &mut ch.description_hash,
            cs.description.as_deref(),
            cs.description_hash.as_deref(),
        );
        let description_changed = old_desc != (ch.description.clone(), ch.description_hash.clone());

        if is_new && !links_changed {
            // Channels that already listed this (then unknown) id as linked.
            let back: Vec<u32> = self
                .channels
                .values()
                .filter(|c| c.id != id && c.links.contains(&id))
                .map(|c| c.id)
                .collect();
            if let Some(ch) = self.channels.get_mut(&id) {
                ch.links.extend(back);
            }
        }
        if links_changed || is_new {
            self.mirror_links(id);
        }
        let channel = self.channels.get(&id)?.clone();
        Some(ChannelChange {
            channel,
            is_new,
            description_changed,
        })
    }

    /// Makes every other channel's link to `id` match `id`'s own link set
    /// (Mumble links are symmetric).
    fn mirror_links(&mut self, id: u32) {
        let Some(links) = self.channels.get(&id).map(|c| c.links.clone()) else {
            return;
        };
        for (peer, c) in self.channels.iter_mut().filter(|(peer, _)| **peer != id) {
            if links.contains(peer) {
                c.links.insert(id);
            } else {
                c.links.remove(&id);
            }
        }
    }

    /// Removes a channel (and every link to it). Returns the last known
    /// state, if any.
    pub fn apply_channel_remove(&mut self, id: u32) -> Option<Channel> {
        let removed = self.channels.remove(&id);
        for c in self.channels.values_mut() {
            c.links.remove(&id);
        }
        removed
    }

    /// Applies `ServerSync`: sets our session and marks the state synced.
    pub fn apply_server_sync(&mut self, ss: &proto::ServerSync) {
        if let Some(s) = ss.session {
            self.session = Some(s);
        }
        if let Some(t) = &ss.welcome_text {
            self.welcome_text = Some(t.clone());
        }
        if let Some(b) = ss.max_bandwidth {
            self.server.max_bandwidth = Some(b);
        }
        if let Some(p) = ss.permissions {
            self.root_permissions = Some(p);
        }
        self.synced = true;
    }

    /// Applies `ServerConfig` (partial).
    pub fn apply_server_config(&mut self, sc: &proto::ServerConfig) {
        let s = &mut self.server;
        if sc.max_bandwidth.is_some() {
            s.max_bandwidth = sc.max_bandwidth;
        }
        if sc.allow_html.is_some() {
            s.allow_html = sc.allow_html;
        }
        if sc.message_length.is_some() {
            s.message_length = sc.message_length;
        }
        if sc.image_message_length.is_some() {
            s.image_message_length = sc.image_message_length;
        }
        if sc.max_users.is_some() {
            s.max_users = sc.max_users;
        }
        if sc.recording_allowed.is_some() {
            s.recording_allowed = sc.recording_allowed;
        }
        if let Some(t) = &sc.welcome_text {
            self.welcome_text = Some(t.clone());
        }
    }
}

/// Mumble "blob" semantics shared by channel descriptions and user comments:
/// * text present → store it (empty text clears both text and hash);
///   the hash becomes SHA-1 of the text;
/// * only hash present → if it differs from what we have, our cached text is
///   stale and is dropped (fetch it with `RequestBlob`).
fn apply_blob(
    text: &mut Option<String>,
    hash: &mut Option<Vec<u8>>,
    new_text: Option<&str>,
    new_hash: Option<&[u8]>,
) {
    match (new_text, new_hash) {
        (Some(""), _) | (None, Some([])) => {
            *text = None;
            *hash = None;
        }
        (Some(t), _) => {
            *text = Some(t.to_owned());
            *hash = Some(blob_hash(t).to_vec());
        }
        (None, Some(h)) => {
            if hash.as_deref() != Some(h) {
                *text = None;
                *hash = Some(h.to_vec());
            }
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn us(session: u32) -> proto::UserState {
        proto::UserState {
            session: Some(session),
            ..Default::default()
        }
    }

    #[test]
    fn user_partial_updates() {
        let mut s = State::default();
        let c = s
            .apply_user_state(&proto::UserState {
                name: Some("alice".into()),
                channel_id: Some(0),
                hash: Some("ABCDEF".into()),
                self_mute: Some(true),
                ..us(5)
            })
            .unwrap();
        assert!(c.is_new);
        assert_eq!(c.previous_channel, None);
        assert_eq!(c.user.hash.as_deref(), Some("abcdef"));

        // Only self_deaf changes; everything else must be preserved.
        let c = s
            .apply_user_state(&proto::UserState {
                self_deaf: Some(true),
                ..us(5)
            })
            .unwrap();
        assert!(!c.is_new);
        assert_eq!(c.previous_channel, None);
        assert_eq!(c.user.name, "alice");
        assert!(c.user.self_mute);
        assert!(c.user.self_deaf);
        assert_eq!(c.user.channel_id, 0);

        // Move.
        let c = s
            .apply_user_state(&proto::UserState {
                channel_id: Some(3),
                ..us(5)
            })
            .unwrap();
        assert_eq!(c.previous_channel, Some(0));
        assert_eq!(s.user(5).unwrap().channel_id, 3);
        // Same channel again: not a move.
        let c = s
            .apply_user_state(&proto::UserState {
                channel_id: Some(3),
                ..us(5)
            })
            .unwrap();
        assert_eq!(c.previous_channel, None);

        // Explicit false overwrites.
        s.apply_user_state(&proto::UserState {
            self_mute: Some(false),
            ..us(5)
        });
        assert!(!s.user(5).unwrap().self_mute);

        // Registration and unregistration.
        s.apply_user_state(&proto::UserState {
            user_id: Some(12),
            ..us(5)
        });
        assert_eq!(s.user(5).unwrap().user_id, Some(12));
        s.apply_user_state(&proto::UserState {
            user_id: Some(u32::MAX),
            ..us(5)
        });
        assert_eq!(s.user(5).unwrap().user_id, None);

        assert_eq!(s.apply_user_remove(5).unwrap().name, "alice");
        assert!(s.user(5).is_none());
        assert!(s.apply_user_remove(5).is_none());
    }

    #[test]
    fn user_state_without_session_targets_self() {
        let mut s = State::default();
        assert!(
            s.apply_user_state(&proto::UserState {
                self_mute: Some(true),
                ..Default::default()
            })
            .is_none()
        );
        s.apply_server_sync(&proto::ServerSync {
            session: Some(9),
            ..Default::default()
        });
        let c = s
            .apply_user_state(&proto::UserState {
                self_mute: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(c.user.session, 9);
        assert!(s.synced);
        assert_eq!(s.own_user().unwrap().session, 9);
    }

    #[test]
    fn listening_channels() {
        let mut s = State::default();
        s.apply_user_state(&proto::UserState {
            listening_channel_add: vec![1, 2],
            ..us(1)
        });
        s.apply_user_state(&proto::UserState {
            listening_channel_remove: vec![1],
            ..us(1)
        });
        assert_eq!(s.user(1).unwrap().listening_channels, BTreeSet::from([2]));
    }

    #[test]
    fn channel_partial_updates_and_description() {
        let mut s = State::default();
        let c = s
            .apply_channel_state(&proto::ChannelState {
                channel_id: Some(0),
                name: Some("Root".into()),
                description: Some("mvid:v1;h=ab".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(c.is_new);
        assert!(c.description_changed);
        assert_eq!(c.channel.parent, None);
        assert_eq!(
            c.channel.description_hash.as_deref(),
            Some(&blob_hash("mvid:v1;h=ab")[..])
        );

        // Rename only; description untouched.
        let c = s
            .apply_channel_state(&proto::ChannelState {
                channel_id: Some(0),
                name: Some("R".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!c.is_new);
        assert!(!c.description_changed);
        assert_eq!(c.channel.description.as_deref(), Some("mvid:v1;h=ab"));

        // Same hash as our cached text: keep text.
        let h = blob_hash("mvid:v1;h=ab").to_vec();
        let c = s
            .apply_channel_state(&proto::ChannelState {
                channel_id: Some(0),
                description_hash: Some(h),
                ..Default::default()
            })
            .unwrap();
        assert!(!c.description_changed);
        assert_eq!(c.channel.description.as_deref(), Some("mvid:v1;h=ab"));

        // Different hash only: text is stale, blob pending.
        let c = s
            .apply_channel_state(&proto::ChannelState {
                channel_id: Some(0),
                description_hash: Some(vec![1; 20]),
                ..Default::default()
            })
            .unwrap();
        assert!(c.description_changed);
        assert!(c.channel.description_pending());

        // Cleared.
        let c = s
            .apply_channel_state(&proto::ChannelState {
                channel_id: Some(0),
                description: Some(String::new()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(c.channel.description, None);
        assert_eq!(c.channel.description_hash, None);

        // Child channel + links.
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(4),
            parent: Some(0),
            name: Some("Games".into()),
            links: vec![0],
            ..Default::default()
        });
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(4),
            links_add: vec![7],
            links_remove: vec![0],
            ..Default::default()
        });
        let ch = s.channel(4).unwrap();
        assert_eq!(ch.parent, Some(0));
        assert_eq!(ch.links, BTreeSet::from([7]));
        assert_eq!(ch.name, "Games");

        assert!(
            s.apply_channel_state(&proto::ChannelState::default())
                .is_none()
        );
        assert_eq!(s.apply_channel_remove(4).unwrap().name, "Games");
    }

    #[test]
    fn channel_links_are_symmetric() {
        let mut s = State::default();
        for id in 0..4 {
            s.apply_channel_state(&proto::ChannelState {
                channel_id: Some(id),
                parent: Some(0),
                ..Default::default()
            });
        }
        let links = |s: &State, id: u32| s.channel(id).unwrap().links.clone();

        // Murmur announces an incremental link on one side only.
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(1),
            links_add: vec![2, 3],
            ..Default::default()
        });
        assert_eq!(links(&s, 1), BTreeSet::from([2, 3]));
        assert_eq!(links(&s, 2), BTreeSet::from([1]));
        assert_eq!(links(&s, 3), BTreeSet::from([1]));

        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(3),
            links_remove: vec![1],
            ..Default::default()
        });
        assert_eq!(links(&s, 1), BTreeSet::from([2]));
        assert!(links(&s, 3).is_empty());

        // A full list replaces the old links on both sides.
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(1),
            links: vec![3],
            ..Default::default()
        });
        assert_eq!(links(&s, 1), BTreeSet::from([3]));
        assert!(links(&s, 2).is_empty());
        assert_eq!(links(&s, 3), BTreeSet::from([1]));

        // Initial-sync style: both sides listed.
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(3),
            links: vec![1],
            ..Default::default()
        });
        assert_eq!(links(&s, 1), BTreeSet::from([3]));

        // Unrelated updates leave links alone; a self-link is ignored.
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(1),
            name: Some("x".into()),
            ..Default::default()
        });
        assert_eq!(links(&s, 1), BTreeSet::from([3]));
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(2),
            links_add: vec![2],
            ..Default::default()
        });
        assert!(links(&s, 2).is_empty());

        // A link to a channel that appears later is mirrored when it does.
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(2),
            links_add: vec![9],
            ..Default::default()
        });
        s.apply_channel_state(&proto::ChannelState {
            channel_id: Some(9),
            parent: Some(0),
            ..Default::default()
        });
        assert_eq!(links(&s, 9), BTreeSet::from([2]));

        // Removing a channel prunes links to it.
        s.apply_channel_remove(3);
        assert!(links(&s, 1).is_empty());
        s.apply_channel_remove(9);
        assert!(links(&s, 2).is_empty());
    }

    #[test]
    fn server_config_partial() {
        let mut s = State::default();
        s.apply_server_config(&proto::ServerConfig {
            allow_html: Some(true),
            message_length: Some(5000),
            ..Default::default()
        });
        s.apply_server_config(&proto::ServerConfig {
            max_users: Some(10),
            ..Default::default()
        });
        assert_eq!(s.server.allow_html, Some(true));
        assert_eq!(s.server.message_length, Some(5000));
        assert_eq!(s.server.max_users, Some(10));
    }
}
