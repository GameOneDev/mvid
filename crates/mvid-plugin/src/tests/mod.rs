//! Integration-style tests of the plugin core, worker and IPC, driven through
//! the same callback handlers the FFI exports use, with [`MockApi`].

mod ipc_tests;

use std::time::{Duration, Instant};

use mvid_proto::ipc::{AppToPlugin, PluginToApp, TagStatus};
use mvid_proto::launch::LaunchTarget;
use mvid_proto::pacer::PacerConfig;
use mvid_proto::transport::{Transport, TransportConfig};
use mvid_proto::{Caps, RejectReason, Signal, StreamKind};
use tokio::sync::mpsc;

use crate::callbacks::{Callbacks, Input};
use crate::core::{Core, CoreConfig};
use crate::ffi;
use crate::mock::{MockApi, SentData};

pub(crate) const ALICE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub(crate) const BOB_HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
pub(crate) const CAROL_HASH: &str = "cccccccccccccccccccccccccccccccccccccccc";

pub(crate) fn fast_transport() -> TransportConfig {
    TransportConfig {
        pacer: PacerConfig {
            rate: 1000.0,
            burst: 1000.0,
            min_rate: 1000.0,
            min_burst: 1000.0,
            recover_after: 1,
        },
        ..Default::default()
    }
}

pub(crate) fn fast_core_config(seed: u32) -> CoreConfig {
    CoreConfig {
        transport: fast_transport(),
        seed,
        initial_state_seq: 100,
        ..CoreConfig::default()
    }
}

/// A simulated Mumble client with the plugin loaded.
struct Node {
    local: u32,
    api: MockApi,
    cb: Callbacks<MockApi>,
    rx: mpsc::UnboundedReceiver<Input>,
    core: Core<MockApi>,
    app_out: Vec<PluginToApp>,
}

impl Node {
    fn new(local: u32, name: &str, hash: &str, now: Instant) -> Self {
        let api = MockApi::new(local, name);
        api.state().users.get_mut(&local).unwrap().hash = hash.into();
        api.add_channel(5, "Games");
        let (tx, rx) = mpsc::unbounded_channel();
        let cb = Callbacks::new(api.clone(), tx);
        let mut core = Core::new(api.clone(), fast_core_config(local * 1000), now);
        core.set_launch_target(Some(LaunchTarget {
            ipc: format!("mvid-plugin-test{local}.sock"),
            token: "tok".into(),
            watch: None,
        }));
        Self {
            local,
            api,
            cb,
            rx,
            core,
            app_out: Vec::new(),
        }
    }

    /// Process pending callback events and collect app messages.
    fn drain(&mut self, now: Instant) {
        while let Ok(input) = self.rx.try_recv() {
            self.core.handle_input(input, now);
        }
        self.core.handle_timeout(now);
        self.app_out.extend(self.core.take_app_messages());
    }

    fn sync(&mut self, now: Instant) {
        self.cb.on_server_synchronized(self.api.conn());
        self.drain(now);
    }

    fn connect_app(&mut self, now: Instant) {
        self.core.app_connected(
            Caps {
                p2p: true,
                sfu: false,
                codecs: vec!["vp8".into()],
            },
            now,
        );
        self.app_out.extend(self.core.take_app_messages());
    }

    fn app(&mut self, msg: AppToPlugin, now: Instant) {
        self.core.app_message(msg, now);
        self.app_out.extend(self.core.take_app_messages());
    }

    fn take_app(&mut self) -> Vec<PluginToApp> {
        std::mem::take(&mut self.app_out)
    }
}

/// Deliver everything `from` sent to `to` (through `to`'s callback handler,
/// i.e. the `onReceiveData` path). `drop` filters packets (simulated loss).
fn deliver(
    from: &mut Node,
    to: &mut Node,
    now: Instant,
    drop: &mut dyn FnMut(&SentData) -> bool,
) -> usize {
    let mut n = 0;
    for p in from.api.take_sent() {
        if p.receivers.contains(&to.local) && !drop(&p) {
            n += 1;
            let conn = to.api.conn();
            assert!(to.cb.on_receive_data(conn, from.local, &p.data, &p.data_id));
        }
    }
    to.drain(now);
    n
}

fn pump(a: &mut Node, b: &mut Node, now: Instant) {
    let mut keep = |_: &SentData| false;
    for _ in 0..50 {
        let x = deliver(a, b, now, &mut keep);
        let y = deliver(b, a, now, &mut keep);
        if x == 0 && y == 0 {
            return;
        }
    }
    panic!("pump did not settle");
}

/// Alice (1) and Bob (2) in the root channel, both synchronized and
/// mutually capable.
fn pair(now: Instant) -> (Node, Node) {
    let mut a = Node::new(1, "alice", ALICE_HASH, now);
    let mut b = Node::new(2, "bob", BOB_HASH, now);
    a.api.add_user(2, "bob", BOB_HASH, 0);
    b.api.add_user(1, "alice", ALICE_HASH, 0);
    a.sync(now);
    b.sync(now);
    pump(&mut a, &mut b, now);
    (a, b)
}

/// Wire packets for `signal` as if sent by some session (for crafted input).
fn raw_packets(
    signal: &Signal,
    to: u32,
    reliable: bool,
    seed: u32,
) -> Vec<(&'static str, Vec<u8>)> {
    let now = Instant::now();
    let mut t = Transport::new(fast_transport(), seed, now);
    t.send(vec![to], signal, reliable, now).unwrap();
    let mut out = Vec::new();
    while let Some(p) = t.poll_transmit(now) {
        out.push((p.data_id, p.data));
    }
    out
}

