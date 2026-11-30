# Automatic updates (plugin and app)

Status: IMPLEMENTED (see §11 for where the code differs from this design).

mvid has two parts that are installed separately, so they update separately:

* **The Mumble plugin** updates through Mumble's own plugin updater. mvid only
  answers Mumble's two questions ("is there an update?", "where is it?").
* **The companion app** (`mvid-app`) checks GitHub itself, shows a banner, and
  installs the new version when the user clicks **Update**.

Both read the same thing: the latest published GitHub release of
`GameOneDev/mvid` and its assets. **Release asset names are a contract** (§2).

## 1. Goals and non-goals

Goals

* The plugin answers `mumble_hasUpdate` / `mumble_getUpdateDownloadURL`. No
  setting in mvid: Mumble's "Automatically download and install plugin
  updates" option (off by default) is the switch.
* The app checks at start (after a short delay) and every 6 hours when
  `auto_update` is on (default on). **Check now** works whatever the setting.
* The app updates itself in place on macOS (`.app` bundle swap), Windows
  (silent Inno Setup installer) and Linux (tarball binary replacement), and
  shows a link to the release page wherever it cannot do that safely.
* Every downloaded app asset is checked against the release's `SHA256SUMS`
  before it is used.
* No personal data leaves the machine: fixed User-Agent, no cookies, no
  tokens, no identifiers. GitHub sees the IP address, as with any download
  (said in `docs/USER.md`).
* An update never interrupts a share or a watch without the user's click.

Non-goals

* Code signatures of our own (minisign etc.) on top of TLS + `SHA256SUMS`
  (see §10, open risks).
* Updating the bridge (`mvid-bridge`), AppImage/deb/distro installs, or the
  Windows portable zip in place: these get a link.
* Delta updates, background (unattended) installs, update channels beyond
  "stable" vs "prerelease if you already run a prerelease".

## 2. The release contract

From `.github/workflows/release.yml` (version `<v>` = the workspace version,
e.g. `0.2.0` or `0.2.0-rc.1`; tag `v<v>`):

| Asset | Used by |
|---|---|
| `mvid-<v>.mumble_plugin` | plugin updater (Mumble downloads it) |
| `mvid-<v>-macos.zip` (`ditto -c -k --keepParent mvid.app`: one top-level `mvid.app`) | app updater, macOS |
| `mvid-app-<v>-setup.exe` (Inno Setup, `packaging/windows/mvid-app.iss`) | app updater, Windows |
| `mvid-app-<v>-windows-x64.zip` | not used (portable; link only) |
| `mvid-app-<v>-linux-x86_64.tar.gz` (one top-level dir `mvid-app-<v>-linux-x86_64/` with `mvid-app`) | app updater, Linux x86_64 |
| `SHA256SUMS` (`sha256sum -- *` over all assets: `<64 hex>  <name>`) | app updater (verification) |

Rules the updaters rely on:

* Tag is `v` + a SemVer version equal to the version inside every artifact.
* Releases are created as drafts and published by hand. Drafts are invisible
  to unauthenticated API calls. Only `X.Y.Z-suffix` versions are marked
  prerelease; `/releases/latest` never returns drafts or prereleases.
* `browser_download_url` of each asset is
  `https://github.com/GameOneDev/mvid/releases/download/v<v>/<name>`.
* `SHA256SUMS` lists every asset above.

The comment block at the top of `release.yml` and the packaging section of
`docs/DEVELOPING.md` get a sentence saying that renaming any of these assets
(or changing the zip/tarball layout) breaks the updaters of every installed
copy, so a rename needs a transition release that ships both names.

Shared, pure code for this contract goes into **`mvid_proto::release`**
(new module in `crates/mvid-proto`, which both the plugin and the app already
depend on and which already has `serde` + `serde_json`; add `semver = "1.0.28"`,
already in `Cargo.lock`):

```rust
pub const REPO: &str = "GameOneDev/mvid";
pub const API_LATEST: &str = "https://api.github.com/repos/GameOneDev/mvid/releases/latest";
pub const API_LIST:   &str = "https://api.github.com/repos/GameOneDev/mvid/releases?per_page=20";
pub const RELEASES_PAGE: &str = "https://github.com/GameOneDev/mvid/releases/latest";

pub struct Release { pub version: semver::Version, pub tag: String,
                     pub html_url: String, pub assets: Vec<Asset> }
pub struct Asset   { pub name: String, pub url: String, pub size: u64 }

pub fn parse_release(json: &[u8]) -> Result<Release, ReleaseError>;      // one object
pub fn parse_release_list(json: &[u8]) -> Result<Vec<Release>, ReleaseError>; // skips bad entries
/// Newest release strictly newer than `current`; prereleases only when `current` is one.
pub fn pick_update(current: &semver::Version, releases: &[Release]) -> Option<&Release>;
pub fn is_newer(current: &semver::Version, candidate: &semver::Version, allow_pre: bool) -> bool;
pub fn plugin_asset_name(v: &semver::Version) -> String;          // mvid-<v>.mumble_plugin
pub fn app_asset_name(v: &semver::Version, p: AppPlatform) -> Option<String>;
pub const DOWNLOAD_BASE: &str = "https://github.com/GameOneDev/mvid/releases/download";
/// `<base>/<tag>/<name>`; production always passes `DOWNLOAD_BASE`.
pub fn expected_download_url(base: &str, tag: &str, name: &str) -> String;
/// The asset named `name`, only if its URL is exactly `expected_download_url(base, ..)`.
pub fn find_asset<'a>(r: &'a Release, base: &str, name: &str) -> Option<&'a Asset>;
pub use semver::Version;   // so the plugin needs no direct semver dependency
pub fn parse_sha256sums(text: &str) -> Result<BTreeMap<String, [u8; 32]>, ReleaseError>;
pub enum AppPlatform { MacosUniversal, WindowsX64Setup, LinuxX86_64 }
```

`parse_release` rejects: `draft: true`; a `tag_name` that is not `v` +
SemVer; a `html_url` that does not start with
`https://github.com/GameOneDev/mvid/releases/` (then `RELEASES_PAGE` is used
instead, never a URL from the JSON as-is). Unknown JSON fields are ignored
(`serde_json::Value` walk or `#[derive(Deserialize)]` with only the fields we
need). `prerelease: true` is kept as a flag and also implied by a SemVer
pre-release part; `pick_update` uses both.

