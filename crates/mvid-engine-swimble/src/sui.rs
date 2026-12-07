//! `sui/1` documents (Swimble's declarative UI, `rust-core/include/sui-1.md`):
//! the engine's own check of the host's rules, so a tree the host would
//! refuse is caught in tests (and logged in debug builds) rather than
//! silently missing in Swimble.
//!
//! Ported from Swimble's validator (`plugin_host/ext/ui_tree.rs`): the size,
//! depth, node, string and id caps, the required fields of known node types,
//! and the menu-slot rule (only `button`, `toggle`, `menu`, `divider` and
//! `label` render in `user_menu`, `channel_menu`, `app_menu`, `menubar`),
//! plus the `swimble.ui` version 2 additions: a `video` node's native
//! player fields (`controls`, `title`, `subtitle`, `live`, `volume`,
//! `volume_max`, `muted`, `stats`, `menu`, `actions`) and a badge's `style`.

use std::collections::HashSet;

use serde_json::{Map, Value};

pub const SUI_VERSION: &str = "sui/1";
pub const MAX_TREE_BYTES: usize = 256 * 1024;
pub const MAX_DEPTH: usize = 32;
pub const MAX_NODES: usize = 4096;
pub const MAX_STRING: usize = 64 * 1024;
pub const MAX_ID: usize = 128;
/// Most `stats` entries of a `video` node (service v2).
pub const MAX_VIDEO_STATS: usize = 32;
pub const MAX_STAT_LABEL: usize = 128;
pub const MAX_STAT_VALUE: usize = 1024;
/// Node types allowed in a `video` node's `menu` (and nested menus there).
const VIDEO_MENU_NODES: &[&str] = &["button", "toggle", "picker", "divider", "menu"];

/// Most `actions` (control-bar buttons) of a `video` node (service v2).
const MAX_VIDEO_ACTIONS: usize = 4;
const BADGE_STYLES: &[&str] = &["tinted", "filled"];

const INTERACTIVE: &[&str] = &[
    "toggle",
    "picker",
    "slider",
    "stepper",
    "text_field",
    "secure_field",
    "button",
];

/// Nodes a menu-like slot renders (layout containers are flattened).
const MENU_NODES: &[&str] = &[
    "button", "toggle", "menu", "divider", "label", "vstack", "hstack", "zstack", "scroll", "form",
    "list", "section",
];

/// A whole document for `root`.
pub fn document(root: Value) -> Value {
    serde_json::json!({ "v": SUI_VERSION, "root": root })
}

/// Whether `slot` is a menu-like slot.
pub fn is_menu_slot(slot: &str) -> bool {
    matches!(slot, "user_menu" | "channel_menu" | "app_menu" | "menubar")
}

/// Whether `slot` names a slot the host knows (`window:<id>` ids are
/// `[A-Za-z0-9_.-]{1,64}`, `<conn>` is a non-negative number).
pub fn is_valid_slot(slot: &str) -> bool {
    let conn = |c: &str| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit());
    match slot.split_once(':') {
        None => matches!(
            slot,
            "settings"
                | "user_menu"
                | "channel_menu"
                | "app_menu"
                | "channel_decoration"
                | "user_decoration"
                | "menubar"
                | "status"
                | "overlay"
        ),
        Some(("window", id)) => {
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        }
        Some(("hud" | "inspector" | "stage" | "toolbar", c)) => conn(c),
        _ => false,
    }
}

struct Walker {
    nodes: usize,
    ids: HashSet<String>,
    menu: bool,
}

impl Walker {
    fn node(&mut self, v: &Value, depth: usize) -> Result<(), String> {
        self.node_in(v, depth, false)
    }

