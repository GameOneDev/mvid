//! Mumble's legacy variable-length integer encoding (`PacketDataStream`), used
//! by the pre-1.5 ("legacy") voice packet format.
//!
//! | prefix | total bytes | value |
//! |---|---|---|
//! | `0xxxxxxx` | 1 | 7-bit |
//! | `10xxxxxx` | 2 | 14-bit |
//! | `110xxxxx` | 3 | 21-bit |
//! | `1110xxxx` | 4 | 28-bit |
//! | `111100__` | 5 | 32-bit (big-endian follows) |
//! | `111101__` | 9 | 64-bit (big-endian follows) |
//! | `111110__` | 1 + n | negated recursive varint |
//! | `111111xx` | 1 | inverted 2-bit value (`!xx`) |
//!
//! Values are handled as `u64` bit patterns (negative numbers are two's
//! complement). Encoding only produces the positive forms, which is all the
//! voice relay needs (sessions, sequence numbers, sizes).

/// Appends the encoding of `v` to `out`.
pub fn write(out: &mut Vec<u8>, v: u64) {
    if v < 0x80 {
        out.push(v as u8);
    } else if v < 0x4000 {
        out.extend_from_slice(&[0x80 | (v >> 8) as u8, v as u8]);
    } else if v < 0x20_0000 {
        out.extend_from_slice(&[0xC0 | (v >> 16) as u8, (v >> 8) as u8, v as u8]);
    } else if v < 0x1000_0000 {
        out.extend_from_slice(&[
            0xE0 | (v >> 24) as u8,
            (v >> 16) as u8,
            (v >> 8) as u8,
            v as u8,
        ]);
    } else if v < 0x1_0000_0000 {
        out.push(0xF0);
        out.extend_from_slice(&(v as u32).to_be_bytes());
    } else {
        out.push(0xF4);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

/// Decodes one varint from the start of `buf`, returning the value and the
/// number of bytes consumed, or `None` if `buf` is truncated.
pub fn read(buf: &[u8]) -> Option<(u64, usize)> {
    let b0 = *buf.first()?;
    let byte = |i: usize| buf.get(i).map(|&b| u64::from(b));
    match b0 {
        0x00..=0x7F => Some((u64::from(b0), 1)),
        0x80..=0xBF => Some(((u64::from(b0 & 0x3F) << 8) | byte(1)?, 2)),
        0xC0..=0xDF => Some(((u64::from(b0 & 0x1F) << 16) | (byte(1)? << 8) | byte(2)?, 3)),
        0xE0..=0xEF => Some((
            (u64::from(b0 & 0x0F) << 24) | (byte(1)? << 16) | (byte(2)? << 8) | byte(3)?,
            4,
        )),
        _ => match b0 & 0xFC {
            0xF0 => {
                let b: [u8; 4] = buf.get(1..5)?.try_into().ok()?;
                Some((u64::from(u32::from_be_bytes(b)), 5))
            }
            0xF4 => {
                let b: [u8; 8] = buf.get(1..9)?.try_into().ok()?;
                Some((u64::from_be_bytes(b), 9))
            }
            0xF8 => {
                let (v, n) = read(buf.get(1..)?)?;
                Some((!v, n + 1))
            }
            // 0xFC
            _ => Some((!u64::from(b0 & 0x03), 1)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write(&mut out, v);
        out
    }

    #[test]
    fn known_encodings() {
        assert_eq!(enc(0), [0x00]);
        assert_eq!(enc(0x7F), [0x7F]);
        assert_eq!(enc(0x80), [0x80, 0x80]);
        assert_eq!(enc(0x3FFF), [0xBF, 0xFF]);
        assert_eq!(enc(0x4000), [0xC0, 0x40, 0x00]);
        assert_eq!(enc(0x1F_FFFF), [0xDF, 0xFF, 0xFF]);
        assert_eq!(enc(0x20_0000), [0xE0, 0x20, 0x00, 0x00]);
        assert_eq!(enc(0x1000_0000), [0xF0, 0x10, 0x00, 0x00, 0x00]);
        assert_eq!(enc(0x1_0000_0000), [0xF4, 0, 0, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn roundtrip_boundaries() {
        for v in [
            0u64,
            1,
            0x7F,
            0x80,
            0x3FFF,
            0x4000,
            0x1F_FFFF,
            0x20_0000,
            0xFFF_FFFF,
            0x1000_0000,
            u32::MAX as u64,
            1 << 40,
            u64::MAX,
        ] {
            let e = enc(v);
            assert_eq!(read(&e), Some((v, e.len())), "value {v:#x}");
        }
    }

    #[test]
    fn negative_forms() {
        // 0xFC | 2 => !2
        assert_eq!(read(&[0xFE]), Some((!2u64, 1)));
        // 0xF8 + 0x05 => !5
        assert_eq!(read(&[0xF8, 0x05]), Some((!5u64, 2)));
    }

    #[test]
    fn truncated() {
        assert_eq!(read(&[]), None);
        assert_eq!(read(&[0x80]), None);
        assert_eq!(read(&[0xC0, 0x00]), None);
        assert_eq!(read(&[0xF0, 1, 2, 3]), None);
        assert_eq!(read(&[0xF4, 1, 2, 3, 4, 5, 6, 7]), None);
        assert_eq!(read(&[0xF8]), None);
    }
}