`parse_sha256sums` accepts `<hex>  <name>`, `<hex> *<name>` (binary marker),
CRLF, upper/lower-case hex, blank lines; rejects a malformed line, a name with
`/` or `\`, and a duplicate name with different hashes.

`app_asset_name` is chosen at compile time by the app: macOS (any arch) →
`MacosUniversal`; Windows x86_64 → `WindowsX64Setup`; Linux x86_64 →
`LinuxX86_64`; anything else (e.g. a self-built aarch64 Windows/Linux app) →
no asset (link only).

## 3. Plugin: Mumble's updater

### 3.1 What Mumble does (PluginUpdater.cpp, Plugin.cpp)

* At start, only when the user turned on automatic plugin updates,
  `PluginUpdater::checkForUpdates` runs **one `QtConcurrent` worker thread**
  that loops over all plugins and calls `plugin->hasUpdate()` (our
  `mumble_hasUpdate`), and if it returns true, `getUpdateDownloadURL()`.
  Plugins are checked one after another, so a slow plugin delays the others.
* The header says both functions **may be called without the plugin being
  initialised** (`mumble_init` not called, or the plugin disabled).
* The URL is accepted when `QUrl::isValid`, non-empty and `fileName()`
  non-empty. The file is saved under that file name in the temp dir.
* `Plugin::extractWrappedString` copies the string and then calls
  `releaseResource(data)` if `needsReleasing`.
* Mumble asks the user (dialog) which plugins to update, downloads with
  `QNetworkAccessManager`, follows up to `MAX_REDIRECTS` 3xx hops to *any*
  host, checks only the HTTP status and non-empty body (no checksum), then
  unloads the plugin and runs `PluginInstaller` on the file, and rescans.

### 3.2 Exports (crates/mvid-plugin/src/exports.rs)

```rust
#[unsafe(no_mangle)]
pub extern "C" fn mumble_hasUpdate() -> bool {
    guard("mumble_hasUpdate", false, crate::update::has_update)
}
#[unsafe(no_mangle)]
pub extern "C" fn mumble_getUpdateDownloadURL() -> MumbleStringWrapper {
    guard("mumble_getUpdateDownloadURL", static_string(c""), crate::update::download_url_wrapper)
}
```

`mumble_releaseResource` stops being a no-op: it calls
`crate::update::release(pointer)`, which frees the pointer **only if it is one
we handed out** (see 3.4) and ignores everything else (the static strings of
`mumble_getName` etc. are never passed, since their `needsReleasing` is false,
but a foreign pointer must still never be freed).

Neither function touches `STATE`, the worker, or `ffi_api`: they work before
`mumble_init`, after `mumble_shutdown`, and while the plugin is disabled.
`logging::init()` is not called from them (it may create the log file of a
plugin that is not enabled); `tracing` calls without a subscriber are no-ops.

### 3.3 The check (new crates/mvid-plugin/src/update.rs)

```rust
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);   // whole check, wall clock
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_BODY: usize = 1 << 20;                            // 1 MiB of JSON

pub fn has_update() -> bool;                 // runs (or reuses) the check
pub fn download_url_wrapper() -> MumbleStringWrapper;
pub fn release(ptr: *const c_void);

// Testable core: fetcher injected.
pub(crate) fn check_with(current: &semver::Version,
                         fetch: &dyn Fn(&str) -> Result<Vec<u8>, HttpError>)
                         -> Option<String>;   // the asset URL
```

1. `has_update` returns the cached answer if a check finished less than
   `CACHE_TTL` ago (Mumble calls `hasUpdate` once per start; the cache mainly
   serves `getUpdateDownloadURL`, and protects against repeated calls).
2. Otherwise it starts **one short-lived thread** (`std::thread::Builder`,
   name `mvid-update-check`) that runs `check_with(CARGO_PKG_VERSION,
   https::get)` and sends the result over a `std::sync::mpsc` channel, and
   waits with `recv_timeout(CHECK_TIMEOUT)`.
   * Result in time: store `Cache { at, url: Option<String> }` in a
     `static Mutex<Option<Cache>>`, return `url.is_some()`.
   * Timeout: store "no update", call `util::pin_library()` (the thread still
     runs code from this image, same rule as the detached worker in
     `mumble_shutdown`), return `false`. The thread ends on its own when its
     socket timeouts expire; only a hung `getaddrinfo` can keep it longer, and
     then the pinned library keeps that safe.
   * Why a thread at all: `ToSocketAddrs` (DNS) has no timeout. Everything
     else has (connect, read, write timeouts derived from one deadline).
   * No thread is left behind in the normal case; no tokio runtime, no
     signal handlers, no global TLS provider is installed.
3. `check_with`: GET `API_LATEST`, `parse_release`, ignore prereleases (also
   when the plugin itself is a prerelease: `/releases/latest` never returns
   them anyway), `is_newer(current, release.version, false)`, then
   `find_asset(release, DOWNLOAD_BASE, plugin_asset_name(version))`. The URL
   returned to Mumble is `expected_download_url(DOWNLOAD_BASE, tag, name)`, i.e. always
   `https://github.com/GameOneDev/mvid/releases/download/v<v>/mvid-<v>.mumble_plugin`,
   whose `fileName()` is the bundle name. Any error → `None` (logged at
   `debug`/`info`, no panic; `guard` catches the rest).
4. `download_url_wrapper`: if the cache holds a URL, `CString::new(url)`
   → `into_raw`, record the pointer in `static OWNED: Mutex<Vec<usize>>`, and
   return `{ data, size: url.len(), needsReleasing: true }`. Without a cached
   URL (called without `hasUpdate`, or no update) it returns the static empty
   string with `needsReleasing: false`; it never starts a network check
   itself (Mumble only calls it after `hasUpdate` returned true).
5. `release(ptr)`: remove `ptr as usize` from `OWNED`; if it was there,
   `CString::from_raw`. A leaked entry (Mumble never releases) costs a few
   bytes once per start.

Version used: the full `env!("CARGO_PKG_VERSION")` parsed with `semver`
(not `plugin_version()`, which drops the pre-release part), so a
`0.2.0-rc.1` plugin is offered `0.2.0`. A version that does not parse (local
hack) → no update.

### 3.4 Minimal HTTPS client (new crates/mvid-plugin/src/https.rs)

Blocking, `std::net::TcpStream` + `rustls` 0.23 `StreamOwned`, HTTP/1.1, one
request per connection (`Connection: close`). About 200 lines:

```rust
pub struct Request<'a> { pub host: &'a str, pub path: &'a str, pub deadline: Instant }
pub fn get(url: &str) -> Result<Vec<u8>, HttpError>;            // production: webpki roots, port 443
pub(crate) fn get_with(url: &str, cfg: &ClientCfg) -> Result<Vec<u8>, HttpError>; // tests: roots + address override
pub(crate) fn parse_response(raw: &[u8], max_body: usize) -> Result<Response, HttpError>; // pure
```

* Only `https://` URLs; host must be `api.github.com` in production
  (`ClientCfg` allows `localhost` for tests). No proxy support (direct only).
* `rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))`
  with protocol defaults, `webpki_roots::TLS_SERVER_ROOTS` (compiled-in
  roots: no OS trust store, so a corporate TLS-intercepting proxy makes the
  check fail, which only means "no update").
  Never `install_default()` (process-wide state inside Mumble).
* Request headers: `Host`, `User-Agent: mvid-plugin`,
  `Accept: application/vnd.github+json`, `X-GitHub-Api-Version: 2022-11-28`,
  `Connection: close`. Nothing else.
* Response: status line, headers, body by `Content-Length`, `chunked`, or
  read-to-EOF; body capped at `MAX_BODY`; any other `Transfer-Encoding` →
  error. `200` only. A `301/302/307/308` to `https://api.github.com/...` is
  followed once (repository renamed/transferred); anything else is an error.
* Every connect/read/write uses the remaining time to the deadline
  (`connect_timeout`, `set_read_timeout`, `set_write_timeout`). The socket is
  wrapped in a `DeadlineStream` that sets the time left before *each* socket
  read and write and fails with `TimedOut` once it is gone: one rustls
  `read` (or the handshake) can make many socket reads, so a timeout set once
  per `tls.read()` would let a peer that drips one byte at a time keep the
  request alive past the deadline (regression test
  `dripping_peer_hits_the_deadline`).

Dependencies added to `crates/mvid-plugin/Cargo.toml` (all in `Cargo.lock`,
same versions/features the app tree already resolves, so `--offline` works):

```toml
rustls = { version = "0.23.46", default-features = false, features = ["ring", "std", "tls12"] }
webpki-roots = "1.0.12"
# semver comes through mvid_proto::release (re-exported Version).
[dev-dependencies]
rcgen = { version = "0.14", default-features = false, features = ["crypto", "pem", "ring"] } # local TLS test server
```

