//! The release contract both updaters rely on (docs/design/auto-update.md §2).
//!
//! The Mumble plugin (through Mumble's plugin updater) and the companion app
//! (its own updater) read the latest published GitHub release of
//! `GameOneDev/mvid`. This module holds the pure parts: parsing GitHub's
//! release JSON, picking an update by SemVer, the asset names (computed from
//! the version, never taken from the JSON), the download URLs we accept, and
//! `SHA256SUMS` parsing. No I/O.
//!
//! **Asset names are a contract**: renaming one in `.github/workflows/release.yml`
//! (or changing the zip/tarball layout) breaks the updater of every installed
//! copy.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde::Deserialize;

pub use semver::Version;

/// `owner/name` of the GitHub repository releases come from.
pub const REPO: &str = "GameOneDev/mvid";
/// Latest published, non-prerelease release.
pub const API_LATEST: &str = "https://api.github.com/repos/GameOneDev/mvid/releases/latest";
/// Recent releases (prereleases included), for prerelease users.
pub const API_LIST: &str = "https://api.github.com/repos/GameOneDev/mvid/releases?per_page=20";
/// The page linked when we cannot (or may not) install an update ourselves.
pub const RELEASES_PAGE: &str = "https://github.com/GameOneDev/mvid/releases/latest";
/// Release pages (`html_url`) must start with this.
pub const RELEASE_PAGE_PREFIX: &str = "https://github.com/GameOneDev/mvid/releases/";
/// `browser_download_url` = `<DOWNLOAD_BASE>/<tag>/<name>`.
pub const DOWNLOAD_BASE: &str = "https://github.com/GameOneDev/mvid/releases/download";
/// Name of the checksum asset (`sha256sum -- *` over all other assets).
pub const SHA256SUMS: &str = "SHA256SUMS";

/// Why a release (or `SHA256SUMS`) was not accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReleaseError {
    #[error("invalid release JSON: {0}")]
    Json(String),
    #[error("release is a draft")]
    Draft,
    #[error("release tag {0:?} is not v<SemVer>")]
    BadTag(String),
    #[error("invalid SHA256SUMS: {0}")]
    Sums(String),
}

/// One downloadable file of a release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    /// `browser_download_url`.
    pub url: String,
    /// Size in bytes as GitHub reports it.
    pub size: u64,
}

/// A published release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// `v<version>`, exactly as GitHub has it.
    pub tag: String,
    /// The release page: the JSON's `html_url` when it is on our repository's
    /// releases, else [`RELEASES_PAGE`].
    pub html_url: String,
    /// GitHub's `prerelease` flag.
    pub prerelease_flag: bool,
    pub assets: Vec<Asset>,
}

impl Release {
    /// Marked prerelease on GitHub, or a SemVer pre-release version.
    pub fn is_prerelease(&self) -> bool {
        self.prerelease_flag || !self.version.pre.is_empty()
    }
}

#[derive(Deserialize)]
struct RawRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    assets: Vec<RawAsset>,
}

#[derive(Deserialize)]
struct RawAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// `v1.2.3[-pre][+build]` → the version.
pub fn parse_tag(tag: &str) -> Result<Version, ReleaseError> {
    tag.strip_prefix('v')
        .and_then(|v| Version::parse(v).ok())
        .ok_or_else(|| ReleaseError::BadTag(tag.to_string()))
}

fn convert(raw: RawRelease) -> Result<Release, ReleaseError> {
    if raw.draft {
        return Err(ReleaseError::Draft);
    }
    let version = parse_tag(&raw.tag_name)?;
    let html_url = raw
        .html_url
        .filter(|u| u.starts_with(RELEASE_PAGE_PREFIX) && !u.contains(['"', '\'', ' ', '\\']))
        .unwrap_or_else(|| RELEASES_PAGE.to_string());
    Ok(Release {
        version,
        tag: raw.tag_name,
        html_url,
        prerelease_flag: raw.prerelease,
        assets: raw
            .assets
            .into_iter()
            .map(|a| Asset {
                name: a.name,
                url: a.browser_download_url,
                size: a.size,
            })
            .collect(),
    })
}

/// One release object (`/releases/latest`). Unknown fields are ignored.
pub fn parse_release(json: &[u8]) -> Result<Release, ReleaseError> {
    let raw: RawRelease =
        serde_json::from_slice(json).map_err(|e| ReleaseError::Json(e.to_string()))?;
    convert(raw)
}

