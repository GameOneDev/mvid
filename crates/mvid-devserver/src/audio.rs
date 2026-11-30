//! Voice packets carried in `UDPTunnel` messages (voice over the TCP control
//! connection), in both wire formats Mumble uses:
//!
//! * **Protobuf** (Mumble ≥ 1.5 talking to a ≥ 1.5 server): one type byte
//!   (`0` = Audio, `1` = Ping) followed by a `MumbleUDP.Audio` / `MumbleUDP.Ping`
//!   protobuf. Clients send `target`; the server sends `context` and
//!   `sender_session`.
//! * **Legacy** (< 1.5): a header byte `codec << 5 | target`, then (server to
//!   client only) the sender session as a [`crate::varint`], then the
//!   sequence number and the codec frames, then optional positional data.
//!
//! Which format a client speaks is decided by the version it announced (like
//! Murmur does), never by sniffing bytes: legacy CELT-alpha packets with
//! target 0 start with `0x00` exactly like protobuf Audio packets.
//!
//! Only Opus can be translated between the formats. Legacy CELT/Speex packets
//! are relayed to legacy clients only.

use bytes::Bytes;
use prost::Message as _;

use crate::udp_proto;
use crate::varint;

/// Protobuf UDP message type byte for Audio.
pub const PROTOBUF_TYPE_AUDIO: u8 = 0;
/// Protobuf UDP message type byte for Ping.
pub const PROTOBUF_TYPE_PING: u8 = 1;

/// Legacy codec / message type ids (top three bits of the header byte).
pub mod legacy_type {
    /// CELT 0.7.0 ("alpha").
    pub const CELT_ALPHA: u8 = 0;
    /// UDP ping.
    pub const PING: u8 = 1;
    /// Speex.
    pub const SPEEX: u8 = 2;
    /// CELT 0.11.0 ("beta").
    pub const CELT_BETA: u8 = 3;
    /// Opus.
    pub const OPUS: u8 = 4;
}

/// Audio target "server loopback": the server echoes the audio to the sender.
pub const TARGET_LOOPBACK: u32 = 31;
/// Audio target "normal talking" (to the sender's channel).
pub const TARGET_NORMAL: u32 = 0;

/// Largest Opus payload the legacy format can describe (13-bit size field).
const LEGACY_MAX_OPUS_LEN: usize = 0x1FFF;
/// Terminator flag in the legacy Opus size header.
const LEGACY_TERMINATOR: u64 = 0x2000;

/// The voice wire format a client speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceFormat {
    /// Mumble ≥ 1.5 protobuf format.
    Protobuf,
    /// Pre-1.5 legacy format.
    Legacy,
}

impl VoiceFormat {
    /// The format a client uses given its announced version (`(major, minor,
    /// patch)`), or legacy if it announced none.
    pub fn for_client_version(version: Option<(u16, u16, u16)>) -> Self {
        match version {
            Some(v) if v >= (1, 5, 0) => VoiceFormat::Protobuf,
            _ => VoiceFormat::Legacy,
        }
    }
}

/// One Opus audio packet, format independent.
#[derive(Debug, Clone, PartialEq)]
pub struct OpusPacket {
    /// Target as sent by the client (0 normal, 1..=30 voice target, 31 loopback).
    pub target: u32,
    /// Sequence number of the first frame.
    pub frame_number: u64,
    /// Opus payload.
    pub opus_data: Bytes,
    /// Positional audio coordinates (empty or 3 floats).
    pub positional: Vec<f32>,
    /// End of transmission.
    pub is_terminator: bool,
}

/// A parsed inbound voice packet.
#[derive(Debug, Clone, PartialEq)]
pub enum InboundVoice {
    /// Opus audio (either format).
    Opus(OpusPacket),
    /// Legacy CELT/Speex audio: relayed verbatim to legacy clients only.
    LegacyOther {
        /// Legacy codec id.
        codec: u8,
        /// Target from the header.
        target: u32,
        /// Everything after the header byte (sequence number, frames, position).
        body: Bytes,
    },
}

impl InboundVoice {
    /// The audio target.
    pub fn target(&self) -> u32 {
        match self {
            InboundVoice::Opus(p) => p.target,
            InboundVoice::LegacyOther { target, .. } => *target,
        }
    }
}

/// Why a tunnelled packet was not treated as audio.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VoiceError {
    /// Zero-length packet.
    #[error("empty voice packet")]
    Empty,
    /// A UDP ping sent through the tunnel (not relayed).
    #[error("ping packet")]
    Ping,
    /// Unknown message type.
    #[error("unsupported voice packet type {0}")]
    UnsupportedType(u8),
    /// Truncated or otherwise malformed packet.
    #[error("malformed voice packet: {0}")]
    Malformed(&'static str),
}

