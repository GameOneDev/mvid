//! `mvid-devserver` command line: runs a minimal Mumble server for local
//! development. See `mvid-devserver --help`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context as _;
use clap::Parser;
use mvid_devserver::{DevServer, DevServerConfig, load_or_create_identity};
use tracing_subscriber::EnvFilter;

/// Minimal Mumble server for mvid development and tests (TCP only; voice is
/// tunnelled over TCP).
///
/// Settings come from built-in defaults, then the optional TOML file
/// (`--config`), then the flags given here.
#[derive(Debug, Parser)]
#[command(name = "mvid-devserver", version)]
struct Cli {
    /// TOML configuration file (keys as in `DevServerConfig`, e.g. `bind`,
    /// `channels`, `root_description`, `plugin_message_limit`).
    #[arg(long, short = 'c')]
    config: Option<PathBuf>,

    /// Address to listen on [default: 127.0.0.1:64738].
    #[arg(long, short = 'b')]
    bind: Option<SocketAddr>,

    /// Sub-channel to create (repeatable, in order; "Parent/Child" nests).
    /// Replaces the default "Lobby", "Room A", "Room B".
    #[arg(long = "channel", value_name = "NAME")]
    channels: Vec<String>,

    /// Name of the root channel [default: Root].
    #[arg(long)]
    root_name: Option<String>,

    /// Root channel description (sent inline only if < 128 UTF-16 units).
    #[arg(long)]
    root_description: Option<String>,

    /// Channel new users join (name or path) [default: root].
    #[arg(long)]
    default_channel: Option<String>,

    /// Welcome text.
    #[arg(long)]
    welcome_text: Option<String>,

    /// Server password.
    #[arg(long)]
    password: Option<String>,

    /// Plugin messages per second per client [default: 4].
    #[arg(long)]
    plugin_message_limit: Option<u32>,

    /// Plugin message burst per client [default: 15].
    #[arg(long)]
    plugin_message_burst: Option<u32>,

    /// Directory for the persistent server certificate (cert.pem, key.pem)
    /// [default: the per-user data directory, see --print-cert-hash].
    #[arg(long)]
    cert_dir: Option<PathBuf>,

    /// Use a throw-away in-memory certificate instead of a persistent one.
    #[arg(long, conflicts_with = "cert_dir")]
    ephemeral_cert: bool,

    /// Print the server certificate SHA-1 (creating the certificate if
    /// needed) and exit.
    #[arg(long)]
    print_cert_hash: bool,
}

fn default_cert_dir() -> PathBuf {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        if let Some(appdata) = env("APPDATA") {
            return appdata.join("mvid-devserver");
        }
    } else if cfg!(target_os = "macos") {
        if let Some(home) = env("HOME") {
            return home.join("Library/Application Support/mvid-devserver");
        }
    } else if let Some(xdg) = env("XDG_DATA_HOME") {
        return xdg.join("mvid-devserver");
    } else if let Some(home) = env("HOME") {
        return home.join(".local/share/mvid-devserver");
    }
    PathBuf::from("mvid-devserver-data")
}

fn build_config(cli: &Cli) -> anyhow::Result<DevServerConfig> {
    let mut cfg = match &cli.config {
        Some(path) => DevServerConfig::from_toml_file(path)?,
        None => DevServerConfig::default(),
    };
    if let Some(b) = cli.bind {
        cfg.bind = b;
    }
    if !cli.channels.is_empty() {
        cfg.channels = cli.channels.clone();
    }
    macro_rules! set {
        ($($field:ident),*) => { $( if let Some(v) = &cli.$field { cfg.$field = v.clone(); } )* };
    }
    set!(
        root_name,
        root_description,
        welcome_text,
        plugin_message_limit,
        plugin_message_burst
    );
    if cli.default_channel.is_some() {
        cfg.default_channel = cli.default_channel.clone();
    }
    if cli.password.is_some() {
        cfg.password = cli.password.clone();
    }
    if cli.ephemeral_cert {
        cfg.cert_dir = None;
    } else if let Some(d) = &cli.cert_dir {
        cfg.cert_dir = Some(d.clone());
    } else if cfg.cert_dir.is_none() {
        cfg.cert_dir = Some(default_cert_dir());
    }
    Ok(cfg)
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let cfg = build_config(&cli)?;

    if cli.print_cert_hash {
        let dir = cfg
            .cert_dir
            .as_ref()
            .context("--print-cert-hash needs a persistent certificate (not --ephemeral-cert)")?;
        let id = load_or_create_identity(dir)
            .with_context(|| format!("loading certificate from {}", dir.display()))?;
        println!("{}", id.hash());
        return Ok(());
    }

    let server = DevServer::start(cfg.clone())
        .await
        .context("starting server")?;
    let url = server.mumble_url();
    println!(
        "mvid-devserver {} listening on {}",
        env!("CARGO_PKG_VERSION"),
        server.local_addr()
    );
    println!("  certificate SHA-1 : {}", server.cert_sha1());
    match &cfg.cert_dir {
        Some(d) => println!("  certificate dir   : {}", d.display()),
        None => println!("  certificate dir   : (in-memory, changes every start)"),
    }
    let channels: Vec<String> = server
        .channels()
        .iter()
        .map(|c| format!("{} [{}]", c.name, c.id))
        .collect();
    println!("  channels          : {}", channels.join(", "));
    println!(
        "  plugin data limit : {}/s, burst {}",
        cfg.plugin_message_limit.max(1),
        cfg.plugin_message_burst.max(1)
    );
    println!(
        "  password          : {}",
        if cfg.password.is_some() {
            "required"
        } else {
            "none"
        }
    );
    println!();
    println!("Connect with the Mumble client:");
    println!("  mumble {url}                (macOS: open -a Mumble '{url}')");
    println!(
        "  (accept the self-signed certificate once; use 'mumble --multiple' for a second client)"
    );
    println!("Press Ctrl+C to stop.");

    tokio::signal::ctrl_c()
        .await
        .context("waiting for Ctrl+C")?;
    println!("shutting down...");
    server.shutdown().await;
    Ok(())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_overrides_defaults() {
        let cli = Cli::parse_from([
            "mvid-devserver",
            "--bind",
            "0.0.0.0:7000",
            "--channel",
            "X",
            "--channel",
            "X/Y",
            "--plugin-message-limit",
            "1",
            "--ephemeral-cert",
        ]);
        let cfg = build_config(&cli).unwrap();
        assert_eq!(cfg.bind.port(), 7000);
        assert_eq!(cfg.channels, vec!["X".to_string(), "X/Y".to_string()]);
        assert_eq!(cfg.plugin_message_limit, 1);
        assert_eq!(cfg.plugin_message_burst, 15);
        assert!(cfg.cert_dir.is_none());
    }

    #[test]
    fn default_uses_persistent_cert() {
        let cli = Cli::parse_from(["mvid-devserver"]);
        let cfg = build_config(&cli).unwrap();
        assert!(cfg.cert_dir.is_some());
        assert_eq!(cfg.bind.port(), 64738);
    }
}
