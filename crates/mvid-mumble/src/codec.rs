//! Wire framing for the Mumble control channel.
//!
//! Each frame is a 2-byte big-endian message type, a 4-byte big-endian payload
//! length, then the payload. Both codecs here are symmetric, so they work for
//! clients and servers alike.
//!
//! Each codec has exactly one `Encoder` impl (so `framed.send(x.into())` infers):
//!
//! * [`FrameCodec`] reads and writes [`RawFrame`]s and never inspects payloads
//!   (convert with `RawFrame::from(&message)` / [`RawFrame::decode`]). Use it when
//!   a malformed protobuf message should be logged and skipped instead of
//!   tearing down the connection (the [`crate::client`] does this).
//! * [`MumbleCodec`] reads and writes typed [`Message`]s; a malformed payload
//!   is a fatal stream error.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio_util::codec::{Decoder, Encoder};

use crate::msg::Message;

/// Length of the frame header (type + length).
pub const HEADER_LEN: usize = 6;

/// Maximum accepted payload size (8 MiB), matching Mumble's own limit.
pub const MAX_PAYLOAD_LEN: usize = 8 * 1024 * 1024;

/// Framing errors.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    /// Socket I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// A frame (incoming or outgoing) exceeds [`MAX_PAYLOAD_LEN`].
    #[error("frame payload of {len} bytes exceeds the {max} byte limit (type {ty})")]
    Oversize {
        /// Message type id.
        ty: u16,
        /// Declared or actual payload length.
        len: usize,
        /// The limit in force.
        max: usize,
    },
    /// The payload of a known type was not valid protobuf ([`MumbleCodec`] only).
    #[error("protobuf decode error for message type {ty}: {source}")]
    Decode {
        /// Message type id.
        ty: u16,
        /// The prost error.
        #[source]
        source: prost::DecodeError,
    },
}

/// An undecoded frame: message type id plus payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    /// Message type id (see [`crate::MessageType`]).
    pub ty: u16,
    /// Payload bytes.
    pub payload: Bytes,
}

impl RawFrame {
    /// Decodes the payload into a typed [`Message`].
    pub fn decode(self) -> crate::Result<Message> {
        Message::decode(self.ty, self.payload)
    }
}

impl From<&Message> for RawFrame {
    fn from(m: &Message) -> Self {
        let (ty, payload) = m.encode();
        RawFrame { ty, payload }
    }
}

impl From<Message> for RawFrame {
    fn from(m: Message) -> Self {
        RawFrame::from(&m)
    }
}

/// Codec producing and consuming [`RawFrame`]s.
#[derive(Debug, Clone, Copy)]
pub struct FrameCodec {
    max_payload: usize,
}

impl Default for FrameCodec {
    fn default() -> Self {
        Self {
            max_payload: MAX_PAYLOAD_LEN,
        }
    }
}

impl FrameCodec {
    /// A codec with the default 8 MiB payload cap.
    pub fn new() -> Self {
        Self::default()
    }

    /// A codec with a custom payload cap (never above [`MAX_PAYLOAD_LEN`]).
    pub fn with_max_payload(max: usize) -> Self {
        Self {
            max_payload: max.min(MAX_PAYLOAD_LEN),
        }
    }

    /// The payload cap in force.
    pub fn max_payload(&self) -> usize {
        self.max_payload
    }
}

impl Decoder for FrameCodec {
    type Item = RawFrame;
    type Error = CodecError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<RawFrame>, CodecError> {
        if src.len() < HEADER_LEN {
            src.reserve(HEADER_LEN - src.len());
            return Ok(None);
        }
        let ty = u16::from_be_bytes([src[0], src[1]]);
        let len = u32::from_be_bytes([src[2], src[3], src[4], src[5]]) as usize;
        if len > self.max_payload {
            return Err(CodecError::Oversize {
                ty,
                len,
                max: self.max_payload,
            });
        }
        let total = HEADER_LEN + len;
        if src.len() < total {
            src.reserve(total - src.len());
            return Ok(None);
        }
        src.advance(HEADER_LEN);
        let payload = src.split_to(len).freeze();
        Ok(Some(RawFrame { ty, payload }))
    }
}

impl Encoder<RawFrame> for FrameCodec {
    type Error = CodecError;

    fn encode(&mut self, frame: RawFrame, dst: &mut BytesMut) -> Result<(), CodecError> {
        encode_parts(frame.ty, &frame.payload, self.max_payload, dst)
    }
}

fn encode_parts(ty: u16, payload: &[u8], max: usize, dst: &mut BytesMut) -> Result<(), CodecError> {
    if payload.len() > max {
        return Err(CodecError::Oversize {
            ty,
            len: payload.len(),
            max,
        });
    }
    dst.reserve(HEADER_LEN + payload.len());
    dst.put_u16(ty);
    // Cannot truncate: len <= MAX_PAYLOAD_LEN < u32::MAX.
    dst.put_u32(payload.len() as u32);
    dst.put_slice(payload);
    Ok(())
}

/// Codec producing and consuming typed [`Message`]s.
///
/// Decoding a known message type with a malformed protobuf payload returns
/// [`CodecError::Decode`], which ends a `Framed` stream. Use [`FrameCodec`] if
/// you want to tolerate that.
#[derive(Debug, Clone, Copy, Default)]
pub struct MumbleCodec {
    inner: FrameCodec,
}