    /// `in_video_menu`: the node sits (directly or nested) in a `video`
    /// node's `menu`, where only [`VIDEO_MENU_NODES`] are allowed.
    fn node_in(&mut self, v: &Value, depth: usize, in_video_menu: bool) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!("depth exceeds {MAX_DEPTH}"));
        }
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(format!("more than {MAX_NODES} nodes"));
        }
        let obj = v.as_object().ok_or("node is not an object")?;
        let ty = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or("node without string \"type\"")?;
        check_strings(obj)?;
        if self.menu && !MENU_NODES.contains(&ty) {
            return Err(format!("{ty} does not render in a menu slot"));
        }
        if in_video_menu && !VIDEO_MENU_NODES.contains(&ty) {
            return Err(format!("{ty} is not allowed in a video menu"));
        }
        match obj.get("id") {
            None | Some(Value::Null) => {
                if INTERACTIVE.contains(&ty) {
                    return Err(format!("{ty} needs an \"id\""));
                }
            }
            Some(Value::String(id)) if !id.is_empty() && id.len() <= MAX_ID => {
                if !self.ids.insert(id.clone()) {
                    return Err(format!("duplicate id {id:?}"));
                }
            }
            Some(_) => return Err("\"id\" must be a non-empty string of at most 128 bytes".into()),
        }
        let need_str = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .map(|_| ())
                .ok_or_else(|| format!("{ty} needs string \"{k}\""))
        };
        let need_num = |k: &str| {
            obj.get(k)
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite())
                .map(|_| ())
                .ok_or_else(|| format!("{ty} needs finite number \"{k}\""))
        };
        match ty {
            "label" | "markdown" => need_str("text")?,
            "badge" => {
                need_str("text")?;
                match obj.get("style") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(st)) if BADGE_STYLES.contains(&st.as_str()) => {}
                    Some(_) => {
                        return Err("badge \"style\" must be \"tinted\" or \"filled\"".into());
                    }
                }
            }
            "image" => need_str("symbol")?,
            "toggle" | "button" | "stepper" | "menu" => need_str("label")?,
            "link" => {
                need_str("label")?;
                let url = obj.get("url").and_then(Value::as_str).unwrap_or_default();
                let lower = url.trim().to_ascii_lowercase();
                if !(lower.starts_with("https://")
                    || lower.starts_with("http://")
                    || lower.starts_with("mailto:"))
                {
                    return Err("link url must be http(s) or mailto".into());
                }
            }
            "picker" => {
                let opts = obj
                    .get("options")
                    .and_then(Value::as_array)
                    .ok_or("picker needs \"options\" array")?;
                for o in opts {
                    if o.get("label").and_then(Value::as_str).is_none() || o.get("value").is_none()
                    {
                        return Err("picker option needs \"value\" and string \"label\"".into());
                    }
                }
            }
            "video" => {
                obj.get("surface_id")
                    .and_then(Value::as_u64)
                    .ok_or("video needs integer \"surface_id\"")?;
                self.video_player(obj, depth)?;
            }
            _ => {}
        }
        if matches!(ty, "slider" | "stepper") {
            need_num("min")?;
            need_num("max")?;
            need_num("value")?;
        }
        match obj.get("children") {
            None | Some(Value::Null) => Ok(()),
            Some(Value::Array(children)) => children
                .iter()
                .try_for_each(|c| self.node_in(c, depth + 1, in_video_menu)),
            Some(_) => Err("\"children\" must be an array".into()),
        }
    }

    /// The native player fields of a `video` node (service v2).
    fn video_player(&mut self, obj: &Map<String, Value>, depth: usize) -> Result<(), String> {
        let opt_bool = |k: &str| match obj.get(k) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(format!("video \"{k}\" must be a bool")),
        };
        let opt_num = |k: &str| match obj.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_f64()
                .filter(|f| f.is_finite())
                .map(Some)
                .ok_or_else(|| format!("video \"{k}\" must be a finite number")),
        };
        let controls = opt_bool("controls")?;
        opt_bool("live")?;
        opt_bool("muted")?;
        for k in ["title", "subtitle"] {
            match obj.get(k) {
                None | Some(Value::Null) | Some(Value::String(_)) => {}
                Some(_) => return Err(format!("video \"{k}\" must be a string")),
            }
        }
        if opt_num("volume_max")?.is_some_and(|m| m <= 0.0) {
            return Err("video \"volume_max\" must be positive".into());
        }
        if let Some(v) = opt_num("volume")? {
            if v < 0.0 {
                return Err("video \"volume\" must not be negative".into());
            }
            if controls && obj.get("id").and_then(Value::as_str).is_none() {
                return Err("video with controls and \"volume\" needs an \"id\"".into());
            }
        }
        match obj.get("stats") {
            None | Some(Value::Null) => {}
            Some(Value::Array(stats)) => {
                if stats.len() > MAX_VIDEO_STATS {
                    return Err(format!("more than {MAX_VIDEO_STATS} video stats"));
                }
                for st in stats {
                    let (Some(label), Some(value)) = (
                        st.get("label").and_then(Value::as_str),
                        st.get("value").and_then(Value::as_str),
                    ) else {
                        return Err("video stats entry needs string \"label\" and \"value\"".into());
                    };
                    if label.len() > MAX_STAT_LABEL || value.len() > MAX_STAT_VALUE {
                        return Err("video stats entry too long".into());
                    }
                }
            }
            Some(_) => return Err("video \"stats\" must be an array".into()),
        }
        match obj.get("menu") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => items
                .iter()
                .try_for_each(|c| self.node_in(c, depth + 1, true))?,
            Some(_) => return Err("video \"menu\" must be an array".into()),
        }
        match obj.get("actions") {
            None | Some(Value::Null) => Ok(()),
            Some(Value::Array(items)) => {
                if items.len() > MAX_VIDEO_ACTIONS {
                    return Err(format!("more than {MAX_VIDEO_ACTIONS} video actions"));
                }
                items.iter().try_for_each(|c| {
                    if c.get("type").and_then(Value::as_str) != Some("button") {
                        return Err("video \"actions\" may only hold buttons".to_string());
                    }
                    self.node_in(c, depth + 1, true)
                })
            }
            Some(_) => Err("video \"actions\" must be an array".into()),
        }
    }
}

