//! egui window: tile grid of streams, local preview, share buttons, roster
//! mirrored from Mumble, status bar, the settings window, the video
//! statistics overlay (right-click a video) and the trust / privacy dialogs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use eframe::egui::{self, Color32, RichText, TextureHandle, TextureOptions, Vec2};
use mvid_proto::StreamKind;
use tokio::sync::mpsc;

use crate::config::{LOG_LEVELS, TurnConfig};
use crate::core::{
    ConsentState, P2pAnswer, P2pPrompt, PluginStatus, SfuStatus, Shared, UiCommand, ViewModel,
    short_hash,
};
use crate::gpu_video::{GpuTile, YuvRenderer};
use crate::media::audio_playback::{MAX_VOLUME, StreamGain};
use crate::media::capture_source::{ScreenChoice, ScreenSource, SourceInfo};
use crate::media::{FrameStore, Owner, TileKey};
use crate::p2p::WatchState;
use crate::settings::{
    Codec, Degradation, Quality, ScreenContent, StreamParams, VideoSettings, order_codecs,
};
use crate::trust::TofuPrompt;
use crate::update::{UpdateAction, UpdateStatus, UpdateView};

/// What the advanced section explains (ceilings, not fixed values).
const ADVANCED_HELP: &str = "These are upper limits. mvid always adapts the bitrate to your \
     connection below them (WebRTC congestion control, i.e. variable bitrate) and lowers \
     resolution or frame rate when the network or CPU cannot keep up. Changing a value \
     here makes the quality \"Custom\".";

/// Picture height choices in the advanced section (0 = as captured).
const HEIGHTS: [u32; 8] = [0, 360, 480, 540, 720, 1080, 1440, 2160];

/// Text fields of the network settings, edited until "Apply".
#[derive(Clone, Debug, Default, PartialEq)]
struct NetworkDraft {
    ice: String,
    turn_urls: String,
    turn_user: String,
    turn_credential: String,
}

impl NetworkDraft {
    fn from_vm(vm: &ViewModel) -> Self {
        let t = vm.config.turn.clone().unwrap_or_default();
        Self {
            ice: vm.config.ice_servers.join("\n"),
            turn_urls: t.urls.join("\n"),
            turn_user: t.username,
            turn_credential: t.credential,
        }
    }

    fn command(&self) -> UiCommand {
        let lines = |s: &str| -> Vec<String> {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        };
        let urls = lines(&self.turn_urls);
        UiCommand::SetNetwork {
            ice_servers: lines(&self.ice),
            turn: (!urls.is_empty()).then(|| TurnConfig {
                urls,
                username: self.turn_user.trim().to_string(),
                credential: self.turn_credential.clone(),
            }),
        }
    }
}

/// What a tile's right-click menu asked for.
enum TileAction {
    ToggleStats(TileKey),
    StatsAll(bool),
    Enlarge(TileKey),
    Unwatch(u32, StreamKind),
    StopSharing(StreamKind),
    OpenSettings,
    /// Volume/mute of a watched screen's computer audio.
    SetGain(TileKey, StreamGain),
}

/// The size to convert tile video at, given the last one and the cell size
/// now (device pixels).
///
/// The cell size follows the layout, which can shift by a few pixels from
/// frame to frame (the resizable roster grows to fit its content, bars
/// change height). Every new size rescales each frame to it and rebuilds the
/// tile's GPU textures, so a wobbling layout (most visible in a large or
/// fullscreen window) made the window stutter. Keep the last size until the
/// cell differs from it by more than ~6 % in either direction, and round to
/// 16 px.
fn stable_tile_px(last: [u32; 2], now: [u32; 2]) -> [u32; 2] {
    let close = |a: u32, b: u32| a > 0 && a.abs_diff(b) * 16 <= a;
    if close(last[0], now[0]) && close(last[1], now[1]) {
        return last;
    }
    now.map(|v| v.max(16).div_ceil(16) * 16)
}

/// The largest size of aspect ratio `aspect` inside `cell`.
fn fit_aspect(cell: Vec2, aspect: f32) -> Vec2 {
    let s = Vec2::new(cell.x, cell.x / aspect);
    if s.y > cell.y {
        Vec2::new(cell.y * aspect, cell.y)
    } else {
        s
    }
}

/// Your own tile while mvid is in the background: no picture, a note that
/// the stream is still going out (the stats overlay is drawn on top).
fn paint_paused_preview(ui: &egui::Ui, rect: egui::Rect, kind: StreamKind) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    let what = match kind {
        StreamKind::Screen => "your screen",
        StreamKind::Camera => "your camera",
    };
    painter.text(
        rect.center() - Vec2::new(0.0, 10.0),
        egui::Align2::CENTER_CENTER,
        format!("● You are streaming {what}"),
        egui::FontId::proportional(18.0),
        Color32::LIGHT_RED,
    );
    painter.text(
        rect.center() + Vec2::new(0.0, 14.0),
        egui::Align2::CENTER_CENTER,
        "Preview paused while mvid is in the background",
        egui::FontId::proportional(13.0),
        ui.visuals().weak_text_color(),
    );
}

/// mvid's screen/window picker (Windows). The sources (with thumbnails) are
/// listed on a background thread: `PrintWindow` takes a moment per window.
struct Picker {
    sources: Arc<parking_lot::Mutex<Option<Vec<SourceInfo>>>>,
    textures: Vec<Option<TextureHandle>>,
}

impl Picker {
    fn open(ctx: &egui::Context) -> Self {
        let sources = Arc::new(parking_lot::Mutex::new(None));
        let (s, c) = (sources.clone(), ctx.clone());
        let _ = std::thread::Builder::new()
            .name("mvid-picker".into())
            .spawn(move || {
                let list = crate::media::capture_source::list_sources();
                *s.lock() = Some(list);
                c.request_repaint();
            });
        Self {
            sources,
            textures: Vec::new(),
        }
    }
}

/// Size of a picker thumbnail cell.
const PICK_W: f32 = 220.0;
const PICK_H: f32 = 124.0;

/// One picker entry: thumbnail (or a placeholder), title, program and size.
/// Clicking the picture picks it.
fn source_card(ui: &mut egui::Ui, s: &SourceInfo, tex: Option<&TextureHandle>) -> egui::Response {
    ui.allocate_ui(Vec2::new(PICK_W, PICK_H + 44.0), |ui| {
        ui.set_max_width(PICK_W);
        ui.vertical(|ui| {
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(PICK_W, PICK_H), egui::Sense::click());
            let painter = ui.painter();
            painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
            match tex {
                Some(t) => {
                    let size = t.size_vec2();
                    let scale = (PICK_W / size.x).min(PICK_H / size.y);
                    let img = egui::Rect::from_center_size(rect.center(), size * scale);
                    egui::Image::new(egui::load::SizedTexture::new(t.id(), size * scale))
                        .paint_at(ui, img);
                }
                None => {
                    painter.text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "No preview",
                        egui::FontId::proportional(13.0),
                        ui.visuals().weak_text_color(),
                    );
                }
            }
            if resp.hovered() {
                ui.painter().rect_stroke(
                    rect,
                    4.0,
                    ui.visuals().selection.stroke,
                    egui::StrokeKind::Inside,
                );
            }
            ui.add(egui::Label::new(RichText::new(&s.title)).truncate());
            let sub = if s.program.is_empty() {
                format!("{}×{}", s.width, s.height)
            } else {
                format!("{} · {}×{}", s.program, s.width, s.height)
            };
            ui.add(egui::Label::new(RichText::new(sub).weak().small()).truncate());
            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(&s.title)
        })
        .inner
    })
    .inner
}

/// Whether `tile` carries computer audio: our screen share while it is
/// shared with audio, a watched screen whose owner announces audio. (A
/// playing stream alone does not count: P2P keeps a silent track after the
/// sharer switched audio off, there is no renegotiation.)
fn tile_has_audio(vm: &ViewModel, tile: TileKey) -> bool {
    if tile.kind != StreamKind::Screen {
        return false;
    }
    match tile.owner {
        Owner::Local => vm.screen_audio,
        Owner::Remote(s) => vm.users.iter().any(|u| u.session == s && u.screen_audio),
    }
}

/// The speaker badge of a tile with audio (muted: crossed out).
fn audio_badge(muted: bool) -> &'static str {
    if muted { "🔇" } else { "🔊" }
}

/// The texture of one video tile.
enum TileTex {
    /// RGBA converted on the CPU, uploaded by egui.
    Managed(TextureHandle),
    /// I420 planes converted on the GPU ([`gpu_video`]).
    Gpu(Box<GpuTile>),
}

/// One texture per video tile: (texture, frame `seq` it shows, size).
#[derive(Default)]
struct TileTextures {
    map: HashMap<TileKey, (TileTex, u64, [usize; 2])>,
    /// Converts YUV frames on the GPU (when the window renders with wgpu).
    gpu: Option<YuvRenderer>,
}

impl TileTextures {
    fn get(&self, tile: &TileKey) -> Option<(egui::TextureId, u64, [usize; 2])> {
        self.map.get(tile).map(|(tex, seq, size)| {
            let id = match tex {
                TileTex::Managed(h) => h.id(),
                TileTex::Gpu(g) => g.id(),
            };
            (id, *seq, *size)
        })
    }

    fn release(&self, tex: TileTex) {
        if let (TileTex::Gpu(g), Some(gpu)) = (tex, &self.gpu) {
            gpu.free(*g);
        }
    }

    /// Upload new frames to textures; drop textures of ended tiles. A
    /// texture is only touched when its tile got a newer frame, and the
    /// frame's pixels are handed over as they are (shared, not copied).
    /// Returns the tiles that exist.
    fn sync(&mut self, ctx: &egui::Context, frames: &FrameStore) -> Vec<TileKey> {
        let tiles = frames.tiles();
        let ended: Vec<TileKey> = self
            .map
            .keys()
            .filter(|k| !tiles.contains(k))
            .copied()
            .collect();
        for k in ended {
            if let Some((tex, _, _)) = self.map.remove(&k) {
                self.release(tex);
            }
        }
        for &tile in &tiles {
            let seq = self.map.get(&tile).map_or(0, |t| t.1);
            let Some(f) = frames.frame_if_newer(tile, seq) else {
                continue;
            };
            let old = self.map.remove(&tile).map(|t| t.0);
            let tex = match (f.yuv, &self.gpu) {
                (Some(yuv), Some(gpu)) => {
                    let reuse = match old {
                        Some(TileTex::Gpu(g)) => Some(*g),
                        other => {
                            drop(other); // a managed texture frees itself
                            None
                        }
                    };
                    TileTex::Gpu(Box::new(gpu.upload(reuse, &yuv)))
                }
                (yuv, _) => {
                    if yuv.is_some() {
                        // Planes but no GPU converter: never set up that way.
                        tracing::warn!("YUV frame without a GPU converter");
                    }
                    let img = egui::ImageData::Color(f.image);
                    match old {
                        Some(TileTex::Managed(mut h)) => {
                            h.set(img, TextureOptions::LINEAR);
                            TileTex::Managed(h)
                        }
                        other => {
                            if let Some(o) = other {
                                self.release(o);
                            }
                            let name = format!("tile-{tile:?}");
                            TileTex::Managed(ctx.load_texture(name, img, TextureOptions::LINEAR))
                        }
                    }
                }
            };
            let size = match &tex {
                TileTex::Gpu(g) => g.size(),
                TileTex::Managed(h) => h.size(),
            };
            self.map.insert(tile, (tex, f.seq, size));
        }
        tiles
    }
}

/// Delay for "repaint now, once". `request_repaint()` (zero delay) makes
/// egui run two passes per request "to let things settle"; for a new video
/// frame or view model one pass is enough, and two doubled the UI's CPU and
/// GPU work while watching (30 passes/s for a 15 fps stream). Any non-zero
/// delay repaints once, and egui subtracts the predicted frame time, so this
/// still repaints immediately.
const REPAINT_ONCE: std::time::Duration = std::time::Duration::from_nanos(1);

/// The eframe application.
pub struct MvidUi {
    shared: Arc<Shared>,
    /// Converted frames of the tiles ([`Shared::frame_store`]).
    frames: Arc<FrameStore>,
    cmd: mpsc::UnboundedSender<UiCommand>,
    textures: TileTextures,
    enlarged: Option<TileKey>,
    /// Pixel size video is converted at for the tile cells (see
    /// [`stable_tile_px`]).
    tile_px: [u32; 2],
    /// mvid's screen/window picker while open (Windows).
    picker: Option<Picker>,
    /// The consent prompt as last shown (to notice new reasons to ask).
    last_prompt: Option<P2pPrompt>,
    settings_open: bool,
    /// Video settings being edited (sent once no slider is dragged and no
    /// text field is focused), and what was sent last.
    video_draft: Option<VideoSettings>,
    /// "Most direct viewers" while being changed (until the core has it).
    max_viewers_draft: Option<usize>,
    /// "Relay to at most" while being changed.
    relay_draft: Option<usize>,
    video_sent: Option<VideoSettings>,
    network_draft: Option<NetworkDraft>,
    cameras_requested: bool,
    /// Tiles with the statistics overlay on, and what the controller was
    /// told last.
    stats_tiles: HashSet<TileKey>,
    stats_sent: Vec<TileKey>,
    /// The Update (or Restart now) button was clicked while
    /// sharing/watching: ask first, where it was clicked.
    update_confirm: Option<ConfirmAt>,
}