/// A release list (`/releases`): entries that are drafts or do not parse
/// are skipped.
pub fn parse_release_list(json: &[u8]) -> Result<Vec<Release>, ReleaseError> {
    let list: Vec<serde_json::Value> =
        serde_json::from_slice(json).map_err(|e| ReleaseError::Json(e.to_string()))?;
    Ok(list
        .into_iter()
        .filter_map(|v| serde_json::from_value::<RawRelease>(v).ok())
        .filter_map(|r| convert(r).ok())
        .collect())
}

/// `candidate` is strictly newer than `current` (build metadata ignored);
/// a pre-release candidate only counts with `allow_pre`.
pub fn is_newer(current: &Version, candidate: &Version, allow_pre: bool) -> bool {
    if !allow_pre && !candidate.pre.is_empty() {
        return false;
    }
    candidate.cmp_precedence(current) == Ordering::Greater
}

/// The newest release strictly newer than `current`. Prereleases only when
/// `current` is one itself.
pub fn pick_update<'a>(current: &Version, releases: &'a [Release]) -> Option<&'a Release> {
    let allow_pre = !current.pre.is_empty();
    releases
        .iter()
        .filter(|r| allow_pre || !r.is_prerelease())
        .filter(|r| is_newer(current, &r.version, allow_pre))
        .max_by(|a, b| a.version.cmp_precedence(&b.version))
}

/// `mvid-<v>.mumble_plugin`.
pub fn plugin_asset_name(v: &Version) -> String {
    format!("mvid-{}.mumble_plugin", bare(v))
}

/// The app builds a release publishes an updatable asset for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppPlatform {
    /// `mvid-<v>-macos.zip` (universal `mvid.app`).
    MacosUniversal,
    /// `mvid-app-<v>-setup.exe` (Inno Setup, x64).
    WindowsX64Setup,
    /// `mvid-app-<v>-linux-x86_64.tar.gz`.
    LinuxX86_64,
}

impl AppPlatform {
    /// The platform this build updates from, if any (e.g. a self-built
    /// aarch64 Linux app has no release asset).
    pub fn current() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::MacosUniversal)
        } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            Some(Self::WindowsX64Setup)
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Self::LinuxX86_64)
        } else {
            None
        }
    }
}

/// The version as it appears in file names (no build metadata).
fn bare(v: &Version) -> String {
    let mut s = format!("{}.{}.{}", v.major, v.minor, v.patch);
    if !v.pre.is_empty() {
        s.push('-');
        s.push_str(v.pre.as_str());
    }
    s
}

/// The app asset of `v` for `p`.
pub fn app_asset_name(v: &Version, p: AppPlatform) -> String {
    let v = bare(v);
    match p {
        AppPlatform::MacosUniversal => format!("mvid-{v}-macos.zip"),
        AppPlatform::WindowsX64Setup => format!("mvid-app-{v}-setup.exe"),
        AppPlatform::LinuxX86_64 => format!("mvid-app-{v}-linux-x86_64.tar.gz"),
    }
}

/// The executable inside the Linux tarball.
pub fn linux_tar_member(v: &Version) -> String {
    format!("mvid-app-{}-linux-x86_64/mvid-app", bare(v))
}

/// `<base>/<tag>/<name>`; production always passes [`DOWNLOAD_BASE`].
pub fn expected_download_url(base: &str, tag: &str, name: &str) -> String {
    format!("{}/{tag}/{name}", base.trim_end_matches('/'))
}

/// The asset named `name`, only if its URL is exactly
/// [`expected_download_url`]`(base, tag, name)`.
pub fn find_asset<'a>(r: &'a Release, base: &str, name: &str) -> Option<&'a Asset> {
    let want = expected_download_url(base, &r.tag, name);
    r.assets.iter().find(|a| a.name == name && a.url == want)
}

/// `SHA256SUMS` (`<64 hex>  <name>` or `<64 hex> *<name>` per line) →
/// name → digest. CRLF, upper-case hex and blank lines are accepted; a
/// malformed line, a name with a path separator, or a name listed twice with
/// different digests is an error.
pub fn parse_sha256sums(text: &str) -> Result<BTreeMap<String, [u8; 32]>, ReleaseError> {
    let mut out = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let bad = |why: &str| ReleaseError::Sums(format!("line {}: {why}", i + 1));
        let (hex, rest) = line.split_at_checked(64).ok_or_else(|| bad("too short"))?;
        let digest = decode_hex32(hex).ok_or_else(|| bad("bad digest"))?;
        let name = rest
            .strip_prefix("  ")
            .or_else(|| rest.strip_prefix(" *"))
            .ok_or_else(|| bad("expected two spaces or ' *' after the digest"))?;
        if name.is_empty() || name.contains(['/', '\\']) {
            return Err(bad("bad file name"));
        }
        match out.get(name) {
            Some(d) if *d != digest => return Err(bad("file listed twice")),
            _ => {
                out.insert(name.to_string(), digest);
            }
        }
    }
    Ok(out)
}