fn check_strings(obj: &Map<String, Value>) -> Result<(), String> {
    for (k, v) in obj {
        if let Value::String(s) = v
            && s.len() > MAX_STRING
        {
            return Err(format!("string field {k:?} exceeds {MAX_STRING} bytes"));
        }
    }
    Ok(())
}

/// Validate a document's JSON text as the host would for `slot`.
pub fn validate(slot: &str, json: &str) -> Result<(), String> {
    if !is_valid_slot(slot) {
        return Err(format!("unknown slot {slot:?}"));
    }
    if json.len() > MAX_TREE_BYTES {
        return Err(format!("JSON exceeds {MAX_TREE_BYTES} bytes"));
    }
    let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let obj = v.as_object().ok_or("top level must be an object")?;
    match obj.get("v").and_then(Value::as_str) {
        Some(SUI_VERSION) => {}
        Some(other) => return Err(format!("unsupported version {other:?}")),
        None => return Err("missing \"v\": \"sui/1\"".into()),
    }
    let root = obj.get("root").ok_or("missing \"root\"")?;
    Walker {
        nodes: 0,
        ids: HashSet::new(),
        menu: is_menu_slot(slot),
    }
    .node(root, 1)
}

/// Every `surface_id` a document shows.
pub fn surface_ids(v: &Value) -> Vec<u64> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<u64>) {
        if v.get("type").and_then(Value::as_str) == Some("video")
            && let Some(id) = v.get("surface_id").and_then(Value::as_u64)
        {
            out.push(id);
        }
        if let Some(c) = v.get("children").and_then(Value::as_array) {
            c.iter().for_each(|c| walk(c, out));
        }
        if let Some(r) = v.get("root") {
            walk(r, out);
        }
    }
    walk(v, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(slot: &str, root: Value) -> Result<(), String> {
        validate(slot, &document(root).to_string())
    }

    #[test]
    fn enforces_the_host_rules() {
        assert!(ok("settings", json!({"type":"form","children":[]})).is_ok());
        assert!(ok("bogus", json!({"type":"form"})).is_err());
        assert!(ok("window:a b", json!({"type":"form"})).is_err());
        assert!(ok("hud:3", json!({"type":"hstack"})).is_ok());
        assert!(ok("hud:x", json!({"type":"hstack"})).is_err());
        // Interactive nodes need ids, ids are unique.
        assert!(ok("settings", json!({"type":"button","label":"x"})).is_err());
        assert!(
            ok(
                "settings",
                json!({"type":"vstack","children":[
                    {"type":"button","id":"a","label":"x"},
                    {"type":"button","id":"a","label":"y"}]})
            )
            .is_err()
        );
        assert!(
            ok(
                "settings",
                json!({"type":"slider","id":"s","min":0,"max":1})
            )
            .is_err()
        );
        assert!(ok("settings", json!({"type":"video","surface_id":-1})).is_err());
        assert!(
            ok(
                "settings",
                json!({"type":"link","label":"x","url":"file:///"})
            )
            .is_err()
        );
        // Unknown types are kept (forward compatibility), but not in menus.
        assert!(ok("settings", json!({"type":"future"})).is_ok());
        assert!(ok("user_menu", json!({"type":"vstack","children":[{"type":"slider","id":"s","min":0,"max":1,"value":0}]})).is_err());
        assert!(
            ok(
                "user_menu",
                json!({"type":"vstack","children":[{"type":"button","id":"b","label":"Watch"}]})
            )
            .is_ok()
        );
        // Service v2: the native video player and badge styles.
        let player = |extra: Value| {
            let mut v = json!({"type":"video","surface_id":1,"controls":true});
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            ok("window:viewer", v)
        };
        assert!(
            player(
                json!({"id":"v","volume":1.0,"volume_max":2.0,"muted":false,"live":true,
            "title":"t","subtitle":"s","stats":[{"label":"a","value":"b"}],
            "menu":[{"type":"button","id":"b","label":"Stop"},{"type":"divider"}]})
            )
            .is_ok()
        );
        assert!(player(json!({"volume":1.0})).is_err(), "volume needs an id");
        assert!(player(json!({"id":"v","live":"yes"})).is_err());
        assert!(player(json!({"id":"v","stats":[{"label":"a","value":1}]})).is_err());
        let many: Vec<Value> = (0..=MAX_VIDEO_STATS)
            .map(|i| json!({"label":i.to_string(),"value":"x"}))
            .collect();
        assert!(player(json!({"id":"v","stats":many})).is_err());
        assert!(player(json!({"id":"v","menu":[{"type":"label","text":"x"}]})).is_err());
        assert!(
            player(json!({"id":"v","actions":[{"type":"button","id":"s","label":"Stop","symbol":"xmark.circle"}]}))
                .is_ok()
        );
        assert!(
            player(
                json!({"id":"v","actions":[{"type":"toggle","id":"t","label":"x","value":true}]})
            )
            .is_err()
        );
        assert!(
            player(json!({"id":"v","menu":[{"type":"button","id":"v","label":"x"}]})).is_err(),
            "menu ids count toward uniqueness"
        );
        assert!(
            ok(
                "user_decoration",
                json!({"type":"badge","text":"LIVE","style":"filled"})
            )
            .is_ok()
        );
        assert!(
            ok(
                "user_decoration",
                json!({"type":"badge","text":"LIVE","style":"loud"})
            )
            .is_err()
        );
        // Depth.
        let mut deep = json!({"type":"label","text":"x"});
        for _ in 0..MAX_DEPTH {
            deep = json!({"type":"vstack","children":[deep]});
        }
        assert!(ok("settings", deep).is_err());
    }
}
