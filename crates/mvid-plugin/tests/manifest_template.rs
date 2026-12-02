//! `packaging/plugin/manifest.xml.in` must agree with the plugin: the
//! `<swimble>` block lists exactly the capabilities `swimble_plugin_attach`
//! requests (Swimble's trust sheet shows the manifest list before the first
//! enable and the attach-time list afterwards), and the engine component sits
//! where the engine loader looks for it.

use mvid_plugin::ffi_swimble as sw;
use mvid_plugin::swimble::REQUESTED_CAPS;

/// Swimble's manifest names of the capabilities (Swimble PLUGINS.md,
/// "Capabilities"; `CAPABILITY_NAMES` in its `plugin_host/ext/abi.rs`).
const CAP_NAMES: &[(u64, &str)] = &[
    (sw::SWIMBLE_CAP_UI, "ui"),
    (sw::SWIMBLE_CAP_STORAGE, "storage"),
    (sw::SWIMBLE_CAP_SECRETS, "secrets"),
    (sw::SWIMBLE_CAP_NOTIFY, "notify"),
    (sw::SWIMBLE_CAP_PROMPTS, "prompts"),
    (sw::SWIMBLE_CAP_VIDEO, "video"),
    (sw::SWIMBLE_CAP_CAPTURE_SCREEN, "capture_screen"),
    (sw::SWIMBLE_CAP_CAPTURE_CAMERA, "capture_camera"),
    (sw::SWIMBLE_CAP_CAPTURE_AUDIO, "capture_audio"),
    (sw::SWIMBLE_CAP_MULTI_CONNECTION, "multi_connection"),
];

/// The template after its leading XML comment.
fn template() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/plugin/manifest.xml.in"
    );
    let xml = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    xml.split_once("-->")
        .expect("template has a leading comment")
        .1
        .to_string()
}

/// Text of every `<tag ...>text</tag>` element on its own line.
fn elements(xml: &str, tag: &str) -> Vec<String> {
    let close = format!("</{tag}>");
    xml.lines()
        .map(str::trim)
        .filter(|l| l.starts_with(&format!("<{tag}")) && l.ends_with(&close))
        .map(|l| {
            let start = l.find('>').expect("element") + 1;
            l[start..l.len() - close.len()].to_string()
        })
        .collect()
}

#[test]
fn permissions_match_requested_caps() {
    let xml = template();
    let mut listed = elements(&xml, "permission");
    listed.sort();
    let mut requested: Vec<String> = CAP_NAMES
        .iter()
        .filter(|(bit, _)| REQUESTED_CAPS & bit != 0)
        .map(|(_, name)| (*name).to_string())
        .collect();
    requested.sort();
    let named: u64 = CAP_NAMES.iter().map(|(bit, _)| bit).fold(0, |a, b| a | b);
    assert_eq!(
        REQUESTED_CAPS & !named,
        0,
        "REQUESTED_CAPS has a bit this test cannot name; extend CAP_NAMES"
    );
    assert_eq!(
        listed, requested,
        "manifest.xml.in <permission> entries must equal REQUESTED_CAPS"
    );
}

#[test]
fn engine_component_matches_the_loader() {
    let xml = template();
    let components = elements(&xml, "component");
    assert_eq!(components, ["swimble/libmvid_engine.dylib"]);
    let line = xml
        .lines()
        .find(|l| l.trim_start().starts_with("<component"))
        .expect("component line");
    for attr in [
        r#"id="engine""#,
        r#"os="macos""#,
        r#"arch="universal""#,
        r#"sha256="@ENGINE_SHA256@""#,
    ] {
        assert!(line.contains(attr), "component lacks {attr}: {line}");
    }
    assert!(
        !line.contains("href="),
        "the engine ships inside the bundle"
    );
    assert!(xml.contains(r#"<swimble abi="1">"#));
    // The block is dropped line-wise by scripts/package-plugin.sh.
    let open = xml
        .lines()
        .filter(|l| l.trim_start().starts_with("<swimble "))
        .count();
    let close = xml.lines().filter(|l| l.trim() == "</swimble>").count();
    assert_eq!((open, close), (1, 1));
}

#[test]
fn services_are_swimble_services() {
    let xml = template();
    let services = elements(&xml, "service");
    assert!(!services.is_empty());
    for s in &services {
        assert!(
            s.starts_with("swimble.") && !s.contains(char::is_whitespace),
            "bad service name {s:?}"
        );
    }
    for needed in ["swimble.core", "swimble.ui", "swimble.video"] {
        assert!(services.iter().any(|s| s == needed), "missing {needed}");
    }
}