fn hello_count(sent: &[SentData]) -> usize {
    sent.iter().filter(|s| s.data_id == "mvid/hello").count()
}

#[test]
fn two_cores_exchange_hello_and_become_capable() {
    let now = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, now);
    let mut b = Node::new(2, "bob", BOB_HASH, now);
    a.api.add_user(2, "bob", BOB_HASH, 0);
    b.api.add_user(1, "alice", ALICE_HASH, 0);

    a.sync(now);
    let sent = a.api.state().sent.clone();
    assert_eq!(hello_count(&sent), 1, "probe sent at sync");
    assert_eq!(sent[0].receivers, vec![2]);
    assert!(a.core.peer(2).is_none());

    b.sync(now);
    pump(&mut a, &mut b, now);

    for (node, other) in [(&a, 2u32), (&b, 1u32)] {
        let p = node.core.peer(other).expect("peer known");
        assert!(p.capable, "{} sees {} capable", node.local, other);
        assert!(!p.app);
        let roster = node.core.roster();
        assert_eq!(roster.len(), 2);
        assert!(roster[0].is_local);
        assert!(roster[1].capable);
    }
    // The ready line was posted once per node, as plain text (Mumble
    // escapes markup) and without the IPC token.
    let logs = a.api.logs();
    assert_eq!(
        logs.iter()
            .filter(|l| l.as_str() == crate::core::HINT_START_APP)
            .count(),
        1
    );
    assert!(logs.iter().all(|l| !l.contains('<') && !l.contains("tok")));

    // A second sync callback for the same connection does not re-probe or
    // re-announce.
    a.sync(now);
    assert_eq!(hello_count(&a.api.take_sent()), 0);
    assert_eq!(a.api.logs().len(), logs.len());
}

#[test]
fn state_broadcast_logs_watch_link_and_drops_stale() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.connect_app(now);
    // App flag is announced to capable peers.
    pump(&mut a, &mut b, now);
    assert!(b.core.peer(1).unwrap().app);

    a.app(
        AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: false,
        },
        now,
    );
    assert_eq!(a.core.local_state().seq, 101);
    let sent = a.api.state().sent.clone();
    assert!(
        sent.iter()
            .any(|s| s.data_id == "mvid/state" && s.receivers == vec![2])
    );
    pump(&mut a, &mut b, now);

    let p = b.core.peer(1).unwrap();
    assert!(p.screen && !p.camera);
    assert_eq!(p.state_seq, Some(101));
    let line = b
        .api
        .logs()
        .into_iter()
        .find(|l| l.contains("started sharing their screen"))
        .expect("log line");
    assert_eq!(
        line,
        "alice started sharing their screen. Start the mvid app to watch \
         (it connects automatically)."
    );
    // The local user's app sees itself sharing in the roster.
    let ch = a
        .take_app()
        .into_iter()
        .rev()
        .find_map(|m| match m {
            PluginToApp::Channel { users, .. } => Some(users),
            _ => None,
        })
        .unwrap();
    assert!(ch.iter().any(|u| u.is_local && u.screen));

    // A stale (lower seq) state is ignored.
    let conn = b.api.conn();
    let stale = Signal::State {
        seq: 50,
        screen: false,
        camera: true,
        screen_audio: false,
    };
    for (id, data) in raw_packets(&stale, 2, false, 77_000) {
        b.cb.on_receive_data(conn, 1, &data, id);
    }
    b.drain(now);
    let p = b.core.peer(1).unwrap();
    assert!(p.screen && !p.camera, "stale state must be dropped");

    // A newcomer gets our current state after the Hello exchange.
    let mut c = Node::new(3, "carol", CAROL_HASH, now);
    a.api.add_user(3, "carol", CAROL_HASH, 0);
    c.api.add_user(1, "alice", ALICE_HASH, 0);
    c.api.add_user(2, "bob", BOB_HASH, 0);
    c.sync(now);
    a.cb.on_channel_entered(a.api.conn(), 3, -1, 0);
    a.drain(now);
    pump(&mut a, &mut c, now);
    let p = c.core.peer(1).expect("carol knows alice");
    assert!(p.capable && p.screen);
}

#[test]
fn signal_forwarding_uses_hash_at_receipt() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.connect_app(now);
    b.connect_app(now);
    pump(&mut a, &mut b, now);
    a.take_app();
    b.take_app();

    // Bob's client now reports a different certificate hash for session 1
    // (e.g. the session id was reused). Forwarded signals must carry it.
    b.api.state().users.get_mut(&1).unwrap().hash = "newhash".into();

    let offer = Signal::Offer {
        sid: 9,
        kind: StreamKind::Screen,
        sdp: "v=0\r\n".repeat(400),
    };
    a.app(
        AppToPlugin::Send {
            req: 7,
            to: vec![2, 1],
            signal: offer.clone(),
            reliable: true,
        },
        now,
    );
    let queued = a.take_app();
    let Some(PluginToApp::Queued { req: 7, msg_id }) = queued.first().cloned() else {
        panic!("expected Queued, got {queued:?}")
    };
    assert!(msg_id > 0);
    let sent = a.api.state().sent.clone();
    assert!(
        sent.iter().all(|s| !s.receivers.contains(&1)),
        "never sent to self"
    );
    pump(&mut a, &mut b, now);

    let got: Vec<_> = b
        .take_app()
        .into_iter()
        .filter(|m| matches!(m, PluginToApp::Signal { .. }))
        .collect();
    assert_eq!(
        got,
        vec![PluginToApp::Signal {
            from: 1,
            from_hash: "newhash".into(),
            from_name: "alice".into(),
            signal: offer,
        }]
    );

    // Plugin-owned signals cannot be sent by the app.
    a.app(
        AppToPlugin::Send {
            req: 8,
            to: vec![2],
            signal: Signal::Ack { ids: vec![1] },
            reliable: false,
        },
        now,
    );
    assert_eq!(
        a.take_app(),
        vec![PluginToApp::SendRejected {
            req: 8,
            reason: crate::core::REJECT_PLUGIN_OWNED.into()
        }]
    );
}

