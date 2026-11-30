//! Encoding of [`Signal`]s into Mumble plugin-data payloads.
//!
//! A message is `deflate(cbor(signal))`, split into chunks. Each chunk is sent
//! as one Mumble plugin message with this 8-byte header:
//!
//! ```text
//! byte 0     version (FRAME_VERSION)
//! byte 1     flags   (bit 0 = NEED_ACK)
//! bytes 2-5  msg_id  (u32 big endian, unique per sender)
//! byte 6     idx     (0-based chunk index)
//! byte 7     total   (number of chunks, 1..=MAX_CHUNKS)
//! bytes 8..  chunk data (≤ MAX_CHUNK_DATA bytes)
//! ```

use std::collections::HashMap;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use crate::{ProtoError, Signal};

pub const FRAME_VERSION: u8 = 1;
pub const FLAG_NEED_ACK: u8 = 0b0000_0001;
pub const HEADER_LEN: usize = 8;
/// Data bytes per chunk. Header + data stays well below Mumble's 1000-byte cap.
pub const MAX_CHUNK_DATA: usize = 960;
/// Upper bound on chunks per message (≈15 KB compressed).
pub const MAX_CHUNKS: usize = 16;
/// Max decompressed size accepted (guards against deflate bombs).
pub const MAX_DECOMPRESSED: usize = 64 * 1024;
/// Partial messages are dropped after this long without completing.
pub const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(10);

const _: () = assert!(HEADER_LEN + MAX_CHUNK_DATA <= crate::MUMBLE_MAX_DATA_LENGTH);

/// Serialize and compress a signal.
pub fn encode_signal(sig: &Signal) -> Result<Vec<u8>, ProtoError> {
    let mut cbor = Vec::with_capacity(256);
    ciborium::into_writer(sig, &mut cbor).map_err(|e| ProtoError::Encode(e.to_string()))?;
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(&cbor)
        .map_err(|e| ProtoError::Encode(e.to_string()))?;
    enc.finish().map_err(|e| ProtoError::Encode(e.to_string()))
}

/// Decompress and deserialize a signal.
pub fn decode_signal(body: &[u8]) -> Result<Signal, ProtoError> {
    let dec = flate2::read::DeflateDecoder::new(body);
    let mut cbor = Vec::new();
    let n = dec
        .take(MAX_DECOMPRESSED as u64 + 1)
        .read_to_end(&mut cbor)
        .map_err(|e| ProtoError::Decode(e.to_string()))?;
    if n > MAX_DECOMPRESSED {
        return Err(ProtoError::Decode("decompressed message too large".into()));
    }
    ciborium::from_reader(cbor.as_slice()).map_err(|e| ProtoError::Decode(e.to_string()))
}

/// Parsed chunk header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkHeader {
    pub flags: u8,
    pub msg_id: u32,
    pub idx: u8,
    pub total: u8,
}

impl ChunkHeader {
    pub fn need_ack(&self) -> bool {
        self.flags & FLAG_NEED_ACK != 0
    }
}

/// Split an encoded body into framed chunks.
pub fn chunk(body: &[u8], msg_id: u32, need_ack: bool) -> Result<Vec<Vec<u8>>, ProtoError> {
    let max = MAX_CHUNKS * MAX_CHUNK_DATA;
    if body.len() > max {
        return Err(ProtoError::TooLarge(body.len(), max));
    }
    let parts: Vec<&[u8]> = if body.is_empty() {
        vec![&[][..]]
    } else {
        body.chunks(MAX_CHUNK_DATA).collect()
    };
    let total = parts.len() as u8;
    let flags = if need_ack { FLAG_NEED_ACK } else { 0 };
    Ok(parts
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let mut v = Vec::with_capacity(HEADER_LEN + p.len());
            v.push(FRAME_VERSION);
            v.push(flags);
            v.extend_from_slice(&msg_id.to_be_bytes());
            v.push(i as u8);
            v.push(total);
            v.extend_from_slice(p);
            v
        })
        .collect())
}

/// Parse a framed chunk into header + data.
pub fn parse_chunk(data: &[u8]) -> Result<(ChunkHeader, &[u8]), ProtoError> {
    if data.len() < HEADER_LEN {
        return Err(ProtoError::Decode("chunk shorter than header".into()));
    }
    if data[0] != FRAME_VERSION {
        return Err(ProtoError::Decode(format!(
            "unsupported frame version {}",
            data[0]
        )));
    }
    let hdr = ChunkHeader {
        flags: data[1],
        msg_id: u32::from_be_bytes([data[2], data[3], data[4], data[5]]),
        idx: data[6],
        total: data[7],
    };
    if hdr.total == 0 || hdr.total as usize > MAX_CHUNKS || hdr.idx >= hdr.total {
        return Err(ProtoError::Decode("bad chunk index".into()));
    }
    let body = &data[HEADER_LEN..];
    if body.len() > MAX_CHUNK_DATA {
        return Err(ProtoError::Decode("chunk too large".into()));
    }
    Ok((hdr, body))
}

struct Partial {
    total: u8,
    parts: Vec<Option<Vec<u8>>>,
    received: u8,
    first_seen: Instant,
}

/// A fully reassembled message.
#[derive(Debug)]
pub struct Assembled {
    pub sender: u32,
    pub msg_id: u32,
    pub need_ack: bool,
    pub body: Vec<u8>,
}