impl MumbleCodec {
    /// A codec with the default 8 MiB payload cap.
    pub fn new() -> Self {
        Self::default()
    }
}

impl Decoder for MumbleCodec {
    type Item = Message;
    type Error = CodecError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Message>, CodecError> {
        match self.inner.decode(src)? {
            None => Ok(None),
            Some(frame) => {
                let ty = frame.ty;
                match Message::decode(frame.ty, frame.payload) {
                    Ok(m) => Ok(Some(m)),
                    Err(crate::Error::Decode { source, .. }) => {
                        Err(CodecError::Decode { ty, source })
                    }
                    // Message::decode only fails with Error::Decode.
                    Err(other) => Err(CodecError::Io(std::io::Error::other(other.to_string()))),
                }
            }
        }
    }
}

impl Encoder<Message> for MumbleCodec {
    type Error = CodecError;

    fn encode(&mut self, msg: Message, dst: &mut BytesMut) -> Result<(), CodecError> {
        let (ty, payload) = msg.encode();
        encode_parts(ty, &payload, self.inner.max_payload, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto;

    fn ping(ts: u64) -> Message {
        Message::Ping(proto::Ping {
            timestamp: Some(ts),
            ..Default::default()
        })
    }

    #[test]
    fn roundtrip_multiple_frames() {
        let mut codec = MumbleCodec::new();
        let mut buf = BytesMut::new();
        let msgs = vec![
            ping(1),
            Message::UdpTunnel(Bytes::from_static(b"voice")),
            Message::ServerSync(proto::ServerSync {
                session: Some(5),
                ..Default::default()
            }),
            Message::Unknown {
                ty: 4242,
                bytes: Bytes::from_static(b"?"),
            },
        ];
        for m in &msgs {
            codec.encode(m.clone(), &mut buf).unwrap();
        }
        let mut out = Vec::new();
        while let Some(m) = codec.decode(&mut buf).unwrap() {
            out.push(m);
        }
        assert_eq!(out, msgs);
        assert!(buf.is_empty());
    }

    #[test]
    fn header_layout_is_big_endian() {
        let mut buf = BytesMut::new();
        FrameCodec::new()
            .encode(
                RawFrame {
                    ty: 0x0102,
                    payload: Bytes::from_static(&[9, 8, 7]),
                },
                &mut buf,
            )
            .unwrap();
        assert_eq!(&buf[..], &[0x01, 0x02, 0, 0, 0, 3, 9, 8, 7]);
    }

    #[test]
    fn partial_frames_byte_by_byte() {
        let mut enc = BytesMut::new();
        let mut codec = FrameCodec::new();
        codec.encode(ping(77).into(), &mut enc).unwrap();
        codec
            .encode(Message::UdpTunnel(Bytes::new()).into(), &mut enc)
            .unwrap();

        let mut buf = BytesMut::new();
        let mut frames = Vec::new();
        for b in enc.iter() {
            buf.put_u8(*b);
            if let Some(f) = codec.decode(&mut buf).unwrap() {
                frames.push(f);
            }
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].clone().decode().unwrap(), ping(77));
        assert_eq!(
            frames[1],
            RawFrame {
                ty: 1,
                payload: Bytes::new()
            }
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn oversize_incoming_is_rejected_from_header_alone() {
        let mut buf = BytesMut::new();
        buf.put_u16(9);
        buf.put_u32((MAX_PAYLOAD_LEN + 1) as u32);
        let err = FrameCodec::new().decode(&mut buf).unwrap_err();
        assert!(matches!(err, CodecError::Oversize { ty: 9, .. }));
    }

    #[test]
    fn oversize_outgoing_is_rejected() {
        let mut codec = FrameCodec::with_max_payload(4);
        let mut buf = BytesMut::new();
        let err = codec
            .encode(
                RawFrame {
                    ty: 1,
                    payload: Bytes::from_static(b"12345"),
                },
                &mut buf,
            )
            .unwrap_err();
        assert!(matches!(err, CodecError::Oversize { len: 5, max: 4, .. }));
        assert!(buf.is_empty());
        // Exactly at the cap is fine.
        codec
            .encode(
                RawFrame {
                    ty: 1,
                    payload: Bytes::from_static(b"1234"),
                },
                &mut buf,
            )
            .unwrap();
    }

    #[test]
    fn exactly_max_payload_is_accepted() {
        let mut buf = BytesMut::new();
        let payload = Bytes::from(vec![0u8; MAX_PAYLOAD_LEN]);
        FrameCodec::new()
            .encode(RawFrame { ty: 1, payload }, &mut buf)
            .unwrap();
        let f = FrameCodec::new().decode(&mut buf).unwrap().unwrap();
        assert_eq!(f.payload.len(), MAX_PAYLOAD_LEN);
    }

    #[test]
    fn mumble_codec_malformed_payload_errors() {
        let mut buf = BytesMut::new();
        FrameCodec::new()
            .encode(
                RawFrame {
                    ty: 7,
                    payload: Bytes::from_static(&[0xff, 0xff]),
                },
                &mut buf,
            )
            .unwrap();
        let err = MumbleCodec::new().decode(&mut buf).unwrap_err();
        assert!(matches!(err, CodecError::Decode { ty: 7, .. }));
    }
}