#[test]
fn reliable_send_survives_loss() {
    let t0 = Instant::now();
    let (mut a, mut b) = pair(t0);
    a.connect_app(t0);
    b.connect_app(t0);
    pump(&mut a, &mut b, t0);
    b.take_app();

    let bye = Signal::Bye { sid: 3 };
    a.app(
        AppToPlugin::Send {
            req: 1,
            to: vec![2],
            signal: bye.clone(),
            reliable: true,
        },
        t0,
    );
    // First transmission lost.
    let mut drop_sig = |p: &SentData| p.data_id == "mvid/sig";
    deliver(&mut a, &mut b, t0, &mut drop_sig);
    assert!(b.take_app().is_empty());

    // Retransmit after the timeout gets through; exactly one delivery.
    let t1 = t0 + Duration::from_secs(2);
    a.core.handle_timeout(t1);
    pump(&mut a, &mut b, t1);
    let got: Vec<_> = b
        .take_app()
        .into_iter()
        .filter(|m| matches!(m, PluginToApp::Signal { .. }))
        .collect();
    assert_eq!(got.len(), 1);
    // Later timeouts produce neither duplicates nor a failure.
    let t2 = t1 + Duration::from_secs(60);
    a.core.handle_timeout(t2);
    pump(&mut a, &mut b, t2);
    assert!(b.take_app().is_empty());
    a.app_out.extend(a.core.take_app_messages());
    assert!(
        !a.take_app()
            .iter()
            .any(|m| matches!(m, PluginToApp::SendFailed { .. }))
    );
}

#[test]
fn reliable_send_reports_failure_after_retries() {
    let t0 = Instant::now();
    let (mut a, mut b) = pair(t0);
    a.connect_app(t0);
    a.take_app();
    a.app(
        AppToPlugin::Send {
            req: 2,
            to: vec![2],
            signal: Signal::Bye { sid: 4 },
            reliable: true,
        },
        t0,
    );
    let Some(PluginToApp::Queued { msg_id, .. }) = a.take_app().first().cloned() else {
        panic!()
    };
    let mut drop_all = |_: &SentData| true;
    let mut t = t0;
    for _ in 0..10 {
        deliver(&mut a, &mut b, t, &mut drop_all);
        t += Duration::from_secs(60);
        a.core.handle_timeout(t);
    }
    a.app_out.extend(a.core.take_app_messages());
    assert!(a.take_app().contains(&PluginToApp::SendFailed {
        msg_id,
        to: vec![2]
    }));
}

#[test]
fn api_timeout_requeues_packet() {
    let t0 = Instant::now();
    let (mut a, mut b) = pair(t0);
    a.connect_app(t0);
    b.connect_app(t0);
    pump(&mut a, &mut b, t0);
    b.take_app();

    a.api.fail_next_sends(ffi::MUMBLE_EC_API_REQUEST_TIMEOUT, 1);
    a.app(
        AppToPlugin::Send {
            req: 5,
            to: vec![2],
            signal: Signal::Unwatch { sid: 1 },
            reliable: false,
        },
        t0,
    );
    assert!(a.api.take_sent().is_empty(), "first attempt timed out");
    let next = a.core.poll_timeout(t0).expect("retry scheduled");
    assert!(next > t0 && next <= t0 + Duration::from_secs(1));
    a.core.handle_timeout(next);
    let sent = a.api.state().sent.clone();
    assert_eq!(sent.len(), 1, "packet retried, not lost");
    pump(&mut a, &mut b, next);
    assert!(b.take_app().iter().any(|m| matches!(
        m,
        PluginToApp::Signal {
            signal: Signal::Unwatch { sid: 1 },
            ..
        }
    )));
}

#[test]
fn user_not_found_falls_back_to_individual_sends() {
    let t0 = Instant::now();
    let (mut a, mut b) = pair(t0);
    a.connect_app(t0);
    a.take_app();
    a.api.take_sent();
    // Session 9 is unknown to Mumble: the batched call fails as a whole.
    a.app(
        AppToPlugin::Send {
            req: 1,
            to: vec![2, 9],
            signal: Signal::Unwatch { sid: 2 },
            reliable: false,
        },
        t0,
    );
    let sent = a.api.state().sent.clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].receivers, vec![2]);
    let _ = &mut b;
}

#[test]
fn watch_without_app_is_rejected() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.connect_app(now);
    a.take_app();
    a.app(
        AppToPlugin::Send {
            req: 1,
            to: vec![2],
            signal: Signal::Watch {
                sid: 11,
                kind: StreamKind::Camera,
            },
            reliable: true,
        },
        now,
    );
    pump(&mut a, &mut b, now);
    assert!(a.take_app().iter().any(|m| matches!(
        m,
        PluginToApp::Signal {
            from: 2,
            signal: Signal::Reject {
                sid: 11,
                reason: RejectReason::NoApp
            },
            ..
        }
    )));
}

