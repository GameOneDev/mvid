//! Bridge trust tag in the Mumble root channel description.
//!
//! Format: `mvid:v1;h=<40 lowercase hex chars>` anywhere in the description
//! (HTML allowed around it). The hash is the SHA-1 of the bridge bot's DER
//! client certificate, i.e. what Mumble's `getUserHash` returns for it.
//!
//! Mumble only sends channel descriptions inline when they are shorter than
//! 128 UTF-16 units (HTML included); longer ones arrive as a hash and the
//! plugin API reports `MUMBLE_EC_UNSYNCHRONIZED_BLOB` until the user hovers the
//! channel. Keep the root description short if you rely on the tag.

pub const TAG_PREFIX: &str = "mvid:v1;";

/// Format a tag for a certificate hash.
pub fn format_tag(cert_sha1_hex: &str) -> String {
    format!("{TAG_PREFIX}h={}", cert_sha1_hex.to_ascii_lowercase())
}

/// Extract the bridge hash from a channel description, if present.
pub fn parse_tag(description: &str) -> Option<String> {
    let mut rest = description;
    while let Some(pos) = rest.find(TAG_PREFIX) {
        let after = &rest[pos + TAG_PREFIX.len()..];
        // Fields are `;`-separated `k=v` pairs; stop at whitespace or markup.
        let fields = after
            .split(|c: char| c.is_whitespace() || c == '<' || c == '"' || c == '\'')
            .next()
            .unwrap_or("");
        for f in fields.split(';') {
            if let Some(h) = f.strip_prefix("h=") {
                let h = h.trim();
                if h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(h.to_ascii_lowercase());
                }
            }
        }
        rest = after;
    }
    None
}

/// Compare two certificate hashes (case-insensitive; empty never matches).
pub fn hash_eq(a: &str, b: &str) -> bool {
    !a.is_empty() && a.len() == b.len() && a.eq_ignore_ascii_case(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn parses_plain_and_html() {
        assert_eq!(parse_tag(&format_tag(H)), Some(H.into()));
        let html = format!("<p>Welcome!</p><!-- mvid:v1;h={} -->", H.to_uppercase());
        assert_eq!(parse_tag(&html), Some(H.into()));
        let with_more = format!("mvid:v1;x=1;h={H};y=2");
        assert_eq!(parse_tag(&with_more), Some(H.into()));
    }

    #[test]
    fn rejects_invalid() {
        assert_eq!(parse_tag("mvid:v1;h=abc"), None);
        assert_eq!(parse_tag("nothing here"), None);
        assert_eq!(parse_tag(&format!("mvid:v2;h={H}")), None);
    }

    #[test]
    fn short_enough_to_be_inline() {
        // Must fit Mumble's 128-unit inline limit with room to spare.
        assert!(format_tag(H).encode_utf16().count() < 64);
    }

    #[test]
    fn hash_compare() {
        assert!(hash_eq(H, &H.to_uppercase()));
        assert!(!hash_eq("", ""));
        assert!(!hash_eq(H, &H[1..]));
    }
}