/// Where the update confirmation row shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfirmAt {
    Banner,
    Settings,
}

impl MvidUi {
    /// Create the UI and hook frame arrival up to egui repaints.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Arc<Shared>,
        cmd: mpsc::UnboundedSender<UiCommand>,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        // The companion app always starts the controller with its frame
        // store; a controller with another sink shows no video here.
        let frames = shared.frame_store.clone().unwrap_or_else(|| {
            tracing::warn!("controller renders elsewhere; the window shows no video");
            Arc::new(FrameStore::new(1, 16))
        });
        frames.set_notifier(Arc::new(move || ctx.request_repaint_after(REPAINT_ONCE)));
        watchdog::spawn(frames.clone());
        // Convert video on the GPU when rendering with wgpu: the frame store
        // then hands out YUV planes instead of converting to RGBA.
        // `MVID_CPU_VIDEO=1` keeps the CPU conversion (diagnostics, drivers
        // that misbehave).
        if let Some(rs) = &cc.wgpu_render_state {
            let info = rs.adapter.get_info();
            // `WGPU_BACKEND=dx12` / `vulkan` / `gl` picks another one.
            tracing::info!(
                backend = ?info.backend,
                gpu = %info.name,
                driver = %info.driver_info,
                "window rendering"
            );
        }
        let gpu = if std::env::var_os("MVID_CPU_VIDEO").is_some_and(|v| v != "0") {
            None
        } else {
            cc.wgpu_render_state.as_ref().map(YuvRenderer::new)
        };
        frames.set_yuv_output(gpu.is_some());
        // Streams nobody looks at (window minimized or covered) are paused
        // at the SFU instead of being received and decoded for nothing.
        frames.set_pause_hidden(true);
        Self {
            shared,
            frames,
            cmd,
            textures: TileTextures {
                map: HashMap::new(),
                gpu,
            },
            enlarged: None,
            tile_px: [0, 0],
            picker: None,
            last_prompt: None,
            settings_open: false,
            video_draft: None,
            max_viewers_draft: None,
            relay_draft: None,
            video_sent: None,
            network_draft: None,
            cameras_requested: false,
            stats_tiles: HashSet::new(),
            stats_sent: Vec::new(),
            update_confirm: None,
        }
    }

    fn open_settings(&mut self) {
        self.settings_open = true;
    }

    /// Send new video settings at once (menus, reset).
    fn send_video(&mut self, v: VideoSettings) {
        self.video_draft = None;
        self.video_sent = None;
        self.send(UiCommand::SetVideoSettings(v));
    }

    /// "Show video stats on all videos" from a menu: sent at once, on top
    /// of any edit in the settings window that is not sent yet (which
    /// would otherwise be lost).
    fn set_stats_all(&mut self, vm: &ViewModel, on: bool) {
        let v = with_stats_all(self.video_draft.as_ref(), &vm.config.video, on);
        self.send_video(v);
    }

    fn send(&self, c: UiCommand) {
        let _ = self.cmd.send(c);
    }

    fn tile_label(vm: &ViewModel, tile: TileKey) -> String {
        let who = match tile.owner {
            Owner::Local => "You".to_string(),
            Owner::Remote(s) => vm.user_name(s),
        };
        let what = match tile.kind {
            StreamKind::Screen => "screen",
            StreamKind::Camera => "camera",
        };
        let mut label = format!("{who} · {what}");
        // A relayed stream always names the relay: it re-encodes, so it
        // could show anything under the sharer's name.
        if let Owner::Remote(s) = tile.owner {
            match vm.watches.get(&(s, tile.kind)) {
                Some(WatchState::Rerouting) => label.push_str(" · rerouting…"),
                _ => {
                    if let Some(v) = vm.watch_via.get(&(s, tile.kind)) {
                        label.push_str(&format!(" · via {}", vm.user_name(*v)));
                    }
                }
            }
        }
        label
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, vm: &ViewModel) {
        ui.horizontal(|ui| {
            if vm.sharing_screen {
                if ui.button("⏹ Stop screen").clicked() {
                    self.send(UiCommand::Stop(StreamKind::Screen));
                }
                ui.label(
                    RichText::new(format!("Sharing: {}", vm.screen_label))
                        .color(Color32::LIGHT_RED),
                );
            } else if ui.button("🖥 Share screen").clicked() {
                if crate::media::capture_source::picker_supported() {
                    self.picker = Some(Picker::open(ui.ctx()));
                } else {
                    self.send(UiCommand::StartScreen);
                }
            }
            ui.separator();
            if vm.sharing_camera {
                if ui.button("⏹ Stop camera").clicked() {
                    self.send(UiCommand::Stop(StreamKind::Camera));
                }
            } else {
                let b = ui.add_enabled(vm.camera_supported, egui::Button::new("📷 Camera"));
                if b.clicked() {
                    self.send(UiCommand::StartCamera);
                }
            }
            if vm.sharing_screen || vm.sharing_camera {
                ui.separator();
                if ui.button("Stop all").clicked() {
                    self.send(UiCommand::Stop(StreamKind::Screen));
                    self.send(UiCommand::Stop(StreamKind::Camera));
                }
                if vm.mode == "P2P" {
                    ui.label(viewers_text(vm.viewers, vm.relayed_viewers));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut stats_all = vm.config.video.show_stats_all;
                ui.menu_button("☰", |ui| {
                    if ui.button("⚙ Settings…").clicked() {
                        self.open_settings();
                        ui.close();
                    }
                    if ui
                        .checkbox(&mut stats_all, "Show video stats on all videos")
                        .changed()
                    {
                        self.set_stats_all(vm, stats_all);
                        ui.close();
                    }
                    ui.separator();
                    ui.label(
                        RichText::new("Tip: right-click a video for its stats")
                            .weak()
                            .small(),
                    );
                    ui.label(
                        RichText::new(format!("mvid {}", crate::APP_VERSION))
                            .weak()
                            .small(),
                    );
                })
                .response
                .on_hover_text("Menu");
                if ui
                    .button("⚙ Settings")
                    .on_hover_text("Video quality, camera, start with Mumble, …")
                    .clicked()
                {
                    self.settings_open = !self.settings_open;
                }
            });
        });
    }

    fn roster(&self, ui: &mut egui::Ui, vm: &ViewModel) {
        ui.heading(vm.channel_name.as_deref().unwrap_or("Not in a channel"));
        ui.separator();
        if vm.users.is_empty() {
            ui.label(RichText::new("No users").weak());
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for u in &vm.users {
                ui.horizontal(|ui| {
                    let name = if u.is_local {
                        RichText::new(format!("{} (you)", u.name)).strong()
                    } else if u.capable {
                        RichText::new(&u.name)
                    } else {
                        RichText::new(&u.name).weak()
                    };
                    ui.label(name).on_hover_text(if u.capable {
                        if u.app {
                            "mvid ready"
                        } else {
                            "mvid plugin, app not running"
                        }
                    } else {
                        "no mvid plugin"
                    });
                    if u.screen {
                        ui.label("🖥");
                        if u.screen_audio {
                            ui.label("🔊").on_hover_text("shares computer audio");
                        }
                    }
                    if u.camera {
                        ui.label("📷");
                    }
                });
                if u.is_local {
                    continue;
                }
                for (on, kind) in [
                    (u.screen, StreamKind::Screen),
                    (u.camera, StreamKind::Camera),
                ] {
                    let key = (u.session, kind);
                    // In SFU mode a stream in the room is received only
                    // while watched (subscribe on watch); others (peers that
                    // use P2P only) can still be watched directly.
                    if vm.sfu_watching.contains(&key) || vm.sfu_streams.contains(&key) {
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            let txt = if vm.sfu_streams.contains(&key) {
                                "watching (via the server)"
                            } else if vm.sfu_available.contains(&key) {
                                "connecting…"
                            } else {
                                "waiting for the stream…"
                            };
                            ui.label(RichText::new(txt).weak());
                            if ui.small_button("Stop").clicked() {
                                self.send(UiCommand::Unwatch {
                                    session: u.session,
                                    kind,
                                });
                            }
                        });
                        continue;
                    }
                    let in_room = vm.sfu_available.contains(&key);
                    let on = on || in_room;
                    let state = vm.watches.get(&(u.session, kind));
                    let asking = vm
                        .p2p_prompt
                        .as_ref()
                        .is_some_and(|p| p.watch.contains(&(u.session, kind)));
                    if !on && state.is_none() && !asking {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        match state {
                            None if asking => {
                                ui.label(RichText::new("waiting for your OK…").weak());
                                if ui.small_button("Stop").clicked() {
                                    self.send(UiCommand::Unwatch {
                                        session: u.session,
                                        kind,
                                    });
                                }
                            }
                            None => {
                                if ui
                                    .small_button(format!("▶ Watch {}", kind.as_str()))
                                    .clicked()
                                {
                                    self.send(UiCommand::Watch {
                                        session: u.session,
                                        kind,
                                    });
                                }
                            }
                            Some(s) => {
                                let via = vm
                                    .watch_via
                                    .get(&(u.session, kind))
                                    .map(|v| vm.user_name(*v));
                                let txt = match (s, via) {
                                    (WatchState::Requesting, Some(v)) => {
                                        format!("requesting via {v}…")
                                    }
                                    // A sharer without consent is asked first.
                                    (WatchState::Requesting, None) => {
                                        "requesting… (they may have to accept)".into()
                                    }
                                    (WatchState::Connecting, _) => "connecting…".into(),
                                    (WatchState::Connected, Some(v)) => {
                                        format!("watching via {v}")
                                    }
                                    (WatchState::Connected, None) => "watching".into(),
                                    (WatchState::Rerouting, _) => "rerouting…".into(),
                                    _ => String::new(),
                                };
                                ui.label(RichText::new(txt).weak());
                                if ui.small_button("Stop").clicked() {
                                    self.send(UiCommand::Unwatch {
                                        session: u.session,
                                        kind,
                                    });
                                }
                            }
                        }
                    });
                }
            }
        });
    }

    fn status_bar(&self, ui: &mut egui::Ui, vm: &ViewModel) {
        if !vm.messages.is_empty() {
            ui.horizontal_wrapped(|ui| {
                if let Some(m) = vm.messages.back() {
                    ui.label(RichText::new(m).color(Color32::YELLOW));
                }
                if vm.messages.len() > 1 {
                    ui.label(RichText::new(format!("(+{} more)", vm.messages.len() - 1)).weak())
                        .on_hover_text(vm.messages.iter().cloned().collect::<Vec<_>>().join("\n"));
                }
                if ui.small_button("✖").clicked() {
                    self.send(UiCommand::ClearMessages);
                }
            });
            ui.separator();
        }
        ui.horizontal(|ui| {
            let mode = match (&vm.sfu, vm.mode) {
                (_, "P2P") => "Mode: P2P".to_string(),
                (SfuStatus::Connected { room }, _) => format!("Mode: SFU ({room})"),
                (SfuStatus::RequestingToken, _) => "Mode: SFU (requesting token…)".into(),
                (SfuStatus::Connecting, _) => "Mode: SFU (connecting…)".into(),
                (SfuStatus::Failed(e), _) => format!("Mode: SFU (failed: {e})"),
                (SfuStatus::Idle, m) => format!("Mode: {m}"),
            };
            ui.label(mode);
            ui.separator();
            let (txt, color) = match &vm.plugin {
                PluginStatus::NotConfigured => (
                    "Plugin: not configured (no discovery directory; start from Mumble)"
                        .to_string(),
                    Color32::GRAY,
                ),
                PluginStatus::Waiting => (
                    "Plugin: waiting for Mumble (start Mumble with the mvid plugin enabled)"
                        .to_string(),
                    Color32::GRAY,
                ),
                PluginStatus::Connecting => ("Plugin: connecting…".into(), Color32::YELLOW),
                PluginStatus::Connected { version } => (
                    format!("Plugin: connected (v{version})"),
                    Color32::LIGHT_GREEN,
                ),
                PluginStatus::Disconnected { reason } => (
                    format!("Plugin: disconnected ({reason})"),
                    Color32::LIGHT_RED,
                ),
                PluginStatus::Shutdown => ("Plugin: Mumble closed".into(), Color32::LIGHT_RED),
                PluginStatus::VersionMismatch { plugin, app } => (
                    format!("Plugin: incompatible (plugin IPC v{plugin}, app v{app}; update both)"),
                    Color32::LIGHT_RED,
                ),
            };
            ui.label(RichText::new(txt).color(color));
            ui.separator();
            if !vm.server_connected {
                ui.label("Server: not connected");
            }
            match &vm.bridge {
                None => {
                    ui.label("Bridge: none");
                }
                Some(b) => {
                    let t = match b.trusted {
                        Some(src) => format!("Bridge: {} (trusted: {src})", short_hash(&b.hash)),
                        None => format!("Bridge: {} (untrusted)", short_hash(&b.hash)),
                    };
                    ui.label(t).on_hover_text(format!("{}\n{}", b.hash, b.url));
                }
            }
        });
    }

    fn tiles(&mut self, ui: &mut egui::Ui, vm: &ViewModel, tiles: &[TileKey]) {
        if tiles.is_empty() {
            self.frames.set_visible_tiles(HashMap::new());
            ui.centered_and_justified(|ui| {
                let r = ui.add(
                    egui::Label::new(
                        RichText::new(
                            "No video yet. Share your screen or camera, or watch someone.",
                        )
                        .weak(),
                    )
                    .sense(egui::Sense::click()),
                );
                r.context_menu(|ui| {
                    if ui.button("⚙ Settings…").clicked() {
                        self.settings_open = true;
                        ui.close();
                    }
                });
            });
            return;
        }
        if let Some(t) = self.enlarged
            && !tiles.contains(&t)
        {
            self.enlarged = None;
        }
        let shown: Vec<TileKey> = match self.enlarged {
            Some(t) => vec![t],
            None => tiles.to_vec(),
        };
        let n = shown.len();
        let cols = (n as f32).sqrt().ceil().max(1.0) as usize;
        let rows = n.div_ceil(cols);
        let avail = ui.available_size();
        let label_h = 20.0;
        let cell = Vec2::new(
            (avail.x / cols as f32 - 8.0).max(80.0),
            (avail.y / rows as f32 - label_h - 8.0).max(60.0),
        );
        // Only what is drawn gets converted, at about the size it is drawn.
        let ppp = ui.ctx().pixels_per_point();
        let px = [(cell.x * ppp).ceil() as u32, (cell.y * ppp).ceil() as u32];
        self.tile_px = stable_tile_px(self.tile_px, px);
        let px = self.tile_px;
        // While mvid is in the background your own preview pauses (nothing
        // is converted or copied back for it); others' streams go on.
        let focused = ui.ctx().input(|i| i.viewport().focused.unwrap_or(true));
        let paused = |t: &TileKey| !focused && t.owner == Owner::Local;
        self.frames.set_visible_tiles(
            shown
                .iter()
                .filter(|t| !paused(t))
                .map(|&t| (t, px))
                .collect(),
        );
        let stats_all = vm.config.video.show_stats_all;
        let stats = self.shared.stats.lock().clone();
        let idle = self.shared.stats_idle.lock().clone();
        let mut actions: Vec<TileAction> = Vec::new();
        egui::Grid::new("tiles").spacing([8.0, 8.0]).show(ui, |ui| {
            for (i, tile) in shown.iter().enumerate() {
                ui.vertical(|ui| {
                    // Sense::click covers every mouse button: left click
                    // enlarges, right click opens the menu.
                    let r = if paused(tile) {
                        // Same size as the picture, so the layout stays put.
                        let s = self.textures.get(tile).map_or(cell, |(_, _, size)| {
                            fit_aspect(cell, size[0] as f32 / size[1].max(1) as f32)
                        });
                        let r = ui.allocate_response(s, egui::Sense::click());
                        paint_paused_preview(ui, r.rect, tile.kind);
                        r
                    } else if let Some((tex, _, size)) = self.textures.get(tile) {
                        let aspect = size[0] as f32 / size[1].max(1) as f32;
                        let mut s = Vec2::new(cell.x, cell.x / aspect);
                        if s.y > cell.y {
                            s = Vec2::new(cell.y * aspect, cell.y);
                        }
                        let img = egui::Image::new(egui::load::SizedTexture::new(tex, s))
                            .sense(egui::Sense::click());
                        ui.add(img)
                    } else {
                        ui.allocate_response(cell, egui::Sense::click())
                    };
                    if r.clicked() {
                        actions.push(TileAction::Enlarge(*tile));
                    }
                    let shows_stats = stats_all || self.stats_tiles.contains(tile);
                    let remote_screen =
                        tile.kind == StreamKind::Screen && tile.owner != Owner::Local;
                    // Audio is playing for this tile (an older plugin relay
                    // may not announce it).
                    let playing = remote_screen
                        && self
                            .shared
                            .audio
                            .meter(*tile)
                            .is_some_and(|m| m.frames() > 0);
                    let has_audio = tile_has_audio(vm, *tile) || playing;
                    // Volume/mute for every screen we receive, so they can be
                    // set before its audio starts.
                    let gain = remote_screen.then(|| self.shared.audio.gain(*tile));
                    r.context_menu(|ui| {
                        Self::tile_menu(
                            ui,
                            vm,
                            *tile,
                            shows_stats,
                            stats_all,
                            self.enlarged,
                            gain,
                            &mut actions,
                        );
                    });
                    if shows_stats {
                        paint_stats(
                            ui,
                            r.rect,
                            stats.get(tile).map(Vec::as_slice),
                            idle.get(tile).copied(),
                        );
                    }
                    let mut label = Self::tile_label(vm, *tile);
                    if has_audio {
                        let muted = gain.is_some_and(|g| g.muted || g.volume <= 0.0);
                        label.push(' ');
                        label.push_str(audio_badge(muted));
                    }
                    ui.label(label);
                });
                if (i + 1) % cols == 0 {
                    ui.end_row();
                }
            }
        });
        for a in actions {
            match a {
                TileAction::Enlarge(t) => {
                    self.enlarged = if self.enlarged == Some(t) {
                        None
                    } else {
                        Some(t)
                    };
                }
                TileAction::ToggleStats(t) => {
                    if !self.stats_tiles.remove(&t) {
                        self.stats_tiles.insert(t);
                    }
                }
                TileAction::StatsAll(on) => self.set_stats_all(vm, on),
                TileAction::Unwatch(session, kind) => {
                    self.send(UiCommand::Unwatch { session, kind })
                }
                TileAction::StopSharing(kind) => self.send(UiCommand::Stop(kind)),
                TileAction::OpenSettings => self.open_settings(),
                TileAction::SetGain(tile, gain) => {
                    self.send(UiCommand::SetStreamGain { tile, gain })
                }
            }
        }
    }

    /// The right-click menu of a video tile. `gain`: the volume/mute of the
    /// computer audio of a remote screen share.
    #[allow(clippy::too_many_arguments)]
    fn tile_menu(
        ui: &mut egui::Ui,
        vm: &ViewModel,
        tile: TileKey,
        shows_stats: bool,
        stats_all: bool,
        enlarged: Option<TileKey>,
        gain: Option<StreamGain>,
        actions: &mut Vec<TileAction>,
    ) {
        ui.label(RichText::new(Self::tile_label(vm, tile)).strong());
        ui.separator();
        if let Some(mut g) = gain {
            let before = g;
            ui.checkbox(&mut g.muted, "Mute stream audio");
            let mut pct = (g.volume * 100.0).round();
            ui.add_enabled(
                !g.muted,
                egui::Slider::new(&mut pct, 0.0..=MAX_VOLUME * 100.0)
                    .step_by(1.0)
                    .suffix(" %")
                    .text("Volume"),
            );
            g.volume = pct / 100.0;
            if g != before {
                actions.push(TileAction::SetGain(tile, g));
            }
            ui.separator();
        }
        if stats_all {
            if ui.button("Hide video stats (all videos)").clicked() {
                actions.push(TileAction::StatsAll(false));
                ui.close();
            }
        } else {
            let txt = if shows_stats {
                "Hide video stats"
            } else {
                "Show video stats"
            };
            if ui.button(txt).clicked() {
                actions.push(TileAction::ToggleStats(tile));
                ui.close();
            }
            if ui.button("Show video stats on all videos").clicked() {
                actions.push(TileAction::StatsAll(true));
                ui.close();
            }
        }
        let txt = if enlarged == Some(tile) {
            "Back to all videos"
        } else {
            "Enlarge"
        };
        if ui.button(txt).clicked() {
            actions.push(TileAction::Enlarge(tile));
            ui.close();
        }
        match tile.owner {
            Owner::Remote(session) => {
                if ui.button("Stop watching").clicked() {
                    actions.push(TileAction::Unwatch(session, tile.kind));
                    ui.close();
                }
            }
            Owner::Local => {
                let txt = match tile.kind {
                    StreamKind::Screen => "Stop sharing screen",
                    StreamKind::Camera => "Stop camera",
                };
                if ui.button(txt).clicked() {
                    actions.push(TileAction::StopSharing(tile.kind));
                    ui.close();
                }
            }
        }
        ui.separator();
        if ui.button("⚙ Settings…").clicked() {
            actions.push(TileAction::OpenSettings);
            ui.close();
        }
    }

    /// Tell the controller which overlays are open (it polls stats only
    /// for those).
    fn sync_stats_wanted(&mut self, tiles: &[TileKey]) {
        self.stats_tiles.retain(|t| tiles.contains(t));
        let mut wanted: Vec<TileKey> = self.stats_tiles.iter().copied().collect();
        wanted.sort();
        if wanted != self.stats_sent {
            self.stats_sent = wanted.clone();
            self.send(UiCommand::SetStatsWanted(wanted));
        }
    }

    // ------------------------------------------------------------ settings

    fn settings_window(&mut self, ctx: &egui::Context, vm: &ViewModel) {
        if !self.settings_open {
            self.video_draft = None;
            self.video_sent = None;
            self.network_draft = None;
            return;
        }
        if !self.cameras_requested && vm.camera_supported {
            self.cameras_requested = true;
            self.send(UiCommand::RefreshCameras);
        }
        // A real window of its own (an in-app window where the backend
        // cannot open more windows).
        let close = ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("mvid-settings"),
            egui::ViewportBuilder::default()
                .with_title("mvid Settings")
                .with_inner_size([480.0, 680.0])
                .with_min_inner_size([360.0, 300.0]),
            |ui, _class| {
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.settings_ui(ui, vm));
                });
                ui.ctx().input(|i| i.viewport().close_requested())
            },
        );
        if close {
            self.settings_open = false;
        }
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui, vm: &ViewModel) {
        let base = vm.config.video.clone();
        if self.video_draft.as_ref() == Some(&base) {
            self.video_draft = None;
            self.video_sent = None;
        }
        let mut v = self.video_draft.clone().unwrap_or_else(|| base.clone());

        if let Some(why) = &vm.settings_unsaved {
            ui.label(RichText::new(format!("⚠ {why}")).color(ui.visuals().warn_fg_color));
            ui.add_space(4.0);
        }
        ui.heading("Video quality");
        for kind in [StreamKind::Screen, StreamKind::Camera] {
            ui.add_space(4.0);
            ui.strong(match kind {
                StreamKind::Screen => "Screen sharing",
                StreamKind::Camera => "Camera",
            });
            let mut q = v.stream(kind).quality;
            let before = q;
            for preset in Quality::PRESETS {
                choice(ui, &mut q, preset, preset.label(), preset.explain());
            }
            if q == Quality::Custom {
                choice(
                    ui,
                    &mut q,
                    Quality::Custom,
                    Quality::Custom.label(),
                    Quality::Custom.explain(),
                );
            }
            if q != before {
                v.set_quality(kind, q);
            }
            if kind == StreamKind::Screen {
                ui.add_space(2.0);
                ui.label("Screen sharing is optimised for:");
                let mut c = v.screen_content;
                for content in ScreenContent::ALL {
                    choice(ui, &mut c, content, content.label(), content.explain());
                }
                if c != v.screen_content {
                    v.screen_content = c;
                }
                ui.add_space(2.0);
                ui.checkbox(
                    &mut v.share_audio,
                    "Share computer audio when sharing my screen",
                )
                .on_hover_text(
                    "Everything your computer plays except Mumble and mvid (or only the app \
                     you pick on macOS). Camera shares never include audio.",
                );
                hint(
                    ui,
                    "Viewers hear what your computer plays, never your Mumble voice chat. \
                     Turning it off stops the audio at once.",
                );
                if cfg!(target_os = "windows") {
                    ui.add_space(2.0);
                    ui.checkbox(&mut v.gpu_encode, "Encode my screen on the graphics card")
                        .on_hover_text(
                            "AV1 or H.264 on the GPU (NVIDIA, AMD or Intel) instead of the \
                             processor: higher frame rates with less CPU. Falls back to the \
                             processor when no hardware encoder is found. Applies from the next \
                             share.",
                        );
                    hint(
                        ui,
                        "Uses AV1 when the GPU can (NVIDIA RTX 40, AMD RX 7000, Intel Arc or \
                         newer), else H.264; put H.264 above AV1 in the screen's codec list \
                         (Advanced) to prefer it. Viewers decode AV1 on the processor.",
                    );
                }
            }
        }

        if vm.camera_supported {
            ui.add_space(6.0);
            ui.strong("Which camera");
            self.camera_picker(ui, vm);
        }

        ui.add_space(6.0);
        ui.strong("While watching");
        ui.horizontal(|ui| {
            ui.label("Extra buffering");
            let name = |ms: u32| {
                if ms == 0 {
                    "Off (lowest delay)".to_string()
                } else {
                    format!("{ms} ms")
                }
            };
            egui::ComboBox::from_id_salt("watch-buffer")
                .selected_text(name(v.watch_buffer_ms))
                .show_ui(ui, |ui| {
                    for ms in crate::settings::WATCH_BUFFERS_MS {
                        ui.selectable_value(&mut v.watch_buffer_ms, ms, name(ms));
                    }
                });
        });
        hint(
            ui,
            "Holds received video and sound this much longer before showing it, so short \
             network hiccups do not show as stutter. Adds that much delay; applies at once.",
        );
        ui.checkbox(&mut v.keep_screen_awake, "Keep screen awake while watching");
        hint(
            ui,
            "While somebody's video is on screen, the display does not dim, sleep or lock \
             for inactivity, like in other video players.",
        );

        ui.add_space(8.0);
        ui.separator();
        ui.heading("Starting mvid");
        let mut auto = vm.autostart.unwrap_or(false);
        let r = ui.add_enabled(
            vm.autostart.is_some(),
            egui::Checkbox::new(&mut auto, "Start mvid automatically when Mumble connects"),
        );
        if r.changed() {
            self.send(UiCommand::SetAutostart(auto));
        }
        hint(
            ui,
            "Mumble (with the mvid plugin) then opens this window whenever you join a server. \
             It starts this copy of mvid, wherever it is; open it once after moving it.",
        );
        if vm.autostart.is_none() {
            hint(
                ui,
                "Unavailable: mvid cannot save settings on this computer.",
            );
        }

        self.updates_ui(ui, vm);

        ui.add_space(8.0);
        ui.separator();
        ui.heading("Direct connections");
        let (state, can_reset) = match vm.consent {
            ConsentState::Ask => ("mvid asks you before connecting directly.", false),
            ConsentState::ThisServer => (
                "Allowed on this server until you close mvid (\"Connect this time\").",
                true,
            ),
            ConsentState::Always => ("Always allowed (\"Always allow\").", true),
        };
        ui.label(state);
        if ui
            .add_enabled(can_reset, egui::Button::new("Ask me again"))
            .clicked()
        {
            self.send(UiCommand::ResetP2pConsent);
        }
        hint(
            ui,
            "A direct connection shows the other person your IP address. Through a server's \
             video bridge it does not.",
        );
        ui.add_space(4.0);
        if self.max_viewers_draft == Some(vm.config.p2p_max_viewers) {
            self.max_viewers_draft = None;
        }
        let mut max = self.max_viewers_draft.unwrap_or(vm.config.p2p_max_viewers);
        let r = ui.add(
            egui::Slider::new(&mut max, 1..=crate::config::P2P_MAX_VIEWERS_LIMIT)
                .text("Most direct viewers"),
        );
        if r.changed() || r.dragged() {
            self.max_viewers_draft = Some(max);
        }
        // Send once, when the drag ends (or on a click / typed value).
        if r.drag_stopped() || (r.changed() && !r.dragged()) {
            self.send(UiCommand::SetP2pMaxViewers(max));
        }
        hint(
            ui,
            "How many people can watch each of your streams directly at once. Each one gets \
             its own copy, so every viewer adds to your upload. Viewers through a server's \
             video bridge do not count. When all places are taken, newcomers watch through \
             viewers who help relay.",
        );
        ui.add_space(4.0);
        let mut relay = vm.config.p2p_relay;
        if ui
            .checkbox(&mut relay, "Help relay streams to others")
            .changed()
        {
            self.relay_draft = None;
            self.send(UiCommand::SetRelay {
                enabled: relay,
                capacity: vm.config.p2p_relay_capacity,
            });
        }
        hint(ui, RELAY_HELP);
        if self.relay_draft == Some(vm.config.p2p_relay_capacity) {
            self.relay_draft = None;
        }
        let mut cap = self.relay_draft.unwrap_or(vm.config.p2p_relay_capacity);
        let r = ui.add_enabled(
            vm.config.p2p_relay,
            egui::Slider::new(&mut cap, 0..=crate::config::P2P_RELAY_CAPACITY_LIMIT)
                .text("Relay to at most"),
        );
        if r.changed() || r.dragged() {
            self.relay_draft = Some(cap);
        }
        // Send once, when the drag ends (or on a click / typed value).
        if r.drag_stopped() || (r.changed() && !r.dragged()) {
            self.send(UiCommand::SetRelay {
                enabled: vm.config.p2p_relay,
                capacity: cap,
            });
        }

        ui.add_space(8.0);
        ui.separator();
        let adv = egui::CollapsingHeader::new("Advanced")
            .default_open(false)
            .show(ui, |ui| {
                hint(ui, ADVANCED_HELP);
                for kind in [StreamKind::Screen, StreamKind::Camera] {
                    ui.add_space(6.0);
                    let name = match kind {
                        StreamKind::Screen => "Screen sharing",
                        StreamKind::Camera => "Camera",
                    };
                    ui.strong(format!("{name} · {}", v.stream(kind).quality.label()));
                    let mut p = v.effective(kind);
                    if advanced_stream(ui, kind, &mut p, &vm.encodable) {
                        let enc = (!vm.encodable.is_empty()).then_some(vm.encodable.as_slice());
                        v.set_params_for(kind, p, enc);
                    }
                }
                ui.add_space(6.0);
                ui.checkbox(&mut v.show_stats_all, "Show video stats on all videos");
                self.network_ui(ui, vm);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Log level");
                    let cur = if vm.config.log_level.is_empty() {
                        "default"
                    } else {
                        vm.config.log_level.as_str()
                    };
                    egui::ComboBox::from_id_salt("log-level")
                        .selected_text(cur)
                        .show_ui(ui, |ui| {
                            for l in std::iter::once("default").chain(LOG_LEVELS) {
                                if ui.selectable_label(cur == l, l).clicked() {
                                    let level = if l == "default" { "" } else { l };
                                    self.send(UiCommand::SetLogLevel(level.into()));
                                }
                            }
                        });
                });
                if vm.log_env_override {
                    hint(ui, "RUST_LOG is set, so it decides the log level.");
                }
                ui.add_space(6.0);
                if ui
                    .button("Reset quality settings to defaults")
                    .on_hover_text(
                        "Screen sharing and camera back to Auto. Keeps the sharp/smooth \
                         choice and the stats switch.",
                    )
                    .clicked()
                {
                    v.reset_quality();
                }
            });
        adv.header_response.on_hover_text(ADVANCED_HELP);

        // Send once nothing is being dragged or typed (a slider sends one
        // change, not one per frame).
        if v != base {
            let ctx = ui.ctx().clone();
            let settled = !ctx.input(|i| i.pointer.any_down()) && !ctx.egui_wants_keyboard_input();
            if settled && self.video_sent.as_ref() != Some(&v) {
                self.video_sent = Some(v.clone());
                self.send(UiCommand::SetVideoSettings(v.clone()));
            }
            self.video_draft = Some(v);
        } else {
            self.video_draft = None;
        }
    }

    /// "Updates" in the basic settings (none in a build without the
    /// updater).
    fn updates_ui(&mut self, ui: &mut egui::Ui, vm: &ViewModel) {
        if !cfg!(feature = "updater") {
            return;
        }
        ui.add_space(8.0);
        ui.separator();
        ui.heading("Updates");
        let u = &vm.update;
        ui.horizontal(|ui| {
            let mut auto = vm.config.auto_update;
            if ui
                .checkbox(&mut auto, "Check for mvid updates automatically")
                .changed()
            {
                self.send(UiCommand::SetAutoUpdate(auto));
            }
            if ui
                .add_enabled(!u.busy(), egui::Button::new("Check now"))
                .clicked()
            {
                self.send(UiCommand::CheckForUpdates);
            }
        });
        self.update_status(ui, vm);
        if u.available.is_some() && !u.installing() {
            ui.horizontal_wrapped(|ui| self.update_actions(ui, vm, false));
        }
        if self.update_confirm == Some(ConfirmAt::Settings) {
            self.update_confirm_row(ui, vm);
        }
        hint(
            ui,
            "When this is on, mvid asks GitHub for a new version when it starts and every few \
             hours. When it is off, mvid never contacts GitHub by itself (\"Check now\" still \
             works). GitHub sees your IP address, as with any download; nothing else is sent.",
        );
    }

    /// The status line of the updater (settings).
    fn update_status(&self, ui: &mut egui::Ui, vm: &ViewModel) {
        let u = &vm.update;
        if let UpdateStatus::Downloading { done, total } = u.status
            && total > 0
        {
            ui.add(
                egui::ProgressBar::new(done as f32 / total as f32)
                    .text(update_status_text(u))
                    .desired_width(240.0),
            );
        } else if let UpdateStatus::Failed(_) = u.status {
            ui.label(RichText::new(update_status_text(u)).color(ui.visuals().warn_fg_color));
        } else {
            ui.label(update_status_text(u));
        }
    }

    /// Update / download link, release notes and (banner) dismiss.
    fn update_actions(&mut self, ui: &mut egui::Ui, vm: &ViewModel, banner: bool) {
        let Some(a) = &vm.update.available else {
            return;
        };
        let at = if banner {
            ConfirmAt::Banner
        } else {
            ConfirmAt::Settings
        };
        match &a.action {
            UpdateAction::Install => {
                let u = &vm.update;
                let (label, tip) = if u.ready_to_restart() {
                    ("Restart now", "Restart mvid to use the installed update.")
                } else if u.status == UpdateStatus::Checking {
                    ("Update", "Wait until the check for updates is done.")
                } else {
                    (
                        "Update",
                        "Download, check and install it, then restart mvid.",
                    )
                };
                if ui
                    .add_enabled(u.status != UpdateStatus::Checking, egui::Button::new(label))
                    .on_hover_text(tip)
                    .on_disabled_hover_text(tip)
                    .clicked()
                {
                    if vm_streaming(vm) {
                        self.update_confirm = Some(at);
                    } else {
                        self.send(UiCommand::InstallUpdate {
                            stop_streams: false,
                        });
                    }
                }
            }
            UpdateAction::Link { why } => {
                ui.hyperlink_to(format!("Download mvid {}", a.version), &a.notes_url)
                    .on_hover_text(why);
                if !banner {
                    hint(ui, why);
                }
            }
        }
        ui.hyperlink_to("Release notes", &a.notes_url);
        if banner
            && !vm.update.ready_to_restart()
            && ui
                .small_button("✖")
                .on_hover_text("Hide this until the next version (Settings still shows it)")
                .clicked()
        {
            self.send(UiCommand::DismissUpdate(a.version.clone()));
        }
    }

    fn update_confirm_row(&mut self, ui: &mut egui::Ui, vm: &ViewModel) {
        let (text, go) = if vm.update.ready_to_restart() {
            (
                "Restarting mvid stops your share and the videos you watch.",
                "Restart anyway",
            )
        } else {
            (
                "Updating restarts mvid and stops your share and the videos you watch.",
                "Update anyway",
            )
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(text).color(ui.visuals().warn_fg_color));
            if ui.button(go).clicked() {
                self.update_confirm = None;
                self.send(UiCommand::InstallUpdate { stop_streams: true });
            }
            if ui.button("Later").clicked() {
                self.update_confirm = None;
            }
        });
    }

    /// The update banner in the main window.
    fn update_banner(&mut self, ui: &mut egui::Ui, vm: &ViewModel) {
        let u = &vm.update;
        ui.horizontal_wrapped(|ui| {
            if let Some(a) = &u.available {
                if u.ready_to_restart() {
                    ui.strong(format!("mvid {} is installed.", a.version));
                } else {
                    ui.strong(format!("mvid {} is available.", a.version));
                }
            }
            match &u.status {
                UpdateStatus::Downloading { done, total } if *total > 0 => {
                    ui.add(
                        egui::ProgressBar::new(*done as f32 / *total as f32)
                            .text(update_status_text(u))
                            .desired_width(220.0),
                    );
                }
                UpdateStatus::Installing | UpdateStatus::Restarting => {
                    ui.label(update_status_text(u));
                }
                UpdateStatus::Failed(_) => {
                    ui.label(
                        RichText::new(update_status_text(u)).color(ui.visuals().warn_fg_color),
                    );
                }
                _ => {}
            }
            if !u.installing() {
                self.update_actions(ui, vm, true);
            }
        });
        if self.update_confirm == Some(ConfirmAt::Banner) {
            self.update_confirm_row(ui, vm);
        }
    }

    fn camera_picker(&mut self, ui: &mut egui::Ui, vm: &ViewModel) {
        let cur_id = &vm.config.camera_id;
        let cur_dev = vm.config.camera_device;
        let selected = vm
            .cameras
            .iter()
            .find(|c| {
                (!cur_id.is_empty() && c.id == *cur_id) || (cur_id.is_empty() && c.index == cur_dev)
            })
            .map(|c| c.name.clone())
            .unwrap_or_else(|| {
                if cur_dev == 0 {
                    "Default camera".to_string()
                } else {
                    format!("Camera {}", cur_dev + 1)
                }
            });
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("camera")
                .selected_text(selected)
                .width(260.0)
                .show_ui(ui, |ui| {
                    // Nothing listed (error, or not listed yet): the
                    // default camera is always there to choose.
                    if vm.cameras.is_empty()
                        && ui
                            .selectable_label(cur_dev == 0, "Default camera")
                            .clicked()
                    {
                        self.send(UiCommand::SetCamera {
                            device: 0,
                            id: String::new(),
                        });
                    }
                    for c in &vm.cameras {
                        let on = if cur_id.is_empty() {
                            c.index == cur_dev
                        } else {
                            c.id == *cur_id
                        };
                        if ui.selectable_label(on, &c.name).clicked() {
                            self.send(UiCommand::SetCamera {
                                device: c.index,
                                id: c.id.clone(),
                            });
                        }
                    }
                });
            if vm.cameras_loading {
                ui.spinner();
            } else if ui
                .small_button("↻")
                .on_hover_text("Look for cameras again")
                .clicked()
            {
                self.send(UiCommand::RefreshCameras);
            }
        });
        if let Some(e) = &vm.cameras_error {
            hint(
                ui,
                &format!("Could not list cameras ({e}); the default camera is used."),
            );
        }
    }

    fn network_ui(&mut self, ui: &mut egui::Ui, vm: &ViewModel) {
        ui.add_space(6.0);
        ui.strong("Network (direct connections)");
        hint(
            ui,
            "STUN/TURN servers help direct connections through routers. They see your public \
             IP address. Applies to new connections.",
        );
        let current = NetworkDraft::from_vm(vm);
        let d = self.network_draft.get_or_insert_with(|| current.clone());
        ui.label("STUN servers (one per line)");
        ui.add(
            egui::TextEdit::multiline(&mut d.ice)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text("stun:stun.example.org:3478"),
        );
        ui.label("TURN relay (optional, one URL per line)");
        ui.add(
            egui::TextEdit::multiline(&mut d.turn_urls)
                .desired_rows(1)
                .desired_width(f32::INFINITY)
                .hint_text("turn:turn.example.org:3478"),
        );
        egui::Grid::new("turn-cred").num_columns(2).show(ui, |ui| {
            ui.label("Username");
            ui.text_edit_singleline(&mut d.turn_user);
            ui.end_row();
            ui.label("Password");
            ui.add(egui::TextEdit::singleline(&mut d.turn_credential).password(true));
            ui.end_row();
        });
        let changed = *d != current;
        let cmd = d.command();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(changed, egui::Button::new("Apply"))
                .clicked()
            {
                self.send(cmd);
                self.network_draft = None;
            }
            if ui.add_enabled(changed, egui::Button::new("Undo")).clicked() {
                self.network_draft = None;
            }
        });
    }

    /// The screen/window picker while open: picking one starts the share.
    fn picker_window(&mut self, ctx: &egui::Context) {
        let Some(p) = self.picker.as_mut() else {
            return;
        };
        let list = p.sources.lock().clone();
        if let Some(list) = &list
            && p.textures.len() != list.len()
        {
            p.textures = list
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    s.thumbnail.as_ref().map(|t| {
                        ctx.load_texture(
                            format!("mvid-pick-{i}"),
                            egui::ColorImage::from_rgba_unmultiplied(
                                [t.width as usize, t.height as usize],
                                &t.rgba,
                            ),
                            TextureOptions::LINEAR,
                        )
                    })
                })
                .collect();
        }
        let mut chosen: Option<ScreenChoice> = None;
        let (mut close, mut refresh) = (false, false);
        let textures = &p.textures;
        let resp = egui::Modal::new(egui::Id::new("screen-picker")).show(ctx, |ui| {
            ui.set_width(3.0 * (PICK_W + 16.0) + 24.0);
            ui.heading("Share your screen");
            ui.label(
                RichText::new(
                    "Pick a screen, or one window (viewers then only hear that program).",
                )
                .weak(),
            );
            ui.add_space(4.0);
            match &list {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Looking for screens and windows…");
                    });
                }
                Some(list) => {
                    egui::ScrollArea::vertical()
                        .max_height(520.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (heading, monitors) in [("Screens", true), ("Windows", false)] {
                                let items: Vec<usize> = (0..list.len())
                                    .filter(|&i| {
                                        matches!(list[i].source, ScreenSource::Monitor { .. })
                                            == monitors
                                    })
                                    .collect();
                                if items.is_empty() {
                                    continue;
                                }
                                ui.strong(heading);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(16.0, 12.0);
                                    for i in items {
                                        let tex = textures.get(i).and_then(|t| t.as_ref());
                                        if source_card(ui, &list[i], tex).clicked() {
                                            chosen = Some(ScreenChoice {
                                                source: list[i].source,
                                                title: list[i].title.clone(),
                                            });
                                        }
                                    }
                                });
                                ui.add_space(8.0);
                            }
                        });
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("↻ Refresh").clicked() {
                    refresh = true;
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
        if resp.should_close() {
            close = true;
        }
        if let Some(c) = chosen {
            self.picker = None;
            self.send(UiCommand::StartScreenSource(c));
        } else if close {
            self.picker = None;
        } else if refresh {
            self.picker = Some(Picker::open(ctx));
        }
    }

    fn dialogs(&self, ctx: &egui::Context, vm: &ViewModel) {
        // Held watch requests expire (and the viewer is turned away) if
        // nobody answers, while the trust prompt waits: show those first.
        let p2p_first = vm
            .p2p_prompt
            .as_ref()
            .is_some_and(|p| !p.viewers.is_empty());
        match (&vm.tofu, &vm.p2p_prompt) {
            (_, Some(p)) if p2p_first => self.p2p_dialog(ctx, vm, p),
            (Some(t), _) => self.tofu_dialog(ctx, t),
            (None, Some(p)) => self.p2p_dialog(ctx, vm, p),
            (None, None) => {
                if should_ask_relay(vm) {
                    self.relay_dialog(ctx, vm);
                }
            }
        }
    }

    /// Asked once, the first time the user watches a stream directly.
    fn relay_dialog(&self, ctx: &egui::Context, vm: &ViewModel) {
        egui::Modal::new(egui::Id::new("relay-ask")).show(ctx, |ui| {
            ui.set_max_width(440.0);
            ui.heading("Help others watch this stream?");
            ui.label(RELAY_ASK);
            ui.add_space(4.0);
            ui.label(RichText::new("You can change this later in Settings.").weak());
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let capacity = vm.config.p2p_relay_capacity;
                if ui.button("Yes, help").clicked() {
                    self.send(UiCommand::SetRelay {
                        enabled: true,
                        capacity,
                    });
                }
                if ui.button("No").clicked() {
                    self.send(UiCommand::SetRelay {
                        enabled: false,
                        capacity,
                    });
                }
            });
        });
    }

    fn tofu_dialog(&self, ctx: &egui::Context, p: &TofuPrompt) {
        egui::Modal::new(egui::Id::new("tofu")).show(ctx, |ui| {
            ui.heading("Video bridge found");
            ui.label(format!(
                "Mumble user \"{}\" announced video bridge {}. Trust it for this server?",
                p.from_name,
                short_hash(&p.bridge_hash)
            ));
            ui.label(
                RichText::new(
                    "Anyone on the server can announce a bridge; only trust it if you \
                     know this user runs the server's bridge.",
                )
                .weak(),
            );
            ui.label(RichText::new(&p.bridge_hash).monospace().weak());
            ui.label(RichText::new(&p.url).weak());
            ui.label("Video then goes through this server's bridge instead of direct connections.");
            ui.horizontal(|ui| {
                if ui.button("Trust").clicked() {
                    self.send(UiCommand::AnswerTofu {
                        prompt: p.clone(),
                        trust: true,
                    });
                }
                if ui.button("Not now").clicked() {
                    self.send(UiCommand::AnswerTofu {
                        prompt: p.clone(),
                        trust: false,
                    });
                }
            });
        });
    }

    fn p2p_dialog(&self, ctx: &egui::Context, vm: &ViewModel, p: &P2pPrompt) {
        egui::Modal::new(egui::Id::new("p2p-consent")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.heading("Connect directly?");
            for line in p2p_prompt_lines(vm, p) {
                ui.label(line);
            }
            ui.add_space(4.0);
            for line in p2p_risk_lines(vm, p) {
                ui.label(line);
            }
            ui.label(RichText::new(p2p_bridge_note(vm)).weak());
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Connect this time").clicked() {
                    self.send(UiCommand::AnswerP2p(P2pAnswer::Once));
                }
                if ui.button("Always allow").clicked() {
                    self.send(UiCommand::AnswerP2p(P2pAnswer::Always));
                }
                if ui.button("Cancel").clicked() {
                    self.send(UiCommand::AnswerP2p(P2pAnswer::Cancel));
                }
                // The window behind is blocked by this dialog, so offer
                // the way out of sharing here too.
                let sharing = vm.sharing_screen || vm.sharing_camera;
                if sharing
                    && (p.sharing || !p.viewers.is_empty())
                    && ui.button("Stop sharing").clicked()
                {
                    for kind in [StreamKind::Screen, StreamKind::Camera] {
                        self.send(UiCommand::Stop(kind));
                    }
                }
            });
            ui.label(
                RichText::new(
                    "\"Connect this time\" allows direct connections on this server until \
                     you close mvid; \"Always allow\" remembers it for every server.",
                )
                .weak()
                .small(),
            );
        });
    }
}