#[test]
fn channel_changes_probe_newcomers_and_forget_leavers() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.api.add_user(3, "carol", CAROL_HASH, 5);
    a.api.take_sent();

    // Alice moves to Games where Carol is: probe Carol only.
    a.api.move_user(1, 5);
    a.cb.on_channel_entered(a.api.conn(), 1, 0, 5);
    a.drain(now);
    let sent = a.api.take_sent();
    assert_eq!(hello_count(&sent), 1);
    assert_eq!(sent[0].receivers, vec![3]);
    let roster = a.core.roster();
    assert_eq!(
        roster.iter().map(|u| u.session).collect::<Vec<_>>(),
        vec![1, 3]
    );

    // Bob joins Games: probe Bob.
    a.api.move_user(2, 5);
    a.cb.on_channel_entered(a.api.conn(), 2, 0, 5);
    a.drain(now);
    let sent = a.api.take_sent();
    assert_eq!(hello_count(&sent), 1);
    assert_eq!(sent[0].receivers, vec![2]);

    // Bob disconnects.
    a.api.remove_user(2);
    a.cb.on_channel_exited(a.api.conn(), 2, 5);
    a.cb.on_user_removed(a.api.conn(), 2);
    a.drain(now);
    assert!(a.core.peer(2).is_none());
    assert_eq!(a.core.roster().len(), 2);
    let _ = &mut b;
}

#[test]
fn root_tag_read_unsynchronized_and_repolled() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    let tag = mvid_proto::tag::format_tag(BOB_HASH);
    a.api
        .set_description(0, Err(ffi::MUMBLE_EC_UNSYNCHRONIZED_BLOB));
    a.connect_app(t0);
    a.take_app();
    a.sync(t0);
    assert_eq!(a.core.root_tag(), (None, TagStatus::Unsynchronized));
    assert!(a.take_app().contains(&PluginToApp::RootTag {
        bridge_hash: None,
        status: TagStatus::Unsynchronized
    }));

    // The description becomes available; picked up by the 30 s re-poll.
    a.api.set_description(0, Ok(format!("<p>Hi</p>{tag}")));
    a.core.handle_timeout(t0 + Duration::from_secs(10));
    assert_eq!(a.core.root_tag().1, TagStatus::Unsynchronized);
    a.core.handle_timeout(t0 + Duration::from_secs(31));
    assert_eq!(
        a.core.root_tag(),
        (Some(BOB_HASH.to_string()), TagStatus::Read)
    );
    a.app_out.extend(a.core.take_app_messages());
    assert!(a.take_app().contains(&PluginToApp::RootTag {
        bridge_hash: Some(BOB_HASH.into()),
        status: TagStatus::Read
    }));
}

#[test]
fn screen_audio_flag_reaches_peers_and_welcome_has_mumble_pid() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.connect_app(now);
    let snap = a.take_app();
    assert!(
        matches!(
            snap[0],
            PluginToApp::Welcome { mumble_pid: Some(pid), .. } if pid == std::process::id()
        ),
        "{:?}",
        snap[0]
    );
    pump(&mut a, &mut b, now);
    a.app(
        AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: false,
        },
        now,
    );
    pump(&mut a, &mut b, now);
    let seq = a.core.local_state().seq;
    assert!(!b.core.peer(1).unwrap().screen_audio);
    // Audio starting later (capture came up) is a new state.
    a.app(
        AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: true,
        },
        now,
    );
    assert_eq!(a.core.local_state().seq, seq + 1);
    pump(&mut a, &mut b, now);
    let p = b.core.peer(1).unwrap();
    assert!(p.screen && p.screen_audio);
    let users = b.take_app().into_iter().rev().find_map(|m| match m {
        PluginToApp::Channel { users, .. } => Some(users),
        _ => None,
    });
    if let Some(users) = users {
        assert!(users.iter().any(|u| u.session == 1 && u.screen_audio));
    }
    // Audio without a screen share is not a thing.
    a.app(
        AppToPlugin::SetState {
            screen: false,
            camera: true,
            screen_audio: true,
        },
        now,
    );
    assert!(!a.core.local_state().screen_audio);
    pump(&mut a, &mut b, now);
    assert!(!b.core.peer(1).unwrap().screen_audio);
}

#[test]
fn app_snapshot_and_disconnect_resets_state() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.connect_app(now);
    let snap = a.take_app();
    assert!(matches!(
        snap[0],
        PluginToApp::Welcome { ipc_version: 1, .. }
    ));
    assert!(matches!(
        snap[1],
        PluginToApp::Server {
            connected: true,
            local_session: Some(1),
            ..
        }
    ));
    assert!(matches!(&snap[2], PluginToApp::Channel { users, .. } if users.len() == 2));
    assert!(matches!(snap[3], PluginToApp::RootTag { .. }));

    a.app(
        AppToPlugin::SetState {
            screen: true,
            camera: true,
            screen_audio: false,
        },
        now,
    );
    pump(&mut a, &mut b, now);
    assert!(b.core.peer(1).unwrap().camera);

    a.core.app_disconnected(now);
    assert_eq!(
        (a.core.local_state().screen, a.core.local_state().camera),
        (false, false)
    );
    pump(&mut a, &mut b, now);
    let p = b.core.peer(1).unwrap();
    assert!(!p.screen && !p.camera && !p.app);
}

