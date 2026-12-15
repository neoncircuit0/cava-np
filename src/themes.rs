//! Built-in theme table, theme resolution, and live theme switching.

use std::fs;
use std::sync::Mutex;

use crate::config::persist_config;
use crate::gradient::parse_hex;

/// Read gradient stops from a named theme file in
/// `~/.config/cava/themes/<name>`, `<name>.theme`, or `<name>.conf`.
/// cava order applies: gradient_color_1 is the BOTTOM of the bar, the
/// last color is the TOP. `gradient_count` (if present) caps the stops used.
pub(crate) fn theme_stops(home: &str, name: &str) -> Option<Vec<(u8, u8, u8)>> {
    let name = name.trim().trim_matches(|c| c == '"' || c == '\'');
    let dir = format!("{home}/.config/cava/themes");
    for candidate in [
        format!("{dir}/{name}"),
        format!("{dir}/{name}.theme"),
        format!("{dir}/{name}.conf"),
    ] {
        if let Ok(text) = fs::read_to_string(&candidate) {
            let mut stops = collect_stops(&text);
            if let Some(count) = gradient_count(&text) {
                stops.truncate(count);
            }
            if !stops.is_empty() {
                return Some(stops);
            }
        }
    }
    None
}

/// Read `gradient_count = N` from a config or theme text, if present.
pub(crate) fn gradient_count(text: &str) -> Option<usize> {
    for line in text.lines() {
        if let Some((key, val)) = line.trim().split_once('=') {
            if key.trim().eq_ignore_ascii_case("gradient_count") {
                return val.trim().parse().ok();
            }
        }
    }
    None
}

// ---------- Built-in themes ----------
// Ordered gradient stop lists (gradient_color_1..N, bottom -> top),
// ported from cava's theme collection / the respective palettes.

/// Name of the theme we fall back to when nothing else is configured.
pub(crate) const DEFAULT_THEME: &str = "catppuccin-mocha-pink";

/// The built-in themes: (name, gradient stops bottom -> top).
pub(crate) const THEMES: [(&str, [&str; 5]); 11] = [
    ("catppuccin-mocha-pink", ["#8002ad", "#ff53bf", "#ff9ad9", "#8da3ff", "#4363d9"]),
    ("catppuccin-mocha", ["#cba6f7", "#b4befe", "#89b4fa", "#94e2d5", "#a6e3a1"]),
    ("catppuccin-latte", ["#8839ef", "#7287fd", "#04a5e5", "#179299", "#40a02b"]),
    ("catppuccin-frappe", ["#ca9ee6", "#8caaee", "#81c8be", "#a6d189", "#e5c890"]),
    ("catppuccin-macchiato", ["#c6a0f6", "#8aadf4", "#7dc4e4", "#a6da95", "#eed49f"]),
    ("dracula", ["#ff79c6", "#bd93f9", "#8be9fd", "#50fa7b", "#f1fa8c"]),
    ("nord", ["#8fbcbb", "#88c0d0", "#81a1c1", "#5e81ac", "#a3be8c"]),
    ("gruvbox", ["#fb4934", "#fabd2f", "#b8bb26", "#8ec07c", "#83a598"]),
    ("tokyo-night", ["#bb9af7", "#7aa2f7", "#7dcfff", "#9ece6a", "#e0af68"]),
    ("rose-pine", ["#ebbcba", "#c4a7e7", "#9ccfd8", "#f6c177", "#ea9a97"]),
    ("everforest", ["#a7c080", "#d3c6aa", "#e69875", "#dbbc7f", "#7fbbb3"]),
];

/// Look up a built-in theme by name (case-insensitive, quotes stripped).
pub(crate) fn builtin_theme(name: &str) -> Option<Vec<(u8, u8, u8)>> {
    let name = name.trim().trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase();
    THEMES
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, hexes)| hexes.iter().map(|h| parse_hex(h).unwrap()).collect())
}

/// The active theme: its display name plus gradient stops (bottom -> top).
/// Swapped live by the stdin watcher on j/k.
#[derive(Clone)]
pub(crate) struct Theme {
    pub(crate) name: String,
    pub(crate) stops: Vec<(u8, u8, u8)>,
}

/// The currently active theme, set once at startup and swapped by j/k.
pub(crate) static THEME: Mutex<Option<Theme>> = Mutex::new(None);

/// Resolve a theme name to stops: the built-in table first, then the user's
/// cava theme files under `~/.config/cava/themes/`.
pub(crate) fn resolve_theme(name: &str, home: &str) -> Option<Vec<(u8, u8, u8)>> {
    builtin_theme(name).or_else(|| theme_stops(home, name))
}

/// Read `theme = NAME` from a config text (any section), if present.
pub(crate) fn theme_name_from_config(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some((key, val)) = line.trim().split_once('=') {
            if key.trim().eq_ignore_ascii_case("theme") {
                let val = val.trim().trim_matches(|c| c == '"' || c == '\'');
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

/// Cycle the theme (dir = +1 next / -1 previous), rebuild its stops, persist
/// the choice, and log it. Called from the stdin watcher on j/k.
pub(crate) fn cycle_theme(dir: i32) {
    let new = {
        let guard = THEME.lock().unwrap();
        let cur = guard.clone().unwrap_or_else(|| Theme {
            name: DEFAULT_THEME.to_string(),
            stops: builtin_theme(DEFAULT_THEME).unwrap(),
        });
        let idx = THEMES.iter().position(|(key, _)| *key == cur.name).unwrap_or(0) as i32;
        let next = (idx + dir).rem_euclid(THEMES.len() as i32);
        let (name, hexes) = &THEMES[next as usize];
        Theme {
            name: name.to_string(),
            stops: hexes.iter().map(|h| parse_hex(h).unwrap()).collect(),
        }
    }; // THEME guard dropped before persist_config (which locks THEME/STYLE)
    eprintln!("cava-np: theme: {}", new.name);
    *THEME.lock().unwrap() = Some(new);
    persist_config();
}

/// Collect gradient_color_1..8 from a config text in numeric order, skipping
/// absent or unparsable entries.
pub(crate) fn collect_stops(text: &str) -> Vec<(u8, u8, u8)> {
    let mut found: Vec<(usize, (u8, u8, u8))> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some((key, val)) = line.split_once('=') {
            if let Some(rest) = key.trim().to_ascii_lowercase().strip_prefix("gradient_color_") {
                if let Ok(n) = rest.parse::<usize>() {
                    if (1..=8).contains(&n) {
                        if let Some(c) = parse_hex(val) {
                            found.push((n, c));
                        }
                    }
                }
            }
        }
    }
    found.sort_by_key(|(n, _)| *n);
    found.into_iter().map(|(_, c)| c).collect()
}

/// The built-in default theme.
pub(crate) fn default_theme() -> Theme {
    Theme {
        name: DEFAULT_THEME.to_string(),
        stops: builtin_theme(DEFAULT_THEME).unwrap(),
    }
}
