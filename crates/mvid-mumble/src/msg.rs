//! Mumble TCP message types and the typed [`Message`] enum.
//!
//! Every message on a Mumble control (TLS/TCP) connection is a `(type, payload)`
//! pair. For all types except `UDPTunnel` the payload is a protobuf message from
//! `Mumble.proto` (see [`crate::proto`]); `UDPTunnel` carries a raw voice packet.

use bytes::Bytes;
use prost::Message as _;

use crate::error::{Error, Result};
use crate::proto;

macro_rules! message_types {
    ($( $(#[$doc:meta])* $name:ident = $id:literal ),* $(,)?) => {
        /// Mumble TCP message type ids (`MumbleProtocol.h`).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr(u16)]
        pub enum MessageType {
            $( $(#[$doc])* $name = $id, )*
        }

        impl MessageType {
            /// All known message types, in id order.
            pub const ALL: &'static [MessageType] = &[$(MessageType::$name),*];

            /// The upstream name of the message type (e.g. `"UserState"`).
            pub fn name(self) -> &'static str {
                match self { $( MessageType::$name => stringify!($name), )* }
            }
        }

        impl TryFrom<u16> for MessageType {
            type Error = u16;

            /// Converts a wire id into a [`MessageType`]; returns the id back
            /// if it is unknown.
            fn try_from(v: u16) -> std::result::Result<Self, u16> {
                match v {
                    $( $id => Ok(MessageType::$name), )*
                    other => Err(other),
                }
            }
        }
    };
}

message_types! {
    /// Protocol/client version exchange.
    Version = 0,
    /// Voice packet tunnelled over TCP (raw bytes, not protobuf).
    UdpTunnel = 1,
    /// Client credentials.
    Authenticate = 2,
    /// Keepalive / latency.
    Ping = 3,
    /// Connection refused by the server.
    Reject = 4,
    /// Server finished sending initial state.
    ServerSync = 5,
    /// A channel was removed.
    ChannelRemove = 6,
    /// Channel created or updated.
    ChannelState = 7,
    /// A user disconnected or was kicked/banned.
    UserRemove = 8,
    /// User connected or updated.
    UserState = 9,
    /// Ban list query/update.
    BanList = 10,
    /// Text chat message.
    TextMessage = 11,
    /// An operation was denied.
    PermissionDenied = 12,
    /// Channel ACL query/update.
    Acl = 13,
    /// Registered user lookup.
    QueryUsers = 14,
    /// Voice crypto key setup.
    CryptSetup = 15,
    /// Context menu action registration.
    ContextActionModify = 16,
    /// Context menu action invocation.
    ContextAction = 17,
    /// Registered user list.
    UserList = 18,
    /// Whisper/shout target setup.
    VoiceTarget = 19,
    /// Permission query/answer.
    PermissionQuery = 20,
    /// Audio codec negotiation.
    CodecVersion = 21,
    /// User statistics.
    UserStats = 22,
    /// Request for large blobs (comments, descriptions, textures).
    RequestBlob = 23,
    /// Server configuration.
    ServerConfig = 24,
    /// Suggested client configuration.
    SuggestConfig = 25,
    /// Plugin data between clients.
    PluginDataTransmission = 26,
}

impl From<MessageType> for u16 {
    fn from(t: MessageType) -> u16 {
        t as u16
    }
}

impl std::fmt::Display for MessageType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

macro_rules! messages {
    ($( $variant:ident ( $ty:ty ) ),* $(,)?) => {
        /// A decoded Mumble control message.
        ///
        /// Protobuf messages are carried as the prost-generated structs from
        /// [`crate::proto`]. `UdpTunnel` is raw bytes. Anything with an id not
        /// listed in [`MessageType`] decodes as [`Message::Unknown`].
        #[derive(Debug, Clone, PartialEq)]
        pub enum Message {
            /// Voice packet tunnelled over TCP (raw, opaque bytes).
            UdpTunnel(Bytes),
            $(
                #[doc = concat!("`", stringify!($variant), "` protobuf message.")]
                $variant($ty),
            )*
            /// A message with a type id this crate does not know.
            Unknown {
                /// Wire type id.
                ty: u16,
                /// Raw payload.
                bytes: Bytes,
            },
        }

        impl Message {
            /// The wire type id of this message.
            pub fn type_id(&self) -> u16 {
                match self {
                    Message::UdpTunnel(_) => MessageType::UdpTunnel as u16,
                    $( Message::$variant(_) => MessageType::$variant as u16, )*
                    Message::Unknown { ty, .. } => *ty,
                }
            }

            /// The [`MessageType`], or `None` for [`Message::Unknown`].
            pub fn message_type(&self) -> Option<MessageType> {
                MessageType::try_from(self.type_id()).ok()
            }

            /// Encodes the message into `(type id, payload bytes)`.
            pub fn encode(&self) -> (u16, Bytes) {
                let payload = match self {
                    Message::UdpTunnel(b) => b.clone(),
                    $( Message::$variant(m) => Bytes::from(m.encode_to_vec()), )*
                    Message::Unknown { bytes, .. } => bytes.clone(),
                };
                (self.type_id(), payload)
            }

            /// Length in bytes of the encoded payload (without the 6-byte header).
            pub fn encoded_len(&self) -> usize {
                match self {
                    Message::UdpTunnel(b) => b.len(),
                    $( Message::$variant(m) => m.encoded_len(), )*
                    Message::Unknown { bytes, .. } => bytes.len(),
                }
            }

            /// Decodes a payload of wire type `ty`.
            ///
            /// Unknown type ids yield [`Message::Unknown`]; a malformed protobuf
            /// payload yields [`Error::Decode`].
            pub fn decode(ty: u16, payload: Bytes) -> Result<Message> {
                let Ok(mt) = MessageType::try_from(ty) else {
                    return Ok(Message::Unknown { ty, bytes: payload });
                };
                let map = |source| Error::Decode { ty, source };
                Ok(match mt {
                    MessageType::UdpTunnel => Message::UdpTunnel(payload),
                    $( MessageType::$variant => Message::$variant(<$ty>::decode(payload).map_err(map)?), )*
                })
            }
        }

        $(
            impl From<$ty> for Message {
                fn from(m: $ty) -> Message {
                    Message::$variant(m)
                }
            }
        )*
    };
}

messages! {
    Version(proto::Version),
    Authenticate(proto::Authenticate),
    Ping(proto::Ping),
    Reject(proto::Reject),
    ServerSync(proto::ServerSync),
    ChannelRemove(proto::ChannelRemove),
    ChannelState(proto::ChannelState),
    UserRemove(proto::UserRemove),
    UserState(proto::UserState),
    BanList(proto::BanList),
    TextMessage(proto::TextMessage),
    PermissionDenied(proto::PermissionDenied),
    Acl(proto::Acl),
    QueryUsers(proto::QueryUsers),
    CryptSetup(proto::CryptSetup),
    ContextActionModify(proto::ContextActionModify),
    ContextAction(proto::ContextAction),
    UserList(proto::UserList),
    VoiceTarget(proto::VoiceTarget),
    PermissionQuery(proto::PermissionQuery),
    CodecVersion(proto::CodecVersion),
    UserStats(proto::UserStats),
    RequestBlob(proto::RequestBlob),
    ServerConfig(proto::ServerConfig),
    SuggestConfig(proto::SuggestConfig),
    PluginDataTransmission(proto::PluginDataTransmission),
}

impl Message {
    /// A short name for logging (e.g. `"UserState"` or `"Unknown(99)"`).
    pub fn name(&self) -> std::borrow::Cow<'static, str> {
        match self.message_type() {
            Some(t) => t.name().into(),
            None => format!("Unknown({})", self.type_id()).into(),
        }
    }
}

/// Mumble version encoding helpers.
///
/// Mumble encodes versions in two ways: the legacy `version_v1`
/// (`major << 16 | minor << 8 | patch`, each component 8 bits) and since 1.5
/// `version_v2` (`major << 48 | minor << 32 | patch << 16`, 16 bits each).
pub mod version {
    /// Encodes `major.minor.patch` as a legacy `version_v1` value.
    /// Components are saturated to 8 bits.
    pub const fn v1(major: u16, minor: u16, patch: u16) -> u32 {
        const fn c(x: u16) -> u32 {
            if x > 0xff { 0xff } else { x as u32 }
        }
        (c(major) << 16) | (c(minor) << 8) | c(patch)
    }

    /// Encodes `major.minor.patch` as a 1.5+ `version_v2` value.
    pub const fn v2(major: u16, minor: u16, patch: u16) -> u64 {
        ((major as u64) << 48) | ((minor as u64) << 32) | ((patch as u64) << 16)
    }

    /// Decodes a `version_v1` value into `(major, minor, patch)`.
    pub const fn from_v1(v: u32) -> (u16, u16, u16) {
        (
            ((v >> 16) & 0xffff) as u16,
            ((v >> 8) & 0xff) as u16,
            (v & 0xff) as u16,
        )
    }

    /// Decodes a `version_v2` value into `(major, minor, patch)`.
    pub const fn from_v2(v: u64) -> (u16, u16, u16) {
        (
            ((v >> 48) & 0xffff) as u16,
            ((v >> 32) & 0xffff) as u16,
            ((v >> 16) & 0xffff) as u16,
        )
    }

    /// Mumble 1.5.0 as `version_v1` (what this crate advertises).
    pub const MUMBLE_1_5_V1: u32 = v1(1, 5, 0);
    /// Mumble 1.5.0 as `version_v2` (what this crate advertises).
    pub const MUMBLE_1_5_V2: u64 = v2(1, 5, 0);
}

/// Builds a `Version` message advertising Mumble 1.5.0 (both `version_v1` and
/// `version_v2`), with the given release string and this machine's OS.
pub fn version_message(release: &str) -> proto::Version {
    proto::Version {
        version_v1: Some(version::MUMBLE_1_5_V1),
        version_v2: Some(version::MUMBLE_1_5_V2),
        release: Some(release.to_owned()),
        os: Some(std::env::consts::OS.to_owned()),
        os_version: Some(std::env::consts::ARCH.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_type_ids() {
        assert_eq!(MessageType::try_from(0), Ok(MessageType::Version));
        assert_eq!(MessageType::try_from(9), Ok(MessageType::UserState));
        assert_eq!(
            MessageType::try_from(26),
            Ok(MessageType::PluginDataTransmission)
        );
        assert_eq!(MessageType::try_from(27), Err(27));
        for (i, t) in MessageType::ALL.iter().enumerate() {
            assert_eq!(*t as u16, i as u16);
            assert_eq!(MessageType::try_from(i as u16), Ok(*t));
        }
    }

    #[test]
    fn plugin_data_roundtrip() {
        let m = Message::PluginDataTransmission(proto::PluginDataTransmission {
            sender_session: Some(7),
            receiver_sessions: vec![1, 2, 300],
            data: Some(vec![0, 1, 2, 255]),
            data_id: Some("mvid/hello".into()),
        });
        let (ty, payload) = m.encode();
        assert_eq!(ty, 26);
        assert_eq!(payload.len(), m.encoded_len());
        let back = Message::decode(ty, payload).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn user_state_roundtrip_keeps_presence() {
        let m = Message::UserState(proto::UserState {
            session: Some(3),
            channel_id: Some(0),
            self_deaf: Some(false),
            hash: Some("ab".repeat(20)),
            ..Default::default()
        });
        let (ty, payload) = m.encode();
        assert_eq!(ty, 9);
        let Message::UserState(us) = Message::decode(ty, payload).unwrap() else {
            panic!("wrong variant");
        };
        // proto2 presence: explicitly-set default values survive.
        assert_eq!(us.channel_id, Some(0));
        assert_eq!(us.self_deaf, Some(false));
        assert_eq!(us.name, None);
        assert_eq!(us.self_mute, None);
    }

    #[test]
    fn udp_tunnel_and_unknown_are_raw() {
        let raw = Bytes::from_static(b"\x80\x01opaque");
        assert_eq!(
            Message::decode(1, raw.clone()).unwrap(),
            Message::UdpTunnel(raw.clone())
        );
        let m = Message::decode(99, raw.clone()).unwrap();
        assert_eq!(
            m,
            Message::Unknown {
                ty: 99,
                bytes: raw.clone()
            }
        );
        assert_eq!(m.encode(), (99, raw));
        assert_eq!(m.name(), "Unknown(99)");
    }

    #[test]
    fn malformed_protobuf_is_error() {
        let err = Message::decode(9, Bytes::from_static(&[0xff, 0xff, 0xff])).unwrap_err();
        assert!(matches!(err, Error::Decode { ty: 9, .. }));
    }

    #[test]
    fn version_encoding() {
        assert_eq!(version::MUMBLE_1_5_V1, (1 << 16) | (5 << 8));
        assert_eq!(version::MUMBLE_1_5_V2, (1u64 << 48) | (5u64 << 32));
        assert_eq!(version::from_v1(version::v1(1, 4, 287)), (1, 4, 255));
        assert_eq!(version::from_v2(version::v2(1, 5, 857)), (1, 5, 857));
    }
}
