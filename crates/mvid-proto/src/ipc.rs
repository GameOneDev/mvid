//! IPC between `mvid-plugin` (inside Mumble) and `mvid-app` (companion).
//!
//! Transport: a local socket (Unix domain socket / Windows named pipe, via the
//! `interprocess` crate, namespaced name from [`crate::launch::ipc_socket_name`]).
//! The **plugin listens**, the app connects. Framing: one JSON object per line
//! (UTF-8, `\n` terminated), see [`encode_line`] / [`decode_line`].
//!
//! Handshake: the app's first message must be [`AppToPlugin::Hello`] carrying
//! the token the plugin generated and passed in the launch args / URL. The
//! plugin closes connections with a wrong token. The plugin then sends
//! [`PluginToApp::Welcome`] followed by a full state snapshot (`Server`,
//! `Channel`, `RootTag`). Only one app connection is active at a time; a new
//! authenticated connection replaces the old one.

use serde::{Deserialize, Serialize};

use crate::Signal;

/// Version of this IPC schema. Bumped on incompatible changes.
pub const IPC_VERSION: u16 = 1;

/// Max accepted line length (bytes). Larger lines are a protocol error.
pub const MAX_LINE: usize = 256 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct PeerInfo {
    /// Mumble session id (valid for this connection only; may be reused).
    pub session: u32,
    pub name: String,
    /// Lowercase hex SHA-1 of the user's certificate; empty if none.
    pub hash: String,
    /// This user runs mvid-plugin (answered our Hello).
    pub capable: bool,
    /// This user's companion app is connected (from their Hello).
    pub app: bool,
    /// Latest published state.
    pub screen: bool,
    pub camera: bool,
    /// The screen share carries computer audio (from the peer's latest
    /// `State`; false for older versions).
    #[serde(default)]
    pub screen_audio: bool,
    /// This is us.
    pub is_local: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TagStatus {
    /// Root description read; `bridge_hash` is set if it carries a tag.
    Read,
    /// Root description is too long to be sent inline and is not cached
    /// (`MUMBLE_EC_UNSYNCHRONIZED_BLOB`). Hovering the root channel in Mumble
    /// once loads it.
    Unsynchronized,
    /// Not connected / not yet synchronized.
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginToApp {
    Welcome {
        ipc_version: u16,
        plugin_version: String,
        /// PID of the Mumble process the plugin runs in, so screen-share
        /// audio can leave Mumble out. `None` from older plugins.
        #[serde(default)]
        mumble_pid: Option<u32>,
    },
    /// Connection state. Sent on change and in the initial snapshot.
    Server {
        /// True once the connection is synchronized (ServerSync received).
        connected: bool,
        /// `getServerHash` — opaque per-server key (use for pinning/caching).
        server_hash: Option<String>,
        local_session: Option<u32>,
        local_name: Option<String>,
        local_hash: Option<String>,
    },
    /// The local user's current channel and everyone in it (including us).
    Channel {
        channel_id: u32,
        channel_name: String,
        users: Vec<PeerInfo>,
    },
    /// Result of reading the root channel description for a bridge tag.
    RootTag {
        bridge_hash: Option<String>,
        status: TagStatus,
    },
    /// A signal for the app (see [`Signal::is_for_app`]). `from_hash` is the
    /// sender's certificate hash as reported by Mumble *at receipt time* — use
    /// it for every trust decision (session ids get reused).
    Signal {
        from: u32,
        from_hash: String,
        from_name: String,
        signal: Signal,
    },
    /// A reliable send gave up for these receivers.
    SendFailed { msg_id: u32, to: Vec<u32> },
    /// Reply to [`AppToPlugin::Send`] with the transport message id.
    Queued { req: u64, msg_id: u32 },
    /// Reply to [`AppToPlugin::Send`] when the plugin refused it (not
    /// connected, plugin-owned signal such as `Hello`/`State`/`Ack`, encoding
    /// error, no valid receivers, ...).
    SendRejected { req: u64, reason: String },
    /// Plugin is shutting down (Mumble exiting or plugin disabled).
    Shutdown,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppToPlugin {
    Hello {
        ipc_version: u16,
        token: String,
        app_version: String,
        caps: crate::Caps,
    },
    /// Send a signal to Mumble sessions via plugin data. `req` is echoed in
    /// [`PluginToApp::Queued`].
    Send {
        req: u64,
        to: Vec<u32>,
        signal: Signal,
        reliable: bool,
    },
    /// What we publish now; the plugin broadcasts `State` to the channel and
    /// posts a log line.
    SetState {
        screen: bool,
        camera: bool,
        /// The screen share carries computer audio.
        #[serde(default)]
        screen_audio: bool,
    },
    /// Post an HTML line to the Mumble chat log (local only).
    Log { html: String },
    /// Ask the plugin to re-read the root description and re-send snapshots.
    Refresh,
    /// App is quitting.
    Bye,
}

/// Encode one message as a JSON line (with trailing `\n`).
pub fn encode_line<T: Serialize>(msg: &T) -> Vec<u8> {
    let mut v = serde_json::to_vec(msg).expect("IPC types always serialize");
    v.push(b'\n');
    v
}

/// Decode one JSON line (trailing whitespace allowed).
pub fn decode_line<'a, T: Deserialize<'a>>(line: &'a [u8]) -> Result<T, crate::ProtoError> {
    if line.len() > MAX_LINE {
        return Err(crate::ProtoError::Decode("IPC line too long".into()));
    }
    serde_json::from_slice(line.trim_ascii_end())
        .map_err(|e| crate::ProtoError::Decode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Caps, StreamKind};

    #[test]
    fn roundtrip() {
        let m = AppToPlugin::Send {
            req: 3,
            to: vec![1, 2],
            signal: Signal::Watch {
                sid: 5,
                kind: StreamKind::Screen,
            },
            reliable: true,
        };
        let line = encode_line(&m);
        assert_eq!(*line.last().unwrap(), b'\n');
        assert_eq!(decode_line::<AppToPlugin>(&line).unwrap(), m);

        let h = AppToPlugin::Hello {
            ipc_version: IPC_VERSION,
            token: "t".into(),
            app_version: "0.1".into(),
            caps: Caps {
                p2p: true,
                sfu: true,
                codecs: vec!["vp8".into()],
            },
        };
        assert_eq!(decode_line::<AppToPlugin>(&encode_line(&h)).unwrap(), h);

        let p = PluginToApp::Channel {
            channel_id: 0,
            channel_name: "Root".into(),
            users: vec![PeerInfo {
                session: 1,
                name: "a".into(),
                ..Default::default()
            }],
        };
        assert_eq!(decode_line::<PluginToApp>(&encode_line(&p)).unwrap(), p);
        let s = String::from_utf8(encode_line(&p)).unwrap();
        assert!(s.contains("\"type\":\"channel\""));
    }

    #[test]
    fn older_messages_decode_with_defaults() {
        let w: PluginToApp =
            decode_line(br#"{"type":"welcome","ipc_version":1,"plugin_version":"0.1"}"#).unwrap();
        assert_eq!(
            w,
            PluginToApp::Welcome {
                ipc_version: 1,
                plugin_version: "0.1".into(),
                mumble_pid: None
            }
        );
        let s: AppToPlugin =
            decode_line(br#"{"type":"set_state","screen":true,"camera":false}"#).unwrap();
        assert_eq!(
            s,
            AppToPlugin::SetState {
                screen: true,
                camera: false,
                screen_audio: false
            }
        );
        let p: PeerInfo = serde_json::from_str(
            r#"{"session":1,"name":"a","hash":"","capable":true,"app":true,"screen":true,"camera":false,"is_local":false}"#,
        )
        .unwrap();
        assert!(p.screen && !p.screen_audio);
    }
}
