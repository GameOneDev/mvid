//! Local-socket IPC server for `mvid-app` (JSON lines, see `mvid_proto::ipc`).
//!
//! The plugin listens on a namespaced local socket
//! (`ipc_socket_name(user, instance)`, instance 0..N so several Mumble
//! instances can coexist). A client must send `AppToPlugin::Hello` with the
//! right token within the auth timeout or it is dropped. Authenticated
//! connections are handed to the worker as [`IpcEvent::Authenticated`]; the
//! worker keeps at most one active and drops the others.
//!
//! On Unix the peer must also run as the same user (checked with the socket's
//! peer credentials before anything is read): on Linux the namespaced name is
//! an abstract socket, which has no file permissions at all.
//!
//! An app with the right token but another IPC version gets a `Welcome`
//! carrying our version before the connection is closed, so it can tell the
//! user to update instead of reconnecting forever.

// `split` is deprecated upstream in favour of sharing `&Stream`; we keep the
// halves because each connection's reader and writer live in separate tasks,
// and both halves are always dropped together, which closes the socket.
#![allow(deprecated)]

use std::io;
use std::time::Duration;

use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::tokio::{Listener, SendHalf, Stream};
use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Name};
use mvid_proto::Caps;
use mvid_proto::ipc::{AppToPlugin, IPC_VERSION, MAX_LINE, PluginToApp, decode_line, encode_line};
use mvid_proto::launch::ipc_socket_name;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::util::ct_eq;

/// Max queued outgoing messages per app connection before it is considered
/// stuck and dropped.
pub const OUT_QUEUE: usize = 4096;
/// A single write to the app taking longer than this drops the connection.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Events from IPC tasks to the worker loop.
#[derive(Debug)]
pub enum IpcEvent {
    /// A client presented the right token.
    Authenticated {
        /// Connection id.
        id: u64,
        /// Capabilities the app announced.
        caps: Caps,
        /// App version string.
        app_version: String,
        /// Queue for messages to the app.
        tx: mpsc::Sender<PluginToApp>,
        /// Dropping this closes the connection.
        close: oneshot::Sender<()>,
        /// The writer task (finishes after flushing once `tx` is dropped).
        writer: tokio::task::JoinHandle<()>,
    },
    /// A message from an authenticated connection.
    Message {
        /// Connection id.
        id: u64,
        /// The message.
        msg: AppToPlugin,
    },
    /// An authenticated connection closed.
    Closed {
        /// Connection id.
        id: u64,
    },
}

fn ns_name(s: &str) -> io::Result<Name<'static>> {
    Ok(s.to_ns_name::<GenericNamespaced>()?.into_owned())
}

/// Bind the first free instance name. Returns the listener and its name.
///
/// An `AddrInUse` name is probed: if nothing accepts connections there it is
/// a stale socket from a crashed process and is reclaimed.
pub async fn bind(user: &str, instances: u32) -> Option<(Listener, String)> {
    for instance in 0..instances {
        let name_str = ipc_socket_name(user, instance);
        let name = match ns_name(&name_str) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(error = %e, name = name_str, "invalid IPC socket name");
                return None;
            }
        };
        match ListenerOptions::new().name(name.clone()).create_tokio() {
            Ok(l) => {
                tracing::info!(name = name_str, "IPC listening");
                return Some((l, name_str));
            }
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                let live = matches!(
                    tokio::time::timeout(Duration::from_millis(300), Stream::connect(name.clone()))
                        .await,
                    Ok(Ok(_))
                );
                if live {
                    tracing::debug!(name = name_str, "IPC name in use by a live instance");
                    continue;
                }
                match ListenerOptions::new()
                    .name(name)
                    .try_overwrite(true)
                    .max_spin_time(Duration::from_millis(200))
                    .create_tokio()
                {
                    Ok(l) => {
                        tracing::info!(name = name_str, "IPC listening (reclaimed stale socket)");
                        return Some((l, name_str));
                    }
                    Err(e) => tracing::warn!(error = %e, name = name_str, "IPC bind failed"),
                }
            }
            Err(e) => tracing::warn!(error = %e, name = name_str, "IPC bind failed"),
        }
    }
    None
}

/// Accept connections forever, spawning one task per connection.
pub async fn accept_loop(
    listener: Listener,
    token: String,
    auth_timeout: Duration,
    events: mpsc::UnboundedSender<IpcEvent>,
) {
    let mut next_id = 1u64;
    loop {
        match listener.accept().await {
            Ok(stream) => {
                let id = next_id;
                next_id += 1;
                tracing::debug!(id, "IPC connection");
                tokio::spawn(connection(
                    id,
                    stream,
                    token.clone(),
                    auth_timeout,
                    events.clone(),
                ));
            }
            Err(e) => {
                tracing::warn!(error = %e, "IPC accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Read one `\n`-terminated line of at most [`MAX_LINE`] bytes into `buf`.
/// Returns `Ok(false)` on EOF.
pub async fn read_line<R: AsyncBufRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<bool> {
    buf.clear();
    let n = (&mut *r)
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', buf)
        .await?;
    if n == 0 {
        return Ok(false);
    }
    if buf.len() > MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC line too long",
        ));
    }
    Ok(true)
}

/// Ends a connection when dropped. Dropping the split halves of a Windows
/// pipe neither flushes nor closes it (the app would not see EOF), so there
/// this disconnects the pipe explicitly; elsewhere it does nothing.
struct Closer {
    #[cfg(windows)]
    pipe: Option<std::sync::Arc<std::os::windows::io::OwnedHandle>>,
}

impl Closer {
    #[cfg_attr(not(windows), allow(unused_variables))]
    fn new(stream: &Stream) -> Self {
        Self {
            #[cfg(windows)]
            pipe: {
                use std::os::windows::io::AsHandle;
                let Stream::NamedPipe(s) = stream;
                s.inner()
                    .as_handle()
                    .try_clone_to_owned()
                    .ok()
                    .map(std::sync::Arc::new)
            },
        }
    }

    /// Wait up to `budget` for the app to read what was written, then close.
    #[cfg_attr(not(windows), allow(unused_variables))]
    async fn close(self, budget: Duration) {
        #[cfg(windows)]
        if let Some(h) = self.pipe.clone() {
            use std::os::windows::io::AsRawHandle;
            // SAFETY: `h` keeps the handle open for the call.
            let flush = tokio::task::spawn_blocking(move || unsafe {
                win::FlushFileBuffers(h.as_raw_handle())
            });
            let _ = tokio::time::timeout(budget, flush).await;
        }
    }
}

#[cfg(windows)]
impl Drop for Closer {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        if let Some(h) = &self.pipe {
            // SAFETY: a valid pipe handle; this also ends a flush still waiting.
            unsafe { win::DisconnectNamedPipe(h.as_raw_handle()) };
        }
    }
}

#[cfg(windows)]
mod win {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn FlushFileBuffers(h: *mut std::ffi::c_void) -> i32;
        pub fn DisconnectNamedPipe(h: *mut std::ffi::c_void) -> i32;
    }
}