Why not `reqwest`: `reqwest::blocking` starts its own runtime thread per
client and pulls hyper, h2/http/tower layers into a library that Mumble loads
and unloads; the plugin needs one GET of one JSON document. `rustls` + `ring`
+ `webpki-roots` add roughly 1-2 MB per architecture to the library (×2 in the
universal macOS dylib); acceptable, measured and noted in the PR.

`deny.toml` / `about.toml`: `ring` (ISC/MIT/OpenSSL-style), `rustls`,
`webpki-roots` (CDLA-Permissive-2.0 for the root data) are already accepted
for the app's dependency tree; check `cargo deny check` still passes with the
plugin also using them.

### 3.5 What the user sees

Nothing from mvid. With Mumble's option on, Mumble shows its own dialog at
start listing "mvid", downloads the bundle and reinstalls it. With the option
off (default), Mumble never calls `mumble_hasUpdate`, and mvid makes no
network request from the plugin at all.

## 4. App: design overview

```
            UI thread (egui)                       core task (tokio)                 update tasks (tokio + spawn_blocking)
 ┌────────────────────────────┐   UiCommand   ┌──────────────────────────┐ spawn  ┌─────────────────────────────┐
 │ settings: checkbox, Check  │ ────────────► │ Updater (state machine)  │ ─────► │ check: GET API (reqwest)    │
 │ now, status, Update        │               │  next_wake() → deadline  │        │ download + SHA-256 (stream) │
 │ banner: Update / notes / × │ ◄──────────── │  vm.update (publish())   │ ◄───── │ stage/install (blocking fs) │
 └────────────────────────────┘   ViewModel   └──────────────────────────┘ events └─────────────────────────────┘
                                                     │ Staged → Shared.post_exit, quit
                                     main.rs after the window and runtime stop: run_post_exit()
                                     (macOS/Linux: relaunch helper; Windows: start the installer)
```

### 4.1 Module layout (crates/mvid-app/src/update/)

| File | Contents | Tested |
|---|---|---|
| `mod.rs` | `UpdateOptions`, `UpdateView`/`UpdateStatus` (view model), `Updater` (pure state machine owned by `Core`), `UpdateEvent`, scheduling (`auto_check_due`) | unit (pure) |
| `http.rs` | reqwest client (policy below), `fetch_release`, `fetch_small` (capped), `download` (streamed to file, hashed, progress) | local HTTP server |
| `install.rs` | `InstallKind` detection from explicit paths/env, `PostExit`, `stage()` dispatch, stale-temp cleanup | unit (temp dirs) |
| `macos.rs` | unzip with `ditto`, bundle checks, `codesign` checks, swap (`renamex_np(RENAME_SWAP)` + fallback), relaunch helper | unit on macOS (temp dirs, fake bundles) |
| `windows.rs` | Inno arguments, install-dir checks, installer launch | pure parts on all OSes |
| `linux.rs` | tar.gz member extraction (`flate2` + `tar_reader`), replace binary, relaunch helper | unit (temp dirs) |
| `tar_reader.rs` | ~80-line ustar reader: finds one regular-file member by exact path | unit on all OSes |

Plus `mvid_proto::release` (§2). `lib.rs` gets `pub mod update;`.

The OS modules are compiled on every OS where they have pure parts
(`windows.rs` argument building, `tar_reader.rs`), and their effectful parts
are `#[cfg(target_os = ...)]`.

### 4.2 Crates (app)

* **`reqwest` 0.12.28** — already compiled into the app through
  `livekit-net` with `rustls-tls-webpki-roots` (ring provider) and `json`.
  Declared as `reqwest = { version = "0.12.28", default-features = false,
  features = ["rustls-tls-webpki-roots"] }`: no new crates, no new features,
  no native-tls/OpenSSL. (`reqwest` 0.13.5 is in the lock file only for
  crates the app does not build; do not use it.) Async on the existing
  2-worker runtime; `Response::chunk()` for streaming (no `stream` feature).
* **`sha2` 0.10.9** — in `Cargo.lock` (bridge, livekit-api), new to the app's
  build but no new download.
* **`semver` 1.0.28** — via `mvid_proto::release`.
* **`flate2` 1.1.11** — already a dependency of `mvid-proto`; Linux tarball.
  No `tar` crate (not available offline): `tar_reader.rs`.
* **No `zip` crate**: macOS uses `/usr/bin/ditto -x -k`, the exact inverse
  of how `scripts/bundle-macos-app.sh` builds the zip (keeps symlinks,
  modes, the code signature layout).
* **`tokio`**: add the `fs` feature to the app's tokio dependency (feature
  only, same crate) for writing the download.
* `libc` (already, unix): `access(W_OK)`, `renamex_np`, `statfs`.

### 4.3 HTTP policy (http.rs)

```rust
reqwest::Client::builder()
    .user_agent(concat!("mvid-app/", env!("CARGO_PKG_VERSION")))
    .https_only(!opts.allow_loopback_http)            // tests only (see 4.9)
    .redirect(Policy::custom(|a| if a.previous().len() >= 5 || !allowed_redirect(a.url()) { a.stop() } else { a.follow() }))
    .connect_timeout(Duration::from_secs(10))
    .read_timeout(Duration::from_secs(60))             // idle timeout per read
    .build()
```

* `allowed_redirect(url)` (pure, unit-tested): scheme `https`, host one of
  `api.github.com`, `github.com`, `objects.githubusercontent.com`,
  `release-assets.githubusercontent.com`, default port. A stopped redirect is
  a 3xx response, which we treat as an error.
  With `allow_loopback_http` (tests, debug override) `http://127.0.0.1` and
  `http://localhost` are allowed too; nothing else changes.
* Headers: `Accept: application/vnd.github+json` (API) or
  `application/octet-stream` (assets), `X-GitHub-Api-Version: 2022-11-28`. No
  cookies (no cookie store), no auth, no query data besides `per_page`.
* Check request: whole request `timeout(30 s)`. API body ≤ 1 MiB;
  `SHA256SUMS` ≤ 64 KiB (read with a cap, not `.json()`/`.text()` unbounded).
* Asset download: no total timeout (slow links), idle timeout 60 s, aborted
  when the size exceeds the asset's `size` from the API (which must be
  ≤ 512 MiB) or when the user quits; must end at exactly `size` bytes;
  `Content-Length`, when present, must equal `size`.
* GitHub's unauthenticated limit is 60 API requests/hour per IP. We make at
  most ~4/day per app plus manual checks; a 403/429 is shown as "GitHub
  limits checks right now, try again later" and retried at the next slot.

### 4.4 What is fetched

* Current version stable (no pre-release part): `GET API_LATEST`.
* Current version is a prerelease: `GET API_LIST`, newest by SemVer among
  non-draft releases (stable or prerelease), `pick_update`.
