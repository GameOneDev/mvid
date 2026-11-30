//! Single instance per plugin socket.
//!
//! The app owns a second local socket named after the plugin socket it serves
//! (`mvid-app-for-<plugin socket>`). A second launch for the same plugin
//! connects to it, forwards its launch URL (new token, `watch` request) and
//! exits. Forwarded targets for a *different* plugin socket are ignored so a
//! local process cannot redirect us to a fake plugin.
//!
//! Both directions check that the other end runs as the same OS user
//! ([`check_peer_is_same_user`]): the forwarded URL carries the plugin token,
//! and the socket name is predictable. (Not enforced on Windows, where only
//! the pipe name protects it.)
//!
//! [`expected_ipc_name`] validates plugin socket names that arrive from
//! untrusted places (URLs opened by the OS, e.g. a link clicked in a browser).

use std::io;

use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::{Stream, prelude::*};
use mvid_proto::launch::LaunchTarget;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::ipc::{check_peer_is_same_user, read_line_limited, socket_name};

/// The user name the plugin uses for its socket name (same lookup as the
/// plugin's config: `USER`, `USERNAME`, `LOGNAME`, else `user`).
pub fn socket_user() -> String {
    ["USER", "USERNAME", "LOGNAME"]
        .into_iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "user".into())
}

/// Whether `ipc` is a plugin socket name the plugin of `user` can have
/// (`mvid-plugin-<user>[-<n>].sock`). URLs from the OS URL handler can come
/// from anywhere (a web page), so they must not point us at arbitrary sockets.
pub fn expected_ipc_name(ipc: &str, user: &str) -> bool {
    (0..=32).any(|n| mvid_proto::launch::ipc_socket_name(user, n) == ipc)
}

/// Accept a launch URL from the OS URL handler (macOS Apple Event): parse it
/// and require a plugin socket name of this user.
pub fn accept_url(url: &str, user: &str) -> Option<LaunchTarget> {
    let t = LaunchTarget::parse_url(url.trim())?;
    if !expected_ipc_name(&t.ipc, user) {
        tracing::warn!(ipc = %t.ipc, "launch URL for an unexpected plugin socket ignored");
        return None;
    }
    Some(t)
}

/// Name of the app's own socket for a plugin socket name.
pub fn instance_socket_name(plugin_ipc: &str) -> String {
    let base: String = plugin_ipc
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect();
    format!("mvid-app-for-{base}")
}

/// Result of [`acquire`].
pub enum Instance {
    /// We are the primary instance; forwarded launch targets arrive here.
    Primary(mpsc::UnboundedReceiver<LaunchTarget>),
    /// Another instance is running and received our target; exit.
    Forwarded,
}

/// Become the primary instance for `target.ipc`, or forward `target` to the
/// running one.
pub async fn acquire(target: &LaunchTarget) -> io::Result<Instance> {
    let name = instance_socket_name(&target.ipc);
    // Try the running instance first.
    if let Ok(Ok(mut conn)) = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        Stream::connect(socket_name(&name)?),
    )
    .await
    {
        // The URL carries the plugin token: only hand it to our own user.
        check_peer_is_same_user(&conn)?;
        let mut line = target.to_url().into_bytes();
        line.push(b'\n');
        conn.write_all(&line).await?;
        conn.flush().await?;
        tracing::info!("forwarded launch request to running instance");
        return Ok(Instance::Forwarded);
    }
    // Nobody answered: any existing socket file is stale.
    let listener = ListenerOptions::new()
        .name(socket_name(&name)?)
        .try_overwrite(true)
        .create_tokio()?;
    let (tx, rx) = mpsc::unbounded_channel();
    let ipc = target.ipc.clone();
    tokio::spawn(async move {
        loop {
            let conn = match listener.accept().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "single-instance accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
            };
            if let Err(e) = check_peer_is_same_user(&conn) {
                tracing::warn!(error = %e, "single-instance connection refused");
                continue;
            }
            let tx2 = tx.clone();
            let ipc = ipc.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(conn);
                let mut line = Vec::new();
                let read = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    read_line_limited(&mut r, &mut line, 4096),
                )
                .await;
                if !matches!(read, Ok(Ok(true))) {
                    return;
                }
                let Some(t) = std::str::from_utf8(&line)
                    .ok()
                    .and_then(|s| LaunchTarget::parse_url(s.trim()))
                else {
                    tracing::warn!("invalid forwarded launch request ignored");
                    return;
                };
                if t.ipc != ipc {
                    tracing::warn!(ipc = %t.ipc, "forwarded launch for another plugin socket ignored");
                    return;
                }
                let _ = tx2.send(t);
            });
            if tx.is_closed() {
                return;
            }
        }
    });
    Ok(Instance::Primary(rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mvid_proto::StreamKind;

    #[test]
    fn name_is_sanitized() {
        assert_eq!(
            instance_socket_name("mvid-plugin-bob.sock"),
            "mvid-app-for-mvid-plugin-bob.sock"
        );
        assert_eq!(instance_socket_name("a/b c"), "mvid-app-for-abc");
    }

    #[test]
    fn url_targets_must_name_our_plugin_socket() {
        assert!(expected_ipc_name("mvid-plugin-bob.sock", "bob"));
        assert!(expected_ipc_name("mvid-plugin-bob-2.sock", "bob"));
        assert!(!expected_ipc_name("mvid-plugin-eve.sock", "bob"));
        assert!(!expected_ipc_name("evil.sock", "bob"));
        let t = accept_url(
            "mvid://watch?ipc=mvid-plugin-bob.sock&token=t&session=4&kind=camera",
            "bob",
        )
        .unwrap();
        assert_eq!(t.watch, Some((4, StreamKind::Camera)));
        assert!(accept_url("mvid://open?ipc=evil.sock&token=t", "bob").is_none());
        assert!(accept_url("https://example.org", "bob").is_none());
    }

    #[tokio::test]
    async fn second_launch_forwards() {
        let ipc = format!("mvid-si-test-{}.sock", std::process::id());
        let t1 = LaunchTarget {
            ipc: ipc.clone(),
            token: "one".into(),
            watch: None,
        };
        let Instance::Primary(mut rx) = acquire(&t1).await.unwrap() else {
            panic!("expected primary");
        };
        let t2 = LaunchTarget {
            ipc: ipc.clone(),
            token: "two".into(),
            watch: Some((7, StreamKind::Camera)),
        };
        assert!(matches!(acquire(&t2).await.unwrap(), Instance::Forwarded));
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, t2);
    }
}