/// Whether the connected peer runs as our (effective) user.
#[cfg(unix)]
fn peer_is_same_user(stream: &Stream) -> io::Result<bool> {
    let creds = stream.peer_creds()?;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    Ok(creds.euid() == Some(me))
}

async fn connection(
    id: u64,
    stream: Stream,
    token: String,
    auth_timeout: Duration,
    events: mpsc::UnboundedSender<IpcEvent>,
) {
    #[cfg(unix)]
    match peer_is_same_user(&stream) {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(id, "IPC client runs as another user; dropped");
            return;
        }
        Err(e) => {
            tracing::warn!(id, error = %e, "IPC peer credentials unavailable; dropped");
            return;
        }
    }
    let closer = Closer::new(&stream);
    let (rh, mut wh) = stream.split();
    let mut reader = BufReader::new(rh);
    let mut line = Vec::new();
    let first = tokio::time::timeout(auth_timeout, read_line(&mut reader, &mut line)).await;
    let hello = match first {
        Ok(Ok(true)) => decode_line::<AppToPlugin>(&line),
        Ok(Ok(false)) | Ok(Err(_)) => {
            tracing::debug!(id, "IPC client left before Hello");
            return;
        }
        Err(_) => {
            tracing::info!(id, "IPC client did not authenticate in time");
            return;
        }
    };
    let (caps, app_version) = match hello {
        Ok(AppToPlugin::Hello {
            ipc_version,
            token: t,
            app_version,
            caps,
        }) => {
            if !ct_eq(&t, &token) {
                tracing::warn!(id, "IPC client sent a wrong token");
                return;
            }
            if ipc_version != IPC_VERSION {
                tracing::warn!(id, ipc_version, "IPC version mismatch");
                // Tell the app which version we speak, then close.
                let welcome = encode_line(&PluginToApp::Welcome {
                    ipc_version: IPC_VERSION,
                    plugin_version: env!("CARGO_PKG_VERSION").into(),
                    mumble_pid: Some(std::process::id()),
                });
                let _ = tokio::time::timeout(WRITE_TIMEOUT, async {
                    wh.write_all(&welcome).await?;
                    wh.flush().await
                })
                .await;
                closer.close(WRITE_TIMEOUT).await;
                return;
            }
            (caps, app_version)
        }
        Ok(_) => {
            tracing::warn!(id, "IPC client's first message was not Hello");
            return;
        }
        Err(e) => {
            tracing::warn!(id, error = %e, "IPC Hello undecodable");
            return;
        }
    };
    tracing::info!(id, app_version, "IPC client authenticated");
    let (tx, rx) = mpsc::channel(OUT_QUEUE);
    let (close_tx, mut close_rx) = oneshot::channel::<()>();
    let writer = tokio::spawn(write_loop(id, wh, rx, closer));
    if events
        .send(IpcEvent::Authenticated {
            id,
            caps,
            app_version,
            tx,
            close: close_tx,
            writer,
        })
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            _ = &mut close_rx => break,
            r = read_line(&mut reader, &mut line) => match r {
                Ok(true) => match decode_line::<AppToPlugin>(&line) {
                    Ok(msg) => {
                        if events.send(IpcEvent::Message { id, msg }).is_err() {
                            break;
                        }
                    }
                    Err(e) => tracing::warn!(id, error = %e, "undecodable IPC line ignored"),
                },
                Ok(false) => break,
                Err(e) => {
                    tracing::warn!(id, error = %e, "IPC read failed");
                    break;
                }
            },
        }
    }
    let _ = events.send(IpcEvent::Closed { id });
}

async fn write_loop(
    id: u64,
    mut wh: SendHalf,
    mut rx: mpsc::Receiver<PluginToApp>,
    closer: Closer,
) {
    while let Some(msg) = rx.recv().await {
        let last = matches!(msg, PluginToApp::Shutdown);
        let line = encode_line(&msg);
        match tokio::time::timeout(WRITE_TIMEOUT, wh.write_all(&line)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::debug!(id, error = %e, "IPC write failed");
                break;
            }
            Err(_) => {
                tracing::warn!(id, "IPC write timed out; app not reading");
                break;
            }
        }
        if last {
            break;
        }
    }
    let _ = wh.flush().await;
    closer.close(WRITE_TIMEOUT).await;
}