/// The video settings with the stats switch set: the unsent draft if
/// there is one, else the saved settings.
fn with_stats_all(draft: Option<&VideoSettings>, saved: &VideoSettings, on: bool) -> VideoSettings {
    let mut v = draft.cloned().unwrap_or_else(|| saved.clone());
    v.show_stats_all = on;
    v
}

/// A radio choice with a plain one-line explanation under it.
fn choice<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    cur: &mut T,
    value: T,
    label: &str,
    explain: &str,
) {
    ui.radio_value(cur, value, label);
    ui.horizontal(|ui| {
        ui.add_space(24.0);
        ui.label(RichText::new(explain).weak().small());
    });
}

/// Whether the update banner shows: a new version the user did not hide,
/// or an update being installed or waiting for a restart.
fn show_update_banner(u: &UpdateView) -> bool {
    u.installing() || u.ready_to_restart() || (u.available.is_some() && !u.dismissed)
}

/// Something is shared, watched or relayed (updating restarts mvid).
fn vm_streaming(vm: &ViewModel) -> bool {
    vm.sharing_screen
        || vm.sharing_camera
        || !vm.watches.is_empty()
        || !vm.sfu_watching.is_empty()
        || !vm.relaying.is_empty()
}

fn megabytes(b: u64) -> String {
    format!("{:.1}", b as f64 / 1_000_000.0)
}

