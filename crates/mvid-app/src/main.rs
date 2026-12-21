//! mvid-app entry point.

// Windows release builds are GUI programs: no console window opens when the
// app is started from the Start menu, a shortcut or a mvid:// link (the
// Mumble plugin already starts it without one). Started from a terminal,
// it attaches to that terminal for its log ([`attach_parent_console`]).
// Debug builds (tests, development) stay console programs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::process::ExitCode;
use std::time::Duration;

use mvid_app::args::{AppArgs, USAGE};
use mvid_app::config::Config;
use mvid_app::core::{self, CoreOptions, UiCommand};
use mvid_app::single_instance::{self, Instance};
use mvid_proto::launch::LaunchTarget;
use tokio::sync::mpsc;

/// Windows GUI build started from a terminal: write the log (and `--help`,
/// `--version`) to that terminal. Output that already goes somewhere (a pipe
/// or file the parent set up, as in tests and the plugin) is left alone.
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    // SAFETY: plain queries; attaching fails harmlessly without a parent
    // console (started from Explorer, a shortcut or the plugin).
    unsafe {
        let has_output =
            GetStdHandle(STD_OUTPUT_HANDLE).is_ok_and(|h| !h.is_invalid() && !h.0.is_null());
        if !has_output {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn main() -> ExitCode {
    #[cfg(all(windows, not(debug_assertions)))]
    attach_parent_console();
    let argv: Vec<String> = std::env::args().collect();
    let args = AppArgs::parse(argv.clone());
    if args.help {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if args.version {
        println!("mvid-app {}", mvid_app::APP_VERSION);
        return ExitCode::SUCCESS;
    }

    {
        use tracing_subscriber::prelude::*;
        use tracing_subscriber::{EnvFilter, reload};
        // RUST_LOG wins; otherwise the default, switched live to the log
        // level chosen in the settings (mvid_app::logging).
        let filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(mvid_app::config::log_filter("")));
        let (filter, handle) = reload::Layer::new(filter);
        tracing_subscriber::registry()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .init();
        mvid_app::logging::set_reloader(move |f| {
            let filter = EnvFilter::try_new(f).map_err(|e| e.to_string())?;
            handle.reload(filter).map_err(|e| e.to_string())
        });
    }

    let launch = LaunchTarget::parse_args(argv.iter().skip(1).cloned());

    let config_path = match args
        .config
        .clone()
        .map(Ok)
        .unwrap_or_else(Config::default_path)
    {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!(error = %e, "no config location; using defaults");
            None
        }
    };
    let (config, config_path) = match &config_path {
        Some(p) => match Config::load_or_create(p) {
            Ok(c) => (c, config_path.clone()),
            Err(e) => {
                // Keep the user's file untouched: run with defaults, never save.
                tracing::error!(error = %e, "config unusable; using defaults (not saved)");
                (Config::default(), None)
            }
        },
        None => (Config::default(), None),
    };

    // "Start with Mumble" is on: record where this copy is, so the plugin
    // starts it even when it is not installed in a standard place. Only
    // for the real window app with its usual settings (not test runs).
    if !args.headless
        && args.config.is_none()
        && config_path.is_some()
        && let Some(p) = mvid_app::autostart::default_path()
        && mvid_app::autostart::is_enabled(&p)
        && let Err(e) =
            mvid_app::autostart::set(&p, true, mvid_app::autostart::app_location().as_deref())
    {
        tracing::info!(error = %e, "autostart marker not refreshed");
    }

    if !config.log_level.is_empty()
        && let Err(e) = mvid_app::logging::apply_level(&config.log_level)
    {
        tracing::info!(error = %e, "log level setting not applied");
    }

    // The app's async work is light (signalling, IPC, stats); video decoding
    // runs on libwebrtc's own threads. One worker per core (10+ on recent
    // Macs) mostly wakes idle workers to steal tiny tasks, which shows up as
    // thousands of wakeups a second and needless CPU/heat while watching.
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("mvid-rt")
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("mvid-app: cannot start runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Launch targets that arrive while running: from a second instance
    // (single-instance socket) and, on macOS, from URL Apple Events.
    let (fwd_tx, fwd_rx) = mpsc::unbounded_channel::<LaunchTarget>();
    if let (Some(t), false) = (&launch, args.no_single_instance) {
        match rt.block_on(single_instance::acquire(t)) {
            Ok(Instance::Forwarded) => return ExitCode::SUCCESS,
            Ok(Instance::Primary(mut rx)) => {
                let tx = fwd_tx.clone();
                rt.spawn(async move {
                    while let Some(t) = rx.recv().await {
                        if tx.send(t).is_err() {
                            return;
                        }
                    }
                });
            }
            Err(e) => tracing::warn!(error = %e, "single-instance socket unavailable"),
        }
    }
    #[cfg(target_os = "macos")]
    if !args.headless
        && let Some(mtm) = objc2::MainThreadMarker::new()
    {
        let (url_tx, mut url_rx) = mpsc::unbounded_channel::<String>();
        mvid_app::macos_url::install(mtm, url_tx);
        let tx = fwd_tx.clone();
        let user = single_instance::socket_user();
        rt.spawn(async move {
            while let Some(url) = url_rx.recv().await {
                if let Some(t) = single_instance::accept_url(&url, &user)
                    && tx.send(t).is_err()
                {
                    return;
                }
            }
        });
    }
    drop(fwd_tx);

    // Started by hand (no launch target): find the plugin through its
    // discovery file.
    let discovery_dir = if launch.is_none() {
        mvid_app::discovery::default_dir()
    } else {
        None
    };

    // Update checks (window app only: headless runs and tests never contact
    // GitHub). The installation is looked at once, here.
    #[cfg(feature = "updater")]
    let updates = (!args.headless).then(update_options);
    #[cfg(not(feature = "updater"))]
    let updates = None;

    let enter = rt.enter();
    let handle = core::spawn(CoreOptions {
        launch,
        discovery_dir,
        forwarded: Some(fwd_rx),
        config,
        config_path,
        test_pattern: args.test_pattern,
        test_tone: args.test_tone,
        share_on_start: args.test_pattern || args.share_screen,
        log_stats: args.headless,
        headless: args.headless,
        updates,
    });

    if args.headless {
        // No window: nothing ever looks at the pixels, so frames are only
        // counted (for the logs), never converted.
        if let Some(store) = &handle.shared.frame_store {
            store.set_visible_tiles(std::collections::HashMap::new());
        }
        let cmd = handle.cmd.clone();
        rt.spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = cmd.send(UiCommand::Quit);
            }
        });
        let res = rt.block_on(handle.task);
        drop(enter);
        finish(rt);
        if let Err(e) = res {
            tracing::error!(error = %e, "controller task failed");
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("mvid")
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([480.0, 320.0]),
        wgpu_options: wgpu_options(),
        ..Default::default()
    };
    let shared = handle.shared.clone();
    let after_exit = handle.shared.clone();
    let cmd = handle.cmd.clone();
    // No display sleep / idle lock while somebody's video is on screen
    // (window only; headless returned above). Dropped (released) on quit.
    // `core::spawn` always renders into its frame store.
    let store = shared.frame_store.clone().expect("default frame store");
    let keep_awake =
        mvid_app::keep_awake::spawn(store.remote_shown(), shared.keep_awake.subscribe());
    let res = eframe::run_native(
        "mvid",
        options,
        Box::new(move |cc| Ok(Box::new(mvid_app::ui::MvidUi::new(cc, shared, cmd)))),
    );
    drop(keep_awake);
    let _ = handle.cmd.send(UiCommand::Quit);
    if rt
        .block_on(tokio::time::timeout(Duration::from_secs(3), handle.task))
        .is_err()
    {
        tracing::warn!("controller did not stop in time");
    }
    drop(enter);
    finish(rt);
    // An update was installed: relaunch (or start the installer) now that
    // the window, the plugin connection and the runtime are gone.
    if let Some(p) = after_exit.post_exit.lock().take() {
        mvid_app::update::run_post_exit(p);
    }
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "window failed");
            eprintln!("mvid-app: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "updater")]
/// The production updater for this installation (removes leftovers of
/// earlier updates). Debug builds: `MVID_UPDATE_API=<url>` replaces the GitHub
/// API URL (and allows `http://127.0.0.1`) for tests against a local server.
fn update_options() -> mvid_app::update::UpdateOptions {
    use mvid_app::update::{UpdateOptions, install};
    let kind = install::detect();
    tracing::info!(install = ?kind, "update install kind");
    install::cleanup_stale(&kind, &std::env::temp_dir());
    #[allow(unused_mut)]
    let mut opts = UpdateOptions::production(kind);
    #[cfg(debug_assertions)]
    if let Some(api) = std::env::var("MVID_UPDATE_API")
        .ok()
        .filter(|s| !s.is_empty())
    {
        tracing::warn!(api = %api, "MVID_UPDATE_API: update checks go to a test server");
        opts.api_latest = api.clone();
        opts.api_list = api;
        opts.allow_loopback_http = true;
        if let Ok(base) = std::env::var("MVID_UPDATE_DOWNLOAD_BASE") {
            opts.download_base = base;
        }
    }
    opts
}

/// Shut the runtime down without waiting for blocking tasks indefinitely:
/// joining a capture thread can block (camera read, permission prompt), and
/// dropping the runtime would wait for it.
fn finish(rt: tokio::runtime::Runtime) {
    rt.shutdown_timeout(Duration::from_secs(2));
}

/// Window renderer setup. Two queued frames instead of eframe's low-latency
/// one: with only one, a frame whose GPU work runs late (video uploads and
/// YUV conversion, large in a fullscreen window) misses vsync and the window
/// drops to half rate in bursts.
fn wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{SurfaceConfig, WgpuSetup};
    let mut options = eframe::NativeOptions::default()
        .wgpu_options
        .with_surface_config(SurfaceConfig::HIGH_THROUGHPUT);
    if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_setup {
        setup.native_adapter_selector = Some(std::sync::Arc::new(pick_adapter));
    }
    options
}

