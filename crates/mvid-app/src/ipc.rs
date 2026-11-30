//! IPC client: connects to the plugin's local socket and speaks the JSON-lines
//! protocol from [`mvid_proto::ipc`].
//!
//! The client reconnects with exponential backoff whenever the connection
//! drops (plugin disabled, Mumble restarted) and re-sends `Hello` each time.
//! Messages queued while disconnected are dropped: the controller re-syncs
//! its state on [`IpcEvent::Connected`].

use std::io;
use std::time::Duration;

use interprocess::local_socket::tokio::{Stream, prelude::*};
use interprocess::local_socket::{GenericNamespaced, Name};
use mvid_proto::Caps;
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, MAX_LINE, PluginToApp, decode_line, encode_line};
use mvid_proto::launch::LaunchTarget;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

/// Map a socket name (as produced by `mvid_proto::launch::ipc_socket_name`)
/// to an `interprocess` name. Must match the plugin's mapping exactly:
/// `GenericNamespaced` (Linux abstract namespace, Windows `\\.\pipe\<name>`,
/// and a socket file under `/tmp` on macOS/BSD, emulated by `interprocess`).
pub fn socket_name(name: &str) -> io::Result<Name<'static>> {
    name.to_string().to_ns_name::<GenericNamespaced>()
}

/// Refuse a local-socket peer that runs as another OS user.
///
/// The socket names are predictable and live in shared namespaces (`/tmp` on
/// macOS, the Linux abstract namespace), so another local user could bind
/// them first: as a fake plugin it would feed us a root tag naming its own
/// bridge and learn our token; as a fake app instance it would receive the
/// forwarded launch URL with the plugin token. Checking the peer's effective
/// uid (getpeereid / SO_PEERCRED) rules both out on Unix.
///
/// Windows named pipes are not checked here (pipe names are global there
/// too; see the module docs of `single_instance`).
pub fn check_peer_is_same_user(stream: &Stream) -> io::Result<()> {
    #[cfg(unix)]
    {
        let creds = stream.peer_creds()?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let ours = unsafe { libc::geteuid() };
        match creds.euid() {
            Some(uid) if uid == ours => Ok(()),
            Some(uid) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("socket peer runs as another user (uid {uid}, we are {ours})"),
            )),
            None => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot determine the socket peer's user",
            )),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = stream;
        Ok(())
    }
}

/// Events from the IPC client.
#[derive(Clone, Debug, PartialEq)]
pub enum IpcEvent {
    /// Socket connected and `Hello` sent (wait for `Welcome`).
    Connected,
    /// Connection lost or could not be established.
    Disconnected { reason: String },
    /// A message from the plugin.
    Message(PluginToApp),
}

/// Backoff settings.
#[derive(Clone, Debug)]
pub struct Backoff {
    pub initial: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(250),
            max: Duration::from_secs(5),
        }
    }
}

/// Handle to the running IPC client task.
pub struct IpcClient {
    tx: mpsc::UnboundedSender<AppToPlugin>,
    target: watch::Sender<LaunchTarget>,
    task: tokio::task::JoinHandle<()>,
}

impl IpcClient {
    /// Spawn the client on the current tokio runtime.
    pub fn spawn(
        target: LaunchTarget,
        caps: Caps,
        backoff: Backoff,
        events: mpsc::UnboundedSender<IpcEvent>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (target_tx, target_rx) = watch::channel(target);
        let task = tokio::spawn(run(target_rx, caps, backoff, rx, events));
        Self {
            tx,
            target: target_tx,
            task,
        }
    }

    /// Queue a message for the plugin (dropped if not connected).
    pub fn send(&self, msg: AppToPlugin) {
        let _ = self.tx.send(msg);
    }

    /// Switch to a new launch target (new token / socket); reconnects.
    pub fn set_target(&self, target: LaunchTarget) {
        self.target.send_replace(target);
    }

    /// Current launch target.
    pub fn target(&self) -> LaunchTarget {
        self.target.borrow().clone()
    }

    /// Stop the client task.
    pub fn abort(&self) {
        self.task.abort();
    }
}

impl Drop for IpcClient {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Read one `\n`-terminated line of at most `max` bytes into `buf` (without
/// the newline). Returns `Ok(false)` on clean EOF.
pub async fn read_line_limited<R: AsyncBufRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    max: usize,
) -> io::Result<bool> {
    buf.clear();
    loop {
        let avail = r.fill_buf().await?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(false);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "partial line"));
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > max {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
            }
            buf.extend_from_slice(&avail[..pos]);
            r.consume(pos + 1);
            return Ok(true);
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        r.consume(n);
        if buf.len() > max {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
    }
}