/// Reassembles chunks keyed by (sender session, msg_id). Tolerates duplicates
/// and reordering; drops partial messages after [`REASSEMBLY_TIMEOUT`].
#[derive(Default)]
pub struct Reassembler {
    partial: HashMap<(u32, u32), Partial>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk. Returns the full message when its last chunk arrives.
    pub fn push(
        &mut self,
        sender: u32,
        hdr: ChunkHeader,
        data: &[u8],
        now: Instant,
    ) -> Option<Assembled> {
        if hdr.total == 1 {
            return Some(Assembled {
                sender,
                msg_id: hdr.msg_id,
                need_ack: hdr.need_ack(),
                body: data.to_vec(),
            });
        }
        // Bound memory: at most 64 partial messages per sender.
        let key = (sender, hdr.msg_id);
        if !self.partial.contains_key(&key)
            && self.partial.keys().filter(|(s, _)| *s == sender).count() >= 64
        {
            return None;
        }
        let p = self.partial.entry(key).or_insert_with(|| Partial {
            total: hdr.total,
            parts: vec![None; hdr.total as usize],
            received: 0,
            first_seen: now,
        });
        if p.total != hdr.total {
            // Inconsistent header for the same id: restart.
            *p = Partial {
                total: hdr.total,
                parts: vec![None; hdr.total as usize],
                received: 0,
                first_seen: now,
            };
        }
        let slot = &mut p.parts[hdr.idx as usize];
        if slot.is_none() {
            *slot = Some(data.to_vec());
            p.received += 1;
        }
        if p.received == p.total {
            let p = self.partial.remove(&key)?;
            let body = p.parts.into_iter().flatten().flatten().collect();
            return Some(Assembled {
                sender,
                msg_id: hdr.msg_id,
                need_ack: hdr.need_ack(),
                body,
            });
        }
        None
    }

    /// Drop partial messages older than the timeout.
    pub fn expire(&mut self, now: Instant) {
        self.partial
            .retain(|_, p| now.duration_since(p.first_seen) < REASSEMBLY_TIMEOUT);
    }

    /// Drop everything from a sender (e.g. user disconnected).
    pub fn forget_sender(&mut self, sender: u32) {
        self.partial.retain(|(s, _), _| *s != sender);
    }

    pub fn earliest_deadline(&self) -> Option<Instant> {
        self.partial
            .values()
            .map(|p| p.first_seen + REASSEMBLY_TIMEOUT)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Signal, StreamKind};

    fn big_offer() -> Signal {
        // Realistic-ish SDP: repetitive text compresses well, but add entropy.
        let mut sdp = String::from("v=0\r\no=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n");
        for i in 0..120 {
            sdp.push_str(&format!(
                "a=candidate:{} 1 udp 2122260223 192.168.{}.{} {} typ host generation 0 ufrag {:x}\r\n",
                i * 7919 % 100000,
                i % 255,
                (i * 13) % 255,
                50000 + i * 37,
                i * 2654435761u64 % 0xffff_ffff
            ));
        }
        Signal::Offer {
            sid: 7,
            kind: StreamKind::Screen,
            sdp,
        }
    }

    #[test]
    fn roundtrip_single_and_multi_chunk() {
        for sig in [Signal::Bye { sid: 1 }, big_offer()] {
            let body = encode_signal(&sig).unwrap();
            let chunks = chunk(&body, 99, true).unwrap();
            for c in &chunks {
                assert!(c.len() <= crate::MUMBLE_MAX_DATA_LENGTH);
            }
            let mut r = Reassembler::new();
            let now = Instant::now();
            let mut out = None;
            for c in &chunks {
                let (h, d) = parse_chunk(c).unwrap();
                assert!(h.need_ack());
                if let Some(a) = r.push(5, h, d, now) {
                    out = Some(a);
                }
            }
            let a = out.expect("assembled");
            assert_eq!(a.msg_id, 99);
            assert_eq!(decode_signal(&a.body).unwrap(), sig);
        }
    }

    #[test]
    fn multi_chunk_offer_is_actually_multi_chunk() {
        let body = encode_signal(&big_offer()).unwrap();
        assert!(chunk(&body, 1, false).unwrap().len() > 1);
    }

    #[test]
    fn reorder_and_duplicates() {
        let sig = big_offer();
        let body = encode_signal(&sig).unwrap();
        let mut chunks = chunk(&body, 3, false).unwrap();
        chunks.reverse();
        let dup = chunks[0].clone();
        chunks.insert(1, dup);
        let mut r = Reassembler::new();
        let now = Instant::now();
        let mut got = vec![];
        for c in &chunks {
            let (h, d) = parse_chunk(c).unwrap();
            if let Some(a) = r.push(1, h, d, now) {
                got.push(a);
            }
        }
        assert_eq!(got.len(), 1);
        assert_eq!(decode_signal(&got[0].body).unwrap(), sig);
    }

    #[test]
    fn partial_expires() {
        let body = encode_signal(&big_offer()).unwrap();
        let chunks = chunk(&body, 3, false).unwrap();
        let mut r = Reassembler::new();
        let t0 = Instant::now();
        let (h, d) = parse_chunk(&chunks[0]).unwrap();
        assert!(r.push(1, h, d, t0).is_none());
        assert!(r.earliest_deadline().is_some());
        r.expire(t0 + REASSEMBLY_TIMEOUT + Duration::from_millis(1));
        assert!(r.earliest_deadline().is_none());
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_chunk(&[1, 0, 0]).is_err());
        assert!(parse_chunk(&[9, 0, 0, 0, 0, 0, 0, 1]).is_err());
        assert!(parse_chunk(&[1, 0, 0, 0, 0, 0, 2, 2]).is_err()); // idx >= total
        assert!(decode_signal(b"not deflate").is_err());
    }

    #[test]
    fn too_large() {
        let body = vec![0u8; MAX_CHUNKS * MAX_CHUNK_DATA + 1];
        assert!(matches!(
            chunk(&body, 1, false),
            Err(ProtoError::TooLarge(..))
        ));
    }
}
