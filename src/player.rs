//! MPRIS player selection (preference list + blocklist) and metadata polling.

use std::fs;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use crate::art::{fetch_art_bytes, file_url_to_path, kitty_png_128, load_art_bytes, ART_PIXELS, ART_PNG, KITTY_IMG_ID};

/// Latest player metadata, refreshed once a second by poll_player.
pub(crate) static NOW: Mutex<Option<NowPlaying>> = Mutex::new(None);

/// One playerctl metadata snapshot.
#[derive(Clone, Default)]
pub(crate) struct NowPlaying {
    pub(crate) status: String,
    pub(crate) artist: String,
    pub(crate) title: String,
    pub(crate) album: String,
    pub(crate) art_url: String,
    /// Playback position in seconds.
    pub(crate) position: f64,
    /// Track length in seconds.
    pub(crate) length: f64,
}

/// Format a duration in seconds as "m:ss".
pub(crate) fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// playerctl --format template for one metadata poll: the fields of
/// NowPlaying separated by "||".
pub(crate) const METADATA_FORMAT: &str =
    "{{status}}||{{artist}}||{{title}}||{{album}}||{{mpris:artUrl}}||{{position}}||{{mpris:length}}";

/// Parse one playerctl metadata line into NowPlaying.
pub(crate) fn parse_meta(s: &str) -> Option<NowPlaying> {
    let f: Vec<&str> = s.trim_end().split("||").collect();
    if f.len() < 7 || f[0].is_empty() {
        return None; // no player
    }
    // position may come back in seconds or microseconds; anything >= 1e6
    // can only be microseconds (1e6 seconds is ~11 days of playback)
    let pos: f64 = f[5].trim().parse().unwrap_or(0.0);
    let position = if pos >= 1_000_000.0 { pos / 1e6 } else { pos };
    // mpris:length is always microseconds
    let len: f64 = f[6].trim().parse().unwrap_or(0.0);
    let length = if len > 0.0 { len / 1e6 } else { 0.0 };
    Some(NowPlaying {
        status: f[0].to_string(),
        artist: f[1].to_string(),
        title: f[2].to_string(),
        album: f[3].to_string(),
        art_url: f[4].to_string(),
        position,
        length,
    })
}

/// Preferred players, in order (case-insensitive, prefix match).
pub(crate) const PREFERRED_PLAYERS: [&str; 10] = [
    "spotify", "spotifyd", "strawberry", "vlc", "mpv", "audacious", "rhythmbox", "elisa",
    "amberol", "shortwave",
];

/// Blocklisted players (browsers/apps that steal the MPRIS "active" slot).
pub(crate) const BLOCKED_PLAYERS: [&str; 10] = [
    "bluesky", "firefox", "chromium", "brave", "chrome", "edge", "vivaldi", "opera",
    "qutebrowser", "waterfox",
];

/// List available players via `playerctl -l`.
pub(crate) fn list_players() -> Vec<String> {
    Command::new("playerctl")
        .arg("-l")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| {
            s.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Pick the player to follow: a pinned --player if present and allowed, else
/// the first preference-list hit, else any non-blocklisted player.
pub(crate) fn pick_player(players: &[String], pinned: &Option<String>) -> Option<String> {
    let candidates: Vec<(&String, String)> = players
        .iter()
        .map(|p| (p, p.to_ascii_lowercase()))
        .filter(|(_, l)| !BLOCKED_PLAYERS.iter().any(|b| l.contains(b)))
        .collect();
    let find = |key: &str| {
        candidates
            .iter()
            .find(|(_, l)| l.as_str() == key || l.starts_with(key))
            .map(|(p, _)| (*p).clone())
    };
    if let Some(pin) = pinned {
        if let Some(p) = find(&pin.to_ascii_lowercase()) {
            return Some(p);
        }
        // pinned player gone/blocklisted → fall through to normal selection
    }
    for pref in PREFERRED_PLAYERS {
        if let Some(p) = find(pref) {
            return Some(p);
        }
    }
    candidates.first().map(|(p, _)| (*p).clone())
}

/// Query one player's metadata with playerctl.
fn fetch_metadata(player: &str) -> Option<NowPlaying> {
    Command::new("playerctl")
        .args(["metadata", &format!("--player={player}"), "--format", METADATA_FORMAT])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| parse_meta(&s))
}

/// Fetch and load the cover art for a track when its artUrl changed:
/// file:// URLs are read directly, http(s):// via curl.
fn maybe_load_art(meta: &NowPlaying, last_art_url: &mut String, art_rows: usize, kitty: bool) {
    if meta.art_url.is_empty() || meta.art_url == *last_art_url {
        return;
    }
    eprintln!("cava-np: artUrl={}", meta.art_url);
    *last_art_url = meta.art_url.clone();
    let bytes = if meta.art_url.starts_with("file://") {
        file_url_to_path(&meta.art_url).and_then(|p| fs::read(p).ok())
    } else {
        fetch_art_bytes(&meta.art_url)
    };
    let Some(bytes) = bytes else {
        eprintln!("cava-np: art: fetch failed for {}", meta.art_url);
        return;
    };
    eprintln!("cava-np: art: fetched {} bytes", bytes.len());
    let Some(art) = load_art_bytes(&bytes, art_rows) else {
        eprintln!("cava-np: art: decode failed");
        return;
    };
    *ART_PIXELS.lock().unwrap() = Some(art);
    if kitty {
        if let Some(png) = kitty_png_128(&bytes) {
            let id = KITTY_IMG_ID.fetch_add(1, Ordering::SeqCst);
            *ART_PNG.lock().unwrap() = Some((id, png));
        }
    }
}

/// Poll playerctl once a second: pick the player by preference (re-evaluated
/// every poll, so a vanished player falls back), query its metadata, and on
/// track change load the cover art. Runs on its own thread forever.
pub(crate) fn poll_player(art_enabled: bool, pinned: Option<String>, art_rows: usize, kitty: bool) {
    thread::spawn(move || {
        let mut last_art_url = String::new();
        let mut current: Option<String> = None;
        loop {
            let chosen = pick_player(&list_players(), &pinned);
            if chosen != current {
                match &chosen {
                    Some(p) => eprintln!("cava-np: player: {p}"),
                    None => eprintln!("cava-np: player: <none>"),
                }
                current = chosen;
            }
            let meta = current.as_ref().and_then(|p| fetch_metadata(p));
            *NOW.lock().unwrap() = meta.clone();
            // fires on the very first poll (startup) too, because
            // last_art_url starts empty
            if art_enabled {
                if let Some(m) = meta {
                    maybe_load_art(&m, &mut last_art_url, art_rows, kitty);
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}
