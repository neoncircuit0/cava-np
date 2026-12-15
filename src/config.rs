//! Config files (cava + cava-np), CLI-arg persistence, and the temp cava config.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::gradient::parse_hex;
use crate::render::{STYLE, MAUVE};
use crate::themes::{default_theme, THEME};

// ---------- Bars: colors + geometry from the user's cava config ----------

/// Bar rendering geometry parsed from the user's cava config. Colors come
/// from the active theme (see THEME), not from here.
pub(crate) struct Bars {
    /// Fallback fill when the theme has no gradient stops.
    pub(crate) solid: (u8, u8, u8),
    /// `[general] bar_width` (default 2).
    pub(crate) width: usize,
    /// `[general] bar_spacing` (default 1).
    pub(crate) spacing: usize,
}

/// Parse the user's cava config into bar geometry and the fallback solid
/// color (foreground, then #cba6f7). Theme colors are resolved separately
/// (see the resolve order in main).
pub(crate) fn parse_user_cfg(cfg: &str) -> Bars {
    let mut section = "";
    let mut foreground: Option<(u8, u8, u8)> = None;
    let mut bar_width: usize = 2;
    let mut bar_spacing: usize = 1;

    for line in cfg.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim();
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            let val = val.trim();
            if section.eq_ignore_ascii_case("color") && key == "foreground" {
                foreground = parse_hex(val);
            }
            if section.eq_ignore_ascii_case("general") {
                match key.as_str() {
                    "bar_width" => bar_width = val.parse().unwrap_or(2),
                    "bar_spacing" => bar_spacing = val.parse().unwrap_or(1),
                    _ => {}
                }
            }
        }
    }

    Bars {
        solid: foreground.unwrap_or(MAUVE),
        width: bar_width.max(1),
        spacing: bar_spacing,
    }
}

/// Extra CLI args forwarded verbatim to cava on every (re)spawn.
pub(crate) static EXTRA_ARGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Read `key = value` from a config text, if present and non-empty.
pub(crate) fn cfg_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        if let Some((k, v)) = line.trim().split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Persist the current theme + bar style to ~/.config/cava-np/config.
pub(crate) fn persist_config() {
    let Ok(home) = env::var("HOME") else {
        return;
    };
    let dir = format!("{home}/.config/cava-np");
    let _ = fs::create_dir_all(&dir);
    let theme = THEME.lock().unwrap().clone().unwrap_or_else(default_theme);
    let style = STYLE.lock().unwrap().unwrap_or_default();
    let _ = fs::write(
        format!("{dir}/config"),
        format!(
            "theme = '{}'\nbar_width = {}\nbar_spacing = {}\nbar_shape = '{}'\n",
            theme.name,
            style.width,
            style.spacing,
            style.shape.name()
        ),
    );
}

/// Read the user's ~/.config/cava/config, if it exists.
pub(crate) fn read_user_config() -> String {
    env::var("HOME")
        .ok()
        .map(|home| format!("{home}/.config/cava/config"))
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default()
}

/// Append one INI section to the output buffer.
pub(crate) fn append_section(out: &mut String, name: &str, lines: &[String]) {
    out.push_str(&format!("[{name}]\n"));
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
}

/// Our forced [input] section: cava-np always captures system audio directly
/// via pipewire — never an external fifo from the user's config.
pub(crate) const INPUT_LINES: [&str; 2] = ["method = pipewire", "source = auto"];

/// Our raw-mode [output] section.
pub(crate) const OUTPUT_LINES: [&str; 5] = [
    "method = raw",
    "raw_target = /dev/stdout",
    "data_format = ascii",
    "bar_delimiter = 59",
    "frame_delimiter = 10",
];

/// An INI file parsed into ordered sections: lines before the first header,
/// then (lowercased section name, body lines) pairs. Duplicate headers in
/// the source merge into the first occurrence.
struct Sections {
    preamble: Vec<String>,
    names: Vec<String>,
    bodies: Vec<Vec<String>>,
}

