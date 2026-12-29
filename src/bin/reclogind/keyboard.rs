//! The keyboard layouts the system is set to.
//!
//! Both OSes keep the desktop keyboard in `/etc/X11/xorg.conf.d/` (the
//! installer's `x11-keyboard` command writes `00-keyboard.conf` on both;
//! `localectl` writes the same file): `Option "XkbLayout" "us,de"`,
//! `"XkbVariant"`, `"XkbModel"`, `"XkbOptions"`. When that gives no layout,
//! `/etc/vconsole.conf`'s `XKBLAYOUT`, `XKBVARIANT`, `XKBMODEL` and
//! `XKBOPTIONS` are used (systemd's own place for it, so LevitateOS only).
//! Without either the layout is `us`. The installer's `keymap` command
//! writes a console keymap name (`KEYMAP=` in `/etc/vconsole.conf`, or
//! `keymap=` in `/etc/conf.d/loadkeys` on OpenRC), which is not an XKB
//! layout and is not read. The names shown come from xkeyboard-config's
//! rules file. Nothing is remembered: the layout picked on the login screen
//! lasts until the greeter is restarted.

use std::path::Path;

use reclogin::protocol::Layout;

pub const XORG_CONF_DIR: &str = "/etc/X11/xorg.conf.d";
pub const VCONSOLE_CONF: &str = "/etc/vconsole.conf";
pub const RULES_XML: &str = "/usr/share/X11/xkb/rules/evdev.xml";
pub const RULES_XML_ALT: &str = "/usr/share/xkeyboard-config-2/rules/evdev.xml";

#[derive(Default)]
struct Setting {
    layout: String,
    variant: String,
    model: String,
    options: String,
}

pub fn configured(conf_dir: &Path, vconsole: &Path, rules_xml: &Path) -> Vec<Layout> {
    let mut setting = read_setting(conf_dir);
    if setting.layout.trim().is_empty() {
        setting = read_vconsole(vconsole);
    }
    let rules_path = if rules_xml.exists() {
        rules_xml
    } else if rules_xml == Path::new(RULES_XML) && Path::new(RULES_XML_ALT).exists() {
        Path::new(RULES_XML_ALT)
    } else {
        rules_xml
    };
    let rules = load_rules_cached(rules_path);
    let layouts: Vec<&str> = setting.layout.split(',').map(str::trim).collect();
    let variants: Vec<&str> = setting.variant.split(',').map(str::trim).collect();
    let mut out = Vec::new();
    for (i, layout) in layouts.iter().enumerate() {
        if layout.is_empty() {
            continue;
        }
        let variant = variants.get(i).copied().unwrap_or("");
        let name = if variant.is_empty() {
            layout.to_string()
        } else {
            format!("{layout}({variant})")
        };
        let label = describe(&rules, layout, variant).unwrap_or_else(|| name.clone());
        out.push(Layout {
            name,
            label,
            xkb_layout: layout.to_string(),
            xkb_variant: variant.to_string(),
            xkb_model: setting.model.clone(),
            xkb_options: setting.options.clone(),
        });
    }
    if out.is_empty() {
        out.push(Layout {
            name: "us".into(),
            label: describe(&rules, "us", "").unwrap_or_else(|| "us".into()),
            xkb_layout: "us".into(),
            xkb_variant: String::new(),
            xkb_model: setting.model,
            xkb_options: setting.options,
        });
    }
    out
}

fn load_rules_cached(rules_xml: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Mutex, OnceLock};
    type Stamp = (std::path::PathBuf, u64, u64, i64, i64);
    static CACHE: OnceLock<Mutex<Option<(Stamp, String)>>> = OnceLock::new();
    let Ok(meta) = std::fs::metadata(rules_xml) else {
        return String::new();
    };
    let stamp = (
        rules_xml.to_path_buf(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
    );
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cell.lock() {
        if let Some((ref cached_stamp, ref text)) = *guard {
            if *cached_stamp == stamp {
                return text.clone();
            }
        }
    }
    let text = std::fs::read_to_string(rules_xml).unwrap_or_default();
    if let Ok(mut guard) = cell.lock() {
        *guard = Some((stamp, text.clone()));
    }
    text
}

fn read_setting(conf_dir: &Path) -> Setting {
    let mut setting = Setting::default();
    let Ok(entries) = std::fs::read_dir(conf_dir) else {
        return setting;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.extension().and_then(|e| e.to_str()) != Some("conf") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some(rest) = line.strip_prefix("Option") else {
                continue;
            };
            let quoted: Vec<&str> = rest.split('"').skip(1).step_by(2).collect();
            let [key, value] = quoted[..] else { continue };
            let slot = match key.to_ascii_lowercase().as_str() {
                "xkblayout" => &mut setting.layout,
                "xkbvariant" => &mut setting.variant,
                "xkbmodel" => &mut setting.model,
                "xkboptions" => &mut setting.options,
                _ => continue,
            };
            *slot = value.to_string();
        }
    }
    setting
}

/// `XKBLAYOUT="de"` and its three siblings, as `/etc/vconsole.conf` has them
/// (shell-style assignments, quotes optional).
fn read_vconsole(path: &Path) -> Setting {
    let mut setting = Setting::default();
    let Ok(text) = std::fs::read_to_string(path) else {
        return setting;
    };
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).to_string();
        match key.trim() {
            "XKBLAYOUT" => setting.layout = value,
            "XKBVARIANT" => setting.variant = value,
            "XKBMODEL" => setting.model = value,
            "XKBOPTIONS" => setting.options = value,
            _ => {}
        }
    }
    setting
}

/// The `<description>` of a layout (or of its variant) in the rules file.
fn describe(rules: &str, layout: &str, variant: &str) -> Option<String> {
    let layout_tag = format!("<name>{layout}</name>");
    for block in rules.split("<layout>").skip(1) {
        let block = block.split("</layout>").next().unwrap_or(block);
        let (head, variants) = block.split_once("<variantList>").unwrap_or((block, ""));
        if !first_name_is(head, &layout_tag) {
            continue;
        }
        if variant.is_empty() {
            return description(head);
        }
        let variant_tag = format!("<name>{variant}</name>");
        for v in variants.split("<variant>").skip(1) {
            if first_name_is(v, &variant_tag) {
                return description(v);
            }
        }
        return None;
    }
    None
}

fn first_name_is(block: &str, tag: &str) -> bool {
    block
        .find("<name>")
        .is_some_and(|at| block[at..].starts_with(tag))
}

fn description(block: &str) -> Option<String> {
    let start = block.find("<description>")? + "<description>".len();
    let end = block[start..].find("</description>")? + start;
    Some(unescape(&block[start..end]))
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}
