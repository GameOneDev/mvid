//! Murmur-compatible handling of "blobs": channel descriptions and user comments.
//!
//! Murmur sends a description inline only if it is shorter than 128 UTF-16 code
//! units (`QString::size()`); otherwise it sends `description_hash` = SHA-1 of
//! the UTF-8 bytes, and clients fetch the text with `RequestBlob`. The same
//! rule applies to user comments (`comment` / `comment_hash`). The Mumble plugin
//! API's `getChannelDescription` only returns text the client actually has, so
//! a server (like `mvid-devserver`) must follow this rule faithfully.

use sha1::{Digest, Sha1};

use crate::proto;

/// Blobs shorter than this many UTF-16 code units are sent inline.
pub const MAX_INLINE_BLOB_UTF16: usize = 128;

/// SHA-1 of the UTF-8 bytes of `text` (Murmur's blob hash).
pub fn blob_hash(text: &str) -> [u8; 20] {
    Sha1::digest(text.as_bytes()).into()
}

/// Length of `text` in UTF-16 code units (what Qt's `QString::size()` returns).
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// How a blob is put on the wire in an initial-state message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobField {
    /// Send the text itself (it is short, possibly empty).
    Inline(String),
    /// Send only the SHA-1 hash; the client must `RequestBlob` it.
    Hash(Vec<u8>),
}

/// Decides between inline text and hash per Murmur's rule.
pub fn blob_field(text: &str) -> BlobField {
    if utf16_len(text) < MAX_INLINE_BLOB_UTF16 {
        BlobField::Inline(text.to_owned())
    } else {
        BlobField::Hash(blob_hash(text).to_vec())
    }
}

/// Fills `description` or `description_hash` of a `ChannelState` sent as part
/// of the initial state or a broadcast update.
pub fn set_channel_description(cs: &mut proto::ChannelState, description: &str) {
    match blob_field(description) {
        BlobField::Inline(t) => {
            cs.description = Some(t);
            cs.description_hash = None;
        }
        BlobField::Hash(h) => {
            cs.description = None;
            cs.description_hash = Some(h);
        }
    }
}

/// Fills `comment` or `comment_hash` of a `UserState`.
pub fn set_user_comment(us: &mut proto::UserState, comment: &str) {
    match blob_field(comment) {
        BlobField::Inline(t) => {
            us.comment = Some(t);
            us.comment_hash = None;
        }
        BlobField::Hash(h) => {
            us.comment = None;
            us.comment_hash = Some(h);
        }
    }
}

/// A `ChannelState` answering a `RequestBlob` for a channel description:
/// always carries the full text.
pub fn description_blob_reply(channel_id: u32, description: &str) -> proto::ChannelState {
    proto::ChannelState {
        channel_id: Some(channel_id),
        description: Some(description.to_owned()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_threshold_in_utf16_units() {
        let short = "a".repeat(127);
        let long = "a".repeat(128);
        assert_eq!(blob_field(&short), BlobField::Inline(short.clone()));
        assert_eq!(
            blob_field(&long),
            BlobField::Hash(blob_hash(&long).to_vec())
        );
        // U+1F600 is 2 UTF-16 units but 4 UTF-8 bytes: 63 emoji = 126 units.
        let emoji63 = "\u{1F600}".repeat(63);
        assert_eq!(utf16_len(&emoji63), 126);
        assert!(matches!(blob_field(&emoji63), BlobField::Inline(_)));
        let emoji64 = "\u{1F600}".repeat(64);
        assert!(matches!(blob_field(&emoji64), BlobField::Hash(_)));
        // 'é' is 1 UTF-16 unit, 2 bytes: 127 of them stay inline.
        assert!(matches!(blob_field(&"é".repeat(127)), BlobField::Inline(_)));
        assert_eq!(blob_field(""), BlobField::Inline(String::new()));
    }

    #[test]
    fn hash_is_sha1_of_utf8() {
        assert_eq!(
            hex::encode(blob_hash("abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }

    #[test]
    fn channel_state_fields() {
        let mut cs = proto::ChannelState::default();
        set_channel_description(&mut cs, "mvid:v1;h=00");
        assert_eq!(cs.description.as_deref(), Some("mvid:v1;h=00"));
        assert!(cs.description_hash.is_none());
        set_channel_description(&mut cs, &"x".repeat(500));
        assert!(cs.description.is_none());
        assert_eq!(cs.description_hash.as_ref().map(Vec::len), Some(20));

        let mut us = proto::UserState::default();
        set_user_comment(&mut us, "hi");
        assert_eq!(us.comment.as_deref(), Some("hi"));
    }
}
