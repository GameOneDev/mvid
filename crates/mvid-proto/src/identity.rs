//! LiveKit naming shared by `mvid-bridge` (mints tokens) and `mvid-app`
//! (maps room participants back to Mumble users).

/// Room for a Mumble channel. `server_key` is a stable per-server string chosen
/// by the bridge (e.g. a prefix of its Murmur certificate hash).
pub fn room_name(server_key: &str, channel_id: u32) -> String {
    let key: String = server_key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(16)
        .collect();
    format!("mvid-{key}-ch{channel_id}")
}

/// Parse a room name back into (server_key, channel_id).
pub fn parse_room_name(room: &str) -> Option<(String, u32)> {
    let rest = room.strip_prefix("mvid-")?;
    let (key, ch) = rest.rsplit_once("-ch")?;
    Some((key.to_string(), ch.parse().ok()?))
}

/// Participant identity for a Mumble user: `s<session>-<cert hash or "nocert">`.
pub fn participant_identity(session: u32, cert_hash: &str) -> String {
    let h = if cert_hash.is_empty() {
        "nocert"
    } else {
        cert_hash
    };
    format!("s{session}-{}", h.to_ascii_lowercase())
}

/// Parse a participant identity into (session, cert hash; empty if none).
pub fn parse_participant_identity(identity: &str) -> Option<(u32, String)> {
    let rest = identity.strip_prefix('s')?;
    let (session, hash) = rest.split_once('-')?;
    let session = session.parse().ok()?;
    let hash = if hash == "nocert" {
        String::new()
    } else {
        hash.to_string()
    };
    Some((session, hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let r = room_name("ab12:cd34ef56aa77bb88cc", 17);
        assert_eq!(r, "mvid-ab12cd34ef56aa77-ch17");
        assert_eq!(parse_room_name(&r), Some(("ab12cd34ef56aa77".into(), 17)));
        let id = participant_identity(5, "ABC");
        assert_eq!(id, "s5-abc");
        assert_eq!(parse_participant_identity(&id), Some((5, "abc".into())));
        assert_eq!(
            parse_participant_identity(&participant_identity(9, "")),
            Some((9, String::new()))
        );
        assert_eq!(parse_participant_identity("bogus"), None);
    }
}