#[test]
fn disconnect_clears_session_and_ignores_stale_data() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.connect_app(now);
    a.take_app();
    let conn = a.api.conn();
    a.cb.on_server_disconnected(conn);
    a.drain(now);
    assert!(!a.core.is_connected());
    assert!(a.take_app().contains(&PluginToApp::Server {
        connected: false,
        server_hash: None,
        local_session: None,
        local_name: None,
        local_hash: None
    }));
    // Data after disconnect is claimed but ignored.
    b.core.app_connected(Caps::default(), now);
    assert!(a.cb.on_receive_data(conn, 2, b"\x01", "mvid/hello"));
    a.drain(now);
    assert!(a.core.peer(2).is_none());
}

#[test]
fn autostart_requests_launch_once() {
    let now = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, now);
    let mut cfg = fast_core_config(5);
    cfg.autostart = Some(true);
    a.core = Core::new(a.api.clone(), cfg, now);
    a.core.set_launch_target(Some(LaunchTarget {
        ipc: "x.sock".into(),
        token: "t".into(),
        watch: None,
    }));
    a.sync(now);
    let actions = a.core.take_actions();
    assert_eq!(actions.len(), 1);
    // The sync line says the app is being started, not how to start it.
    let logs = a.api.logs();
    assert!(
        logs.iter().any(|l| l.contains("starting the mvid app")),
        "{logs:?}"
    );
    assert!(!logs.iter().any(|l| l == crate::core::HINT_START_APP));
    a.sync(now);
    assert!(a.core.take_actions().is_empty());
    a.core
        .on_launch_result(crate::core::LaunchOutcome::NotInstalled);
    a.core
        .on_launch_result(crate::core::LaunchOutcome::NotInstalled);
    a.core.handle_timeout(now);
    assert_eq!(
        a.api
            .logs()
            .iter()
            .filter(|l| l.contains("not installed"))
            .count(),
        1
    );
}

/// The app's "start with Mumble" opt-in file starts the app at the next
/// server connection; `MVID_AUTOSTART=0` overrides it, `=1` works without it.
#[test]
fn autostart_follows_the_app_opt_in_file() {
    let dir = std::env::temp_dir().join(format!("mvid-autostart-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let flag = dir.join(crate::config::AUTOSTART_FILE);
    let launches = |env: Option<bool>, file: bool| -> usize {
        if file {
            std::fs::write(&flag, "on").unwrap();
        } else {
            let _ = std::fs::remove_file(&flag);
        }
        let now = Instant::now();
        let mut a = Node::new(1, "alice", ALICE_HASH, now);
        let mut cfg = fast_core_config(5);
        cfg.autostart = env;
        cfg.autostart_flag = Some(flag.clone());
        a.core = Core::new(a.api.clone(), cfg, now);
        a.core.set_launch_target(Some(LaunchTarget {
            ipc: "x.sock".into(),
            token: "t".into(),
            watch: None,
        }));
        a.sync(now);
        a.core.take_actions().len()
    };
    assert_eq!(launches(None, false), 0);
    assert_eq!(launches(None, true), 1);
    assert_eq!(launches(Some(false), true), 0, "env var turns it off");
    assert_eq!(launches(Some(true), false), 1, "env var turns it on");
    // Without the file the hint names the app setting.
    assert!(crate::core::HINT_START_APP.contains("Start mvid automatically"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Feed crafted packets for `signal` from session `from` into `node`.
fn inject(node: &mut Node, from: u32, signal: &Signal, reliable: bool, seed: u32, now: Instant) {
    let conn = node.api.conn();
    for (id, data) in raw_packets(signal, node.local, reliable, seed) {
        assert!(node.cb.on_receive_data(conn, from, &data, id));
    }
    node.drain(now);
}

fn probe() -> Signal {
    Signal::Hello {
        v: mvid_proto::PROTOCOL_VERSION,
        caps: Caps::default(),
        reply: false,
        app: false,
    }
}

#[test]
fn refused_sends_get_send_rejected_with_req() {
    let now = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, now);
    a.connect_app(now);
    a.take_app();
    let unwatch = Signal::Unwatch { sid: 1 };
    // Not connected to a server yet.
    a.app(
        AppToPlugin::Send {
            req: 41,
            to: vec![2],
            signal: unwatch.clone(),
            reliable: true,
        },
        now,
    );
    assert_eq!(
        a.take_app(),
        vec![PluginToApp::SendRejected {
            req: 41,
            reason: crate::core::REJECT_NOT_CONNECTED.into()
        }]
    );
    // Connected, but the only receiver is ourselves.
    a.sync(now);
    a.take_app();
    a.app(
        AppToPlugin::Send {
            req: 42,
            to: vec![1],
            signal: unwatch,
            reliable: true,
        },
        now,
    );
    assert_eq!(
        a.take_app(),
        vec![PluginToApp::SendRejected {
            req: 42,
            reason: crate::core::REJECT_NO_RECEIVERS.into()
        }]
    );
    // Refusals never look like delivery failures.
    assert!(
        !a.take_app()
            .iter()
            .any(|m| matches!(m, PluginToApp::SendFailed { .. }))
    );
}

#[test]
fn log_lines_are_plain_text() {
    let now = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, now);
    a.api.add_user(2, "Tom & <Jerry>", BOB_HASH, 0);
    a.sync(now);
    inject(&mut a, 2, &probe(), false, 500, now);
    let state = Signal::State {
        seq: 1,
        screen: true,
        camera: false,
        screen_audio: false,
    };
    inject(&mut a, 2, &state, true, 600, now);
    let logs = a.api.logs();
    assert!(
        logs.contains(
            &"Tom & <Jerry> started sharing their screen. Start the mvid app to watch \
              (it connects automatically)."
                .into()
        ),
        "{logs:?}"
    );
    assert!(
        logs.iter()
            .all(|l| !l.contains("&amp;") && !l.contains("<b>"))
    );
    // App-provided HTML is converted to text.
    a.connect_app(now);
    a.app(
        AppToPlugin::Log {
            html: "<b>Hi</b> &amp; bye".into(),
        },
        now,
    );
    assert_eq!(a.api.logs().last().unwrap(), "Hi & bye");
}

#[test]
fn probe_replies_are_rate_limited_per_sender() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    a.api.add_user(2, "bob", BOB_HASH, 0);
    a.api.add_user(7, "mallory", CAROL_HASH, 5);
    a.sync(t0);
    a.api.take_sent();
    // A flood of probes from one member: one reply per interval.
    for i in 0..20 {
        inject(&mut a, 2, &probe(), false, 10_000 + i, t0);
    }
    assert_eq!(hello_count(&a.api.take_sent()), 1);
    let t1 = t0 + crate::core::PROBE_REPLY_INTERVAL;
    inject(&mut a, 2, &probe(), false, 20_000, t1);
    assert_eq!(hello_count(&a.api.take_sent()), 1);

    // Probes from outside our channel are answered too, but limited the same
    // way and never with our State.
    a.connect_app(t1);
    a.app(
        AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: false,
        },
        t1,
    );
    a.api.take_sent();
    for i in 0..5 {
        inject(&mut a, 7, &probe(), false, 30_000 + i, t1);
    }
    let sent = a.api.take_sent();
    assert_eq!(hello_count(&sent), 1);
    assert!(!sent.iter().any(|s| s.data_id == "mvid/state"));
}

#[test]
fn probe_replies_skipped_while_queue_is_backed_up() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    // Slow pacer: everything queues.
    let mut cfg = fast_core_config(9);
    cfg.transport.pacer = PacerConfig {
        rate: 0.001,
        burst: 1.0,
        min_rate: 0.001,
        min_burst: 1.0,
        recover_after: 1,
    };
    a.core = Core::new(a.api.clone(), cfg, t0);
    for s in 2..40 {
        a.api.add_user(s, &format!("u{s}"), BOB_HASH, 0);
    }
    a.sync(t0);
    for s in 2..40u32 {
        inject(&mut a, s, &probe(), false, s * 100, t0);
    }
    assert!(
        a.core.transport().queued() <= crate::core::OPTIONAL_QUEUE_LIMIT + 1,
        "queued {}",
        a.core.transport().queued()
    );
}