/// The updater's status as one line.
fn update_status_text(u: &UpdateView) -> String {
    match &u.status {
        UpdateStatus::Idle if !u.enabled_in_run => {
            format!("Update checks are off in this run (mvid {}).", u.current)
        }
        UpdateStatus::Idle => format!("You have mvid {}.", u.current),
        UpdateStatus::Checking => "Checking for updates…".into(),
        UpdateStatus::UpToDate => format!("mvid is up to date ({}).", u.current),
        UpdateStatus::Available => match &u.available {
            Some(a) => format!("mvid {} is available (you have {}).", a.version, u.current),
            None => format!("You have mvid {}.", u.current),
        },
        UpdateStatus::Downloading { done, total } => {
            format!(
                "Downloading {} of {} MB…",
                megabytes(*done),
                megabytes(*total)
            )
        }
        UpdateStatus::Installing => "Checking and installing the update…".into(),
        UpdateStatus::ReadyToRestart => match &u.available {
            Some(a) => format!("mvid {} is installed; restart mvid to use it.", a.version),
            None => "The update is installed; restart mvid to use it.".into(),
        },
        UpdateStatus::Restarting => "Restarting mvid…".into(),
        UpdateStatus::Failed(e) => format!("⚠ {e}"),
    }
}

/// A weak explanatory line.
fn hint(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).weak().small());
}