async fn run(
    mut target: watch::Receiver<LaunchTarget>,
    caps: Caps,
    backoff: Backoff,
    mut rx: mpsc::UnboundedReceiver<AppToPlugin>,
    events: mpsc::UnboundedSender<IpcEvent>,
) {
    let mut delay = backoff.initial;
    loop {
        let t = target.borrow_and_update().clone();
        let started = tokio::time::Instant::now();
        let reason = match connect(&t).await {
            Ok(stream) => {
                // Drop anything queued while disconnected.
                while rx.try_recv().is_ok() {}
                session(&t, &caps, stream, &mut rx, &mut target, &events).await
            }
            Err(e) => format!("connect {}: {e}", t.ipc),
        };
        if events.is_closed() {
            return;
        }
        let _ = events.send(IpcEvent::Disconnected {
            reason: reason.clone(),
        });
        if started.elapsed() > Duration::from_secs(5) {
            delay = backoff.initial;
        }
        tracing::debug!(%reason, ?delay, "ipc disconnected; retrying");
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            r = target.changed() => {
                if r.is_err() { return; }
                delay = backoff.initial;
                continue;
            }
        }
        delay = (delay * 2).min(backoff.max);
    }
}

async fn connect(t: &LaunchTarget) -> io::Result<Stream> {
    let name = socket_name(&t.ipc)?;
    let stream = tokio::time::timeout(Duration::from_secs(3), Stream::connect(name))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))??;
    // Never send the token to (or take a root tag from) another user's socket.
    check_peer_is_same_user(&stream)?;
    Ok(stream)
}

async fn write_msg<W: AsyncWrite + Unpin>(send: &mut W, msg: &AppToPlugin) -> io::Result<()> {
    send.write_all(&encode_line(msg)).await?;
    send.flush().await
}

