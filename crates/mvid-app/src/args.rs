//! Command-line flags of the app itself (the plugin connection arguments are
//! parsed by [`mvid_proto::launch::LaunchTarget::parse_args`]).

use std::path::PathBuf;

/// App flags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppArgs {
    /// No window; run until Ctrl-C or the plugin asks us to quit.
    pub headless: bool,
    /// Use the synthetic test pattern as the "screen" source and publish it
    /// right away.
    pub test_pattern: bool,
    /// Start sharing the (real) screen right away.
    pub share_screen: bool,
    /// Send a synthetic stereo tone (440 Hz left, 660 Hz right) as the
    /// screen share's audio instead of computer audio.
    pub test_tone: bool,
    /// Config file to use instead of the default location.
    pub config: Option<PathBuf>,
    /// Do not forward to / act as the single running instance.
    pub no_single_instance: bool,
    /// Print usage and exit.
    pub help: bool,
    /// Print the version and exit.
    pub version: bool,
}

/// Usage text.
pub const USAGE: &str = "\
mvid-app: camera video and screen sharing for Mumble

USAGE:
    mvid-app [--ipc <socket> --token <token> [--watch <session>:<screen|camera>]] [FLAGS]
    mvid-app mvid://open?ipc=<socket>&token=<token>

Normally started by the mvid Mumble plugin. Started without a socket/token,
the app finds a running plugin through its discovery file (one per Mumble
instance, newest first) and waits for Mumble if none is running.

FLAGS:
    --headless              no window (automation / tests)
    --test-pattern          publish a synthetic test pattern as your screen
    --share-screen          start sharing the screen immediately
    --test-tone             send a test tone (440 Hz left, 660 Hz right) as
                            the screen share's audio instead of computer audio
    --config <path>         use this config file
    --no-single-instance    do not forward to an already running instance
    -h, --help              show this help
    -V, --version           show the version

ENVIRONMENT:
    RUST_LOG                log filter, e.g. RUST_LOG=mvid_app=debug
    MVID_DISCOVERY_DIR      look for plugin discovery files here instead of
                            the per-user default (tests / debugging)
    MVID_CPU_VIDEO=1        convert video to RGB on the CPU instead of the GPU
";

impl AppArgs {
    /// Parse flags from the full argv (the program name is skipped).
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Self {
        let mut a = AppArgs::default();
        let mut it = args.into_iter().skip(1);
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--headless" => a.headless = true,
                "--test-pattern" => a.test_pattern = true,
                "--share-screen" => a.share_screen = true,
                "--test-tone" => a.test_tone = true,
                "--no-single-instance" => a.no_single_instance = true,
                "--config" => a.config = it.next().map(PathBuf::from),
                "-h" | "--help" => a.help = true,
                "-V" | "--version" => a.version = true,
                // Plugin connection args take a value; skip it.
                "--ipc" | "--token" | "--watch" => {
                    it.next();
                }
                _ => {}
            }
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &[&str]) -> Vec<String> {
        std::iter::once("mvid-app")
            .chain(s.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn parses_flags_and_skips_launch_values() {
        let a = AppArgs::parse(argv(&[
            "--ipc",
            "--headless", // value of --ipc, not a flag
            "--token",
            "t",
            "--test-pattern",
            "--test-tone",
            "--config",
            "/tmp/c.toml",
        ]));
        assert!(!a.headless);
        assert!(a.test_pattern && a.test_tone);
        assert_eq!(a.config, Some(PathBuf::from("/tmp/c.toml")));
        let a = AppArgs::parse(argv(&["--headless", "mvid://open?ipc=a&token=b", "-h"]));
        assert!(a.headless && a.help);
        assert_eq!(AppArgs::parse(argv(&[])), AppArgs::default());
    }
}