#[test]
fn watch_without_app_reject_is_unreliable_and_limited() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    a.api.add_user(2, "bob", BOB_HASH, 0);
    a.sync(t0);
    a.api.take_sent();
    for i in 0..5 {
        let watch = Signal::Watch {
            sid: i,
            kind: StreamKind::Screen,
        };
        inject(&mut a, 2, &watch, true, 1000 + i as u32, t0);
    }
    let rejects = |sent: &[SentData]| sent.iter().filter(|s| s.data_id == "mvid/sig").count();
    assert_eq!(rejects(&a.api.take_sent()), 1, "one reject per interval");
    // Never retransmitted (the requester never ACKs here).
    for k in 1..10 {
        a.core.handle_timeout(t0 + Duration::from_millis(500 * k));
    }
    assert_eq!(rejects(&a.api.take_sent()), 0);
}

#[test]
fn bridge_hello_is_cached_and_replayed_to_the_app() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    a.api.add_user(9, "bridge", BOB_HASH, 5);
    a.sync(t0);
    let bh = Signal::BridgeHello {
        v: 1,
        url: "wss://sfu.example".into(),
    };
    // Arrives before any app is connected.
    inject(&mut a, 9, &bh, false, 900, t0);
    // The bridge's certificate changes later; the replay keeps the hash seen
    // at receipt.
    a.api.state().users.get_mut(&9).unwrap().hash = "other".into();
    a.connect_app(t0);
    let want = PluginToApp::Signal {
        from: 9,
        from_hash: BOB_HASH.into(),
        from_name: "bridge".into(),
        signal: bh.clone(),
    };
    let msgs = a.take_app();
    let pos_tag = msgs
        .iter()
        .position(|m| matches!(m, PluginToApp::RootTag { .. }))
        .unwrap();
    let pos_bh = msgs.iter().position(|m| *m == want).expect("replayed");
    assert!(pos_bh > pos_tag, "after the snapshot");
    // Refresh replays it as well.
    a.app(AppToPlugin::Refresh, t0);
    assert!(a.take_app().contains(&want));
    // The bridge leaves: forgotten.
    a.api.remove_user(9);
    a.cb.on_user_removed(a.api.conn(), 9);
    a.drain(t0);
    a.app(AppToPlugin::Refresh, t0);
    assert!(!a.take_app().contains(&want));
}