async fn session(
    t: &LaunchTarget,
    caps: &Caps,
    stream: Stream,
    rx: &mut mpsc::UnboundedReceiver<AppToPlugin>,
    target: &mut watch::Receiver<LaunchTarget>,
    events: &mpsc::UnboundedSender<IpcEvent>,
) -> String {
    let hello = AppToPlugin::Hello {
        ipc_version: IPC_VERSION,
        token: t.token.clone(),
        app_version: crate::APP_VERSION.to_string(),
        caps: caps.clone(),
    };
    // `&Stream` implements both AsyncRead and AsyncWrite.
    let mut send = &stream;
    if let Err(e) = write_msg(&mut send, &hello).await {
        return format!("send hello: {e}");
    }
    tracing::info!(ipc = %t.ipc, "connected to plugin");
    let _ = events.send(IpcEvent::Connected);
    let mut reader = BufReader::new(&stream);
    let mut line = Vec::with_capacity(4096);
    loop {
        tokio::select! {
            r = read_line_limited(&mut reader, &mut line, MAX_LINE) => match r {
                Ok(true) => {
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    match decode_line::<PluginToApp>(&line) {
                        Ok(msg) => {
                            if events.send(IpcEvent::Message(msg)).is_err() {
                                return "app shutting down".into();
                            }
                        }
                        Err(e) => tracing::warn!(error = %e, "bad message from plugin ignored"),
                    }
                }
                Ok(false) => return "plugin closed the connection".into(),
                Err(e) => return format!("read: {e}"),
            },
            m = rx.recv() => match m {
                Some(msg) => {
                    if let Err(e) = write_msg(&mut send, &msg).await {
                        return format!("write: {e}");
                    }
                }
                None => {
                    let _ = write_msg(&mut send, &AppToPlugin::Bye).await;
                    return "app shutting down".into();
                }
            },
            r = target.changed() => {
                if r.is_err() {
                    return "app shutting down".into();
                }
                return "launch target changed".into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interprocess::local_socket::ListenerOptions;
    use interprocess::local_socket::tokio::Listener;
    use mvid_proto::Signal;
    use mvid_proto::ipc::PeerInfo;

    fn unique_name(tag: &str) -> String {
        format!(
            "mvid-test-{tag}-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        )
    }

    fn listen(name: &str) -> Listener {
        ListenerOptions::new()
            .name(socket_name(name).unwrap())
            .try_overwrite(true)
            .create_tokio()
            .unwrap()
    }

    async fn next_event(rx: &mut mpsc::UnboundedReceiver<IpcEvent>) -> IpcEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out waiting for ipc event")
            .expect("channel closed")
    }

    /// Fake plugin: accepts, checks the Hello token, sends a snapshot, echoes
    /// a Send back as a Signal, then closes; the client must reconnect.
    #[tokio::test]
    async fn talks_to_fake_plugin_and_reconnects() {
        let name = unique_name("ok");
        let listener = listen(&name);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let client = IpcClient::spawn(
            LaunchTarget {
                ipc: name.clone(),
                token: "secret".into(),
                watch: None,
            },
            Caps {
                p2p: true,
                sfu: true,
                codecs: vec!["vp8".into()],
            },
            Backoff {
                initial: Duration::from_millis(20),
                max: Duration::from_millis(100),
            },
            ev_tx,
        );

        for round in 0..2 {
            let conn = listener.accept().await.unwrap();
            let mut send = &conn;
            let mut reader = BufReader::new(&conn);
            let mut line = Vec::new();
            assert!(
                read_line_limited(&mut reader, &mut line, MAX_LINE)
                    .await
                    .unwrap()
            );
            match decode_line::<AppToPlugin>(&line).unwrap() {
                AppToPlugin::Hello {
                    token,
                    ipc_version,
                    caps,
                    ..
                } => {
                    assert_eq!(token, "secret");
                    assert_eq!(ipc_version, IPC_VERSION);
                    assert!(caps.p2p && caps.sfu);
                }
                other => panic!("expected hello, got {other:?}"),
            }
            assert_eq!(next_event(&mut ev_rx).await, IpcEvent::Connected);
            let welcome = PluginToApp::Welcome {
                ipc_version: IPC_VERSION,
                plugin_version: "test".into(),
                mumble_pid: None,
            };
            let chan = PluginToApp::Channel {
                channel_id: 3,
                channel_name: "Lobby".into(),
                users: vec![PeerInfo {
                    session: 1,
                    name: "me".into(),
                    is_local: true,
                    ..Default::default()
                }],
            };
            send.write_all(&encode_line(&welcome)).await.unwrap();
            send.write_all(b"\n").await.unwrap(); // blank lines are ignored
            send.write_all(b"{not json}\n").await.unwrap(); // bad lines are ignored
            send.write_all(&encode_line(&chan)).await.unwrap();
            assert_eq!(next_event(&mut ev_rx).await, IpcEvent::Message(welcome));
            assert_eq!(next_event(&mut ev_rx).await, IpcEvent::Message(chan));

            // App -> plugin.
            client.send(AppToPlugin::Send {
                req: round,
                to: vec![2],
                signal: Signal::Bye { sid: 9 },
                reliable: true,
            });
            assert!(
                read_line_limited(&mut reader, &mut line, MAX_LINE)
                    .await
                    .unwrap()
            );
            assert!(matches!(
                decode_line::<AppToPlugin>(&line).unwrap(),
                AppToPlugin::Send { req, .. } if req == round
            ));
            // Plugin goes away.
            drop(reader);
            drop(conn);
            assert!(matches!(
                next_event(&mut ev_rx).await,
                IpcEvent::Disconnected { .. }
            ));
        }
        client.abort();
    }

    #[tokio::test]
    async fn reports_disconnected_when_no_plugin() {
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let _client = IpcClient::spawn(
            LaunchTarget {
                ipc: unique_name("none"),
                token: "t".into(),
                watch: None,
            },
            Caps::default(),
            Backoff::default(),
            ev_tx,
        );
        assert!(matches!(
            next_event(&mut ev_rx).await,
            IpcEvent::Disconnected { .. }
        ));
    }

    /// Our own listener passes the same-user check.
    #[tokio::test]
    async fn same_user_peer_passes() {
        let name = unique_name("creds");
        let listener = listen(&name);
        let acc = tokio::spawn(async move { listener.accept().await.unwrap() });
        let c = Stream::connect(socket_name(&name).unwrap()).await.unwrap();
        check_peer_is_same_user(&c).unwrap();
        let s = acc.await.unwrap();
        check_peer_is_same_user(&s).unwrap();
    }

    #[tokio::test]
    async fn line_limit() {
        let data = b"short\nthis line is too long\n".to_vec();
        let mut r = BufReader::new(&data[..]);
        let mut buf = Vec::new();
        assert!(read_line_limited(&mut r, &mut buf, 8).await.unwrap());
        assert_eq!(buf, b"short");
        assert!(read_line_limited(&mut r, &mut buf, 8).await.is_err());
        let mut r = BufReader::new(&b""[..]);
        assert!(!read_line_limited(&mut r, &mut buf, 8).await.unwrap());
    }
}