/// The advanced values of one stream; true if one was changed.
fn advanced_stream(
    ui: &mut egui::Ui,
    kind: StreamKind,
    p: &mut StreamParams,
    encodable: &[Codec],
) -> bool {
    let before = p.clone();
    // Windows screen shares can encode AV1/H.264 on the GPU.
    let gpu_list = cfg!(target_os = "windows") && kind == StreamKind::Screen;
    egui::Grid::new(("advanced", kind.as_str()))
        .num_columns(2)
        .spacing([12.0, 4.0])
        .show(ui, |ui| {
            ui.label("Max resolution");
            let name = |h: u32| {
                if h == 0 {
                    "As captured".to_string()
                } else {
                    format!("{h}p")
                }
            };
            egui::ComboBox::from_id_salt(("height", kind.as_str()))
                .selected_text(name(p.max_height))
                .show_ui(ui, |ui| {
                    for h in HEIGHTS {
                        ui.selectable_value(&mut p.max_height, h, name(h));
                    }
                });
            ui.end_row();

            ui.label("Max frame rate");
            ui.add(
                egui::DragValue::new(&mut p.max_fps)
                    .range(1..=crate::settings::MAX_FPS)
                    .speed(0.2)
                    .suffix(" fps"),
            );
            ui.end_row();

            ui.label("Max bitrate");
            ui.add(
                egui::DragValue::new(&mut p.max_bitrate_kbps)
                    .range(crate::settings::MIN_KBPS..=crate::settings::MAX_KBPS)
                    .speed(10.0)
                    .suffix(" kbps"),
            )
            .on_hover_text("A ceiling: the encoder adapts below it to your connection.");
            ui.end_row();

            ui.label("Codecs (preferred first)");
            ui.vertical(|ui| {
                let mut order = order_codecs(&p.codecs, encodable);
                let mut swap = None;
                let n = order.len();
                for (i, c) in order.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.monospace(format!("{}. {}", i + 1, c.label()));
                        if gpu_list && crate::settings::GpuCodec::from_codec(*c).is_some() {
                            ui.label(RichText::new("GPU").small().color(Color32::LIGHT_GREEN))
                                .on_hover_text(
                                    "Can be encoded on the graphics card (Settings: Encode my \
                                     screen on the graphics card). It then uses AV1, or H.264 \
                                     when it is above AV1 here or the GPU has no AV1 encoder.",
                                );
                        }
                        if ui
                            .add_enabled(i > 0, egui::Button::new("⏶").small())
                            .clicked()
                        {
                            swap = Some((i - 1, i));
                        }
                        if ui
                            .add_enabled(i + 1 < n, egui::Button::new("⏷").small())
                            .clicked()
                        {
                            swap = Some((i, i + 1));
                        }
                    });
                }
                if let Some((a, b)) = swap {
                    order.swap(a, b);
                    p.codecs = order;
                }
            })
            .response
            .on_hover_text(
                "Only codecs this computer can encode are listed. Direct viewers get the first \
                 one they can decode; a change applies to new viewers. Through a video bridge \
                 the first one is used.",
            );
            ui.end_row();

            ui.label("When short of bandwidth");
            egui::ComboBox::from_id_salt(("degradation", kind.as_str()))
                .selected_text(p.degradation.label())
                .show_ui(ui, |ui| {
                    for d in Degradation::ALL {
                        ui.selectable_value(&mut p.degradation, d, d.label());
                    }
                })
                .response
                .on_hover_text(
                    "Keep resolution: lower the frame rate first (sharp text). Keep frame rate: \
                     lower the resolution first (smooth motion).",
                );
            ui.end_row();

            ui.label("Simulcast");
            ui.checkbox(&mut p.simulcast, "send several sizes (video bridge only)")
                .on_hover_text(
                    "Lets the video bridge give each viewer the size their connection handles, \
                     at the cost of more upload and CPU.",
                );
            ui.end_row();
        });
    *p != before
}