/// The window's GPU: the most capable kind (discrete, then integrated, ...),
/// and on that DirectX 12 before Vulkan. wgpu alone takes Vulkan first, and
/// on Windows a Vulkan window shown on a monitor wired to another GPU (the
/// integrated one) stuttered and froze when maximized; DXGI handles that
/// case. `WGPU_BACKEND=vulkan` (or `dx12`, `gl`) still restricts the choice.
fn pick_adapter(
    adapters: &[eframe::egui_wgpu::wgpu::Adapter],
    surface: Option<&eframe::egui_wgpu::wgpu::Surface<'_>>,
) -> Result<eframe::egui_wgpu::wgpu::Adapter, String> {
    use eframe::egui_wgpu::wgpu::{Backend, DeviceType};
    let rank = |a: &&eframe::egui_wgpu::wgpu::Adapter| {
        let info = a.get_info();
        let kind = match info.device_type {
            DeviceType::DiscreteGpu => 0,
            DeviceType::IntegratedGpu => 1,
            DeviceType::Other => 2,
            DeviceType::VirtualGpu => 3,
            DeviceType::Cpu => 4,
        };
        let backend = match info.backend {
            Backend::Dx12 | Backend::Metal => 0,
            Backend::Vulkan => 1,
            _ => 2,
        };
        (kind, backend)
    };
    adapters
        .iter()
        .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
        .min_by_key(rank)
        .cloned()
        .ok_or_else(|| format!("no GPU can draw this window ({} found)", adapters.len()))
}