#[test]
fn unacked_state_marks_peer_not_capable_and_reprobes() {
    let t0 = Instant::now();
    let (mut a, mut b) = pair(t0);
    a.connect_app(t0);
    pump(&mut a, &mut b, t0);
    assert!(a.core.peer(2).unwrap().capable);
    // Bob disables mvid: nothing reaches his plugin any more.
    a.app(
        AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: false,
        },
        t0,
    );
    a.api.take_sent();
    let mut t = t0;
    for _ in 0..10 {
        t += Duration::from_secs(60);
        a.core.handle_timeout(t);
    }
    a.app_out.extend(a.core.take_app_messages());
    assert!(!a.core.peer(2).unwrap().capable, "no longer capable");
    let roster = a
        .take_app()
        .into_iter()
        .rev()
        .find_map(|m| match m {
            PluginToApp::Channel { users, .. } => Some(users),
            _ => None,
        })
        .unwrap();
    assert!(!roster[1].capable);
    // He is probed again, and a later State is not sent to him.
    let sent = a.api.take_sent();
    assert!(
        sent.iter()
            .any(|s| s.data_id == "mvid/hello" && s.receivers == vec![2]),
        "re-probed"
    );
    a.app(
        AppToPlugin::SetState {
            screen: false,
            camera: false,
            screen_audio: false,
        },
        t,
    );
    assert!(!a.api.take_sent().iter().any(|s| s.data_id == "mvid/state"));
    // When he comes back (his plugin probes us), he is capable again.
    let t2 = t + Duration::from_secs(120);
    inject(&mut a, 2, &probe(), false, 77_777, t2);
    assert!(a.core.peer(2).unwrap().capable);
    let _ = &mut b;
}

#[test]
fn unanswered_probes_are_retried_with_backoff() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    a.api.add_user(2, "bob-without-mvid", BOB_HASH, 0);
    a.sync(t0);
    assert_eq!(hello_count(&a.api.take_sent()), 1);
    let mut times = Vec::new();
    let mut t = t0;
    for _ in 0..200 {
        t += Duration::from_millis(500);
        a.core.handle_timeout(t);
        let n = hello_count(&a.api.take_sent());
        if n > 0 {
            times.push(t.duration_since(t0).as_secs());
        }
    }
    assert_eq!(times, vec![3, 13, 43], "three re-probes, then give up");
}

#[test]
fn stale_peer_state_reset_when_we_change_channel() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    b.connect_app(now);
    b.app(
        AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: false,
        },
        now,
    );
    pump(&mut a, &mut b, now);
    assert!(a.core.peer(2).unwrap().screen);

    // Alice moves to Games.
    a.api.move_user(1, 5);
    b.api.move_user(1, 5);
    a.cb.on_channel_entered(a.api.conn(), 1, 0, 5);
    b.cb.on_channel_exited(b.api.conn(), 1, 0);
    a.drain(now);
    b.drain(now);
    pump(&mut a, &mut b, now);
    // Bob stops sharing while Alice is away: his State goes to nobody.
    b.app(
        AppToPlugin::SetState {
            screen: false,
            camera: false,
            screen_audio: false,
        },
        now,
    );
    pump(&mut a, &mut b, now);
    assert!(a.core.peer(2).unwrap().screen, "missed (expected)");

    // Alice returns: Bob must not show as sharing any more, even when Bob's
    // own probe of the newcomer (which would also reset it) is lost.
    a.api.move_user(1, 0);
    b.api.move_user(1, 0);
    a.cb.on_channel_entered(a.api.conn(), 1, 5, 0);
    b.cb.on_channel_entered(b.api.conn(), 1, 5, 0);
    a.drain(now);
    b.drain(now);
    let mut drop_hello = |p: &SentData| p.data_id == "mvid/hello";
    let mut keep = |_: &SentData| false;
    for _ in 0..3 {
        deliver(&mut b, &mut a, now, &mut drop_hello);
        deliver(&mut a, &mut b, now, &mut keep);
    }
    let p = a.core.peer(2).unwrap();
    assert!(p.capable && !p.screen, "{p:?}");
    let roster = a.core.roster();
    assert!(!roster[1].screen);
}

#[test]
fn replacing_app_connection_resets_published_state() {
    let now = Instant::now();
    let (mut a, mut b) = pair(now);
    a.connect_app(now);
    a.app(
        AppToPlugin::SetState {
            screen: true,
            camera: false,
            screen_audio: false,
        },
        now,
    );
    pump(&mut a, &mut b, now);
    assert!(b.core.peer(1).unwrap().screen);
    // The first app has a reliable send in flight that will never be ACKed.
    a.app(
        AppToPlugin::Send {
            req: 1,
            to: vec![2],
            signal: Signal::Bye { sid: 1 },
            reliable: true,
        },
        now,
    );
    a.take_app();

    // A second app authenticates: it is not sharing anything.
    a.connect_app(now);
    let msgs = a.take_app();
    assert!(
        matches!(msgs[0], PluginToApp::Welcome { .. }),
        "Welcome first: {msgs:?}"
    );
    assert_eq!(
        (a.core.local_state().screen, a.core.local_state().camera),
        (false, false)
    );
    let mut drop_sig = |p: &SentData| p.data_id == "mvid/sig";
    let mut t = now;
    for _ in 0..10 {
        deliver(&mut a, &mut b, t, &mut drop_sig);
        deliver(&mut b, &mut a, t, &mut |_: &SentData| false);
        t += Duration::from_secs(60);
        a.core.handle_timeout(t);
    }
    let p = b.core.peer(1).unwrap();
    assert!(!p.screen && p.app);
    // The old app's give-up is not reported to the new one.
    a.app_out.extend(a.core.take_app_messages());
    assert!(
        !a.take_app()
            .iter()
            .any(|m| matches!(m, PluginToApp::SendFailed { .. }))
    );
}