/// Draw the statistics overlay in the top-left corner of a video.
fn paint_stats(
    ui: &egui::Ui,
    rect: egui::Rect,
    stats: Option<&[crate::stats::VideoStats]>,
    idle: Option<&str>,
) {
    let font = egui::FontId::monospace(11.0);
    let text = stats_text(stats, idle, overlay_max_lines(ui, rect, &font));
    let painter = ui.painter_at(rect);
    let galley = painter.layout_no_wrap(text, font, Color32::WHITE);
    let pad = Vec2::splat(4.0);
    let bg = egui::Rect::from_min_size(rect.min + Vec2::splat(6.0), galley.size() + pad * 2.0);
    painter.rect_filled(bg, 4.0, Color32::from_black_alpha(170));
    painter.galley(bg.min + pad, galley, Color32::WHITE);
}

/// How many overlay lines fit in a tile of `rect`.
fn overlay_max_lines(ui: &egui::Ui, rect: egui::Rect, font: &egui::FontId) -> usize {
    let row = ui.fonts_mut(|f| f.row_height(font)).max(1.0);
    ((rect.height() - 20.0) / row).floor().max(1.0) as usize
}

/// The overlay text: the stats, else why there are none (yet).
fn stats_text(
    stats: Option<&[crate::stats::VideoStats]>,
    idle: Option<&str>,
    max_lines: usize,
) -> String {
    match (stats, idle) {
        (Some(list), _) if !list.is_empty() => {
            crate::stats::overlay_lines(list, max_lines).join("\n")
        }
        (_, Some(why)) => why.to_string(),
        _ => "collecting stats…".to_string(),
    }
}

/// What a direct connection exposes, shown in the consent prompt.
const P2P_RISK: &str = "mvid would connect your computer directly to theirs. That shows them \
     (and their network) your IP address, which can reveal your rough location and internet \
     provider. Nothing is sent until you choose.";

/// Settings hint of "Help relay streams to others".
const RELAY_HELP: &str = "Pass streams you watch directly on to other viewers, so the person \
     sharing does not have to send everyone their own copy. Uses your upload and some CPU. The \
     viewers you relay to see your IP address, as with any direct connection, and a stream you \
     receive through someone else shows \"via\" their name.";

/// The one-time "Help others watch this stream?" question.
const RELAY_ASK: &str = "mvid can pass the stream you watch on to a few other viewers in this \
     channel, so the person sharing does not have to send everyone their own copy. This uses \
     some of your upload and CPU, and shows your IP address to the people you pass it to.";

/// Whether to ask "Help others watch this stream?": never answered, and the
/// user now watches a stream over a direct (P2P) connection.
fn should_ask_relay(vm: &ViewModel) -> bool {
    !vm.config.p2p_relay_asked
        && vm.watches.iter().any(|(key, state)| {
            matches!(state, WatchState::Connected) && !vm.sfu_watching.contains(key)
        })
}

/// Shown with [`P2P_RISK`] while relaying is on.
fn relay_risk(capacity: usize) -> String {
    format!(
        "While you watch directly, mvid may pass the stream on to up to {capacity} others in \
         this channel; they see your IP address too. You can turn this off in Settings."
    )
}

/// "4 direct viewer(s)", plus " · 9 via relays".
fn viewers_text(direct: usize, relayed: usize) -> String {
    if relayed > 0 {
        format!("{direct} direct viewer(s) · {relayed} via relays")
    } else {
        format!("{direct} direct viewer(s)")
    }
}

/// The risk, including the ICE servers that learn the address too.
fn p2p_risk_lines(vm: &ViewModel, p: &P2pPrompt) -> Vec<String> {
    let mut lines = vec![P2P_RISK.to_string()];
    let cap = vm.config.relay_capacity();
    if cap > 0 {
        lines.push(relay_risk(cap));
    }
    if !p.ice_hosts.is_empty() {
        lines.push(format!(
            "To find a way through, mvid also contacts {} (set in ice_servers / turn), \
             which sees your public IP address too.",
            p.ice_hosts.join(", ")
        ));
    }
    lines
}

/// Why no video bridge carries this, and how one avoids the risk.
fn p2p_bridge_note(vm: &ViewModel) -> &'static str {
    match &vm.bridge {
        Some(_) if vm.mode != "P2P" => {
            "This server's video bridge is in use, but not for this: the other person only \
             uses direct connections."
        }
        Some(b) if b.trusted.is_some() => {
            "This server's video bridge cannot be used right now, so video cannot go through \
             the server."
        }
        Some(_) => {
            "This server announced a video bridge you have not trusted, so it is not used. \
             Through a trusted bridge, video goes via the server instead."
        }
        None => {
            "This server has no video bridge. With one, video goes through the server \
             instead."
        }
    }
}

/// The prompt's reasons, one line each, naming the people involved.
fn p2p_prompt_lines(vm: &ViewModel, p: &P2pPrompt) -> Vec<String> {
    let mut lines = Vec::new();
    for (session, kind) in &p.watch {
        lines.push(format!(
            "To watch {}'s {}, mvid has to connect directly to their computer.",
            vm.user_name(*session),
            kind.as_str()
        ));
    }
    for (session, kind) in &p.viewers {
        lines.push(format!(
            "{} wants to watch your {}. They would connect directly to your computer.",
            vm.user_name(*session),
            kind.as_str()
        ));
    }
    if p.sharing && p.viewers.is_empty() {
        lines.push(
            "You are sharing without a video bridge: people who watch connect directly to \
             your computer."
                .into(),
        );
    }
    lines
}

/// Whether a changed consent prompt should call the user to the window
/// (it is often behind others while sharing, or after a link was clicked
/// in Mumble), and whether to bring it to the front. New watch requests
/// from others expire, so they ask urgently; the user's own watch (a click
/// in the roster or on a link) brings the window forward.
fn prompt_attention(
    prev: Option<&P2pPrompt>,
    cur: Option<&P2pPrompt>,
) -> Option<(egui::UserAttentionType, bool)> {
    let cur = cur?;
    let new_in = |now: &[(u32, StreamKind)], before: Option<&[(u32, StreamKind)]>| {
        now.iter().any(|x| !before.unwrap_or(&[]).contains(x))
    };
    let new_viewer = new_in(&cur.viewers, prev.map(|p| p.viewers.as_slice()));
    let new_watch = new_in(&cur.watch, prev.map(|p| p.watch.as_slice()));
    let new_sharing = cur.sharing && !prev.is_some_and(|p| p.sharing);
    if new_viewer || new_sharing {
        Some((egui::UserAttentionType::Critical, false))
    } else if new_watch {
        Some((egui::UserAttentionType::Informational, true))
    } else {
        None
    }
}

/// Whether the window can be seen: not minimized, hidden or fully covered
/// by other windows (unknown counts as visible).
fn window_visible(info: &egui::ViewportInfo) -> bool {
    info.visible() != Some(false)
}

impl MvidUi {
    /// [`eframe::App::logic`]: runs before every [`Self::draw`] and also
    /// while the window is hidden (when eframe skips `ui`).
    fn logic_pass(&mut self, ctx: &egui::Context) {
        // The controller stopped (e.g. Mumble exited): close the window.
        if self.shared.quit.load(std::sync::atomic::Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // Nobody sees the video: stop converting frames altogether (the
        // streams keep running, so they show at once when it comes back).
        if !ctx.input(|i| window_visible(i.viewport())) {
            self.frames.set_visible_tiles(HashMap::new());
        }
    }

    /// [`eframe::App::ui`]: draws the window (only while it is visible).
    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if self.shared.quit.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        watchdog::phase(watchdog::TEXTURES);
        let vm = self.shared.vm.lock().clone();
        let tiles = self.textures.sync(&ctx, &self.frames);
        watchdog::phase(watchdog::PANELS);

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui, &vm);
            ui.add_space(4.0);
        });
        if vm.update.available.is_none() || vm.update.installing() {
            self.update_confirm = None;
        }
        if show_update_banner(&vm.update) || self.update_confirm == Some(ConfirmAt::Banner) {
            egui::Panel::top("update").show(ui, |ui| {
                ui.add_space(4.0);
                self.update_banner(ui, &vm);
                ui.add_space(4.0);
            });
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(2.0);
            self.status_bar(ui, &vm);
            ui.add_space(2.0);
        });
        egui::Panel::left("roster")
            .resizable(true)
            .default_size(200.0)
            .show(ui, |ui| self.roster(ui, &vm));
        watchdog::phase(watchdog::TILES);
        egui::CentralPanel::default_margins().show(ui, |ui| self.tiles(ui, &vm, &tiles));
        self.sync_stats_wanted(&tiles);
        watchdog::phase(watchdog::DIALOGS);
        self.settings_window(&ctx, &vm);
        self.dialogs(&ctx, &vm);
        self.picker_window(&ctx);
        if let Some((attention, focus)) =
            prompt_attention(self.last_prompt.as_ref(), vm.p2p_prompt.as_ref())
        {
            if focus {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(attention));
        }
        if self.last_prompt != vm.p2p_prompt {
            self.last_prompt = vm.p2p_prompt.clone();
        }
        watchdog::frame_done();
    }
}

