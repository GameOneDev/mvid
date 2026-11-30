//! `mvid-bridge` command-line entry point.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, Subcommand};
use mvid_bridge::config::{Config, default_key_path};
use mvid_bridge::runner::{CERT_COMMON_NAME, load_or_create_identity};
use mvid_mumble::Identity;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// mvid SFU bridge: hands out LiveKit tokens to mvid clients on a Mumble server
/// and keeps LiveKit rooms in sync with Mumble channels.
#[derive(Debug, Parser)]
#[command(name = "mvid-bridge", version, about)]
struct Cli {
    /// Path of the TOML configuration file.
    #[arg(
        short,
        long,
        env = "MVID_BRIDGE_CONFIG",
        default_value = "mvid-bridge.toml",
        global = true
    )]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the bridge (default).
    Run,
    /// Create the bridge's client certificate if missing, and print its SHA-1
    /// and the root channel description tag.
    GenCert {
        /// Certificate path (overrides the config file; the config file is not
        /// needed when given).
        #[arg(long)]
        cert: Option<PathBuf>,
        /// Key path (default: derived from the certificate path).
        #[arg(long)]
        key: Option<PathBuf>,
    },
    /// Validate the configuration and print a summary (secrets redacted).
    CheckConfig,
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(true)
        .init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging();
    let result = match cli.command.unwrap_or(Command::Run) {
        Command::Run => cmd_run(&cli.config),
        Command::GenCert { cert, key } => cmd_gen_cert(&cli.config, cert, key),
        Command::CheckConfig => cmd_check_config(&cli.config),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_run(path: &Path) -> anyhow::Result<()> {
    let cfg = Config::load(path)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("mvid-bridge")
        .build()
        .context("starting tokio runtime")?;
    rt.block_on(async move {
        let shutdown = CancellationToken::new();
        tokio::spawn(wait_for_signals(shutdown.clone()));
        mvid_bridge::run(cfg, shutdown).await
    })
}

/// Cancels `shutdown` on the first SIGINT/SIGTERM; exits immediately on the
/// second.
async fn wait_for_signals(shutdown: CancellationToken) {
    for n in 0.. {
        if let Err(e) = next_signal().await {
            warn!(error = %e, "cannot listen for shutdown signals");
            return;
        }
        if n == 0 {
            info!("shutdown signal received; stopping (send again to force)");
            shutdown.cancel();
        } else {
            warn!("second shutdown signal; exiting immediately");
            std::process::exit(130);
        }
    }
}

#[cfg(unix)]
async fn next_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        r = tokio::signal::ctrl_c() => r,
        _ = term.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn next_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

fn cmd_gen_cert(path: &Path, cert: Option<PathBuf>, key: Option<PathBuf>) -> anyhow::Result<()> {
    let identity = match cert {
        Some(cert) => {
            let key = key.unwrap_or_else(|| default_key_path(&cert));
            Identity::load_or_generate(&cert, &key, CERT_COMMON_NAME).with_context(|| {
                format!("loading/creating {} / {}", cert.display(), key.display())
            })?
        }
        None => {
            let mut cfg = Config::load(path)?;
            if let Some(k) = key {
                cfg.mumble.key_path = Some(k);
            }
            load_or_create_identity(&cfg)?
        }
    };
    let hash = identity.hash();
    println!("certificate SHA-1: {hash}");
    println!("root channel tag:  {}", mvid_proto::tag::format_tag(&hash));
    println!();
    println!("Add the tag to the Mumble root channel description (keep the whole");
    println!("description under 128 characters so clients receive it inline).");
    Ok(())
}

fn cmd_check_config(path: &Path) -> anyhow::Result<()> {
    let cfg = Config::load(path)?;
    let warnings = cfg.validate()?;
    for w in &warnings {
        println!("warning: {w}");
    }
    let cert = &cfg.mumble.cert_path;
    let key = cfg.mumble.key_path();
    let own_hash = match (cert.exists(), key.exists()) {
        (true, true) => {
            let id = Identity::load(cert, &key)
                .with_context(|| format!("loading {}", cert.display()))?;
            Some(id.hash())
        }
        (false, false) => {
            println!(
                "note: certificate {} does not exist yet; `run` or `gen-cert` creates it",
                cert.display()
            );
            None
        }
        _ => anyhow::bail!(
            "only one of {} and {} exists",
            cert.display(),
            key.display()
        ),
    };
    println!("config OK: {}", path.display());
    println!(
        "  mumble:      {}:{} as {:?}",
        cfg.mumble.host, cfg.mumble.port, cfg.mumble.username
    );
    println!(
        "  server cert: {}",
        match (cfg.mumble.server_pin(), cfg.mumble.accept_invalid_cert) {
            (Some(p), _) => format!("pinned {p}"),
            (None, true) => "NOT VERIFIED (accept_invalid_cert)".into(),
            (None, false) => "WebPKI".into(),
        }
    );
    if let Some(h) = &own_hash {
        println!("  bridge cert: {h}");
        println!("  tag:         {}", mvid_proto::tag::format_tag(h));
        println!("  server key:  {}", cfg.server_key(h));
    }
    println!(
        "  livekit:     public {} / api {}",
        cfg.livekit.public_url,
        cfg.livekit.api_url()
    );
    println!("  token ttl:   {} s", cfg.livekit.token_ttl_secs);
    println!(
        "  webhooks:    http://{}/livekit/webhook",
        cfg.livekit.webhook_listen
    );
    println!(
        "  channels:    {}",
        match &cfg.bridge.allowed_channels {
            None => "all".to_string(),
            Some(list) => format!("{list:?}"),
        }
    );
    println!(
        "  certificate: {}",
        if cfg.bridge.require_cert {
            "required"
        } else {
            "not required"
        }
    );
    println!(
        "  pacing:      {} msg/s, burst {} (Murmur's pluginmessagelimit / pluginmessageburst \
         must be at least this, or messages are dropped silently)",
        cfg.bridge.pacer_rate, cfg.bridge.pacer_burst
    );
    Ok(())
}