#[test]
fn failed_sync_gather_is_retried_from_the_worker() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    a.api.add_user(2, "bob", BOB_HASH, 0);
    a.api.state().synced = false;
    a.sync(t0);
    assert!(!a.core.is_connected());
    let next = a.core.poll_timeout(t0).expect("retry scheduled");
    assert!(next <= t0 + Duration::from_secs(1));
    // Still failing: backs off.
    a.core.handle_timeout(next);
    assert!(!a.core.is_connected());
    // Mumble answers now.
    a.api.state().synced = true;
    let t1 = t0 + Duration::from_secs(5);
    a.core.handle_timeout(t1);
    assert!(a.core.is_connected());
    assert_eq!(a.core.roster().len(), 2);
    assert_eq!(hello_count(&a.api.take_sent()), 1, "members probed");
    // A disconnect cancels a pending retry.
    let mut c = Node::new(3, "carol", CAROL_HASH, t0);
    c.api.state().synced = false;
    c.sync(t0);
    c.cb.on_server_disconnected(c.api.conn());
    c.drain(t0);
    c.api.state().synced = true;
    c.core.handle_timeout(t0 + Duration::from_secs(60));
    assert!(!c.core.is_connected());
}

#[test]
fn started_sharing_lines_are_rate_limited() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    a.api.add_user(2, "bob", BOB_HASH, 0);
    a.sync(t0);
    for i in 0..10u32 {
        let st = Signal::State {
            seq: 10 + i,
            screen: i % 2 == 0,
            camera: false,
            screen_audio: false,
        };
        inject(&mut a, 2, &st, true, 5000 + i, t0);
    }
    let n = |a: &Node| {
        a.api
            .logs()
            .iter()
            .filter(|l| l.contains("started sharing"))
            .count()
    };
    assert_eq!(n(&a), 1);
    let t1 = t0 + crate::core::SHARE_LOG_INTERVAL;
    for (k, i) in (20u32..22).enumerate() {
        let st = Signal::State {
            seq: i,
            screen: k == 1,
            camera: false,
            screen_audio: false,
        };
        inject(&mut a, 2, &st, true, 6000 + i, t1);
    }
    assert_eq!(n(&a), 2);
}

#[test]
fn bridge_sessions_are_not_probed_while_they_stay_the_same_user() {
    let t0 = Instant::now();
    let mut a = Node::new(1, "alice", ALICE_HASH, t0);
    a.api.add_user(9, "bridge", CAROL_HASH, 0);
    a.sync(t0);
    let to_bridge = |sent: &[SentData]| {
        sent.iter()
            .filter(|s| s.data_id == "mvid/hello" && s.receivers.contains(&9))
            .count()
    };
    assert_eq!(to_bridge(&a.api.take_sent()), 1, "probed at sync");
    // The bridge announces itself (it never answers Hello).
    let bh = Signal::BridgeHello {
        v: 1,
        url: "wss://sfu.example".into(),
    };
    inject(&mut a, 9, &bh, false, 900, t0);
    // No re-probes at 3, 10 and 30 s.
    let mut t = t0;
    for _ in 0..120 {
        t += Duration::from_millis(500);
        a.core.handle_timeout(t);
    }
    assert_eq!(to_bridge(&a.api.take_sent()), 0, "bridge not re-probed");

    // We leave and come back: the bridge counts as new but is not probed.
    let ch = |a: &mut Node, user: u32, from: i32, to: i32, t: Instant| {
        a.api.move_user(user, to);
        a.cb.on_channel_exited(a.api.conn(), user, from);
        a.cb.on_channel_entered(a.api.conn(), user, from, to);
        a.drain(t);
    };
    ch(&mut a, 1, 0, 5, t);
    ch(&mut a, 1, 5, 0, t);
    // The bridge leaves our channel and comes back.
    ch(&mut a, 9, 0, 5, t);
    ch(&mut a, 9, 5, 0, t);
    for _ in 0..120 {
        t += Duration::from_millis(500);
        a.core.handle_timeout(t);
    }
    assert_eq!(to_bridge(&a.api.take_sent()), 0, "bridge not probed again");
    assert_eq!(
        a.core
            .roster()
            .iter()
            .map(|u| u.session)
            .collect::<Vec<_>>(),
        vec![1, 9]
    );

    // Same session, another certificate: another user, probed when it
    // (re)appears.
    a.api.state().users.get_mut(&9).unwrap().hash = BOB_HASH.into();
    ch(&mut a, 9, 0, 5, t);
    ch(&mut a, 9, 5, 0, t);
    assert_eq!(
        to_bridge(&a.api.take_sent()),
        1,
        "new user behind the session"
    );

    // Known as a bridge again, then it disconnects: forgotten, so a session
    // with that id is probed again.
    inject(&mut a, 9, &bh, false, 901, t);
    a.api.remove_user(9);
    a.cb.on_channel_exited(a.api.conn(), 9, 0);
    a.cb.on_user_removed(a.api.conn(), 9);
    a.drain(t);
    a.api.add_user(9, "bridge", BOB_HASH, 0);
    a.cb.on_user_added(a.api.conn(), 9);
    a.cb.on_channel_entered(a.api.conn(), 9, -1, 0);
    a.drain(t);
    assert_eq!(to_bridge(&a.api.take_sent()), 1, "forgotten on UserRemoved");

    // Known as a bridge, then we disconnect from the server: forgotten.
    inject(&mut a, 9, &bh, false, 902, t);
    a.cb.on_server_disconnected(a.api.conn());
    a.drain(t);
    a.api.take_sent();
    a.sync(t);
    assert_eq!(to_bridge(&a.api.take_sent()), 1, "forgotten on disconnect");
}
