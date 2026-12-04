//! The controller's [`ViewModel`] as Swimble UI (`sui/1` trees), and
//! Swimble UI events as [`UiCommand`]s.
//!
//! Slots:
//!
//! * `settings`: every setting the companion app's settings window offers
//!   that applies inside Swimble (video quality and advanced stream
//!   parameters, screen content, computer audio, camera, watch buffering,
//!   keep awake, direct connections and relaying, STUN/TURN, log level),
//!   plus status and messages. Not here: "start with Mumble" and updates
//!   (Swimble starts the engine and updates the plugin bundle).
//! * `hud:<conn>`: Share Screen / Camera (Stop while sharing), the viewer
//!   count, and a button that opens the viewer window.
//! * `user_menu`: "Watch screen" / "Watch camera" / "Stop watching" while
//!   anybody shares (the menu is the same for every user; a click for a
//!   user who does not share that kind says so). `user_decoration` marks who
//!   shares in the channel tree.
//! * `window:viewer`: one tile per watched stream (and our own previews):
//!   a `video` node on the stream's surface, its state, per-tile volume and
//!   mute for shared computer audio, and Stop.
//! * `status`: a chip with the mode and, while sharing, the viewer count.
//!
//! With `swimble.ui` version 2 ([`RenderCtx::ui_v2`]) the viewer opens as a
//! dockable "stage" presentation, each tile is a native video player (title,
//! status, LIVE, volume/mute, the stream's statistics as its debug info and
//! Stop in its menu) and sharers get a red clickable "LIVE" badge that opens
//! their stream. With version 1 the trees are exactly as before.
//!
//! [`UiBridge::render`] is pure (view model in, host operations out) and
//! diffs per slot: a slot is only sent again when its tree changed, and a
//! slot that is no longer wanted is cleared. Controls are not two-way bound
//! (`sui-1.md`), so a slot the user just touched is sent again even if
//! unchanged, which reverts a value the controller did not take.

use std::collections::{HashMap, HashSet};

use mvid_app::config::{LOG_LEVELS, P2P_MAX_VIEWERS_LIMIT, P2P_RELAY_CAPACITY_LIMIT, TurnConfig};
use mvid_app::core::{ConsentState, PluginStatus, SfuStatus, UiCommand, ViewModel};
use mvid_app::media::audio_playback::StreamGain;
use mvid_app::media::{Owner, TileKey};
use mvid_app::p2p::WatchState;
use mvid_app::settings::{Codec, Degradation, Quality, ScreenContent, VideoSettings, order_codecs};
use mvid_app::stats::VideoStats;
use mvid_proto::StreamKind;
use serde_json::{Value, json};

use crate::sui;

/// The viewer window's id (`window:viewer`).
pub const VIEWER: &str = "viewer";
pub const VIEWER_SLOT: &str = "window:viewer";
const VIEWER_OPTIONS: &str =
    r#"{"title":"mvid","width":960,"height":600,"resizable":true,"floating":false}"#;
/// `swimble.ui` v2: the viewer as a dockable stage (docked in the server
/// window, picture in picture, or its own window, as the user chooses).
const VIEWER_OPTIONS_V2: &str = r#"{"title":"mvid","width":960,"height":600,"resizable":true,"floating":false,"presentation":"stage"}"#;
/// Most volume a tile offers (200 %).
const VOLUME_MAX: f32 = 2.0;
/// The `user_decoration` slot.
const DECORATION_SLOT: &str = "user_decoration";

/// Picture height choices in the advanced section (0 = as captured), as in
/// the companion app.
const HEIGHTS: [u32; 8] = [0, 360, 480, 540, 720, 1080, 1440, 2160];
const KINDS: [StreamKind; 2] = [StreamKind::Screen, StreamKind::Camera];

/// What the host should do.
#[derive(Clone, Debug, PartialEq)]
pub enum HostOp {
    SetTree { slot: String, json: String },
    ClearTree(String),
    OpenWindow { id: String, options: String },
    CloseWindow(String),
}

/// What a UI event asks of the engine.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Cmd(UiCommand),
    /// Open (or bring forward) the viewer window.
    OpenViewer,
    /// Tell the user something (a notification).
    Notify(String),
}

/// A `SWIMBLE_EV_UI` payload.
#[derive(Clone, Debug, PartialEq)]
pub struct UiEvent {
    pub slot: String,
    pub node: String,
    pub action: String,
    pub value: Value,
    /// `context.session` (user menus).
    pub session: Option<u32>,
}

impl UiEvent {
    pub fn parse(json: &str) -> Option<UiEvent> {
        let v: Value = serde_json::from_str(json).ok()?;
        Some(UiEvent {
            slot: v.get("slot")?.as_str()?.to_owned(),
            node: v.get("node")?.as_str()?.to_owned(),
            action: v
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            value: v.get("value").cloned().unwrap_or(Value::Null),
            session: v
                .get("context")
                .and_then(|c| c.get("session"))
                .and_then(Value::as_u64)
                .and_then(|s| u32::try_from(s).ok()),
        })
    }
}

/// Everything besides the view model that the trees show.
#[derive(Clone, Debug, Default)]
pub struct RenderCtx {
    /// The connection the plugin is bound to (the HUD's window).
    pub conn: Option<i32>,
    /// Video surfaces per tile ([`crate::surface_sink::SurfaceSink`]).
    pub surfaces: Vec<(TileKey, u64)>,
    /// Swimble did not grant video surfaces: tiles say so.
    pub video_denied: bool,
    /// The host's `swimble.ui` is version 2 or later (native video player,
    /// filled/clickable badges, stage presentation).
    pub ui_v2: bool,
    /// Video statistics per tile (the controller's, `ui_v2` only).
    pub stats: HashMap<TileKey, Vec<VideoStats>>,
}

/// One tile of the viewer window.
#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    pub key: TileKey,
    pub label: String,
    /// Why there is no picture yet (or how it is carried).
    pub status: Option<String>,
    pub surface: Option<u64>,
    /// A watched screen with computer audio (volume/mute apply).
    pub audio: bool,
}

/// Turns view models into trees and UI events into actions.
#[derive(Default)]
pub struct UiBridge {
    /// The JSON last set per slot.
    sent: HashMap<String, String>,
    /// Slots to send again even if unchanged (just touched by the user).
    dirty: HashSet<String>,
    /// Whether the viewer window had remote tiles at the last render.
    had_remote_tiles: bool,
    /// Whether the viewer window is open (as far as we know).
    viewer_open: bool,
    /// Volume/mute per watched stream, as the user set them.
    gains: HashMap<TileKey, StreamGain>,
    /// `RenderCtx::ui_v2` at the last render.
    ui_v2: bool,
    /// The tiles whose statistics the controller was last asked for.
    stats_sent: Vec<TileKey>,
    /// A new list of tiles to ask statistics for (see
    /// [`UiBridge::take_stats_wanted`]).
    stats_pending: Option<Vec<TileKey>>,
    /// A stream just asked to watch: open the viewer when its tile shows up
    /// (opening it right away would close it again on the next render,
    /// which still has no tile).
    open_for: Option<TileKey>,
    /// The tiles of the last render.
    tiles_shown: HashSet<TileKey>,
}