* Update available when strictly newer (never a downgrade, never "reinstall
  the same version").
* Install mode is decided at check time (4.6), so the banner can say whether
  **Update** installs or opens the release page.

On **Update** (install mode `InPlace` or `Installer`):

1. `SHA256SUMS` asset must exist (`find_asset`), fetched (capped) and parsed;
   it must contain our asset name. Missing/mismatching → error "This release
   has no checksum for <name>; not installing", plus the link.
2. Download the platform asset into a fresh private temp dir
   (`<tmp>/mvid-update-<random>/`, mode 0700 on unix), hashing while writing,
   progress events at most 10/s.
3. Compare SHA-256 (constant-time not needed; it is public). Mismatch →
   delete, error.
4. Stage/install per platform (§5), on `spawn_blocking`.

### 4.5 State machine and scheduling (mod.rs)

```rust
pub struct UpdateOptions {
    pub api_latest: String,          // mvid_proto::release::API_LATEST in production
    pub api_list: String,
    pub download_base: String,       // mvid_proto::release::DOWNLOAD_BASE in production
    pub allow_loopback_http: bool,   // tests (and debug-build override, 4.9)
    pub install: InstallKind,        // detected once in main.rs (§5.4); tests pass temp paths
    pub startup_delay: Duration,     // 15 s
    pub interval: Duration,          // 6 h
    pub retry_after_error: Duration, // 1 h
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct UpdateView {
    pub status: UpdateStatus,
    pub available: Option<AvailableUpdate>,
    /// Banner hidden: the user dismissed this version (config `update_dismissed`).
    pub dismissed: bool,
    /// `false` when the updater is off for this run (`CoreOptions::updates`
    /// is `None`: headless runs, tests).
    pub enabled_in_run: bool,
}
#[derive(Clone, Debug, PartialEq, Default)]
pub enum UpdateStatus {
    #[default] Idle,                         // never checked this run
    Checking,
    UpToDate,                                // "mvid is up to date (0.2.0)"
    Available,                               // see `available`
    Downloading { done: u64, total: u64 },
    Installing,                              // verifying + staging
    ReadyToRestart,                          // staged while streaming; waits for "Restart now"
    Restarting,                              // staged; quitting
    Failed(String),                          // short, user-facing
}
#[derive(Clone, Debug, PartialEq)]
pub struct AvailableUpdate {
    pub version: String,                     // "0.3.0"
    pub notes_url: String,                   // validated html_url or RELEASES_PAGE
    pub action: UpdateAction,
}
#[derive(Clone, Debug, PartialEq)]
pub enum UpdateAction { Install, Link { why: String } }

pub enum UpdateEvent {
    Checked(Result<Option<FoundRelease>, String>),
    Progress { done: u64, total: u64 },
    Staged(Result<PostExit, String>),
}
```

`Updater` (inside `Core`) keeps: the `UpdateOptions` (or `None`), the found
release (assets etc., not in the view), `last_check: Option<SystemTime>`,
`last_failed: bool`, `started: Instant`, the running task's `JoinHandle`
(aborted on quit; one task at a time), and the event sender.

Pure decisions (unit-tested):

```rust
/// When the next automatic check is due.
pub fn auto_check_due(enabled: bool, busy: bool, since_start: Duration, startup_delay: Duration,
                      last: Option<SystemTime>, now: SystemTime, last_failed: bool,
                      interval: Duration, retry: Duration) -> bool;
/// Instant the core should wake to re-evaluate (coarse: at most every 15 min).
pub fn next_wake(...) -> Option<Instant>;
```

* `enabled` = `cfg.auto_update && opts.is_some()`; `busy` = a task running
  or status Downloading/Installing/ReadyToRestart/Restarting.
* A failed *automatic* check while an earlier check found an update keeps
  status `Available` (it only shortens the next retry); the banner shows no
  warning for a check the user did not start. A failed "Check now" shows
  `Failed`.
* Due when `since_start >= startup_delay` and (`last` is `None` or
  `now - last >= interval`, or `>= retry` after a failure).
* Wall-clock (`SystemTime`) for the 6 h interval because `Instant` stops
  during system sleep on macOS; the core wakes at most every 15 minutes to
  re-evaluate, so a laptop that slept 8 h checks within 15 min of waking.
  A clock jumping backwards (`now < last`) counts as "not due" until
  `interval` has passed by `Instant` as well (both are stored).
* Turning `auto_update` off cancels nothing that is running (a check in
  flight finishes) but schedules nothing new. Turning it on schedules a check
  right away if none ran within the interval.
* **Check now** (`UiCommand::CheckForUpdates`): runs immediately unless busy
  (then ignored), whatever `auto_update` says, and updates `last_check`.
  With the updater off for the run (`opts` is `None`) it sets
  `Failed("Updates are not available in this run")`.

### 4.6 Core integration (core.rs)

Following the `SetP2pMaxViewers` / `SetRelay` and `RefreshCameras` patterns:

* `UiCommand` additions:
  * `SetAutoUpdate(bool)` → `cfg.auto_update`, `save_config()`, reschedule.
  * `CheckForUpdates` → `Updater::check_now`.
  * `InstallUpdate { stop_streams: bool }` → refuses (message "Stop sharing
    and watching first, or confirm the update") if a share or watch is active
    and `stop_streams` is false; otherwise starts download/verify/stage, and
    remembers whether this was "Update anyway" during a stream
    (`update_confirmed`). In `ReadyToRestart` the same command is
    "Restart now" (same confirmation rule). While a check runs the Update
    button is disabled and `Updater::install` answers with a message instead
    of doing nothing.
  * `DismissUpdate(String)` → `cfg.update_dismissed = version`,
    `save_config()` (banner hidden for this version only; a newer one shows
    again; settings always show it).
* `Config` additions (config.rs, `#[serde(default)]` already on the struct):
  * `auto_update: bool` — default `true` (in `Default for Config`, so old
    files without the key get `true`).
  * `update_dismissed: String` — default empty.
* `CoreOptions` gets `pub updates: Option<UpdateOptions>`. `None` disables
  all update network access. Every existing `CoreOptions { .. }` literal
  (main.rs, `crates/mvid-app/tests/core_*.rs`, `crates/mvid-e2e/tests/*.rs`,
  `crates/mvid-e2e/examples/demo_peer.rs`) gets `updates: None`; only
  `main.rs` passes `Some(UpdateOptions::production(install_kind))`, and only
  when not `--headless`. So tests and headless/e2e runs never contact GitHub
  even though `auto_update` defaults to true.
* `Core` fields: `updater: Updater`, `update_rx:
  mpsc::UnboundedReceiver<UpdateEvent>`.
* `run()` `select!` gets `Some(ev) = self.update_rx.recv() => self.on_update(ev)`,
  and `next_deadline()` includes `self.updater.next_wake()`; `on_timeout`
  calls `self.updater.poll(now, &self.cfg)` which may spawn a check.
* `ViewModel` gets `pub update: UpdateView` (it derives `PartialEq`, so
  progress updates repaint only when the numbers change; progress events are
  throttled to 10/s in the download task). `publish()` sets
  `vm.update = self.updater.view(&self.cfg)` (computes `dismissed`).
* Streaming check: `!self.local.is_empty()` or any active watch
  (`vm.watches`, `sfu_wanted`) or relaying.
* `on_update(Staged(Ok(post_exit)))`: the updater keeps the `PostExit` and
  goes to `ReadyToRestart`. The download may have taken minutes since the
  click, so the core checks `streaming()` again: if something is shared,
  watched or relayed now and the click was not "Update anyway", it stays
  `ReadyToRestart` (message: click "Restart now" when done; banner shows
  "mvid X is installed." + **Restart now**, even if the version was
  dismissed). Otherwise (`restart_for_update`): `*self.shared.post_exit.lock()
  = Some(post_exit)`, status `Restarting`, message "Restarting to finish the
  update…", `self.quit_requested = true`. The normal shutdown then runs
  (streams stopped, `Bye` to the plugin, window closed via `shared.quit`).
* Quitting normally while `ReadyToRestart`: `Updater::shutdown` returns
  `PostExit::without_relaunch()` — nothing on macOS/Linux (the app was
  already replaced; the next start runs the new version), the installer
  without `/MVIDRELAUNCH=1` on Windows — and the core puts it in
  `shared.post_exit` if nothing else is there.
* `shutdown()` aborts a running update task and removes its temp dir (a
  download in progress is discarded; a staged macOS/Linux replacement is
  already complete and atomic at that point, see §5). Once `Staged(Ok)`
  arrived, the temp dir belongs to the post-exit step and is left alone (the
  Windows installer runs from it; `cleanup_stale` removes it at a later
  start).
* `Shared` gets `pub post_exit: Mutex<Option<PostExit>>`.

### 4.7 main.rs

* Before `core::spawn`: `let install = update::install::detect()` (reads
  `current_exe`, env), only when not headless; also
  `update::install::cleanup_stale(&install)` (best effort: old
  `mvid-update-*` temp dirs > 1 day, leftover `.mvid-update-*` staging dirs
  next to the bundle / `.mvid-app.new-*` next to the binary).
* After the window closed, the core finished and `finish(rt)` ran:
  `if let Some(p) = shared.post_exit.lock().take() { update::run_post_exit(p) }`
  (needs a clone of `handle.shared` kept before `eframe::run_native`).
  `run_post_exit` spawns the helper/installer detached and returns; `main`
  then returns its exit code.
* Debug builds only (`cfg(debug_assertions)`): `MVID_UPDATE_API=<url>`
  overrides `api_latest`/`api_list` and allows `http://127.0.0.1`/`localhost`
  for manual testing against a local server. Release builds ignore it.

### 4.8 UI (ui.rs)

**Settings (basic part of `settings_ui`)**, a new section after
"Starting mvid":

```
Updates
[x] Check for mvid updates automatically      [Check now]
    mvid 0.3.0 is available.  [Update]  Release notes
    (or: mvid is up to date (0.2.0). / Checking… / Downloading 12.3 of 41.0 MB… /
     Installing… / Restarting… / ⚠ <error>)
    When this is on, mvid asks GitHub for a new version when it starts and every
    few hours. When it is off, mvid never contacts GitHub by itself; "Check now"
    still works.
```

* Checkbox → `SetAutoUpdate`. **Check now** disabled while Checking /
  Downloading / Installing / ReadyToRestart / Restarting. **Update** is
  disabled while Checking.
* `UpdateAction::Link { why }`: no **Update** button; shows `why` and a
  hyperlink "Download mvid X.Y.Z" to `notes_url`.
* Links use `ui.hyperlink_to` (egui-winit opens the browser via `webbrowser`,
  already in the tree).

**Banner (main window)**: an `egui::Panel::top("update")` drawn right after
the `top` panel when `vm.update.available.is_some() && !vm.update.dismissed`
(or while Downloading/Installing/Restarting/Failed-after-Update):

```
mvid 0.3.0 is available.   [Update]   Release notes   [×]
```

* `×` → `DismissUpdate(version)`.
* **Update** while sharing/watching: inline confirmation in the banner (no
  modal): "Updating restarts mvid and stops your share and the videos you
  watch. [Update anyway] [Later]". "Update anyway" sends
  `InstallUpdate { stop_streams: true }`. Without active streams the click
  sends `InstallUpdate { stop_streams: false }` directly. The settings
  window has the same confirmation; it shows only where the button was
  clicked (banner or settings), and a click in settings does not reopen a
  dismissed banner.
* Downloading shows a small `egui::ProgressBar`. Nothing is modal; the window
  keeps working during check and download. Only "Restarting" closes it.

### 4.9 Install-type detection (install.rs)

```rust
pub enum InstallKind {
    MacBundle { bundle: PathBuf },             // …/mvid.app, writable parent
    WindowsInstaller { exe: PathBuf, dir: PathBuf, all_users: bool },
    LinuxBinary { exe: PathBuf },              // writable dir
    LinkOnly { why: String },
}
pub fn detect() -> InstallKind;                // reads current_exe + env, calls the pure fns
pub fn classify_macos(exe: &Path, parent_writable: bool, read_only_volume: bool) -> InstallKind;
pub fn classify_windows(exe: &Path, has_uninstaller: bool, local_app_data: Option<&Path>,
                        program_files: &[PathBuf]) -> InstallKind;
pub fn classify_linux(exe: &Path, env: &LinuxEnv, dir_writable: bool) -> InstallKind;
```

`detect()` is the only place that reads `current_exe()`; it is called from
`main.rs` only. Everything that writes takes explicit paths from
`InstallKind`, so **tests can never replace a real installed app**: they
construct `InstallKind` with temp-dir paths, and `UpdateOptions` in tests is
built from those.

## 5. Platform installs

### 5.1 macOS (`mvid-<v>-macos.zip`)

Detection (`classify_macos`):

* `current_exe` canonicalized (macOS/Linux only; see 5.2 for Windows); bundle = `…/X.app` when the path is
  `X.app/Contents/MacOS/mvid-app` (reuse `autostart::bundle_of`, made
  `pub(crate)`). Not in a bundle (cargo run, dev binary) → `LinkOnly`.
* Path contains `/AppTranslocation/` (Gatekeeper App Translocation: a
  quarantined app opened from Downloads runs from a random read-only mount) →
  `LinkOnly { why: "Move mvid to the Applications folder, open it from there, then update." }`.
* Read-only volume (`statfs` `MNT_RDONLY`, e.g. run from the DMG/zip mount)
  or parent directory not writable (`access(parent, W_OK)`, e.g. a standard
  user and `/Applications` owned by an admin) → `LinkOnly`.

Staging and swap (`spawn_blocking`):

1. `staging = <parent>/.mvid-update-<pid>-<rand>/` (same volume as the
   bundle, so renames are atomic and need no copy); `ditto -x -k <zip>
   <staging>/new`. Hidden name so Finder/Launch Services ignore it.
2. Checks on `<staging>/new`: exactly one entry `mvid.app`, a real directory
   (not a symlink); `Contents/Info.plist` exists;
   `plutil -extract CFBundleShortVersionString raw` equals the release's
   numeric version (`X.Y.Z`; `bundle-macos-app.sh` strips the pre-release
   part); `Contents/MacOS/mvid-app` is a regular executable file;
   `Contents/MacOS/mvid-app --version` (10 s timeout) prints
   `mvid-app <v>` (proves it launches on this macOS/arch before we commit);
   `codesign --verify --strict <new>` succeeds. If the running bundle has a
   Team ID (`codesign -dv` → `TeamIdentifier=`), the new one must have the
   same one (no silent switch from a Developer ID build to an ad-hoc one).
3. Swap: `renamex_np(new, bundle, RENAME_SWAP)` — atomic exchange; afterwards
   the old bundle sits at `<staging>/new/mvid.app`. When `RENAME_SWAP` is not
   supported (`ENOTSUP`/`EINVAL`, e.g. exFAT or SMB volumes): `rename(bundle,
   <staging>/old.app)`, `rename(new, bundle)`; if the second rename fails,
   rename the old one back and report the error.
4. `rm -rf <staging>` best effort (files owned by another user may stay;
   cleaned at the next start or left hidden).
5. If the bundle name is not `mvid.app` (user renamed it), keep the user's
   name: we swap into the existing path, whatever it is called.
6. `PostExit::Relaunch { path: bundle, macos_open: true }`.

Relaunch (`run_post_exit`), a detached helper so it starts after we are gone
(two instances would both claim the plugin's discovery socket):

```
/bin/sh -c 'i=0; while kill -0 "$1" 2>/dev/null && [ $i -lt 150 ]; do sleep 0.2; i=$((i+1)); done; exec /usr/bin/open -n "$2"' mvid-relaunch <our pid> <bundle>
```

Spawned with `process_group(0)`, stdin/stdout/stderr null. Arguments are
positional (`$1`, `$2`), never interpolated into the script. The relaunched
app has no launch target and finds the plugin through its discovery file,
like a manual start.

Code signing / Gatekeeper / TCC:

* Our download has no `com.apple.quarantine` attribute (only apps with
  `LSFileQuarantineEnabled` or browsers set it) and `ditto` creates none, so
  Gatekeeper does not assess or translocate the new bundle; it starts without
  a prompt whether notarized or ad-hoc signed. The new bundle keeps its own
  release-time signature (we never re-sign).
* **TCC (Screen Recording, Camera, Microphone/Audio capture)** is tied to the
  code signature's designated requirement. Developer ID builds: the
  requirement (bundle id + team) is unchanged, permissions survive. Ad-hoc
  builds (releases without signing secrets): the requirement is the cdhash,
  which changes with every build, so macOS asks again (or the old entry shows
  as on but does not apply; the user may need to remove and re-add mvid in
  System Settings). `docs/USER.md` says this; the post-update start could
  show a one-line hint when `codesign -dv` says ad-hoc (optional).
* Launch Services picks up the new `Info.plist` (URL scheme) on `open`.

Failure modes: download/sha errors (nothing changed); ditto failure or a
check failing (staging deleted, nothing changed); swap failure (old bundle
restored or untouched); relaunch failure (the update is installed; the user
starts mvid by hand). The running process keeps running from the old,
already-mapped binary until it quits, which is fine because it is a single
executable.

### 5.2 Windows (`mvid-app-<v>-setup.exe`)

Detection (`classify_windows`):

* The Inno installer puts `unins000.exe` (+ `.dat`; `unins001.exe` … if
  several) next to `mvid-app.exe`; the portable zip has none. No
  `unins*.exe` + `unins*.dat` in the exe's directory → `LinkOnly { why:
  "This copy was not installed with the mvid installer." }`.
* `current_exe` is **not** canonicalized on Windows: `canonicalize` returns a
  verbatim `\\?\C:\…` path, which would never match `%ProgramFiles%` (an
  all-users install would be run with `/CURRENTUSER`) and would reach Inno
  as `/DIR=\\?\…`. `classify_windows` also strips the prefix itself
  (`strip_verbatim`: `\\?\C:\x` → `C:\x`, `\\?\UNC\srv\share` →
  `\\srv\share`); a verbatim path with no plain form (volume GUID) →
  `LinkOnly`.
* `all_users`: the exe's directory is under `%ProgramFiles%`,
  `%ProgramW6432%` or `%ProgramFiles(x86)%`; otherwise per-user (default
  `%LOCALAPPDATA%\Programs\mvid`). (The registry hint `HKCU\Software\mvid\AppPath`
  needs the `Win32_System_Registry` feature and is not required.)
* App not built for x86_64 → `LinkOnly` (only an x64 installer exists).

Install:

1. The verified installer stays in `<tmp>\mvid-update-<rand>\` (the
   installer must exist after we exit; the directory is removed at a later
   start by `cleanup_stale`).
2. `PostExit::RunInstaller { exe, args }` with (pure, unit-tested builder):
   `/SILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS
   /CURRENTUSER|/ALLUSERS "/DIR=<current dir>" /MVIDRELAUNCH=1`.
   `/DIR` and the matching privilege mode keep the upgrade in the same place
   (Inno looks up the previous install under HKCU or HKLM depending on the
   mode; a per-user run over an all-users install would otherwise create a
   second copy). `/ALLUSERS` makes Inno ask for elevation (UAC) itself; the
   user clicked Update, so a prompt is expected.
3. `run_post_exit` starts it with `CreateProcess` semantics via
   `std::process::Command` (+ `CREATE_NEW_PROCESS_GROUP`, `DETACHED_PROCESS`
   through `CommandExt::creation_flags`) as the very last thing before
   `main` returns, so `mvid-app.exe` is unlocked a moment later. Our download
   carries no Mark-of-the-Web (`Zone.Identifier`), so SmartScreen does not
   intercept it; UAC (all-users only) shows "unknown publisher" until the
   installer is signed.

Changes to `packaging/windows/mvid-app.iss`:

```ini
[Setup]
; mvid's updater runs the installer silently while mvid is closing: let Restart
; Manager close a copy that is still running, but do not restart it through
; Restart Manager (the [Run] entry below relaunches it).
CloseApplications=yes
RestartApplications=no
; (UsePreviousAppDir=yes is the default and keeps upgrades in place.)

[Run]
; Relaunch after an update started from inside mvid (/MVIDRELAUNCH=1 only), not
; after a normal or admin silent install. As the original user when elevated.
Filename: "{app}\{#AppExe}"; Flags: nowait runasoriginaluser; Check: RelaunchRequested

[Code]
function RelaunchRequested: Boolean;
begin
  Result := ExpandConstant('{param:MVIDRELAUNCH|0}') = '1';
end;
```

and the comment "No [Run] section: the app is not auto-started" is updated
accordingly. `packaging/windows/README.md` documents `/MVIDRELAUNCH=1`.

Failure modes: exe still locked (we did not exit in time) → Restart Manager
closes it (`/CLOSEAPPLICATIONS`); UAC declined (all-users) → the installer
exits, the old version stays installed, mvid is closed (the user starts it
again; we say this in the confirmation text for all-users installs); installer
fails → Inno's own error, old version stays (Inno replaces files only during
the install step and rolls back on failure). The app cannot report any of
this after exiting; the next start's check shows the old version again.

### 5.3 Linux (`mvid-app-<v>-linux-x86_64.tar.gz`)

Detection (`classify_linux`), `LinkOnly` when:

* `APPIMAGE` is set, or the exe is under `/tmp/.mount_` (AppImage: has its
  own update mechanism and a read-only mount);
* `/.flatpak-info` exists or `SNAP` is set;
* the exe is under `/usr/` but not `/usr/local/` (package-manager owned);
* the exe's directory is not writable (`access(dir, W_OK)`), e.g.
  `/usr/local/bin` owned by root;
* the architecture is not x86_64 (no other Linux app asset exists).

The exe path is captured once at start (`current_exe()` reads
`/proc/self/exe`, which ends in ` (deleted)` after a replacement).

Install (`spawn_blocking`):

1. Stream the verified `.tar.gz` through `flate2::read::GzDecoder` into
   `tar_reader::extract_one(reader, "mvid-app-<v>-linux-x86_64/mvid-app",
   max = 512 MiB, out)`: accepts ustar/GNU headers, regular-file type `0`/NUL
   only, skips other members (incl. `x`/`g` pax and `L` long-name headers),
   checks header checksums; the output file is
   `<dir>/.mvid-app.new-<pid>` opened with `O_CREAT|O_EXCL`, mode 0755.
   No other member is ever written, so path traversal cannot happen.
2. `fsync`, check the ELF magic, run `<new> --version` (10 s timeout) and
   require `mvid-app <v>` (catches a binary that cannot start here, e.g. a
   too-old glibc, before replacing anything).
3. `rename(new, exe)` — atomic; the running process keeps its open inode.
   Keep the original file's mode if it differs from 0755 (owner bits).
4. `PostExit::Relaunch { path: exe, macos_open: false }`: the same
   `/bin/sh` helper with `exec "$2"` instead of `open -n`, `process_group(0)`,
   null stdio, inheriting our environment (`DISPLAY`, `WAYLAND_DISPLAY`, …).

Failure modes: unwritable directory (detected up front → link); extraction or
`--version` failure (temp file removed, nothing changed); rename failure
(temp file removed). The `.desktop` file is not touched.

## 6. Security summary

| Threat | Measure |
|---|---|
| Network attacker | HTTPS only (`https_only`, plugin client refuses `http`), webpki roots, host allowlist for every redirect hop (app) / no redirects except to `api.github.com` (plugin) |
| Lookalike/odd URLs in the API JSON | Download URLs must equal `expected_download_url(tag, name)`; `html_url` must be on `github.com/GameOneDev/mvid/releases/`; asset names are computed from the tag, never taken from the JSON |
| Corrupt or truncated download | Exact size (API `size`, `Content-Length`), `SHA256SUMS` required and matched; asset ≤ 512 MiB, API ≤ 1 MiB, sums ≤ 64 KiB |
| Downgrade / replay of an old release | Only strictly newer SemVer; drafts ignored; prereleases only for prerelease users |
| Archive tricks | macOS: extract into a fresh private staging dir, require exactly `mvid.app` (not a symlink); Linux: one named regular file only; Windows: no extraction |
| Broken new build | `--version` run of the new executable, bundle version + `codesign --verify` (+ same Team ID) on macOS, before anything is replaced |
| Shell injection | No shell strings built from data: `Command` with args; the relaunch helper takes paths as positional parameters |
| Temp-file races | Random dir names, mode 0700 (unix), `O_EXCL` files, staging on the same volume as the target |
| Privacy | Fixed User-Agent (`mvid-plugin`, `mvid-app/<ver>`), no cookies/auth/IDs; auto checks only with `auto_update` on (app) or Mumble's option on (plugin) |
| Plugin inside Mumble | No panics across FFI (`guard`), bounded wait (5 s), no persistent threads, no signal handlers, no process-wide TLS provider; library pinned if a helper thread outlives the wait |

What `SHA256SUMS` does **not** protect against: someone who can publish a
release on `GameOneDev/mvid` (or GitHub itself) controls both the asset and its
checksum. The plugin path (Mumble's downloader) has no checksum at all, only
HTTPS to `github.com` and whatever redirects Mumble follows. See §10.

## 7. Documentation changes

* `docs/USER.md`
  * Settings list: "**Check for mvid updates automatically**" (on by
    default) with **Check now**; what it sends (an anonymous request to
    GitHub, which sees your IP address) and when (at start and every few
    hours; never when off).
  * New section **Updates**: the plugin (Mumble → Settings → Plugins →
    "Automatically download and install plugin updates", off by default;
    Mumble checks when it starts and asks before installing; otherwise install
    the new `.mumble_plugin` by hand), the app (banner, Update, what happens
    on each OS, when you get a link instead: portable zip, AppImage/distro
    packages, a read-only location, not in Applications on macOS), that
    updating stops shares/watches and restarts mvid, and the macOS permissions
    note for ad-hoc signed builds.
  * Configuration table: `auto_update`, `update_dismissed`.
* `docs/ARCHITECTURE.md`: plugin section — `mumble_hasUpdate` /
  `mumble_getUpdateDownloadURL`, the short-lived check thread, `https.rs`;
  app section — `update/` module, the post-exit step in `main.rs`, and that
  the app talks to `api.github.com`/`github.com` (only for updates).
* `docs/DEVELOPING.md`: "Packaging and release" — asset names/layout and
  `SHA256SUMS` are a contract the updaters depend on; drafts/prerelease rules;
  testing the updater (`MVID_UPDATE_API` in debug builds, local server).
* `.github/workflows/release.yml`: comment near the asset names and the
  checksum step pointing at this contract (no behaviour change).
* `packaging/windows/mvid-app.iss` + README (§5.2).

## 8. Test plan

No test contacts GitHub. Network tests use a local server on `127.0.0.1`
(tokio `TcpListener` with a hand-written HTTP/1.1 responder for the app;
a `rustls` server with an `rcgen` certificate for the plugin's HTTPS client).
No test calls `install::detect()` or `run_post_exit()`; install tests run on
temp-dir paths only.

`mvid_proto::release` (unit):

* parse a captured-shape release JSON (fixture written by hand: assets, tag,
  html_url, draft/prerelease flags, unknown fields); reject draft, bad tag
  (`0.2.0`, `v0.2`, `vfoo`), oversize/invalid JSON.
* `is_newer` / `pick_update`: equal, older, newer; stable current ignores
  `0.3.0-rc.1`; prerelease current `0.3.0-rc.1` takes `0.3.0-rc.2` and
  `0.3.0`, newest wins; build metadata ignored.
* asset names for each `AppPlatform` and the plugin; `find_asset` rejects a
  URL on another host/repo/tag.
* `parse_sha256sums`: two spaces, `*name`, CRLF, upper-case hex, duplicates,
  bad hex length, path separators.

Plugin (unit, `crates/mvid-plugin`):

* `check_with` with a fake fetcher: update → URL; same version → none;
  prerelease release → none; missing asset → none; fetch error → none.
* Cache + exports: after a stubbed check (test hook that fills the cache),
  `mumble_getUpdateDownloadURL` returns the URL with `needsReleasing`, and
  `mumble_releaseResource` frees it exactly once (second release and foreign
  pointers are no-ops; run under Miri-friendly code, no double free);
  without a cached URL it returns the static empty string.
* Timeout: a fetcher that sleeps longer than an injected short timeout →
  `false` within the bound.
* A panicking fetcher → `false` (guard).
* `https::parse_response`: content-length, chunked (incl. extensions and
  trailers), EOF-terminated, truncated, oversize, 3xx to allowed/other host,
  404/403.
* `https::get_with` against a local rustls server (rcgen cert for
  `localhost`, custom root store): 200 JSON, chunked, slow server hitting the
  deadline, wrong certificate rejected, plain-HTTP server rejected.
* `ffi` test that the two new exports have the header's signatures (bindgen
  types), as for the existing exports.

App (unit):

* `auto_check_due` / `next_wake`: startup delay, interval, retry after
  error, disabled, busy, wall clock jump backwards, long sleep.
* `allowed_redirect`: allowed hosts, `http`, other host, port, userinfo.
* `classify_macos` (translocation path, not in a bundle, read-only,
  unwritable parent, normal), `classify_windows` (with/without `unins000.exe`
  in a temp dir; Program Files vs LocalAppData → `all_users`),
  `classify_linux` (AppImage env, flatpak marker passed in, `/usr/bin`,
  unwritable dir, normal).
* Inno argument builder (quoting of a dir with spaces, /ALLUSERS vs
  /CURRENTUSER).
* `tar_reader`: a tar built in the test (hand-written headers): finds the
  member; skips pax/long-name entries; rejects a symlink/hardlink member with
  that name, bad checksum, oversize; never writes another member.
* macOS only: swap in a temp dir with two fake bundles (Info.plist,
  `Contents/MacOS/mvid-app` = a tiny shell script printing `mvid-app <v>`,
  ad-hoc signed with `codesign -s -` in the test, skipped if `codesign` is
  missing): RENAME_SWAP path, fallback path (forced), failure restores the
  old bundle, version mismatch refused.
* Linux/unix: replace a fake executable in a temp dir; `--version` mismatch
  refused; temp file removed on failure.
* `Config`: old file without `auto_update` loads as `true`; round trip.

App (integration, `crates/mvid-app/tests/update_flow.rs`):

* Local server serving `/releases/latest`, `SHA256SUMS` and the asset
  (`allow_loopback_http`, URLs rewritten through test `UpdateOptions`; the
  `UpdateOptions::download_base` points at the local server, so
  `find_asset` accepts its URLs; production always uses `DOWNLOAD_BASE`):
  check → Available; download with progress events; SHA mismatch refused;
  missing `SHA256SUMS` refused; size mismatch refused; redirect to a
  disallowed host refused.
* Core-level: `core::spawn` with `updates: Some(test options)` whose
  `InstallKind` points into a temp dir (Linux-style fake binary on unix):
  `CheckForUpdates` → `vm.update.status == Available`; `InstallUpdate {
  stop_streams: false }` while a test-pattern share runs is refused; with
  `true` it ends in `Restarting`, sets `shared.post_exit`, and the core
  stops. `post_exit` is inspected, never run.
* `updates: None` (all existing tests): `CheckForUpdates` → `Failed("…not
  available in this run")`, and no connection is attempted.

Build/CI: `cargo build/clippy/test --offline` for `mvid-proto`,
`mvid-plugin`, `mvid-app` (`CARGO_TARGET_DIR=target-mvid-app`; on the exFAT
volume run `find target-mvid-app -name '._*' -delete` before clippy).
`cargo deny check` for the plugin's new dependencies.

Manual (before the first release that ships the updater, and when the
packaging changes):

* Plugin: Mumble with "Automatically download and install plugin updates" on,
  an older plugin installed, a published newer release → Mumble's dialog
  lists mvid, installs, the plugin reloads; with the option off, no request
  (check with a proxy/log).
* App per OS with `MVID_UPDATE_API` (debug build) pointing at a local server
  that serves real release artifacts from a `workflow_dispatch` run:
  macOS from `/Applications` (Developer ID and ad-hoc builds; check TCC
  prompts), from `~/Downloads` translocated (→ link), from a DMG (→ link);
  Windows per-user and all-users installer installs (UAC), portable zip
  (→ link), app busy sharing (confirmation); Linux tarball in `~/bin`
  (replace + relaunch), in `/usr/local/bin` as a normal user (→ link).
* The first real release after the updater ships: update from it to a
  test prerelease on a prerelease build, then to the next stable.

## 9. Implementation order

1. `mvid_proto::release` + tests.
2. Plugin `https.rs`, `update.rs`, exports, `mumble_releaseResource`, tests.
3. App `update/` pure parts (`mod.rs` decisions, `install.rs` classify,
   `tar_reader.rs`, Windows args) + tests.
4. App `http.rs` + integration tests with the local server.
5. Core/Config/ViewModel/UiCommand wiring, `main.rs` post-exit, UI
   (settings section + banner).
6. Platform install paths (macOS swap, Linux replace, Windows installer +
   `.iss` changes).
7. Docs (§7).

## 10. Open risks

1. **Plugin updates are off by default in Mumble** and Mumble verifies
   nothing beyond HTTPS + status code, and follows redirects to any host.
   Most users will update the plugin by hand; USER.md must say so.
2. **No signature beyond the release itself.** `SHA256SUMS` catches
   corruption, not a compromised GitHub account or CI. A detached signature
   (e.g. minisign key compiled into the app) would close this; out of scope.
3. **macOS ad-hoc builds lose TCC permissions on each update** (cdhash-based
   designated requirement). Signed + notarized releases avoid it.
4. **Windows all-users installs** need UAC; if declined, mvid has already
   closed. The installer is unsigned today (UAC shows "unknown publisher").
   Inno's silent `/CLOSEAPPLICATIONS` + `[Run]` relaunch must be verified on a
   real Windows machine (not testable offline here).
5. **GitHub CDN host changes**: asset downloads redirect to
   `release-assets.githubusercontent.com` (formerly
   `objects.githubusercontent.com`). A new host breaks app downloads (shown
   as an error with the release link) until the allowlist is updated.
6. **Rate limit** (60/h per IP, unauthenticated): users behind a shared NAT
   may see "try again later" on Check now.
7. **Plugin and app versions drift**: the app may update days before Mumble
   updates the plugin (or never, if the Mumble option is off). The
   plugin↔app IPC must stay compatible across at least one minor version in
   both directions (`docs/PROTOCOL.md` versioning); a breaking change needs a
   clear "update the plugin" message in the app.
8. **Plugin size and build**: `rustls` + `ring` + `webpki-roots` grow the
   `.mumble_plugin` by a few MB (universal macOS dylib counts twice), and
   `ring` adds a C/asm build step to every plugin job in `release.yml`
   (x86_64/arm64 Linux on ubuntu-22.04, macOS both arches, Windows MSVC);
   the app jobs already build it, but the plugin jobs must be checked once.
9. **Plugin DNS hang**: if `getaddrinfo` blocks past 5 s, the helper thread
   outlives `mumble_hasUpdate` and the library is pinned until Mumble exits
   (no crash, but "reload plugins" will not unload it).
10. **Asset contract**: renaming a release asset or changing the zip/tarball
    layout silently disables updates for all installed copies; the
    `release.yml` comment and DEVELOPING.md note are the only guard. A CI step
    that checks the produced asset names against `mvid_proto::release` (a
    tiny `cargo test`/script in the release job) would make it enforced.

## 11. Implementation notes (differences from the design above)

Where the code ended up differing, and why:

* **`mvid_proto::release` API.** `Release` has `prerelease_flag` (GitHub's
  flag) plus `is_prerelease()` (flag or SemVer pre-release part).
  `app_asset_name(v, platform)` returns a `String`; `AppPlatform::current()`
  is the `Option` (a build without a release asset gets `None`). Added
  `parse_tag`, `linux_tar_member`, `RELEASE_PAGE_PREFIX` and the
  `SHA256SUMS` constant. File names use the version without build metadata.
* **Platform of the app asset comes from `InstallKind`, not from
  `cfg!(target_os)`** (`InstallKind::platform()`): `detect()` only builds a
  `MacBundle`/`WindowsInstaller`/`LinuxBinary` on the matching OS and
  architecture anyway, and this lets the Linux install path (written for
  POSIX) be tested end to end on macOS too.
* **Missing `SHA256SUMS` is decided at check time**: such a release is
  offered as a link (with the reason) instead of an Update button that would
  then fail. The install task still requires the file and an entry for the
  asset.
* **`/releases/latest` answering 404** (no published release yet) counts as
  "up to date", not as an error.
* **`UpdateOptions`** also has `current` (the running version; tests pretend
  to be older, so they do not depend on the workspace version) and
  `temp_root` (where the private download folder is created; tests use a
  temp dir). `UpdateView` also carries `current` (for "mvid is up to date
  (X)"). `UpdateEvent` has an extra `Installing` step, and `Checked` boxes
  the found release (clippy: large enum variant).
* **`Updater::busy()` is status based** (Checking/Downloading/Installing/
  ReadyToRestart/Restarting), not based on the task handle, so the core never computes "no
  wake-up" in the moment between an event and the task ending.
* **Linux**: no separate ELF-magic check. The `--version` run of the
  extracted file already proves it starts here and is the stronger test;
  dropping the magic check lets the tests use a shell script as the binary.
  The install function is compiled on every unix for the same reason.
* **Windows detection** needs both `unins*.exe` and the matching
  `unins*.dat`. `classify_windows` takes the Program Files directories and an
  x86_64 flag (no `%LOCALAPPDATA%` parameter: everything not under Program
  Files is a per-user install). Paths are split by hand so the rules are the
  same on every OS (unit tests run on macOS/Linux too). Not run on Windows
  here: the `cfg(windows)` spawning code and the `.iss` changes are
  unverified until tried on a real machine.
* **Debug override**: besides `MVID_UPDATE_API`, debug builds read
  `MVID_UPDATE_DOWNLOAD_BASE` (the asset URL prefix of a local test release);
  release builds ignore both.
* **Plugin HTTPS client**: `get(url, deadline)` / `get_with(url, &ClientCfg,
  deadline)`; `ClientCfg` holds the TLS config, allowed hosts, required port
  and an optional fixed address (tests). A redirect is followed once and
  only to an allowed host on the same port.
* **Random names** for the private download/staging folders come from std's
  `RandomState` (no `rand` dependency); the folders are created exclusively
  with mode 0700, so the names need not be secret.
* **UI**: the Update confirmation ("Update anyway" / "Later", or "Restart
  anyway" in `ReadyToRestart`) is an inline row drawn only where it was
  asked for (banner or settings section); settings show the
  same Update / Download link / Release notes controls as the banner (but
  no dismiss).