/// Holds UI frames to the refresh rate of the monitor the window is on
/// (Windows). egui repaints on every mouse event, and vsync normally keeps
/// that to one frame per refresh; but a window on a monitor wired to another
/// GPU than the one drawing it (a second monitor on the integrated GPU) is
/// presented through a cross-adapter copy that does not wait for vsync, so a
/// 1000–8000 Hz mouse drew thousands of frames a second. On a maximized
/// window that backed up the copies until the window froze for seconds.
mod pacer {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    struct State {
        /// When the previous frame started.
        last: Option<Instant>,
        /// One refresh of the window's monitor; zero when unknown (no cap).
        period: Duration,
        checked: Option<Instant>,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        last: None,
        period: Duration::ZERO,
        checked: None,
    });

    /// Re-reads the refresh rate this often (window moved to another
    /// monitor, display mode changed).
    const RECHECK: Duration = Duration::from_secs(1);
    /// Wait for a little less than a refresh, so frames vsync already paces
    /// (timing jitter included) never wait here.
    const SLACK: Duration = Duration::from_micros(1500);

    /// Called at the start of every frame: sleeps until a refresh period
    /// after the previous frame started.
    pub fn wait(frame: &eframe::Frame) {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if s.checked.is_none_or(|t| now - t >= RECHECK) {
            s.checked = Some(now);
            s.period = refresh_hz(frame)
                .map(|hz| Duration::from_secs_f64(1.0 / f64::from(hz)))
                .unwrap_or(Duration::ZERO);
        }
        if let Some(last) = s.last {
            let due = last + s.period.saturating_sub(SLACK);
            if due > now {
                std::thread::sleep(due - now);
            }
        }
        s.last = Some(Instant::now());
    }

    #[cfg(windows)]
    fn refresh_hz(frame: &eframe::Frame) -> Option<u32> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Gdi::{
            DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
            MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
        };
        use windows::core::PCWSTR;

        let RawWindowHandle::Win32(h) = frame.window_handle().ok()?.as_raw() else {
            return None;
        };
        let hwnd = HWND(h.hwnd.get() as *mut _);
        // SAFETY: documented monitor queries on our own live window, with
        // correctly sized structures whose size fields are filled in.
        unsafe {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if !GetMonitorInfoW(monitor, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
                return None;
            }
            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !EnumDisplaySettingsW(
                PCWSTR(mi.szDevice.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut mode,
            )
            .as_bool()
            {
                return None;
            }
            // 0 and 1 mean "hardware default".
            (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
        }
    }

    /// Elsewhere vsync paces the window; no extra cap.
    #[cfg(not(windows))]
    fn refresh_hz(_frame: &eframe::Frame) -> Option<u32> {
        None
    }
}

/// Finds out where the window hangs when it stops responding: the UI marks
/// what it is doing; a thread logs a warning once it is stuck for
/// [`STALL`](watchdog::STALL), naming the step, or, when the UI code finished
/// but no frame follows while video keeps arriving, rendering/presenting.
mod watchdog {
    use std::sync::Arc;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use crate::media::FrameStore;

    /// Between frames: egui painting/presenting, or waiting for events.
    pub const IDLE: u8 = 0;
    pub const TEXTURES: u8 = 1;
    pub const PANELS: u8 = 2;
    pub const TILES: u8 = 3;
    pub const DIALOGS: u8 = 4;

    pub const STALL: Duration = Duration::from_secs(5);

    static PHASE: AtomicU8 = AtomicU8::new(IDLE);
    static LAST_DONE_MS: AtomicU64 = AtomicU64::new(0);
    /// Start of the current frame's UI work, and totals for the slow-frame
    /// report (µs).
    static FRAME_START_US: AtomicU64 = AtomicU64::new(0);
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    static BUSY_US: AtomicU64 = AtomicU64::new(0);
    static MAX_US: AtomicU64 = AtomicU64::new(0);
    /// How often to check for slow UI frames.
    const REPORT_EVERY: Duration = Duration::from_secs(10);
    static START: OnceLock<Instant> = OnceLock::new();

    fn now_ms() -> u64 {
        START.get_or_init(Instant::now).elapsed().as_millis() as u64
    }

    fn name(p: u8) -> &'static str {
        match p {
            TEXTURES => "updating video textures",
            PANELS => "drawing the top/side panels",
            TILES => "drawing the video tiles",
            DIALOGS => "drawing settings or dialogs",
            _ => "rendering/presenting the frame (egui/wgpu/GPU driver)",
        }
    }

    fn now_us() -> u64 {
        START.get_or_init(Instant::now).elapsed().as_micros() as u64
    }

    pub fn phase(p: u8) {
        if p == TEXTURES {
            FRAME_START_US.store(now_us(), Ordering::Relaxed);
        }
        PHASE.store(p, Ordering::Relaxed);
    }

    pub fn frame_done() {
        PHASE.store(IDLE, Ordering::Relaxed);
        LAST_DONE_MS.store(now_ms(), Ordering::Relaxed);
        let start = FRAME_START_US.load(Ordering::Relaxed);
        if start > 0 {
            let us = now_us().saturating_sub(start);
            FRAMES.fetch_add(1, Ordering::Relaxed);
            BUSY_US.fetch_add(us, Ordering::Relaxed);
            MAX_US.fetch_max(us, Ordering::Relaxed);
        }
    }

    /// Every [`REPORT_EVERY`]: log the window's frame rate and the time our
    /// UI code took per frame when it is slow (a window that gets laggy over
    /// time shows here first).
    fn report(since: &mut Instant) {
        if since.elapsed() < REPORT_EVERY {
            return;
        }
        let secs = since.elapsed().as_secs_f64();
        *since = Instant::now();
        let frames = FRAMES.swap(0, Ordering::Relaxed);
        let busy = BUSY_US.swap(0, Ordering::Relaxed);
        let max = MAX_US.swap(0, Ordering::Relaxed);
        if frames == 0 {
            return;
        }
        let avg_ms = busy as f64 / frames as f64 / 1000.0;
        let max_ms = max as f64 / 1000.0;
        if avg_ms >= 8.0 || max_ms >= 50.0 {
            tracing::warn!(
                fps = format!("{:.0}", frames as f64 / secs),
                avg_ui_ms = format!("{avg_ms:.1}"),
                max_ui_ms = format!("{max_ms:.1}"),
                "window frames are slow"
            );
        }
    }

    pub fn spawn(frames: Arc<FrameStore>) {
        frame_done();
        let _ = std::thread::Builder::new()
            .name("mvid-ui-watchdog".into())
            .spawn(move || {
                let mut warned: Option<u64> = None;
                let mut last_seq = frames.seq();
                let mut since = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    report(&mut since);
                    let done = LAST_DONE_MS.load(Ordering::Relaxed);
                    let stalled = Duration::from_millis(now_ms().saturating_sub(done));
                    let seq = frames.seq();
                    let video_moving = seq != last_seq;
                    last_seq = seq;
                    if let Some(at) = warned {
                        if done != at {
                            tracing::warn!("window responsive again");
                            warned = None;
                        }
                        continue;
                    }
                    if stalled < STALL {
                        continue;
                    }
                    let p = PHASE.load(Ordering::Relaxed);
                    // Idle without new video is just a quiet window.
                    if p != IDLE || video_moving {
                        tracing::warn!(
                            secs = stalled.as_secs(),
                            stuck_in = name(p),
                            "window not responding"
                        );
                        warned = Some(done);
                    }
                }
            });
    }
}