fn decode_hex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (nib(b[2 * i])? << 4) | nib(b[2 * i + 1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn release_json(tag: &str, draft: bool, pre: bool) -> String {
        let ver = tag.trim_start_matches('v');
        format!(
            r#"{{
  "url": "https://api.github.com/repos/GameOneDev/mvid/releases/1",
  "html_url": "https://github.com/GameOneDev/mvid/releases/tag/{tag}",
  "id": 1, "tag_name": "{tag}", "name": "mvid {ver}", "draft": {draft},
  "prerelease": {pre}, "author": {{"login": "x"}}, "body": "notes",
  "assets": [
    {{"name": "mvid-{ver}.mumble_plugin", "size": 123, "content_type": "application/zip",
      "browser_download_url": "https://github.com/GameOneDev/mvid/releases/download/{tag}/mvid-{ver}.mumble_plugin"}},
    {{"name": "SHA256SUMS", "size": 400,
      "browser_download_url": "https://github.com/GameOneDev/mvid/releases/download/{tag}/SHA256SUMS"}},
    {{"name": "mvid-{ver}-macos.zip", "size": 999,
      "browser_download_url": "https://evil.example/GameOneDev/mvid/releases/download/{tag}/mvid-{ver}-macos.zip"}}
  ]
}}"#
        )
    }

    #[test]
    fn parses_a_release() {
        let r = parse_release(release_json("v0.2.0", false, false).as_bytes()).unwrap();
        assert_eq!(r.version, v("0.2.0"));
        assert_eq!(r.tag, "v0.2.0");
        assert_eq!(
            r.html_url,
            "https://github.com/GameOneDev/mvid/releases/tag/v0.2.0"
        );
        assert!(!r.is_prerelease());
        assert_eq!(r.assets.len(), 3);
        let a = find_asset(&r, DOWNLOAD_BASE, &plugin_asset_name(&r.version)).unwrap();
        assert_eq!(a.size, 123);
        assert_eq!(
            a.url,
            "https://github.com/GameOneDev/mvid/releases/download/v0.2.0/mvid-0.2.0.mumble_plugin"
        );
        // Lookalike URL on another host.
        let mac = app_asset_name(&r.version, AppPlatform::MacosUniversal);
        assert!(r.assets.iter().any(|a| a.name == mac));
        assert!(find_asset(&r, DOWNLOAD_BASE, &mac).is_none());
        // Another base (tests) or tag does not match either.
        assert!(find_asset(&r, "http://127.0.0.1:1/dl", "SHA256SUMS").is_none());
        assert!(find_asset(&r, DOWNLOAD_BASE, "SHA256SUMS").is_some());
    }

    #[test]
    fn rejects_drafts_bad_tags_and_bad_json() {
        assert_eq!(
            parse_release(release_json("v0.2.0", true, false).as_bytes()),
            Err(ReleaseError::Draft)
        );
        for tag in ["0.2.0", "v0.2", "vfoo", "v", "V0.2.0"] {
            assert!(
                matches!(
                    parse_release(release_json(tag, false, false).as_bytes()),
                    Err(ReleaseError::BadTag(_))
                ),
                "{tag}"
            );
        }
        assert!(matches!(
            parse_release(b"not json"),
            Err(ReleaseError::Json(_))
        ));
        assert!(matches!(parse_release(b"{}"), Err(ReleaseError::Json(_))));
    }

    #[test]
    fn foreign_html_url_is_replaced() {
        let j = release_json("v0.2.0", false, false).replace(
            "https://github.com/GameOneDev/mvid/releases/tag/v0.2.0",
            "https://evil.example/x",
        );
        assert_eq!(parse_release(j.as_bytes()).unwrap().html_url, RELEASES_PAGE);
    }

    #[test]
    fn prerelease_flag_and_version() {
        let r = parse_release(release_json("v0.3.0-rc.1", false, false).as_bytes()).unwrap();
        assert!(r.is_prerelease());
        let r = parse_release(release_json("v0.3.0", false, true).as_bytes()).unwrap();
        assert!(r.is_prerelease());
    }

    #[test]
    fn list_skips_bad_entries() {
        let j = format!(
            "[{}, {}, {}, {{\"x\": 1}}]",
            release_json("v0.2.0", false, false),
            release_json("v0.3.0", true, false),
            release_json("nope", false, false)
        );
        let l = parse_release_list(j.as_bytes()).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].version, v("0.2.0"));
        assert!(parse_release_list(b"{}").is_err());
    }

    fn rel(s: &str, flag: bool) -> Release {
        Release {
            version: v(s),
            tag: format!("v{s}"),
            html_url: RELEASES_PAGE.into(),
            prerelease_flag: flag,
            assets: Vec::new(),
        }
    }

    #[test]
    fn version_rules() {
        assert!(!is_newer(&v("0.2.0"), &v("0.2.0"), false));
        assert!(!is_newer(&v("0.2.0"), &v("0.1.9"), false));
        assert!(is_newer(&v("0.2.0"), &v("0.2.1"), false));
        assert!(!is_newer(&v("0.2.0"), &v("0.3.0-rc.1"), false));
        assert!(is_newer(&v("0.2.0"), &v("0.3.0-rc.1"), true));
        assert!(is_newer(&v("0.3.0-rc.1"), &v("0.3.0"), false));
        // Build metadata is ignored.
        assert!(!is_newer(&v("0.2.0+a"), &v("0.2.0+b"), false));

        let all = [
            rel("0.2.0", false),
            rel("0.3.0-rc.1", true),
            rel("0.3.0-rc.2", true),
            rel("0.2.5", false),
            rel("0.1.0", false),
        ];
        // Stable users never get prereleases.
        assert_eq!(
            pick_update(&v("0.2.0"), &all).map(|r| r.version.to_string()),
            Some("0.2.5".into())
        );
        assert!(pick_update(&v("0.2.5"), &all).is_none());
        // Prerelease users get the newest.
        assert_eq!(
            pick_update(&v("0.3.0-rc.1"), &all).map(|r| r.version.to_string()),
            Some("0.3.0-rc.2".into())
        );
        let with_final = [rel("0.3.0-rc.2", true), rel("0.3.0", false)];
        assert_eq!(
            pick_update(&v("0.3.0-rc.1"), &with_final).map(|r| r.version.to_string()),
            Some("0.3.0".into())
        );
        // A stable version marked prerelease on GitHub is skipped for stable users.
        assert!(pick_update(&v("0.2.0"), &[rel("0.4.0", true)]).is_none());
    }

    #[test]
    fn asset_names() {
        let x = v("1.2.3-rc.1+build.5");
        assert_eq!(plugin_asset_name(&x), "mvid-1.2.3-rc.1.mumble_plugin");
        assert_eq!(
            app_asset_name(&x, AppPlatform::MacosUniversal),
            "mvid-1.2.3-rc.1-macos.zip"
        );
        assert_eq!(
            app_asset_name(&x, AppPlatform::WindowsX64Setup),
            "mvid-app-1.2.3-rc.1-setup.exe"
        );
        assert_eq!(
            app_asset_name(&x, AppPlatform::LinuxX86_64),
            "mvid-app-1.2.3-rc.1-linux-x86_64.tar.gz"
        );
        assert_eq!(
            linux_tar_member(&v("0.2.0")),
            "mvid-app-0.2.0-linux-x86_64/mvid-app"
        );
        assert_eq!(
            expected_download_url("http://h/", "v1", "n"),
            "http://h/v1/n"
        );
    }

    #[test]
    fn sha256sums() {
        let a = "ab".repeat(32);
        let b = "CD".repeat(32);
        let text = format!("{a}  mvid-0.2.0.mumble_plugin\r\n\n{b} *mvid-0.2.0-macos.zip\n");
        let m = parse_sha256sums(&text).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m["mvid-0.2.0.mumble_plugin"], [0xab; 32]);
        assert_eq!(m["mvid-0.2.0-macos.zip"], [0xcd; 32]);
        // Same entry twice is fine, different digests are not.
        assert!(parse_sha256sums(&format!("{a}  x\n{a}  x\n")).is_ok());
        assert!(parse_sha256sums(&format!("{a}  x\n{}  x\n", "00".repeat(32))).is_err());
        assert!(parse_sha256sums(&format!("{}  x\n", "ab".repeat(31))).is_err());
        assert!(parse_sha256sums(&format!("{}  x\n", "zz".repeat(32))).is_err());
        assert!(parse_sha256sums(&format!("{a} x\n")).is_err());
        assert!(parse_sha256sums(&format!("{a}  a/b\n")).is_err());
        assert!(parse_sha256sums(&format!("{a}  a\\b\n")).is_err());
        assert!(parse_sha256sums(&format!("{a}  \n")).is_err());
        assert!(parse_sha256sums("").unwrap().is_empty());
    }
}