impl UiBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// The trees for `vm`, as host operations (only what changed).
    pub fn render(&mut self, vm: &ViewModel, ctx: &RenderCtx) -> Vec<HostOp> {
        self.ui_v2 = ctx.ui_v2;
        let tiles = tiles(vm, &ctx.surfaces);
        let mut want: Vec<(String, Value)> = vec![("settings".into(), settings_tree(vm))];
        if let Some(conn) = ctx.conn.filter(|c| *c >= 0) {
            want.push((format!("hud:{conn}"), hud_tree(vm, !tiles.is_empty())));
        }
        if let Some(t) = status_tree(vm) {
            want.push(("status".into(), t));
        }
        if let Some(t) = user_menu_tree(vm) {
            want.push(("user_menu".into(), t));
        }
        let decoration = if ctx.ui_v2 {
            user_decoration_tree_v2(vm, ctx.conn)
        } else {
            user_decoration_tree(vm, ctx.conn)
        };
        if let Some(t) = decoration {
            want.push((DECORATION_SLOT.into(), t));
        }
        let viewer = if ctx.ui_v2 {
            viewer_tree_v2(vm, &tiles, &self.gains, &ctx.stats, ctx.video_denied)
        } else {
            viewer_tree(vm, &tiles, &self.gains, ctx.video_denied)
        };
        want.push((VIEWER_SLOT.into(), viewer));

        let mut ops = Vec::new();
        let wanted: HashSet<&str> = want.iter().map(|(s, _)| s.as_str()).collect();
        let mut gone: Vec<String> = self
            .sent
            .keys()
            .filter(|s| !wanted.contains(s.as_str()))
            .cloned()
            .collect();
        gone.sort();
        for slot in gone {
            self.sent.remove(&slot);
            ops.push(HostOp::ClearTree(slot));
        }
        for (slot, root) in want {
            let json = sui::document(root).to_string();
            debug_assert!(
                sui::validate(&slot, &json).is_ok(),
                "{slot}: {:?}",
                sui::validate(&slot, &json)
            );
            let unchanged = self.sent.get(&slot) == Some(&json);
            if unchanged && !self.dirty.contains(&slot) {
                continue;
            }
            self.sent.insert(slot.clone(), json.clone());
            ops.push(HostOp::SetTree { slot, json });
        }
        self.dirty.clear();

        // The viewer window comes up when the first watched stream does
        // and goes when nothing is left to show.
        let remote = tiles.iter().any(|t| t.key.owner != Owner::Local);
        // (open_window brings an open window forward, and one the user
        // closed comes back for the next stream.)
        let requested = self
            .open_for
            .is_some_and(|k| tiles.iter().any(|t| t.key == k));
        if requested {
            self.open_for = None;
        }
        if (remote && !self.had_remote_tiles) || requested {
            ops.push(self.open_viewer());
        }
        if tiles.is_empty() && self.viewer_open {
            self.viewer_open = false;
            ops.push(HostOp::CloseWindow(VIEWER.into()));
        }
        self.had_remote_tiles = remote;
        // Forget gains of streams no longer watched.
        let keys: HashSet<TileKey> = tiles.iter().map(|t| t.key).collect();
        self.gains.retain(|k, _| keys.contains(k));
        self.tiles_shown.clone_from(&keys);
        // The player's debug info shows the tiles' statistics (v2), which
        // the controller polls only for the tiles it is asked for.
        // Only while the viewer is shown: nobody sees the numbers otherwise.
        let mut wanted: Vec<TileKey> = if ctx.ui_v2 && self.viewer_open {
            keys.into_iter().collect()
        } else {
            Vec::new()
        };
        wanted.sort();
        if wanted != self.stats_sent {
            self.stats_sent = wanted.clone();
            self.stats_pending = Some(wanted);
        }
        ops
    }

    /// The tiles to ask the controller statistics for
    /// (`UiCommand::SetStatsWanted`), when that changed since the last call.
    pub fn take_stats_wanted(&mut self) -> Option<Vec<TileKey>> {
        self.stats_pending.take()
    }

    /// Whether tiles show statistics (render again now and then so the
    /// player's debug info stays current).
    pub fn wants_stats(&self) -> bool {
        !self.stats_sent.is_empty()
    }

    /// Open the viewer window (a dockable stage with `swimble.ui` v2).
    pub fn open_viewer(&mut self) -> HostOp {
        self.viewer_open = true;
        HostOp::OpenWindow {
            id: VIEWER.into(),
            options: if self.ui_v2 {
                VIEWER_OPTIONS_V2
            } else {
                VIEWER_OPTIONS
            }
            .into(),
        }
    }

    /// Operations the host rejected (e.g. `ui` switched off, which Swimble
    /// sends no event for, or a `hud:<conn>` not there yet): forget them, so
    /// the next render sends those trees again and reopens the viewer.
    /// Returns whether a later render should retry.
    pub fn failed(&mut self, ops: &[HostOp]) -> bool {
        let mut retry = false;
        for op in ops {
            match op {
                HostOp::SetTree { slot, .. } => {
                    self.sent.remove(slot);
                    retry = true;
                }
                HostOp::OpenWindow { .. } => {
                    self.viewer_open = false;
                    self.had_remote_tiles = false;
                    retry = true;
                }
                HostOp::ClearTree(_) | HostOp::CloseWindow(_) => {}
            }
        }
        retry
    }

    /// Remove every tree this bridge set (engine stop).
    pub fn clear_all(&mut self) -> Vec<HostOp> {
        let mut slots: Vec<String> = self.sent.drain().map(|(s, _)| s).collect();
        slots.sort();
        let mut ops: Vec<HostOp> = slots.into_iter().map(HostOp::ClearTree).collect();
        if std::mem::take(&mut self.viewer_open) {
            ops.push(HostOp::CloseWindow(VIEWER.into()));
        }
        ops
    }

    /// The actions for a UI event.
    pub fn on_event(&mut self, ev: &UiEvent, vm: &ViewModel) -> Vec<Action> {
        // Confirm or revert what the host shows optimistically.
        self.dirty.insert(ev.slot.clone());
        if ev.slot == "settings" {
            return settings_event(ev, vm)
                .into_iter()
                .map(Action::Cmd)
                .collect();
        }
        if ev.slot.starts_with("hud:") {
            return match ev.node.as_str() {
                "share.screen" if vm.sharing_screen => {
                    vec![Action::Cmd(UiCommand::Stop(StreamKind::Screen))]
                }
                "share.screen" => vec![Action::Cmd(UiCommand::StartScreen)],
                "share.camera" if vm.sharing_camera => {
                    vec![Action::Cmd(UiCommand::Stop(StreamKind::Camera))]
                }
                "share.camera" => vec![Action::Cmd(UiCommand::StartCamera)],
                "viewer.open" => vec![Action::OpenViewer],
                _ => Vec::new(),
            };
        }
        if ev.slot == "user_menu" {
            let actions = self.user_menu_event(ev, vm);
            return self.open_when_watching(actions);
        }
        if ev.slot == DECORATION_SLOT {
            let actions = live_badge_event(ev, vm);
            return self.open_when_watching(actions);
        }
        if ev.slot == VIEWER_SLOT {
            if ev.node == "window" && ev.action == "close" {
                // The user closed the viewer (swimble.ui v2 reports it).
                self.viewer_open = false;
                return Vec::new();
            }
            return self.viewer_event(ev, vm);
        }
        Vec::new()
    }

    /// A Watch together with OpenViewer: send the Watch now and open the
    /// viewer once the watched stream's tile exists (see `open_for`).
    fn open_when_watching(&mut self, actions: Vec<Action>) -> Vec<Action> {
        let watch = actions.iter().find_map(|a| match a {
            Action::Cmd(UiCommand::Watch { session, kind }) => Some(TileKey {
                owner: Owner::Remote(*session),
                kind: *kind,
            }),
            _ => None,
        });
        let Some(key) = watch else {
            return actions;
        };
        if self.tiles_shown.contains(&key) {
            // Already watched: the tile exists, just raise the viewer.
            return actions;
        }
        self.open_for = Some(key);
        actions
            .into_iter()
            .filter(|a| !matches!(a, Action::OpenViewer))
            .collect()
    }

    fn user_menu_event(&mut self, ev: &UiEvent, vm: &ViewModel) -> Vec<Action> {
        let Some(session) = ev.session else {
            return Vec::new();
        };
        let name = vm.user_name(session);
        let watch = |kind: StreamKind| {
            if shares(vm, session, kind) {
                vec![
                    Action::Cmd(UiCommand::Watch { session, kind }),
                    Action::OpenViewer,
                ]
            } else {
                vec![Action::Notify(format!(
                    "{name} is not sharing their {} with mvid.",
                    kind.as_str()
                ))]
            }
        };
        match ev.node.as_str() {
            "watch.screen" => watch(StreamKind::Screen),
            "watch.camera" => watch(StreamKind::Camera),
            "unwatch" => {
                let w = watched(vm);
                KINDS
                    .into_iter()
                    .filter(|k| w.contains(&(session, *k)))
                    .map(|kind| Action::Cmd(UiCommand::Unwatch { session, kind }))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    fn viewer_event(&mut self, ev: &UiEvent, vm: &ViewModel) -> Vec<Action> {
        // Node ids: tile.<key>.<control>.
        let Some(rest) = ev.node.strip_prefix("tile.") else {
            return Vec::new();
        };
        let Some((key, control)) = rest.rsplit_once('.') else {
            return Vec::new();
        };
        let Some(tile) = parse_tile_id(key) else {
            return Vec::new();
        };
        match (control, tile.owner) {
            ("stop", Owner::Local) => vec![Action::Cmd(UiCommand::Stop(tile.kind))],
            ("stop", Owner::Remote(session)) => vec![Action::Cmd(UiCommand::Unwatch {
                session,
                kind: tile.kind,
            })],
            ("vol", Owner::Remote(_)) => {
                let Some(v) = ev.value.as_f64().filter(|v| v.is_finite()) else {
                    return Vec::new();
                };
                let g = self.gains.entry(tile).or_default();
                g.volume = (v as f32).clamp(0.0, 2.0);
                vec![Action::Cmd(UiCommand::SetStreamGain { tile, gain: *g })]
            }
            ("mute", Owner::Remote(_)) => {
                let Some(m) = ev.value.as_bool() else {
                    return Vec::new();
                };
                let g = self.gains.entry(tile).or_default();
                g.muted = m;
                vec![Action::Cmd(UiCommand::SetStreamGain { tile, gain: *g })]
            }
            // The native player's own controls (swimble.ui v2).
            ("video", Owner::Remote(_)) => match ev.action.as_str() {
                "volume" => {
                    let Some(v) = ev.value.as_f64().filter(|v| v.is_finite()) else {
                        return Vec::new();
                    };
                    let g = self.gains.entry(tile).or_default();
                    g.volume = (v as f32).clamp(0.0, VOLUME_MAX);
                    vec![Action::Cmd(UiCommand::SetStreamGain { tile, gain: *g })]
                }
                "mute" => {
                    let Some(m) = ev.value.as_bool() else {
                        return Vec::new();
                    };
                    let g = self.gains.entry(tile).or_default();
                    g.muted = m;
                    vec![Action::Cmd(UiCommand::SetStreamGain { tile, gain: *g })]
                }
                _ => Vec::new(),
            },
            _ => {
                let _ = vm;
                Vec::new()
            }
        }
    }
}

/// A click on a sharer's LIVE badge (`live.<session>`, swimble.ui v2):
/// open the viewer, watching that user first if needed (their screen if
/// they share it, else their camera).
fn live_badge_event(ev: &UiEvent, vm: &ViewModel) -> Vec<Action> {
    if ev.action != "click" {
        return Vec::new();
    }
    let Some(session) = ev
        .node
        .strip_prefix("live.")
        .and_then(|s| s.parse::<u32>().ok())
        .or(ev.session)
    else {
        return Vec::new();
    };
    if watched(vm).iter().any(|(s, _)| *s == session) {
        return vec![Action::OpenViewer];
    }
    let is_local = vm.local_session == Some(session)
        || vm.users.iter().any(|u| u.session == session && u.is_local);
    if is_local {
        // Our own share: the viewer shows its preview.
        return vec![Action::OpenViewer];
    }
    match KINDS.into_iter().find(|k| shares(vm, session, *k)) {
        Some(kind) => vec![
            Action::Cmd(UiCommand::Watch { session, kind }),
            Action::OpenViewer,
        ],
        None => vec![Action::Notify(format!(
            "{} is not sharing with mvid any more.",
            vm.user_name(session)
        ))],
    }
}

// --------------------------------------------------------------- helpers

/// Remote tiles that may show video: watched, or still shared by their owner.
/// A stream that is neither has ended, even if its track has not (yet).
pub fn live_remote_tiles(vm: &ViewModel) -> HashSet<TileKey> {
    let mut out: HashSet<TileKey> = watched(vm)
        .into_iter()
        .map(|(s, k)| TileKey::remote(s, k))
        .collect();
    for u in vm.users.iter().filter(|u| !u.is_local) {
        for kind in KINDS {
            if shares(vm, u.session, kind) {
                out.insert(TileKey::remote(u.session, kind));
            }
        }
    }
    for (s, k) in &vm.sfu_available {
        out.insert(TileKey::remote(*s, *k));
    }
    out
}

/// Whether another user shares `kind` (announced, or in the bridge's room).
fn shares(vm: &ViewModel, session: u32, kind: StreamKind) -> bool {
    vm.users
        .iter()
        .find(|u| u.session == session)
        .is_some_and(|u| {
            !u.is_local
                && (match kind {
                    StreamKind::Screen => u.screen,
                    StreamKind::Camera => u.camera,
                } || vm.sfu_available.contains(&(session, kind)))
        })
}

fn kind_label(kind: StreamKind) -> &'static str {
    match kind {
        StreamKind::Screen => "Screen sharing",
        StreamKind::Camera => "Camera",
    }
}

/// `r17.screen`, `local.camera`.
pub fn tile_id(t: TileKey) -> String {
    match t.owner {
        Owner::Local => format!("local.{}", t.kind.as_str()),
        Owner::Remote(s) => format!("r{s}.{}", t.kind.as_str()),
    }
}

pub fn parse_tile_id(s: &str) -> Option<TileKey> {
    let (owner, kind) = s.split_once('.')?;
    let kind = match kind {
        "screen" => StreamKind::Screen,
        "camera" => StreamKind::Camera,
        _ => return None,
    };
    if owner == "local" {
        return Some(TileKey::local(kind));
    }
    Some(TileKey::remote(
        owner.strip_prefix('r')?.parse().ok()?,
        kind,
    ))
}

fn serde_str<T: serde::Serialize>(v: T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn serde_parse<T: serde::de::DeserializeOwned>(v: &Value) -> Option<T> {
    serde_json::from_value(v.clone()).ok()
}

fn hint(id: &str, text: &str) -> Value {
    json!({"type":"label","id":id,"text":text,"style":"caption"})
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .filter(|f| f.is_finite())
}

/// Sort key of a stream (screen before camera).
fn stream_order(k: &(u32, StreamKind)) -> (u32, bool) {
    (k.0, k.1 == StreamKind::Camera)
}

fn sorted(mut w: Vec<(u32, StreamKind)>) -> Vec<(u32, StreamKind)> {
    w.sort_by_key(stream_order);
    w.dedup();
    w
}

/// Streams the user watches (or asked to), sorted.
pub fn watched(vm: &ViewModel) -> Vec<(u32, StreamKind)> {
    let mut w: Vec<(u32, StreamKind)> = Vec::new();
    w.extend(vm.sfu_watching.iter().copied());
    w.extend(vm.sfu_streams.iter().copied());
    w.extend(
        vm.watches
            .iter()
            .filter(|(_, s)| !s.is_terminal())
            .map(|(k, _)| *k),
    );
    if let Some(p) = &vm.p2p_prompt {
        w.extend(p.watch.iter().copied());
    }
    sorted(w)
}

/// How a watched stream is doing (as the companion app's roster says it).
pub fn watch_status(vm: &ViewModel, session: u32, kind: StreamKind) -> String {
    let key = (session, kind);
    if vm.sfu_streams.contains(&key) {
        return "via the server".into();
    }
    if vm.sfu_watching.contains(&key) {
        return if vm.sfu_available.contains(&key) {
            "connecting…".into()
        } else {
            "waiting for the stream…".into()
        };
    }
    let via = vm.watch_via.get(&key).map(|v| vm.user_name(*v));
    match (vm.watches.get(&key), via) {
        (None, _)
            if vm
                .p2p_prompt
                .as_ref()
                .is_some_and(|p| p.watch.contains(&key)) =>
        {
            "waiting for your OK…".into()
        }
        (Some(WatchState::Requesting), Some(v)) => format!("requesting via {v}…"),
        (Some(WatchState::Requesting), None) => "requesting… (they may have to accept)".into(),
        (Some(WatchState::Connecting), _) => "connecting…".into(),
        (Some(WatchState::Connected), Some(v)) => format!("watching via {v}"),
        (Some(WatchState::Connected), None) => "watching directly".into(),
        (Some(WatchState::Rerouting), _) => "rerouting…".into(),
        _ => String::new(),
    }
}

/// The viewer window's tiles: our previews first, then watched streams.
pub fn tiles(vm: &ViewModel, surfaces: &[(TileKey, u64)]) -> Vec<Tile> {
    let surface = |k: TileKey| surfaces.iter().find(|(t, _)| *t == k).map(|(_, s)| *s);
    let mut out = Vec::new();
    for (on, kind) in [
        (vm.sharing_screen, StreamKind::Screen),
        (vm.sharing_camera, StreamKind::Camera),
    ] {
        if on {
            let key = TileKey::local(kind);
            out.push(Tile {
                key,
                label: format!("You · {}", kind.as_str()),
                status: Some(viewers_text(vm.viewers, vm.relayed_viewers)),
                surface: surface(key),
                audio: false,
            });
        }
    }
    let mut keys = watched(vm);
    // A stream still rendering after its watch state went away (while its
    // owner still shares it; see `remote_tile_alive`).
    keys.extend(surfaces.iter().filter_map(|(t, _)| match t.owner {
        Owner::Remote(s) if shares(vm, s, t.kind) => Some((s, t.kind)),
        _ => None,
    }));
    for (session, kind) in sorted(keys) {
        let key = TileKey::remote(session, kind);
        let mut label = format!("{} · {}", vm.user_name(session), kind.as_str());
        // A relayed stream always names the relay (it re-encodes).
        if let Some(v) = vm.watch_via.get(&(session, kind)) {
            label.push_str(&format!(" · via {}", vm.user_name(*v)));
        }
        let status = watch_status(vm, session, kind);
        out.push(Tile {
            key,
            label,
            status: (!status.is_empty()).then_some(status),
            surface: surface(key),
            audio: kind == StreamKind::Screen
                && vm
                    .users
                    .iter()
                    .any(|u| u.session == session && u.screen_audio),
        });
    }
    out
}

fn viewers_text(direct: usize, relayed: usize) -> String {
    if relayed > 0 {
        format!("{direct} direct viewer(s) · {relayed} via relays")
    } else {
        format!("{direct} direct viewer(s)")
    }
}

fn plugin_text(p: &PluginStatus) -> String {
    match p {
        PluginStatus::NotConfigured | PluginStatus::Waiting => "Waiting for the plugin".into(),
        PluginStatus::Connecting => "Connecting to the plugin…".into(),
        PluginStatus::Connected { version } => format!("Plugin {version} connected"),
        PluginStatus::Disconnected { reason } => format!("Plugin disconnected: {reason}"),
        PluginStatus::Shutdown => "The plugin is shutting down".into(),
        PluginStatus::VersionMismatch { plugin, app } => format!(
            "The plugin speaks IPC version {plugin}, the engine {app}: update the mvid plugin"
        ),
    }
}

// ----------------------------------------------------------------- trees

/// `hud:<conn>`.
pub fn hud_tree(vm: &ViewModel, has_tiles: bool) -> Value {
    let connected = matches!(vm.plugin, PluginStatus::Connected { .. });
    if !connected {
        return json!({"type":"hstack","children":[
            {"type":"label","id":"hud.status","text":"mvid: starting…","style":"caption"}
        ]});
    }
    let off = !vm.server_connected;
    let mut children = vec![if vm.sharing_screen {
        json!({"type":"button","id":"share.screen","label":"Stop Screen",
               "symbol":"stop.circle","role":"destructive","style":"glass"})
    } else {
        json!({"type":"button","id":"share.screen","label":"Share Screen",
               "symbol":"rectangle.on.rectangle","style":"glass","disabled":off})
    }];
    if vm.camera_supported || vm.sharing_camera {
        children.push(if vm.sharing_camera {
            json!({"type":"button","id":"share.camera","label":"Stop Camera",
                   "symbol":"video.slash","role":"destructive","style":"glass"})
        } else {
            json!({"type":"button","id":"share.camera","label":"Camera",
                   "symbol":"video","style":"glass","disabled":off})
        });
    }
    if vm.sharing_screen || vm.sharing_camera {
        let n = vm.viewers + vm.relayed_viewers;
        children.push(json!({"type":"badge","id":"viewers","text":n.to_string(),"symbol":"eye"}));
    }
    if has_tiles {
        children.push(json!({"type":"button","id":"viewer.open","label":"Viewer",
                             "symbol":"play.rectangle","style":"plain"}));
    }
    json!({"type":"hstack","children":children})
}

/// `status`: mode, and the viewer count while sharing.
pub fn status_tree(vm: &ViewModel) -> Option<Value> {
    if !vm.server_connected {
        return None;
    }
    let mode = if vm.mode.is_empty() { "P2P" } else { vm.mode };
    let mut children = vec![json!({"type":"badge","id":"mvid.mode",
        "text":format!("mvid · {mode}"),"symbol":"video.bubble"})];
    if vm.sharing_screen || vm.sharing_camera {
        children.push(json!({"type":"badge","id":"mvid.live","color":"red",
            "text":format!("Live · {}", vm.viewers + vm.relayed_viewers),"symbol":"eye"}));
    }
    Some(json!({"type":"hstack","children":children}))
}

/// `user_menu`: shown while somebody else shares something.
pub fn user_menu_tree(vm: &ViewModel) -> Option<Value> {
    let others = vm.users.iter().filter(|u| !u.is_local);
    let room = |k: StreamKind| vm.sfu_available.iter().any(|(_, kind)| *kind == k);
    let mut screen = room(StreamKind::Screen);
    let mut camera = room(StreamKind::Camera);
    for u in others {
        screen |= u.screen;
        camera |= u.camera;
    }
    let watching = !watched(vm).is_empty();
    let mut items = Vec::new();
    if screen {
        items.push(
            json!({"type":"button","id":"watch.screen","label":"Watch screen",
                          "symbol":"rectangle.on.rectangle"}),
        );
    }
    if camera {
        items.push(
            json!({"type":"button","id":"watch.camera","label":"Watch camera",
                          "symbol":"video"}),
        );
    }
    if watching {
        items.push(
            json!({"type":"button","id":"unwatch","label":"Stop watching",
                          "symbol":"stop.circle"}),
        );
    }
    (!items.is_empty()).then(|| json!({"type":"vstack","children":items}))
}

fn share_symbol(screen: bool, camera: bool) -> &'static str {
    match (screen, camera) {
        (true, true) => "rectangle.inset.filled.and.person.filled",
        (true, false) => "rectangle.on.rectangle",
        _ => "video.fill",
    }
}

/// `user_decoration` (swimble.ui v2): a red, clickable "LIVE" badge on
/// every user who shares (a click opens their stream).
pub fn user_decoration_tree_v2(vm: &ViewModel, conn: Option<i32>) -> Option<Value> {
    let conn = conn.filter(|c| *c >= 0)?;
    let children: Vec<Value> = vm
        .users
        .iter()
        .filter(|u| u.screen || u.camera)
        .map(|u| {
            json!({"type":"badge","id":format!("live.{}", u.session),"for":u.session,
                   "conn":conn,"text":"LIVE","symbol":share_symbol(u.screen, u.camera),
                   "color":"red","style":"filled"})
        })
        .collect();
    (!children.is_empty()).then(|| json!({"type":"vstack","children":children}))
}

/// `user_decoration`: who shares what (screen / camera icons).
pub fn user_decoration_tree(vm: &ViewModel, conn: Option<i32>) -> Option<Value> {
    let conn = conn.filter(|c| *c >= 0)?;
    let mut children = Vec::new();
    for u in vm.users.iter().filter(|u| u.screen || u.camera) {
        let symbol = share_symbol(u.screen, u.camera);
        children.push(json!({"type":"image","for":u.session,"conn":conn,"symbol":symbol}));
    }
    (!children.is_empty()).then(|| json!({"type":"vstack","children":children}))
}

/// `window:viewer`.
pub fn viewer_tree(
    vm: &ViewModel,
    tiles: &[Tile],
    gains: &HashMap<TileKey, StreamGain>,
    video_denied: bool,
) -> Value {
    let mut children = Vec::new();
    if tiles.is_empty() {
        children.push(json!({"type":"label","id":"viewer.empty",
            "text":"Nothing to watch. Right-click someone who shares and choose Watch."}));
    }
    if video_denied {
        children.push(json!({"type":"label","id":"viewer.denied","color":"orange",
            "text":"Swimble has not allowed mvid to show video (Settings › Plugins › mvid)."}));
    }
    for t in tiles {
        let id = tile_id(t.key);
        let mut col = vec![json!({"type":"label","id":format!("tile.{id}.label"),
                                  "text":t.label,"style":"headline"})];
        match t.surface {
            Some(s) => col.push(json!({"type":"video","id":format!("tile.{id}.video"),
                                       "surface_id":s,"fit":"fit"})),
            None => col.push(json!({"type":"progress","id":format!("tile.{id}.wait"),
                                    "label":"waiting for video…"})),
        }
        let mut row = Vec::new();
        if let Some(st) = &t.status {
            row.push(json!({"type":"label","id":format!("tile.{id}.status"),
                            "text":st,"style":"caption"}));
        }
        row.push(json!({"type":"spacer"}));
        if t.audio {
            let g = gains.get(&t.key).copied().unwrap_or_default();
            row.push(
                json!({"type":"slider","id":format!("tile.{id}.vol"),"label":"Volume",
                            "min":0.0,"max":2.0,"step":0.05,"value":g.volume}),
            );
            row.push(
                json!({"type":"toggle","id":format!("tile.{id}.mute"),"label":"Mute",
                            "value":g.muted}),
            );
        }
        row.push(json!({"type":"button","id":format!("tile.{id}.stop"),
            "label": if t.key.owner == Owner::Local { "Stop sharing" } else { "Stop" },
            "role": if t.key.owner == Owner::Local { "destructive" } else { "cancel" },
            "style":"bordered"}));
        col.push(json!({"type":"hstack","id":format!("tile.{id}.controls"),"children":row}));
        children.push(json!({"type":"vstack","id":format!("tile.{id}"),"children":col}));
    }
    if let Some(m) = vm.messages.back() {
        children.push(json!({"type":"label","id":"viewer.message","text":m,"style":"caption"}));
    }
    json!({"type":"scroll","children":[{"type":"vstack","id":"tiles","spacing":12,
                                        "children":children}]})
}

/// `window:viewer` (swimble.ui v2): one native video player per tile.
pub fn viewer_tree_v2(
    vm: &ViewModel,
    tiles: &[Tile],
    gains: &HashMap<TileKey, StreamGain>,
    stats: &HashMap<TileKey, Vec<VideoStats>>,
    video_denied: bool,
) -> Value {
    let mut children = Vec::new();
    if tiles.is_empty() {
        children.push(json!({"type":"label","id":"viewer.empty",
            "text":"Nothing to watch. Right-click someone who shares and choose Watch."}));
    }
    if video_denied {
        children.push(json!({"type":"label","id":"viewer.denied","color":"orange",
            "text":"Swimble has not allowed mvid to show video (Settings › Plugins › mvid)."}));
    }
    for t in tiles {
        let id = tile_id(t.key);
        let local = t.key.owner == Owner::Local;
        let stop = json!({"type":"button","id":format!("tile.{id}.stop"),
            "label": if local { "Stop sharing" } else { "Stop watching" },
            "symbol": if local { "stop.circle" } else { "xmark.circle" },
            "role": if local { "destructive" } else { "cancel" }});
        let Some(surface) = t.surface else {
            // No picture yet: the label, why, and Stop.
            let mut col = vec![
                json!({"type":"label","id":format!("tile.{id}.label"),
                       "text":t.label,"style":"headline"}),
                json!({"type":"progress","id":format!("tile.{id}.wait"),
                       "label":"waiting for video…"}),
            ];
            let mut row = Vec::new();
            if let Some(st) = &t.status {
                row.push(json!({"type":"label","id":format!("tile.{id}.status"),
                                "text":st,"style":"caption"}));
            }
            row.push(json!({"type":"spacer"}));
            let mut stop = stop;
            stop["style"] = json!("bordered");
            row.push(stop);
            col.push(json!({"type":"hstack","id":format!("tile.{id}.controls"),"children":row}));
            children.push(json!({"type":"vstack","id":format!("tile.{id}"),"children":col}));
            continue;
        };
        let mut video = json!({"type":"video","id":format!("tile.{id}.video"),
            "surface_id":surface,"fit":"fit","controls":true,"title":t.label,
            "live":!local,"actions":[stop]});
        if let Some(st) = &t.status {
            video["subtitle"] = json!(st);
        }
        if t.audio {
            let g = gains.get(&t.key).copied().unwrap_or_default();
            video["volume"] = json!(g.volume);
            video["volume_max"] = json!(VOLUME_MAX);
            video["muted"] = json!(g.muted);
        }
        let rows = stat_rows(t, stats.get(&t.key).map(Vec::as_slice).unwrap_or_default());
        if !rows.is_empty() {
            video["stats"] = Value::Array(rows);
        }
        children.push(json!({"type":"vstack","id":format!("tile.{id}"),"children":[video]}));
    }
    if let Some(m) = vm.messages.back() {
        children.push(json!({"type":"label","id":"viewer.message","text":m,"style":"caption"}));
    }
    json!({"type":"scroll","children":[{"type":"vstack","id":"tiles","spacing":12,
                                        "children":children}]})
}

/// The player's debug info for a tile: its state and, per connection, the
/// controller's statistics (only what it measured; at most
/// [`sui::MAX_VIDEO_STATS`] rows).
pub fn stat_rows(t: &Tile, list: &[VideoStats]) -> Vec<Value> {
    fn kbps(v: f64) -> String {
        format!("{v:.0} kbps")
    }
    let mut rows: Vec<(String, String)> = Vec::new();
    rows.push(("Stream".into(), t.key.kind.as_str().into()));
    if let Some(st) = &t.status {
        rows.push(("Status".into(), st.clone()));
    }
    for s in list {
        // Several connections (a share with several viewers): name each.
        let p = if list.len() > 1 {
            format!("{} · ", s.label)
        } else {
            String::new()
        };
        let dir = if s.outbound { "sending" } else { "receiving" };
        rows.push((format!("{p}Transport"), format!("{} · {dir}", s.label)));
        if s.width > 0 {
            rows.push((
                format!("{p}Resolution"),
                format!("{}x{}", s.width, s.height),
            ));
            rows.push((format!("{p}Frame rate"), format!("{:.1} fps", s.fps)));
        }
        if let Some((w, h, fps)) = s.source {
            rows.push((format!("{p}Capture"), format!("{w}x{h} @ {fps:.0} fps")));
        }
        if let Some(b) = s.bitrate_kbps {
            let mut v = kbps(b);
            if let Some(t) = s.target_kbps {
                v.push_str(&format!(" (target {t:.0})"));
            }
            rows.push((format!("{p}Bitrate"), v));
        }
        if !s.codec.is_empty() {
            let mut v = s.codec.clone();
            if !s.implementation.is_empty() {
                v.push_str(&format!(" ({})", s.implementation));
            }
            rows.push((format!("{p}Codec"), v));
        }
        if s.layers > 1 {
            rows.push((format!("{p}Layers"), s.layers.to_string()));
        }
        if let Some(r) = s.rtt_ms {
            rows.push((format!("{p}RTT"), format!("{r:.0} ms")));
        }
        if let Some(l) = s.loss_pct {
            rows.push((format!("{p}Loss"), format!("{l:.1}%")));
        }
        if let Some(j) = s.jitter_ms {
            rows.push((format!("{p}Jitter"), format!("{j:.0} ms")));
        }
        if let Some(d) = s.frames_dropped {
            rows.push((format!("{p}Dropped frames"), d.to_string()));
        }
        if !s.path.is_empty() {
            rows.push((format!("{p}Path"), s.path.clone()));
        }
        if s.outbound && !s.limited_by.is_empty() {
            rows.push((format!("{p}Limited by"), s.limited_by.clone()));
        }
        if let Some(a) = &s.audio {
            rows.push((format!("{p}Audio"), a.line()));
        }
    }
    rows.truncate(sui::MAX_VIDEO_STATS);
    rows.into_iter()
        .map(|(label, value)| {
            let mut label = label;
            truncate_utf8(&mut label, sui::MAX_STAT_LABEL);
            let mut value = value;
            truncate_utf8(&mut value, sui::MAX_STAT_VALUE);
            json!({"label":label,"value":value})
        })
        .collect()
}

fn truncate_utf8(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

fn picker(id: &str, label: &str, options: Vec<(Value, String)>, value: Value) -> Value {
    let options: Vec<Value> = options
        .into_iter()
        .map(|(v, l)| json!({"value":v,"label":l}))
        .collect();
    json!({"type":"picker","id":id,"label":label,"options":options,"value":value})
}

/// `settings`: the companion app's settings window.
pub fn settings_tree(vm: &ViewModel) -> Value {
    let v = &vm.config.video;
    let mut sections = Vec::new();

    // Status.
    let mut status = vec![json!({"type":"label","id":"st.plugin","text":plugin_text(&vm.plugin)})];
    if vm.server_connected {
        let mut mode = format!("Mode: {}", if vm.mode.is_empty() { "P2P" } else { vm.mode });
        if let Some(b) = &vm.bridge {
            mode.push_str(&format!(
                " · bridge {} ({})",
                mvid_app::core::short_hash(&b.hash),
                b.trusted.unwrap_or("not trusted")
            ));
        }
        match &vm.sfu {
            SfuStatus::Failed(e) => mode.push_str(&format!(" · bridge failed: {e}")),
            SfuStatus::Connected { .. } => mode.push_str(" · connected to the bridge"),
            _ => {}
        }
        status.push(json!({"type":"label","id":"st.mode","text":mode,"style":"caption"}));
    }
    if let Some(why) = &vm.settings_unsaved {
        status.push(
            json!({"type":"label","id":"st.unsaved","text":why,"color":"orange",
                           "symbol":"exclamationmark.triangle"}),
        );
    }
    for (i, m) in vm.messages.iter().enumerate() {
        status.push(json!({"type":"label","id":format!("st.msg.{i}"),"text":m,"style":"caption"}));
    }
    if !vm.messages.is_empty() {
        status.push(
            json!({"type":"button","id":"messages.clear","label":"Clear messages",
                           "style":"plain"}),
        );
    }
    sections.push(json!({"type":"section","id":"sec.status","title":"mvid","children":status}));

    // Video quality.
    let mut q = Vec::new();
    for kind in KINDS {
        let cur = v.stream(kind).quality;
        let mut opts: Vec<(Value, String)> = Quality::PRESETS
            .iter()
            .map(|p| (json!(serde_str(*p)), p.label().to_owned()))
            .collect();
        if cur == Quality::Custom {
            opts.push((
                json!(serde_str(Quality::Custom)),
                Quality::Custom.label().into(),
            ));
        }
        q.push(picker(
            &format!("q.{}", kind.as_str()),
            kind_label(kind),
            opts,
            json!(serde_str(cur)),
        ));
        q.push(hint(&format!("q.{}.hint", kind.as_str()), cur.explain()));
        if kind == StreamKind::Screen {
            q.push(picker(
                "content",
                "Screen sharing is optimised for",
                ScreenContent::ALL
                    .iter()
                    .map(|c| (json!(serde_str(*c)), c.label().to_owned()))
                    .collect(),
                json!(serde_str(v.screen_content)),
            ));
            q.push(hint("content.hint", v.screen_content.explain()));
            q.push(json!({"type":"toggle","id":"share_audio",
                "label":"Share computer audio when sharing my screen","value":v.share_audio}));
            q.push(hint(
                "share_audio.hint",
                "Viewers hear what your computer plays, never your voice chat (Swimble is \
                 left out). Turning it off stops the audio at once.",
            ));
            if cfg!(target_os = "windows") {
                q.push(json!({"type":"toggle","id":"gpu_encode",
                    "label":"Encode my screen on the graphics card","value":v.gpu_encode}));
            }
        }
    }
    sections
        .push(json!({"type":"section","id":"sec.quality","title":"Video quality","children":q}));

    // Camera.
    if vm.camera_supported {
        let mut cam = Vec::new();
        let cur_id = &vm.config.camera_id;
        let cur_dev = vm.config.camera_device;
        let mut opts: Vec<(Value, String)> = Vec::new();
        if vm.cameras.is_empty() {
            opts.push((json!("0|"), "Default camera".into()));
        }
        for c in &vm.cameras {
            opts.push((json!(format!("{}|{}", c.index, c.id)), c.name.clone()));
        }
        let selected = vm
            .cameras
            .iter()
            .find(|c| {
                (!cur_id.is_empty() && c.id == *cur_id) || (cur_id.is_empty() && c.index == cur_dev)
            })
            .map(|c| format!("{}|{}", c.index, c.id))
            .unwrap_or_else(|| format!("{cur_dev}|{cur_id}"));
        cam.push(picker("camera", "Which camera", opts, json!(selected)));
        if vm.cameras_loading {
            cam.push(
                json!({"type":"progress","id":"cameras.loading","label":"Looking for cameras…"}),
            );
        } else {
            cam.push(
                json!({"type":"button","id":"cameras.refresh","label":"Look for cameras again",
                            "symbol":"arrow.clockwise","style":"plain"}),
            );
        }
        if let Some(e) = &vm.cameras_error {
            cam.push(hint(
                "cameras.error",
                &format!("Could not list cameras ({e}); the default camera is used."),
            ));
        }
        sections.push(json!({"type":"section","id":"sec.camera","title":"Camera","children":cam}));
    }

    // While watching.
    let buffers: Vec<(Value, String)> = mvid_app::settings::WATCH_BUFFERS_MS
        .iter()
        .map(|ms| {
            let l = if *ms == 0 {
                "Off (lowest delay)".to_string()
            } else {
                format!("{ms} ms")
            };
            (json!(ms), l)
        })
        .collect();
    let watch = vec![
        picker(
            "watch_buffer",
            "Extra buffering",
            buffers,
            json!(v.watch_buffer_ms),
        ),
        hint(
            "watch_buffer.hint",
            "Holds received video and sound this much longer before showing it, so short \
             network hiccups do not show as stutter. Adds that much delay; applies at once.",
        ),
        json!({"type":"toggle","id":"keep_awake","label":"Keep screen awake while watching",
               "value":v.keep_screen_awake}),
    ];
    sections
        .push(json!({"type":"section","id":"sec.watch","title":"While watching","children":watch}));

    // Direct connections.
    let (state, can_reset) = match vm.consent {
        ConsentState::Ask => ("mvid asks you before connecting directly.", false),
        ConsentState::ThisServer => (
            "Allowed on this server until Swimble quits (\"Connect this time\").",
            true,
        ),
        ConsentState::Always => ("Always allowed (\"Always allow\").", true),
    };
    let direct = vec![
        json!({"type":"label","id":"consent.state","text":state}),
        json!({"type":"button","id":"consent.reset","label":"Ask me again","disabled":!can_reset}),
        hint(
            "consent.hint",
            "A direct connection shows the other person your IP address. Through a server's \
             video bridge it does not.",
        ),
        json!({"type":"slider","id":"p2p.max_viewers","label":"Most direct viewers",
               "min":1,"max":P2P_MAX_VIEWERS_LIMIT,"step":1,"value":vm.config.p2p_max_viewers}),
        hint(
            "p2p.max_viewers.hint",
            "How many people can watch each of your streams directly at once. Each one adds \
             to your upload; viewers through a video bridge do not count.",
        ),
        json!({"type":"toggle","id":"relay","label":"Help relay streams to others",
               "value":vm.config.p2p_relay}),
        json!({"type":"slider","id":"relay.capacity","label":"Relay to at most",
               "min":0,"max":P2P_RELAY_CAPACITY_LIMIT,"step":1,
               "value":vm.config.p2p_relay_capacity,"disabled":!vm.config.p2p_relay}),
    ];
    sections.push(
        json!({"type":"section","id":"sec.direct","title":"Direct connections",
                         "children":direct}),
    );

    // Advanced.
    let mut adv = Vec::new();
    for kind in KINDS {
        let k = kind.as_str();
        let p = v.effective(kind);
        let mut rows = Vec::new();
        rows.push(picker(
            &format!("adv.{k}.height"),
            "Max resolution",
            HEIGHTS
                .iter()
                .map(|h| {
                    let l = if *h == 0 {
                        "As captured".into()
                    } else {
                        format!("{h}p")
                    };
                    (json!(h), l)
                })
                .collect(),
            json!(p.max_height),
        ));
        rows.push(json!({"type":"stepper","id":format!("adv.{k}.fps"),
            "label":format!("Max frame rate: {} fps", p.max_fps),
            "min":1,"max":mvid_app::settings::MAX_FPS,"step":1,"value":p.max_fps}));
        rows.push(json!({"type":"stepper","id":format!("adv.{k}.kbps"),
            "label":format!("Max bitrate: {} kbps", p.max_bitrate_kbps),
            "min":mvid_app::settings::MIN_KBPS,"max":mvid_app::settings::MAX_KBPS,
            "step":100,"value":p.max_bitrate_kbps}));
        let order = order_codecs(&p.codecs, &vm.encodable);
        let n = order.len();
        for (i, c) in order.iter().enumerate() {
            rows.push(json!({"type":"hstack","id":format!("adv.{k}.codec.{i}"),"children":[
                {"type":"label","text":format!("{}. {}", i + 1, c.label()),"style":"monospaced"},
                {"type":"spacer"},
                {"type":"button","id":format!("adv.{k}.codec.{i}.up"),"label":"Up",
                 "symbol":"chevron.up","style":"plain","disabled":i == 0},
                {"type":"button","id":format!("adv.{k}.codec.{i}.down"),"label":"Down",
                 "symbol":"chevron.down","style":"plain","disabled":i + 1 >= n}
            ]}));
        }
        rows.push(picker(
            &format!("adv.{k}.degradation"),
            "When short of bandwidth",
            Degradation::ALL
                .iter()
                .map(|d| (json!(serde_str(*d)), d.label().to_owned()))
                .collect(),
            json!(serde_str(p.degradation)),
        ));
        rows.push(json!({"type":"toggle","id":format!("adv.{k}.simulcast"),
            "label":"Simulcast: send several sizes (video bridge only)","value":p.simulcast}));
        adv.push(json!({"type":"section","id":format!("sec.adv.{k}"),
            "title":format!("{} · {}", kind_label(kind), v.stream(kind).quality.label()),
            "children":rows}));
    }
    let turn = vm.config.turn.clone().unwrap_or_default();
    let has_pw = !turn.credential.is_empty();
    let other = vec![
        json!({"type":"toggle","id":"stats_all","label":"Show video stats on all videos",
               "value":v.show_stats_all}),
        hint(
            "net.hint",
            "STUN/TURN servers help direct connections through routers. They see your public \
             IP address. Applies to new connections. Separate several with spaces.",
        ),
        json!({"type":"text_field","id":"net.stun","label":"STUN servers",
               "placeholder":"stun:stun.example.org:3478","value":vm.config.ice_servers.join(" ")}),
        json!({"type":"text_field","id":"net.turn_urls","label":"TURN relay (optional)",
               "placeholder":"turn:turn.example.org:3478","value":turn.urls.join(" ")}),
        json!({"type":"text_field","id":"net.turn_user","label":"TURN username",
               "value":turn.username,"disabled":turn.urls.is_empty()}),
        json!({"type":"secure_field","id":"net.turn_password","label":"TURN password",
               "placeholder": if has_pw { "(saved; type to replace)" } else { "" },
               "disabled":turn.urls.is_empty()}),
        picker(
            "log_level",
            "Log level",
            std::iter::once((json!(""), "default".to_string()))
                .chain(LOG_LEVELS.iter().map(|l| (json!(l), l.to_string())))
                .collect(),
            json!(vm.config.log_level),
        ),
        json!({"type":"button","id":"reset_quality","label":"Reset quality settings to defaults"}),
    ];
    adv.push(
        json!({"type":"section","id":"sec.adv.other","title":"Network and diagnostics",
                    "children":other}),
    );
    sections.push(json!({"type":"section","id":"sec.adv","title":"Advanced","children":adv}));

    json!({"type":"form","children":sections})
}

// ------------------------------------------------------- settings events

fn video_cmd(vm: &ViewModel, f: impl FnOnce(&mut VideoSettings)) -> Option<UiCommand> {
    let mut v = vm.config.video.clone();
    f(&mut v);
    (v != vm.config.video).then_some(UiCommand::SetVideoSettings(v))
}

fn parse_kind(s: &str) -> Option<StreamKind> {
    match s {
        "screen" => Some(StreamKind::Screen),
        "camera" => Some(StreamKind::Camera),
        _ => None,
    }
}

fn split_list(s: &str) -> Vec<String> {
    s.split(|c: char| c.is_whitespace() || c == ',')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

fn network_cmd(ice: Vec<String>, turn: TurnConfig) -> UiCommand {
    UiCommand::SetNetwork {
        ice_servers: ice,
        turn: (!turn.urls.is_empty()).then_some(turn),
    }
}

/// A `settings` slot event as a command.
pub fn settings_event(ev: &UiEvent, vm: &ViewModel) -> Option<UiCommand> {
    let val = &ev.value;
    let node = ev.node.as_str();
    let turn = || vm.config.turn.clone().unwrap_or_default();
    let ice = || vm.config.ice_servers.clone();
    match node {
        "messages.clear" => Some(UiCommand::ClearMessages),
        "content" => {
            let c: ScreenContent = serde_parse(val)?;
            video_cmd(vm, |v| {
                // Presets follow the content; keep each stream's choice.
                v.screen_content = c;
            })
        }
        "share_audio" => video_cmd(vm, |v| {
            v.share_audio = val.as_bool().unwrap_or(v.share_audio)
        }),
        "gpu_encode" => video_cmd(vm, |v| v.gpu_encode = val.as_bool().unwrap_or(v.gpu_encode)),
        "keep_awake" => video_cmd(vm, |v| {
            v.keep_screen_awake = val.as_bool().unwrap_or(v.keep_screen_awake)
        }),
        "stats_all" => video_cmd(vm, |v| {
            v.show_stats_all = val.as_bool().unwrap_or(v.show_stats_all)
        }),
        "watch_buffer" => {
            let ms = number(val)? as u32;
            video_cmd(vm, |v| v.watch_buffer_ms = ms)
        }
        "reset_quality" => video_cmd(vm, VideoSettings::reset_quality),
        "camera" => {
            let s = val.as_str()?;
            let (idx, id) = s.split_once('|')?;
            Some(UiCommand::SetCamera {
                device: idx.parse().ok()?,
                id: id.to_owned(),
            })
        }
        "cameras.refresh" => Some(UiCommand::RefreshCameras),
        "consent.reset" => Some(UiCommand::ResetP2pConsent),
        "p2p.max_viewers" => {
            let n = number(val)?
                .round()
                .clamp(1.0, P2P_MAX_VIEWERS_LIMIT as f64) as usize;
            Some(UiCommand::SetP2pMaxViewers(n))
        }
        "relay" => Some(UiCommand::SetRelay {
            enabled: val.as_bool()?,
            capacity: vm.config.p2p_relay_capacity,
        }),
        "relay.capacity" => Some(UiCommand::SetRelay {
            enabled: vm.config.p2p_relay,
            capacity: number(val)?
                .round()
                .clamp(0.0, P2P_RELAY_CAPACITY_LIMIT as f64) as usize,
        }),
        "log_level" => Some(UiCommand::SetLogLevel(val.as_str()?.to_owned())),
        "net.stun" => Some(network_cmd(split_list(val.as_str()?), turn())),
        "net.turn_urls" => {
            let mut t = turn();
            t.urls = split_list(val.as_str()?);
            Some(network_cmd(ice(), t))
        }
        "net.turn_user" => {
            let mut t = turn();
            t.username = val.as_str()?.trim().to_owned();
            Some(network_cmd(ice(), t))
        }
        "net.turn_password" => {
            let mut t = turn();
            t.credential = val.as_str()?.to_owned();
            Some(network_cmd(ice(), t))
        }
        _ => {
            if let Some(k) = node.strip_prefix("q.") {
                let kind = parse_kind(k)?;
                let q: Quality = serde_parse(val)?;
                return video_cmd(vm, |v| v.set_quality(kind, q));
            }
            let rest = node.strip_prefix("adv.")?;
            let (k, field) = rest.split_once('.')?;
            let kind = parse_kind(k)?;
            let enc = (!vm.encodable.is_empty()).then_some(vm.encodable.as_slice());
            let mut p = vm.config.video.effective(kind);
            match field {
                "height" => p.max_height = number(val)? as u32,
                "fps" => p.max_fps = number(val)? as u32,
                "kbps" => p.max_bitrate_kbps = number(val)? as u32,
                "degradation" => p.degradation = serde_parse(val)?,
                "simulcast" => p.simulcast = val.as_bool()?,
                f => {
                    // codec.<i>.up / codec.<i>.down
                    let f = f.strip_prefix("codec.")?;
                    let (i, dir) = f.split_once('.')?;
                    let i: usize = i.parse().ok()?;
                    let mut order: Vec<Codec> = order_codecs(&p.codecs, &vm.encodable);
                    let j = match dir {
                        "up" if i > 0 => i - 1,
                        "down" if i + 1 < order.len() => i + 1,
                        _ => return None,
                    };
                    if i >= order.len() {
                        return None;
                    }
                    order.swap(i, j);
                    p.codecs = order;
                }
            }
            video_cmd(vm, |v| v.set_params_for(kind, p, enc))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mvid_proto::ipc::PeerInfo;

    pub(crate) fn peer(session: u32, name: &str, screen: bool, camera: bool) -> PeerInfo {
        PeerInfo {
            session,
            name: name.into(),
            hash: String::new(),
            capable: true,
            app: true,
            screen,
            camera,
            screen_audio: screen,
            is_local: false,
        }
    }

    fn vm() -> ViewModel {
        ViewModel {
            plugin: PluginStatus::Connected {
                version: "0.1.0".into(),
            },
            server_connected: true,
            mode: "P2P",
            camera_supported: true,
            users: vec![
                PeerInfo {
                    is_local: true,
                    ..peer(1, "me", false, false)
                },
                peer(17, "alice", true, false),
                peer(18, "bob", false, true),
            ],
            ..Default::default()
        }
    }

    fn ev(slot: &str, node: &str, value: Value) -> UiEvent {
        UiEvent {
            slot: slot.into(),
            node: node.into(),
            action: "change".into(),
            value,
            session: None,
        }
    }

    #[test]
    fn every_tree_is_valid_sui() {
        let mut b = UiBridge::new();
        let mut vm = vm();
        vm.sharing_screen = true;
        vm.watches
            .insert((17, StreamKind::Screen), WatchState::Connected);
        let ctx = RenderCtx {
            conn: Some(0),
            surfaces: vec![(TileKey::remote(17, StreamKind::Screen), 4)],
            video_denied: false,
            ..Default::default()
        };
        let ops = b.render(&vm, &ctx);
        let mut slots = Vec::new();
        for op in &ops {
            if let HostOp::SetTree { slot, json } = op {
                sui::validate(slot, json).unwrap_or_else(|e| panic!("{slot}: {e}"));
                slots.push(slot.as_str());
            }
        }
        for s in [
            "settings",
            "hud:0",
            "status",
            "user_menu",
            "user_decoration",
            VIEWER_SLOT,
        ] {
            assert!(slots.contains(&s), "{s} missing in {slots:?}");
        }
        assert!(ops.contains(&HostOp::OpenWindow {
            id: VIEWER.into(),
            options: VIEWER_OPTIONS.into()
        }));
        // Same view model: nothing to send.
        assert!(b.render(&vm, &ctx).is_empty());
    }

    #[test]
    fn rejected_trees_and_window_are_sent_again() {
        let mut b = UiBridge::new();
        let mut vm = vm();
        vm.watches
            .insert((17, StreamKind::Screen), WatchState::Connected);
        let ctx = RenderCtx {
            conn: Some(0),
            surfaces: vec![(TileKey::remote(17, StreamKind::Screen), 4)],
            video_denied: false,
            ..Default::default()
        };
        // The host denies everything (`ui` switched off).
        let ops = b.render(&vm, &ctx);
        assert!(b.failed(&ops));
        // Same view model: everything again, the window included.
        let again = b.render(&vm, &ctx);
        assert_eq!(again, ops);
        // Accepted this time: nothing left to send.
        assert!(!b.failed(&[]));
        assert!(b.render(&vm, &ctx).is_empty());
        // Failed clears/closes are not retried.
        assert!(!b.failed(&[
            HostOp::ClearTree("status".into()),
            HostOp::CloseWindow(VIEWER.into())
        ]));
    }

    #[test]
    fn hud_and_menu_map_to_commands() {
        let mut b = UiBridge::new();
        let mut vm = vm();
        assert_eq!(
            b.on_event(&ev("hud:0", "share.screen", Value::Null), &vm),
            vec![Action::Cmd(UiCommand::StartScreen)]
        );
        vm.sharing_screen = true;
        assert_eq!(
            b.on_event(&ev("hud:0", "share.screen", Value::Null), &vm),
            vec![Action::Cmd(UiCommand::Stop(StreamKind::Screen))]
        );
        let mut e = ev("user_menu", "watch.screen", Value::Null);
        e.session = Some(17);
        // The viewer opens once the stream's tile exists (see open_for).
        assert_eq!(
            b.on_event(&e, &vm),
            vec![Action::Cmd(UiCommand::Watch {
                session: 17,
                kind: StreamKind::Screen
            })]
        );
        e.session = Some(18);
        assert!(matches!(&b.on_event(&e, &vm)[..], [Action::Notify(_)]));
        let mut e = ev("user_menu", "watch.camera", Value::Null);
        e.session = Some(18);
        assert_eq!(
            b.on_event(&e, &vm)[0],
            Action::Cmd(UiCommand::Watch {
                session: 18,
                kind: StreamKind::Camera
            })
        );
    }

    #[test]
    fn settings_events_map_to_commands() {
        let vm = vm();
        let cmd = |node: &str, v: Value| settings_event(&ev("settings", node, v), &vm);
        let Some(UiCommand::SetVideoSettings(v)) = cmd("q.screen", json!("best")) else {
            panic!()
        };
        assert_eq!(v.screen.quality, Quality::Best);
        let Some(UiCommand::SetVideoSettings(v)) = cmd("adv.camera.fps", json!(12)) else {
            panic!()
        };
        assert_eq!(v.camera.quality, Quality::Custom);
        assert_eq!(v.effective(StreamKind::Camera).max_fps, 12);
        assert_eq!(
            cmd("p2p.max_viewers", json!(3.0)),
            Some(UiCommand::SetP2pMaxViewers(3))
        );
        assert_eq!(
            cmd("camera", json!("2|usb-1")),
            Some(UiCommand::SetCamera {
                device: 2,
                id: "usb-1".into()
            })
        );
        assert_eq!(
            cmd("net.turn_urls", json!("turn:a:3478 turn:b:3478")),
            Some(UiCommand::SetNetwork {
                ice_servers: vm.config.ice_servers.clone(),
                turn: Some(TurnConfig {
                    urls: vec!["turn:a:3478".into(), "turn:b:3478".into()],
                    ..Default::default()
                })
            })
        );
        assert_eq!(
            cmd("log_level", json!("debug")),
            Some(UiCommand::SetLogLevel("debug".into()))
        );
        assert_eq!(cmd("bogus", json!(1)), None);
    }

    #[test]
    fn tile_ids_roundtrip() {
        for t in [
            TileKey::local(StreamKind::Screen),
            TileKey::remote(17, StreamKind::Camera),
        ] {
            assert_eq!(parse_tile_id(&tile_id(t)), Some(t));
        }
        assert_eq!(parse_tile_id("x.screen"), None);
    }

    fn ctx_v2(surfaces: Vec<(TileKey, u64)>) -> RenderCtx {
        RenderCtx {
            conn: Some(0),
            surfaces,
            ui_v2: true,
            ..Default::default()
        }
    }

    /// The tree a render set for `slot`.
    fn tree(ops: &[HostOp], slot: &str) -> Value {
        ops.iter()
            .find_map(|op| match op {
                HostOp::SetTree { slot: s, json } if s == slot => {
                    sui::validate(slot, json).unwrap_or_else(|e| panic!("{slot}: {e}"));
                    Some(serde_json::from_str::<Value>(json).unwrap()["root"].clone())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{slot} not set"))
    }

    fn find<'a>(v: &'a Value, id: &str) -> Option<&'a Value> {
        if v.get("id").and_then(Value::as_str) == Some(id) {
            return Some(v);
        }
        for key in ["children", "menu", "actions"] {
            if let Some(c) = v.get(key).and_then(Value::as_array) {
                for c in c {
                    if let Some(f) = find(c, id) {
                        return Some(f);
                    }
                }
            }
        }
        None
    }

    #[test]
    fn v1_trees_are_unchanged_by_v2() {
        let mut vm = vm();
        vm.watches
            .insert((17, StreamKind::Screen), WatchState::Connected);
        let surfaces = vec![(TileKey::remote(17, StreamKind::Screen), 4)];
        let mut b = UiBridge::new();
        let ops = b.render(
            &vm,
            &RenderCtx {
                conn: Some(0),
                surfaces: surfaces.clone(),
                ..Default::default()
            },
        );
        let deco = tree(&ops, "user_decoration");
        assert_eq!(deco["children"][0]["type"], "image");
        let viewer = tree(&ops, VIEWER_SLOT);
        assert!(find(&viewer, "tile.r17.screen.vol").is_some());
        assert!(
            find(&viewer, "tile.r17.screen.video")
                .unwrap()
                .get("controls")
                .is_none()
        );
        assert!(ops.contains(&HostOp::OpenWindow {
            id: VIEWER.into(),
            options: VIEWER_OPTIONS.into()
        }));
        assert_eq!(b.take_stats_wanted(), None, "v1 asks for no statistics");
        assert!(!b.wants_stats());
    }

    #[test]
    fn v2_live_badges() {
        let vm = vm();
        let mut b = UiBridge::new();
        let ops = b.render(&vm, &ctx_v2(Vec::new()));
        let deco = tree(&ops, "user_decoration");
        let badges = deco["children"].as_array().unwrap();
        assert_eq!(badges.len(), 2);
        assert_eq!(
            badges[0],
            json!({"type":"badge","id":"live.17","for":17,"conn":0,"text":"LIVE",
                   "symbol":"rectangle.on.rectangle","color":"red","style":"filled"})
        );
        assert_eq!(badges[1]["id"], "live.18");
        assert_eq!(badges[1]["symbol"], "video.fill");
        // No connection: no decorations.
        assert_eq!(user_decoration_tree_v2(&vm, None), None);
    }

    #[test]
    fn v2_live_badge_click_watches_and_opens() {
        let mut b = UiBridge::new();
        let mut vm = vm();
        let click = |node: &str, session: u32| UiEvent {
            slot: "user_decoration".into(),
            node: node.into(),
            action: "click".into(),
            value: Value::Null,
            session: Some(session),
        };
        // Alice shares her screen: watch it (the viewer opens with its tile).
        assert_eq!(
            b.on_event(&click("live.17", 17), &vm),
            vec![Action::Cmd(UiCommand::Watch {
                session: 17,
                kind: StreamKind::Screen
            })]
        );
        // Bob only shares his camera.
        assert_eq!(
            b.on_event(&click("live.18", 18), &vm)[0],
            Action::Cmd(UiCommand::Watch {
                session: 18,
                kind: StreamKind::Camera
            })
        );
        // Already watching: just open the viewer.
        vm.watches
            .insert((17, StreamKind::Screen), WatchState::Connected);
        assert_eq!(
            b.on_event(&click("live.17", 17), &vm),
            vec![Action::OpenViewer]
        );
        // Not a click, or someone who stopped sharing.
        let mut other = click("live.17", 17);
        other.action = "change".into();
        assert!(b.on_event(&other, &vm).is_empty());
        vm.users.retain(|u| u.session != 18);
        assert!(matches!(
            &b.on_event(&click("live.18", 18), &vm)[..],
            [Action::Notify(_)]
        ));
    }

    #[test]
    fn v2_watch_opens_the_viewer_once_its_tile_exists() {
        let mut b = UiBridge::new();
        let mut vm = vm();
        let screen = TileKey::remote(17, StreamKind::Screen);
        let click = UiEvent {
            slot: "user_decoration".into(),
            node: "live.17".into(),
            action: "click".into(),
            value: Value::Null,
            session: Some(17),
        };
        b.render(&vm, &ctx_v2(Vec::new()));
        assert_eq!(b.on_event(&click, &vm).len(), 1);
        // The next render still has no tile: nothing opens or closes.
        let ops = b.render(&vm, &ctx_v2(Vec::new()));
        assert!(
            !ops.iter()
                .any(|o| matches!(o, HostOp::OpenWindow { .. } | HostOp::CloseWindow(_))),
            "{ops:?}"
        );
        // The watched stream's tile shows up: the viewer opens, and the
        // player statistics are asked for while it is shown.
        vm.watches
            .insert((17, StreamKind::Screen), WatchState::Connected);
        let ops = b.render(&vm, &ctx_v2(vec![(screen, 4)]));
        assert!(ops.contains(&HostOp::OpenWindow {
            id: VIEWER.into(),
            options: VIEWER_OPTIONS_V2.into()
        }));
        assert_eq!(b.take_stats_wanted(), Some(vec![screen]));
        // Clicking the badge again only raises the viewer.
        assert_eq!(b.on_event(&click, &vm), vec![Action::OpenViewer]);
        // The user closes the viewer: no more statistics.
        let close = UiEvent {
            slot: VIEWER_SLOT.into(),
            node: "window".into(),
            action: "close".into(),
            value: Value::Null,
            session: None,
        };
        assert!(b.on_event(&close, &vm).is_empty());
        let ops = b.render(&vm, &ctx_v2(vec![(screen, 4)]));
        assert!(!ops.iter().any(|o| matches!(o, HostOp::CloseWindow(_))));
        assert_eq!(b.take_stats_wanted(), Some(Vec::new()));
        assert!(!b.wants_stats());
    }

    #[test]
    fn v2_viewer_is_a_stage_with_native_players() {
        let mut b = UiBridge::new();
        let mut vm = vm();
        vm.sharing_camera = true;
        vm.viewers = 2;
        vm.watches
            .insert((17, StreamKind::Screen), WatchState::Connected);
        vm.watches
            .insert((18, StreamKind::Camera), WatchState::Connecting);
        let screen = TileKey::remote(17, StreamKind::Screen);
        let mut ctx = ctx_v2(vec![(screen, 4), (TileKey::local(StreamKind::Camera), 5)]);
        ctx.stats.insert(
            screen,
            vec![VideoStats {
                label: "P2P".into(),
                width: 1920,
                height: 1080,
                fps: 29.97,
                bitrate_kbps: Some(2500.0),
                codec: "VP9".into(),
                rtt_ms: Some(12.4),
                loss_pct: Some(0.5),
                path: "host udp".into(),
                ..Default::default()
            }],
        );
        let ops = b.render(&vm, &ctx);
        assert!(ops.contains(&HostOp::OpenWindow {
            id: VIEWER.into(),
            options: VIEWER_OPTIONS_V2.into()
        }));
        let opts: Value = serde_json::from_str(VIEWER_OPTIONS_V2).unwrap();
        assert_eq!(opts["presentation"], "stage");
        let viewer = tree(&ops, VIEWER_SLOT);

        // A watched screen with audio: the full player.
        let v = find(&viewer, "tile.r17.screen.video").unwrap();
        assert_eq!(v["controls"], true);
        assert_eq!(v["surface_id"], 4);
        assert_eq!(v["title"], "alice · screen");
        assert_eq!(v["subtitle"], "watching directly");
        assert_eq!(v["live"], true);
        assert_eq!(v["volume"], 1.0);
        assert_eq!(v["volume_max"], 2.0);
        assert_eq!(v["muted"], false);
        assert_eq!(
            v["actions"],
            json!([{"type":"button","id":"tile.r17.screen.stop","label":"Stop watching",
                    "symbol":"xmark.circle","role":"cancel"}])
        );
        let stats: Vec<(String, String)> = v["stats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["label"].as_str().unwrap().to_owned(),
                    s["value"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        for want in [
            ("Transport", "P2P · receiving"),
            ("Resolution", "1920x1080"),
            ("Frame rate", "30.0 fps"),
            ("Bitrate", "2500 kbps"),
            ("Codec", "VP9"),
            ("RTT", "12 ms"),
            ("Loss", "0.5%"),
            ("Path", "host udp"),
        ] {
            assert!(
                stats.contains(&(want.0.into(), want.1.into())),
                "{want:?} in {stats:?}"
            );
        }
        // Nothing measured is not invented.
        assert!(
            !stats
                .iter()
                .any(|(l, _)| l == "Jitter" || l == "Dropped frames")
        );
        // The old row is gone.
        for id in [
            "tile.r17.screen.vol",
            "tile.r17.screen.mute",
            "tile.r17.screen.controls",
        ] {
            assert!(find(&viewer, id).is_none(), "{id}");
        }

        // Our own camera: not live, no volume, Stop sharing.
        let v = find(&viewer, "tile.local.camera.video").unwrap();
        assert_eq!(v["live"], false);
        assert!(v.get("volume").is_none());
        assert_eq!(v["actions"][0]["id"], "tile.local.camera.stop");
        assert_eq!(v["actions"][0]["label"], "Stop sharing");
        assert_eq!(v["actions"][0]["role"], "destructive");

        // No surface yet: progress and a Stop button.
        assert!(find(&viewer, "tile.r18.camera.wait").is_some());
        assert!(find(&viewer, "tile.r18.camera.stop").is_some());
        assert!(find(&viewer, "tile.r18.camera.video").is_none());

        // Statistics are asked for every tile, once.
        let mut wanted = vec![
            TileKey::local(StreamKind::Camera),
            screen,
            TileKey::remote(18, StreamKind::Camera),
        ];
        wanted.sort();
        assert_eq!(b.take_stats_wanted(), Some(wanted));
        assert_eq!(b.take_stats_wanted(), None);
        assert!(b.wants_stats());
        // Nothing watched any more: stop asking.
        vm.watches.clear();
        vm.sharing_camera = false;
        b.render(&vm, &ctx_v2(Vec::new()));
        assert_eq!(b.take_stats_wanted(), Some(Vec::new()));
        assert!(!b.wants_stats());
    }

    #[test]
    fn v2_player_events_set_the_gain() {
        let mut b = UiBridge::new();
        let vm = vm();
        let tile = TileKey::remote(17, StreamKind::Screen);
        let player = |action: &str, value: Value| UiEvent {
            slot: VIEWER_SLOT.into(),
            node: "tile.r17.screen.video".into(),
            action: action.into(),
            value,
            session: None,
        };
        assert_eq!(
            b.on_event(&player("volume", json!(1.5)), &vm),
            vec![Action::Cmd(UiCommand::SetStreamGain {
                tile,
                gain: StreamGain {
                    volume: 1.5,
                    muted: false
                }
            })]
        );
        assert_eq!(
            b.on_event(&player("mute", json!(true)), &vm),
            vec![Action::Cmd(UiCommand::SetStreamGain {
                tile,
                gain: StreamGain {
                    volume: 1.5,
                    muted: true
                }
            })]
        );
        // Clamped to 200 %.
        let Action::Cmd(UiCommand::SetStreamGain { gain, .. }) =
            b.on_event(&player("volume", json!(9.0)), &vm)[0]
        else {
            panic!()
        };
        assert_eq!(gain.volume, 2.0);
        // Bad values and unknown actions do nothing.
        assert!(b.on_event(&player("volume", json!("loud")), &vm).is_empty());
        assert!(b.on_event(&player("mute", json!(1)), &vm).is_empty());
        assert!(b.on_event(&player("seek", json!(1)), &vm).is_empty());
        // The stop button in the player's menu.
        assert_eq!(
            b.on_event(&ev(VIEWER_SLOT, "tile.r17.screen.stop", Value::Null), &vm),
            vec![Action::Cmd(UiCommand::Unwatch {
                session: 17,
                kind: StreamKind::Screen
            })]
        );
        // The rendered player shows the gain the user set.
        let mut vm = vm;
        vm.watches
            .insert((17, StreamKind::Screen), WatchState::Connected);
        let ops = b.render(&vm, &ctx_v2(vec![(tile, 4)]));
        let v = find(&tree(&ops, VIEWER_SLOT), "tile.r17.screen.video")
            .unwrap()
            .clone();
        assert_eq!(v["volume"], 2.0);
        assert_eq!(v["muted"], true);
    }

    #[test]
    fn stat_rows_are_capped() {
        let t = Tile {
            key: TileKey::local(StreamKind::Screen),
            label: "You · screen".into(),
            status: Some("3 direct viewer(s)".into()),
            surface: Some(1),
            audio: false,
        };
        let one = VideoStats {
            label: "P2P → bob".into(),
            outbound: true,
            width: 1280,
            height: 720,
            fps: 30.0,
            bitrate_kbps: Some(1200.0),
            target_kbps: Some(1500.0),
            codec: "H264".into(),
            implementation: "VideoToolbox".into(),
            limited_by: "bandwidth".into(),
            ..Default::default()
        };
        let rows = stat_rows(&t, std::slice::from_ref(&one));
        assert!(rows.contains(&json!({"label":"Bitrate","value":"1200 kbps (target 1500)"})));
        assert!(rows.contains(&json!({"label":"Codec","value":"H264 (VideoToolbox)"})));
        assert!(rows.contains(&json!({"label":"Limited by","value":"bandwidth"})));
        // Several connections are named, and the total is capped.
        let many = vec![one; 10];
        let rows = stat_rows(&t, &many);
        assert_eq!(rows.len(), sui::MAX_VIDEO_STATS);
        assert!(rows.contains(&json!({"label":"P2P → bob · Resolution","value":"1280x720"})));
    }
}