impl eframe::App for MvidUi {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        pacer::wait(frame);
        self.logic_pass(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::BridgeView;
    use mvid_proto::ipc::PeerInfo;

    #[test]
    fn tile_size_ignores_layout_wobble() {
        let first = stable_tile_px([0, 0], [1701, 703]);
        assert_eq!(first, [1712, 704]);
        // A few pixels of layout change keep the size (no rescale, no new
        // textures).
        for now in [[1690, 700], [1720, 710], [1701, 703], [1650, 690]] {
            assert_eq!(stable_tile_px(first, now), first, "{now:?}");
        }
        // A real resize (window, layout, fullscreen) takes the new size.
        assert_eq!(stable_tile_px(first, [3401, 1403]), [3408, 1408]);
        assert_eq!(stable_tile_px(first, [1501, 703]), [1504, 704]);
    }

    /// The network fields become one command: blank lines dropped, no
    /// TURN entry without URLs.
    #[test]
    fn update_banner_and_status() {
        use crate::update::AvailableUpdate;
        let mut u = UpdateView {
            enabled_in_run: true,
            current: "0.2.0".into(),
            ..Default::default()
        };
        assert!(!show_update_banner(&u));
        assert_eq!(update_status_text(&u), "You have mvid 0.2.0.");
        u.status = UpdateStatus::UpToDate;
        assert_eq!(update_status_text(&u), "mvid is up to date (0.2.0).");
        u.status = UpdateStatus::Available;
        u.available = Some(AvailableUpdate {
            version: "0.3.0".into(),
            notes_url: "https://github.com/GameOneDev/mvid/releases/tag/v0.3.0".into(),
            action: UpdateAction::Install,
        });
        assert!(show_update_banner(&u));
        assert!(update_status_text(&u).contains("mvid 0.3.0 is available"));
        u.dismissed = true;
        assert!(!show_update_banner(&u));
        u.status = UpdateStatus::Downloading {
            done: 12_300_000,
            total: 41_000_000,
        };
        assert!(
            show_update_banner(&u),
            "installing shows even when dismissed"
        );
        assert_eq!(update_status_text(&u), "Downloading 12.3 of 41.0 MB…");
        u.status = UpdateStatus::ReadyToRestart;
        assert!(show_update_banner(&u), "waiting for a restart shows too");
        assert_eq!(
            update_status_text(&u),
            "mvid 0.3.0 is installed; restart mvid to use it."
        );
        u.status = UpdateStatus::Failed("nope".into());
        assert_eq!(update_status_text(&u), "⚠ nope");
        u.enabled_in_run = false;
        u.status = UpdateStatus::Idle;
        assert!(update_status_text(&u).contains("off in this run"));

        let mut vm = ViewModel::default();
        assert!(!vm_streaming(&vm));
        vm.sharing_camera = true;
        assert!(vm_streaming(&vm));
    }

    #[test]
    fn stats_switch_keeps_an_unsent_draft() {
        let saved = VideoSettings::default();
        let mut draft = saved.clone();
        draft.set_quality(StreamKind::Camera, crate::settings::Quality::Best);
        let v = with_stats_all(Some(&draft), &saved, true);
        assert!(v.show_stats_all);
        assert_eq!(v.camera.quality, crate::settings::Quality::Best);
        let v = with_stats_all(None, &saved, true);
        assert_eq!(v.camera.quality, crate::settings::Quality::Auto);
        assert!(v.show_stats_all);
    }

    #[test]
    fn overlay_text_says_why_there_are_no_stats() {
        assert_eq!(stats_text(None, None, 10), "collecting stats…");
        assert_eq!(
            stats_text(Some(&[]), Some("not sent to anyone yet"), 10),
            "not sent to anyone yet"
        );
        let s = crate::stats::VideoStats {
            label: "SFU".into(),
            ..Default::default()
        };
        assert!(stats_text(Some(&[s]), Some("x"), 10).starts_with("SFU · receiving"));
    }

    #[test]
    fn network_draft_command() {
        let d = NetworkDraft {
            ice: " stun:a:3478 \n\nstun:b:3478\n".into(),
            turn_urls: "\n".into(),
            turn_user: "u".into(),
            turn_credential: "p".into(),
        };
        assert_eq!(
            d.command(),
            UiCommand::SetNetwork {
                ice_servers: vec!["stun:a:3478".into(), "stun:b:3478".into()],
                turn: None,
            }
        );
        let d = NetworkDraft {
            turn_urls: "turn:t:3478".into(),
            ..d
        };
        let UiCommand::SetNetwork { turn: Some(t), .. } = d.command() else {
            panic!("turn expected");
        };
        assert_eq!(
            (t.urls, t.username, t.credential),
            (vec!["turn:t:3478".to_string()], "u".into(), "p".into())
        );
        // Round trip from the saved config.
        let mut vm = ViewModel::default();
        vm.config.ice_servers = vec!["stun:x:1".into()];
        assert_eq!(
            NetworkDraft::from_vm(&vm).command(),
            UiCommand::SetNetwork {
                ice_servers: vec!["stun:x:1".into()],
                turn: None,
            }
        );
    }

    #[test]
    fn relay_question_only_for_a_connected_direct_watch() {
        let mut vm = ViewModel::default();
        assert!(!should_ask_relay(&vm), "nothing watched");
        let key = (6, StreamKind::Screen);
        vm.watches.insert(key, WatchState::Connected);
        assert!(should_ask_relay(&vm));
        vm.sfu_watching.insert(key);
        assert!(
            !should_ask_relay(&vm),
            "through the bridge: nothing to relay"
        );
        vm.sfu_watching.clear();
        vm.config.p2p_relay_asked = true;
        assert!(!should_ask_relay(&vm), "asked once only");
    }

    #[test]
    fn prompt_names_who_is_involved() {
        let vm = ViewModel {
            users: vec![PeerInfo {
                session: 6,
                name: "alice".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let p = P2pPrompt {
            watch: vec![(6, StreamKind::Screen)],
            viewers: vec![(7, StreamKind::Camera)],
            sharing: true,
            ice_hosts: Vec::new(),
        };
        let lines = p2p_prompt_lines(&vm, &p);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("alice's screen"));
        assert!(lines[1].starts_with("#7 wants to watch your camera"));
        let only_sharing = P2pPrompt {
            sharing: true,
            ..Default::default()
        };
        assert!(p2p_prompt_lines(&vm, &only_sharing)[0].contains("sharing"));
        assert!(P2P_RISK.contains("IP address"));
    }

    /// The prompt names the STUN/TURN servers that see the address, and
    /// does not claim there is no bridge when there is one.
    #[test]
    fn risk_text_names_ice_servers_and_bridge_state() {
        let mut vm = ViewModel {
            mode: "P2P",
            ..Default::default()
        };
        vm.config.p2p_relay = false;
        let mut p = P2pPrompt {
            sharing: true,
            ..Default::default()
        };
        assert_eq!(p2p_risk_lines(&vm, &p).len(), 1);
        p.ice_hosts = vec!["stun.l.google.com".into()];
        let lines = p2p_risk_lines(&vm, &p);
        assert!(lines[1].contains("stun.l.google.com"), "{lines:?}");
        assert!(lines[1].contains("public IP address"));
        // While relaying is on, the prompt says the stream may be passed on.
        vm.config.p2p_relay = true;
        vm.config.p2p_relay_capacity = 3;
        let lines = p2p_risk_lines(&vm, &p);
        assert!(lines[1].contains("up to 3 others"), "{lines:?}");
        assert!(lines[1].contains("IP address"));
        vm.config.p2p_relay_capacity = 0;
        assert_eq!(p2p_risk_lines(&vm, &p).len(), 2);

        assert!(p2p_bridge_note(&vm).contains("no video bridge"));
        let bridge = |trusted| BridgeView {
            hash: "ab".repeat(20),
            url: "wss://x".into(),
            trusted,
        };
        vm.bridge = Some(bridge(None));
        assert!(p2p_bridge_note(&vm).contains("not trusted"));
        vm.bridge = Some(bridge(Some("pinned")));
        assert!(p2p_bridge_note(&vm).contains("cannot be used right now"));
        vm.mode = "SFU";
        let note = p2p_bridge_note(&vm);
        assert!(note.contains("is in use"), "{note}");
        assert!(!note.contains("no video bridge"));
    }

    #[test]
    fn relayed_tiles_name_the_relay() {
        let peer = |session, name: &str| PeerInfo {
            session,
            name: name.into(),
            ..Default::default()
        };
        let mut vm = ViewModel {
            users: vec![peer(1, "alice"), peer(2, "bob")],
            ..Default::default()
        };
        let tile = TileKey::remote(1, StreamKind::Screen);
        vm.watches
            .insert((1, StreamKind::Screen), WatchState::Connected);
        assert_eq!(MvidUi::tile_label(&vm, tile), "alice · screen");
        vm.watch_via.insert((1, StreamKind::Screen), 2);
        assert_eq!(MvidUi::tile_label(&vm, tile), "alice · screen · via bob");
        vm.watches
            .insert((1, StreamKind::Screen), WatchState::Rerouting);
        assert_eq!(MvidUi::tile_label(&vm, tile), "alice · screen · rerouting…");
        assert_eq!(viewers_text(4, 0), "4 direct viewer(s)");
        assert_eq!(viewers_text(4, 9), "4 direct viewer(s) · 9 via relays");
    }

    #[test]
    fn prompt_calls_for_attention_on_new_reasons() {
        use egui::UserAttentionType::{Critical, Informational};
        let viewer = P2pPrompt {
            viewers: vec![(7, StreamKind::Screen)],
            ..Default::default()
        };
        let watch = P2pPrompt {
            watch: vec![(6, StreamKind::Screen)],
            ..Default::default()
        };
        let sharing = P2pPrompt {
            sharing: true,
            ..Default::default()
        };
        assert_eq!(prompt_attention(None, None), None);
        assert_eq!(
            prompt_attention(None, Some(&viewer)),
            Some((Critical, false))
        );
        assert_eq!(
            prompt_attention(None, Some(&sharing)),
            Some((Critical, false))
        );
        assert_eq!(
            prompt_attention(None, Some(&watch)),
            Some((Informational, true))
        );
        // Unchanged or shrinking: once only.
        assert_eq!(prompt_attention(Some(&viewer), Some(&viewer)), None);
        assert_eq!(prompt_attention(Some(&sharing), Some(&sharing)), None);
        let both = P2pPrompt {
            viewers: vec![(7, StreamKind::Screen), (8, StreamKind::Screen)],
            sharing: true,
            ..Default::default()
        };
        assert_eq!(prompt_attention(Some(&both), Some(&viewer)), None);
        // Another viewer joins the open prompt: ask again.
        assert_eq!(
            prompt_attention(Some(&sharing), Some(&both)),
            Some((Critical, false))
        );
    }

    /// Textures are only touched when a tile has a newer frame, and get the
    /// frame's own pixels (no copy).
    #[test]
    fn textures_upload_only_new_frames_without_copying() {
        use crate::media::FrameSink;
        use livekit::webrtc::prelude::I420Buffer;

        let ctx = egui::Context::default();
        let store = FrameStore::new(1_000_000, 1920);
        let tile = TileKey::remote(4, StreamKind::Screen);
        let mut tex = TileTextures::default();
        let take = || ctx.tex_manager().write().take_delta();
        assert!(tex.sync(&ctx, &store).is_empty());
        let _ = take();

        let buf = I420Buffer::new(32, 16);
        store.on_frame(tile, &buf);
        assert_eq!(tex.sync(&ctx, &store), vec![tile]);
        let frame = store.get(tile).unwrap();
        let delta = take();
        assert_eq!(delta.set.len(), 1, "first frame uploaded");
        let egui::ImageData::Color(img) = &delta.set[0].1.image;
        assert!(Arc::ptr_eq(img, &frame.image), "pixels shared, not copied");
        assert_eq!(tex.get(&tile).unwrap().2, [32, 16]);
        drop(delta);

        // No new frame: nothing to upload.
        tex.sync(&ctx, &store);
        assert!(take().set.is_empty(), "no upload without a new frame");

        std::thread::sleep(std::time::Duration::from_millis(2));
        store.on_frame(tile, &buf);
        tex.sync(&ctx, &store);
        assert_eq!(take().set.len(), 1, "new frame uploaded");

        // The tile ends: its texture goes away.
        store.on_end(tile);
        assert!(tex.sync(&ctx, &store).is_empty());
        assert!(tex.get(&tile).is_none());
        assert_eq!(take().free.len(), 1);
    }

    /// A tile that ends and starts again while the window is hidden (no
    /// `sync` in between, so its old texture and seq survive) still gets
    /// the new stream's frames uploaded, not the old stream's last picture.
    #[test]
    fn restarted_tile_uploads_new_frames_after_hidden_sync_gap() {
        use crate::media::FrameSink;
        use livekit::webrtc::prelude::I420Buffer;

        let ctx = egui::Context::default();
        let store = FrameStore::new(1_000_000, 1920);
        let tile = TileKey::remote(4, StreamKind::Screen);
        let other = TileKey::remote(5, StreamKind::Camera);
        let mut tex = TileTextures::default();
        let take = || ctx.tex_manager().write().take_delta();
        let buf = I420Buffer::new(32, 16);
        // A long-running stream (seq far ahead), also bumping the shared
        // counter through another tile.
        for _ in 0..5 {
            store.on_frame(tile, &buf);
            store.on_frame(other, &buf);
        }
        tex.sync(&ctx, &store);
        let old_seq = tex.get(&tile).unwrap().1;
        let _ = take();

        // Hidden: the stream ends and restarts, no sync in between.
        store.on_end(tile);
        store.on_frame(tile, &buf);
        let new = store.get(tile).unwrap();
        assert!(
            new.seq > old_seq,
            "seq never reused: {} > {old_seq}",
            new.seq
        );

        tex.sync(&ctx, &store);
        let delta = take();
        assert_eq!(delta.set.len(), 1, "new stream's frame uploaded");
        let egui::ImageData::Color(img) = &delta.set[0].1.image;
        assert!(Arc::ptr_eq(img, &new.image));
        assert_eq!(tex.get(&tile).unwrap().1, new.seq);
    }

    fn test_ui() -> (MvidUi, Arc<FrameStore>) {
        let frames = Arc::new(FrameStore::new(1_000_000, 1920));
        let shared = Arc::new(Shared {
            vm: parking_lot::Mutex::new(ViewModel::default()),
            frames: frames.clone(),
            frame_store: Some(frames.clone()),
            stats: parking_lot::Mutex::new(HashMap::new()),
            stats_idle: parking_lot::Mutex::new(HashMap::new()),
            quit: std::sync::atomic::AtomicBool::new(false),
            keep_awake: tokio::sync::watch::Sender::new(true),
            audio: crate::media::audio_playback::AudioPlayback::new(),
            screen_audio_meter: parking_lot::Mutex::new(None),
            post_exit: parking_lot::Mutex::new(None),
        });
        let (cmd, _rx) = mpsc::unbounded_channel();
        let ui = MvidUi {
            shared,
            frames: frames.clone(),
            cmd,
            textures: TileTextures::default(),
            enlarged: None,
            tile_px: [0, 0],
            picker: None,
            last_prompt: None,
            settings_open: false,
            video_draft: None,
            max_viewers_draft: None,
            relay_draft: None,
            video_sent: None,
            network_draft: None,
            cameras_requested: false,
            stats_tiles: HashSet::new(),
            stats_sent: Vec::new(),
            update_confirm: None,
        };
        (ui, frames)
    }

    /// One eframe pass: `logic` always, `ui` only when the window is
    /// visible (as eframe does).
    fn pass(app: &mut MvidUi, ctx: &egui::Context, minimized: bool) {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1100.0, 700.0),
            )),
            ..Default::default()
        };
        raw.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                minimized: Some(minimized),
                ..Default::default()
            },
        );
        let _ = ctx.run_ui(raw, |ui| {
            app.logic_pass(ui.ctx());
            if !minimized {
                app.draw(ui);
            }
        });
    }

    /// Minimizing stops conversion (frames only counted); restoring starts
    /// it again on the next pass, and the restarted stream shows.
    #[test]
    fn hiding_the_window_stops_conversion_and_showing_resumes_it() {
        use crate::media::FrameSink;
        use livekit::webrtc::prelude::I420Buffer;

        let ctx = egui::Context::default();
        let (mut app, frames) = test_ui();
        let tile = TileKey::remote(7, StreamKind::Screen);
        let buf = I420Buffer::new(64, 32);
        frames.on_frame(tile, &buf);
        pass(&mut app, &ctx, false);
        frames.on_frame(tile, &buf);
        let shown = frames.get(tile).unwrap();
        assert!(shown.seq > 0, "visible tile converted");

        // Minimized: logic runs, ui does not; nothing is converted.
        pass(&mut app, &ctx, true);
        frames.on_frame(tile, &buf);
        let f = frames.get(tile).unwrap();
        assert_eq!(f.seq, shown.seq, "hidden: not converted");
        assert_eq!(f.received, shown.received + 1, "but counted");
        assert_eq!((f.source_width, f.source_height), (64, 32));

        // The stream restarts while hidden.
        frames.on_end(tile);
        frames.on_frame(tile, &buf);
        assert_eq!(frames.get(tile).unwrap().seq, 0, "hidden: not converted");

        // Restored: the next ui pass asks for the tile again.
        pass(&mut app, &ctx, false);
        frames.on_frame(tile, &buf);
        let f = frames.get(tile).unwrap();
        assert!(f.seq > shown.seq, "converted again after restore");
        pass(&mut app, &ctx, false);
        assert_eq!(app.textures.get(&tile).unwrap().1, f.seq, "uploaded");
    }

    /// Minimized or covered windows count as hidden; unknown as visible.
    #[test]
    fn hidden_window_detection() {
        let info = |minimized, occluded| egui::ViewportInfo {
            minimized,
            occluded,
            ..Default::default()
        };
        assert!(window_visible(&info(None, None)));
        assert!(window_visible(&info(Some(false), None)));
        assert!(window_visible(&info(Some(false), Some(false))));
        assert!(!window_visible(&info(Some(true), None)));
        assert!(!window_visible(&info(Some(false), Some(true))));
    }
}