/// Parses a tunnelled packet sent by a client speaking `format`.
pub fn parse(packet: &[u8], format: VoiceFormat) -> Result<InboundVoice, VoiceError> {
    let (&first, rest) = packet.split_first().ok_or(VoiceError::Empty)?;
    match format {
        VoiceFormat::Protobuf => match first {
            PROTOBUF_TYPE_AUDIO => {
                let audio = udp_proto::Audio::decode(rest)
                    .map_err(|_| VoiceError::Malformed("protobuf Audio"))?;
                let target = match audio.header {
                    Some(udp_proto::audio::Header::Target(t)) => t,
                    _ => TARGET_NORMAL,
                };
                Ok(InboundVoice::Opus(OpusPacket {
                    target,
                    frame_number: audio.frame_number,
                    opus_data: Bytes::from(audio.opus_data),
                    positional: audio.positional_data,
                    is_terminator: audio.is_terminator,
                }))
            }
            PROTOBUF_TYPE_PING => Err(VoiceError::Ping),
            other => Err(VoiceError::UnsupportedType(other)),
        },
        VoiceFormat::Legacy => {
            let codec = first >> 5;
            let target = u32::from(first & 0x1F);
            match codec {
                legacy_type::PING => Err(VoiceError::Ping),
                legacy_type::OPUS => parse_legacy_opus(target, rest).map(InboundVoice::Opus),
                legacy_type::CELT_ALPHA | legacy_type::SPEEX | legacy_type::CELT_BETA => {
                    Ok(InboundVoice::LegacyOther {
                        codec,
                        target,
                        body: Bytes::copy_from_slice(rest),
                    })
                }
                other => Err(VoiceError::UnsupportedType(other)),
            }
        }
    }
}

fn parse_legacy_opus(target: u32, mut rest: &[u8]) -> Result<OpusPacket, VoiceError> {
    let (frame_number, n) = varint::read(rest).ok_or(VoiceError::Malformed("sequence number"))?;
    rest = &rest[n..];
    let (size_hdr, n) = varint::read(rest).ok_or(VoiceError::Malformed("opus size"))?;
    rest = &rest[n..];
    let size = (size_hdr & LEGACY_MAX_OPUS_LEN as u64) as usize;
    let is_terminator = size_hdr & LEGACY_TERMINATOR != 0;
    if rest.len() < size {
        return Err(VoiceError::Malformed("opus data truncated"));
    }
    let (data, tail) = rest.split_at(size);
    let positional = if tail.len() >= 12 {
        // Exactly 12 bytes, so there is no remainder to discard.
        let (floats, _) = tail[..12].as_chunks::<4>();
        floats.iter().map(|c| f32::from_le_bytes(*c)).collect()
    } else {
        Vec::new()
    };
    Ok(OpusPacket {
        target,
        frame_number,
        opus_data: Bytes::copy_from_slice(data),
        positional,
        is_terminator,
    })
}

/// Encodes `voice` (originally sent by session `sender`) for a receiver that
/// speaks `format`, with context "normal speech".
///
/// Returns `None` if the packet cannot be represented in that format (legacy
/// CELT/Speex for a protobuf client, or an Opus payload too large for the
/// legacy size field).
pub fn encode_for(voice: &InboundVoice, sender: u32, format: VoiceFormat) -> Option<Bytes> {
    match (voice, format) {
        (InboundVoice::Opus(p), VoiceFormat::Protobuf) => {
            let audio = udp_proto::Audio {
                header: Some(udp_proto::audio::Header::Context(0)),
                sender_session: sender,
                frame_number: p.frame_number,
                opus_data: p.opus_data.to_vec(),
                positional_data: p.positional.clone(),
                volume_adjustment: 0.0,
                is_terminator: p.is_terminator,
            };
            let mut out = Vec::with_capacity(1 + audio.encoded_len());
            out.push(PROTOBUF_TYPE_AUDIO);
            audio.encode(&mut out).ok()?;
            Some(Bytes::from(out))
        }
        (InboundVoice::Opus(p), VoiceFormat::Legacy) => {
            if p.opus_data.len() > LEGACY_MAX_OPUS_LEN {
                return None;
            }
            let mut out = Vec::with_capacity(p.opus_data.len() + 32);
            out.push(legacy_type::OPUS << 5);
            varint::write(&mut out, u64::from(sender));
            varint::write(&mut out, p.frame_number);
            let size = p.opus_data.len() as u64
                | if p.is_terminator {
                    LEGACY_TERMINATOR
                } else {
                    0
                };
            varint::write(&mut out, size);
            out.extend_from_slice(&p.opus_data);
            if p.positional.len() >= 3 {
                for f in &p.positional[..3] {
                    out.extend_from_slice(&f.to_le_bytes());
                }
            }
            Some(Bytes::from(out))
        }
        (InboundVoice::LegacyOther { codec, body, .. }, VoiceFormat::Legacy) => {
            let mut out = Vec::with_capacity(body.len() + 6);
            out.push(codec << 5);
            varint::write(&mut out, u64::from(sender));
            out.extend_from_slice(body);
            Some(Bytes::from(out))
        }
        (InboundVoice::LegacyOther { .. }, VoiceFormat::Protobuf) => None,
    }
}