/// Parse a config text into ordered sections (see Sections).
fn parse_sections(text: &str) -> Sections {
    let mut sections = Sections {
        preamble: Vec::new(),
        names: Vec::new(),
        bodies: Vec::new(),
    };
    let mut current: Option<usize> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let name = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            current = Some(match sections.names.iter().position(|n| *n == name) {
                Some(i) => i,
                None => {
                    sections.names.push(name);
                    sections.bodies.push(Vec::new());
                    sections.bodies.len() - 1
                }
            });
        } else if let Some(i) = current {
            sections.bodies[i].push(line.to_string());
        } else {
            sections.preamble.push(line.to_string());
        }
    }
    sections
}

/// Rewrite the [general] section body with `bars = <count>` replacing the
/// first existing bars key in place (appended if absent).
fn with_bar_count(body: &[String], bars: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in body {
        if let Some((key, _)) = line.trim().split_once('=') {
            if key.trim().eq_ignore_ascii_case("bars") {
                if !replaced {
                    lines.push(format!("bars = {bars}"));
                    replaced = true;
                }
                continue;
            }
        }
        lines.push(line.clone());
    }
    if !replaced {
        lines.push(format!("bars = {bars}"));
    }
    lines
}

/// Merge the user's cava config with our overrides into ONE ini with no
/// duplicate sections:
///
///  - [general]: user's keys kept; `bars = <computed>` replaces any existing
///    bars key in place (appended if absent);
///  - [input]: replaced entirely with pipewire/auto;
///  - [output]: replaced with the raw block;
///  - everything else ([color] theme, [smoothing], [eq], ...) kept verbatim.
///
/// Panics if the merged output would contain a duplicate section header.
pub(crate) fn merge_temp_config(bars: usize, user_cfg: &str) -> String {
    let sections = parse_sections(user_cfg);

    let mut out = String::new();
    for line in &sections.preamble {
        out.push_str(line);
        out.push('\n');
    }
    for (i, name) in sections.names.iter().enumerate() {
        match name.as_str() {
            "general" => append_section(&mut out, name, &with_bar_count(&sections.bodies[i], bars)),
            "input" => append_section(&mut out, name, &INPUT_LINES.map(String::from)),
            "output" => append_section(&mut out, name, &OUTPUT_LINES.map(String::from)),
            _ => append_section(&mut out, name, &sections.bodies[i]),
        }
    }
    // ensure required sections exist even if absent from the user's config
    if !sections.names.contains(&"general".to_string()) {
        append_section(&mut out, "general", &[format!("bars = {bars}")]);
    }
    if !sections.names.contains(&"input".to_string()) {
        append_section(&mut out, "input", &INPUT_LINES.map(String::from));
    }
    if !sections.names.contains(&"output".to_string()) {
        append_section(&mut out, "output", &OUTPUT_LINES.map(String::from));
    }

    // assert: no duplicate section headers in the merged output
    let mut seen = std::collections::HashSet::new();
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let name = trimmed[1..trimmed.len() - 1].to_ascii_lowercase();
            if !seen.insert(name.clone()) {
                panic!("cava-np: duplicate [{name}] section in merged config");
            }
        }
    }
    out
}

/// Build the temp cava config (merged, see merge_temp_config), write it to
/// /tmp/cava-np-<pid>.conf, and print its full contents to stderr once at
/// startup for verification.
pub(crate) fn write_temp_config(bars: usize, user_cfg: &str) -> Option<PathBuf> {
    let text = merge_temp_config(bars, user_cfg);
    let path = env::temp_dir().join(format!("cava-np-{}.conf", std::process::id()));
    fs::write(&path, &text).ok()?;
    eprintln!("cava-np: temp config {}:\n{text}", path.display());
    Some(path)
}

/// Delete stale /tmp/cava-np-*.conf and /tmp/cava-np-art-* files left over
/// from previous runs.
pub(crate) fn clean_stale_temp_files() {
    if let Ok(rd) = fs::read_dir(env::temp_dir()) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = name.starts_with("cava-np-")
                && (name.ends_with(".conf") || name.starts_with("cava-np-art-"));
            if ours {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}
