//! Murmur ACL permission bits (`ChanACL::Perm`) and the set this server grants.

/// Edit ACLs / channel properties.
pub const WRITE: u64 = 0x1;
/// See the channel.
pub const TRAVERSE: u64 = 0x2;
/// Join the channel.
pub const ENTER: u64 = 0x4;
/// Talk.
pub const SPEAK: u64 = 0x8;
/// Mute/deafen others.
pub const MUTE_DEAFEN: u64 = 0x10;
/// Move others.
pub const MOVE: u64 = 0x20;
/// Create channels.
pub const MAKE_CHANNEL: u64 = 0x40;
/// Link channels.
pub const LINK_CHANNEL: u64 = 0x80;
/// Whisper / shout.
pub const WHISPER: u64 = 0x100;
/// Send text messages.
pub const TEXT_MESSAGE: u64 = 0x200;
/// Create temporary channels.
pub const MAKE_TEMP_CHANNEL: u64 = 0x400;
/// Listen to channels.
pub const LISTEN: u64 = 0x800;
/// Kick (root only).
pub const KICK: u64 = 0x1_0000;
/// Ban (root only).
pub const BAN: u64 = 0x2_0000;
/// Register others (root only).
pub const REGISTER: u64 = 0x4_0000;
/// Register self (root only).
pub const SELF_REGISTER: u64 = 0x8_0000;
/// Reset comments/avatars (root only).
pub const RESET_USER_CONTENT: u64 = 0x10_0000;

/// Everything Murmur defines (`ChanACL::All`).
pub const ALL: u64 = WRITE
    | TRAVERSE
    | ENTER
    | SPEAK
    | MUTE_DEAFEN
    | MOVE
    | MAKE_CHANNEL
    | LINK_CHANNEL
    | WHISPER
    | TEXT_MESSAGE
    | MAKE_TEMP_CHANNEL
    | LISTEN
    | KICK
    | BAN
    | REGISTER
    | SELF_REGISTER
    | RESET_USER_CONTENT;

/// What every user gets, in every channel: everything this server actually
/// implements for a regular user. Features it does not implement are not
/// granted, so the Mumble client greys them out (or reports a permission
/// problem) instead of silently doing nothing: admin operations (channel
/// editing, moving or muting others, kick/ban, registration), whisper/shout
/// (`VoiceTarget` is ignored) and channel listening.
pub const DEFAULT: u64 = TRAVERSE | ENTER | SPEAK | TEXT_MESSAGE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_match_murmur() {
        assert_eq!(ALL, 0x1f_0fff);
        assert_eq!(DEFAULT, 0x20e);
        assert_eq!(DEFAULT & (WHISPER | LISTEN), 0);
    }
}