/// Builds a client-to-server protobuf Audio packet (used by tests and tools).
pub fn client_protobuf_packet(
    target: u32,
    frame_number: u64,
    opus: &[u8],
    is_terminator: bool,
) -> Bytes {
    let audio = udp_proto::Audio {
        header: Some(udp_proto::audio::Header::Target(target)),
        frame_number,
        opus_data: opus.to_vec(),
        is_terminator,
        ..Default::default()
    };
    let mut out = vec![PROTOBUF_TYPE_AUDIO];
    out.extend_from_slice(&audio.encode_to_vec());
    Bytes::from(out)
}

/// Builds a client-to-server legacy Opus packet (used by tests and tools).
pub fn client_legacy_opus_packet(
    target: u32,
    frame_number: u64,
    opus: &[u8],
    is_terminator: bool,
) -> Bytes {
    let mut out = vec![(legacy_type::OPUS << 5) | (target as u8 & 0x1F)];
    varint::write(&mut out, frame_number);
    varint::write(
        &mut out,
        (opus.len() as u64 & LEGACY_MAX_OPUS_LEN as u64)
            | if is_terminator { LEGACY_TERMINATOR } else { 0 },
    );
    out.extend_from_slice(opus);
    Bytes::from(out)
}

/// Decodes a server-to-client packet (either format) into `(sender session,
/// packet)`. Used by tests and tools that act as clients.
pub fn parse_server_packet(
    packet: &[u8],
    format: VoiceFormat,
) -> Result<(u32, InboundVoice), VoiceError> {
    let (&first, rest) = packet.split_first().ok_or(VoiceError::Empty)?;
    match format {
        VoiceFormat::Protobuf => {
            if first != PROTOBUF_TYPE_AUDIO {
                return Err(VoiceError::UnsupportedType(first));
            }
            let audio = udp_proto::Audio::decode(rest)
                .map_err(|_| VoiceError::Malformed("protobuf Audio"))?;
            let context = match audio.header {
                Some(udp_proto::audio::Header::Context(c)) => c,
                _ => 0,
            };
            Ok((
                audio.sender_session,
                InboundVoice::Opus(OpusPacket {
                    target: context,
                    frame_number: audio.frame_number,
                    opus_data: Bytes::from(audio.opus_data),
                    positional: audio.positional_data,
                    is_terminator: audio.is_terminator,
                }),
            ))
        }
        VoiceFormat::Legacy => {
            let (session, n) = varint::read(rest).ok_or(VoiceError::Malformed("session"))?;
            let session = u32::try_from(session)
                .map_err(|_| VoiceError::Malformed("session out of range"))?;
            let mut reassembled = Vec::with_capacity(packet.len());
            reassembled.push(first);
            reassembled.extend_from_slice(&rest[n..]);
            Ok((session, parse(&reassembled, VoiceFormat::Legacy)?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opus(target: u32) -> OpusPacket {
        OpusPacket {
            target,
            frame_number: 1234,
            opus_data: Bytes::from_static(b"\x01\x02\x03opus"),
            positional: Vec::new(),
            is_terminator: false,
        }
    }

    #[test]
    fn version_decides_format() {
        assert_eq!(
            VoiceFormat::for_client_version(Some((1, 5, 857))),
            VoiceFormat::Protobuf
        );
        assert_eq!(
            VoiceFormat::for_client_version(Some((1, 6, 0))),
            VoiceFormat::Protobuf
        );
        assert_eq!(
            VoiceFormat::for_client_version(Some((1, 4, 287))),
            VoiceFormat::Legacy
        );
        assert_eq!(VoiceFormat::for_client_version(None), VoiceFormat::Legacy);
    }

    #[test]
    fn protobuf_client_packet_parses() {
        let pkt = client_protobuf_packet(0, 1234, b"\x01\x02\x03opus", true);
        let InboundVoice::Opus(p) = parse(&pkt, VoiceFormat::Protobuf).unwrap() else {
            panic!("not opus")
        };
        assert_eq!(p.target, 0);
        assert_eq!(p.frame_number, 1234);
        assert_eq!(&p.opus_data[..], b"\x01\x02\x03opus");
        assert!(p.is_terminator);
    }

    #[test]
    fn legacy_client_packet_parses() {
        let pkt = client_legacy_opus_packet(31, 70000, b"abc", false);
        assert_eq!(pkt[0], 0x9F);
        let InboundVoice::Opus(p) = parse(&pkt, VoiceFormat::Legacy).unwrap() else {
            panic!("not opus")
        };
        assert_eq!(p.target, 31);
        assert_eq!(p.frame_number, 70000);
        assert_eq!(&p.opus_data[..], b"abc");
        assert!(!p.is_terminator);
    }

    #[test]
    fn legacy_positional_data() {
        let mut pkt = client_legacy_opus_packet(0, 1, b"xy", true).to_vec();
        for f in [1.0f32, -2.5, 3.25] {
            pkt.extend_from_slice(&f.to_le_bytes());
        }
        let InboundVoice::Opus(p) = parse(&pkt, VoiceFormat::Legacy).unwrap() else {
            panic!("not opus")
        };
        assert_eq!(p.positional, vec![1.0, -2.5, 3.25]);
        assert!(p.is_terminator);
        // and it survives re-encoding for a legacy receiver
        let out = encode_for(&InboundVoice::Opus(p.clone()), 9, VoiceFormat::Legacy).unwrap();
        let (s, back) = parse_server_packet(&out, VoiceFormat::Legacy).unwrap();
        assert_eq!(s, 9);
        assert_eq!(back, InboundVoice::Opus(p));
    }

    #[test]
    fn protobuf_to_both_formats() {
        let v = InboundVoice::Opus(opus(0));
        let pb = encode_for(&v, 7, VoiceFormat::Protobuf).unwrap();
        assert_eq!(pb[0], PROTOBUF_TYPE_AUDIO);
        let audio = udp_proto::Audio::decode(&pb[1..]).unwrap();
        assert_eq!(audio.sender_session, 7);
        assert_eq!(audio.header, Some(udp_proto::audio::Header::Context(0)));
        assert_eq!(audio.frame_number, 1234);

        let lg = encode_for(&v, 300, VoiceFormat::Legacy).unwrap();
        assert_eq!(lg[0], 0x80);
        let (s, back) = parse_server_packet(&lg, VoiceFormat::Legacy).unwrap();
        assert_eq!(s, 300);
        assert_eq!(back, v);
    }

    #[test]
    fn legacy_other_codecs_only_to_legacy() {
        let pkt = [0x40u8, 0x05, 0xAA, 0xBB]; // Speex, target 0
        let v = parse(&pkt, VoiceFormat::Legacy).unwrap();
        assert!(matches!(
            v,
            InboundVoice::LegacyOther {
                codec: legacy_type::SPEEX,
                target: 0,
                ..
            }
        ));
        assert_eq!(encode_for(&v, 3, VoiceFormat::Protobuf), None);
        let out = encode_for(&v, 3, VoiceFormat::Legacy).unwrap();
        assert_eq!(&out[..], &[0x40, 0x03, 0x05, 0xAA, 0xBB]);
    }

    #[test]
    fn rejects_pings_and_garbage() {
        assert_eq!(parse(&[], VoiceFormat::Protobuf), Err(VoiceError::Empty));
        assert_eq!(
            parse(&[1, 0x08, 0x01], VoiceFormat::Protobuf),
            Err(VoiceError::Ping)
        );
        assert_eq!(
            parse(&[0x20, 0x01], VoiceFormat::Legacy),
            Err(VoiceError::Ping)
        );
        assert_eq!(
            parse(&[7], VoiceFormat::Protobuf),
            Err(VoiceError::UnsupportedType(7))
        );
        assert_eq!(
            parse(&[0xE0], VoiceFormat::Legacy),
            Err(VoiceError::UnsupportedType(7))
        );
        assert!(matches!(
            parse(&[0x80, 0x01, 0x10, 0x00], VoiceFormat::Legacy),
            Err(VoiceError::Malformed(_))
        ));
        assert!(matches!(
            parse(&[0, 0xFF, 0xFF], VoiceFormat::Protobuf),
            Err(VoiceError::Malformed(_))
        ));
    }

    #[test]
    fn oversize_opus_not_legacy_encodable() {
        let mut p = opus(0);
        p.opus_data = Bytes::from(vec![0u8; LEGACY_MAX_OPUS_LEN + 1]);
        let v = InboundVoice::Opus(p);
        assert!(encode_for(&v, 1, VoiceFormat::Legacy).is_none());
        assert!(encode_for(&v, 1, VoiceFormat::Protobuf).is_some());
    }
}
