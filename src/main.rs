//! cava-np — cava audio visualizer + a live MPRIS "now playing" readout.
//!
//! Works in ANY ANSI terminal: rendering is plain escape sequences, no
//! ncurses / tmux / terminal-specific code. Album art uses the Kitty
//! graphics protocol inside Kitty (KITTY_WINDOW_ID set); everywhere else
//! it falls back to ▀ half-blocks.
//!
//! Player-agnostic: metadata comes from playerctl with a preference list,
//! so any MPRIS player works (Spotify, VLC, mpv, ...), browsers blocklisted.
//!
//! Usage:
//!   cava-np [extra cava args...]      extra args are forwarded to cava
//!
//! Keys (cbreak mode): j = next theme, k = previous theme,
//!   b = bar width (1,2,3), g = bar spacing (0,1,2), s = shape (block/half/dot/line),
//!   q = quit.
//!
//! Shells out to: cava, playerctl, tput, curl (art only).

mod art;
mod cava;
mod config;
mod gradient;
mod input;
mod player;
mod render;
mod themes;

use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Child, ChildStdout, Command};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use art::{in_kitty, DEFAULT_ART_ROWS};
use cava::{drain_cava_stderr, dump_cava_err, read_frames, spawn_cava, CAVA_CHILD, FRAMES_SEEN, TEMP_CONFIG};
use config::{cfg_value, clean_stale_temp_files, parse_user_cfg, read_user_config, write_temp_config, Bars, EXTRA_ARGS};
use input::{enable_raw_mode, restore_tty, watch_keys, PENDING_RESPAWN};
use player::{poll_player, NOW};
use render::{render, BarStyle, Shape, STYLE};
use themes::{collect_stops, default_theme, resolve_theme, theme_name_from_config, Theme, DEFAULT_THEME, THEME};

/// Terminal size as (cols, rows). Primary: `stty size < /dev/tty`, which
/// works even when stdout is a pipe (tput fails there). Fallback: tput
/// cols/lines, then 80x24.
pub(crate) fn term_size() -> (usize, usize) {
    if let Some(size) = stty_size() {
        return size;
    }
    (tput_dim("cols", 80).max(10), tput_dim("lines", 24).max(8))
}

/// Read the terminal size via `stty size < /dev/tty`; None when unavailable
/// or implausibly small.
fn stty_size() -> Option<(usize, usize)> {
    let out = Command::new("sh")
        .args(["-c", "stty size < /dev/tty"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let mut parts = text.split_whitespace();
    let (Some(rows), Some(cols)) = (parts.next(), parts.next()) else {
        return None;
    };
    let (Ok(rows), Ok(cols)) = (rows.parse::<usize>(), cols.parse::<usize>()) else {
        return None;
    };
    if cols >= 10 && rows >= 8 {
        Some((cols, rows))
    } else {
        None
    }
}

/// Query one tput dimension, falling back to `fallback`.
fn tput_dim(arg: &str, fallback: usize) -> usize {
    Command::new("tput")
        .arg(arg)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(fallback)
}

/// Kill the cava child if it is still running.
fn kill_cava() {
    if let Some(mut child) = CAVA_CHILD.lock().ok().and_then(|mut g| g.take()) {
        let _ = child.kill();
    }
}

/// Exit status of the cava child if it has exited, None while it runs.
fn child_status() -> Option<std::process::ExitStatus> {
    CAVA_CHILD
        .lock()
        .ok()?
        .as_mut()?
        .try_wait()
        .ok()
        .flatten()
}

/// Clean shutdown: kill cava, remove temp files, restore tty + screen.
pub(crate) fn quit_clean() -> ! {
    kill_cava();
    if let Some(path) = TEMP_CONFIG.lock().ok().and_then(|mut g| g.take()) {
        let _ = fs::remove_file(path);
    }
    clean_stale_temp_files();
    restore_tty();
    let mut out = std::io::stdout();
    if in_kitty() {
        let _ = out.write_all(b"\x1b_Ga=d,d=a,q=2\x1b\\");
    }
    let _ = out.write_all(b"\x1b[?25h\x1b[0m\x1b[2J\x1b[H");
    let _ = out.flush();
    std::process::exit(0);
}

/// Our own command-line flags; everything else is forwarded to cava:
///   --art / --no-art   enable/disable the album-art square (default: on
///                      whenever the player reports an mpris:artUrl)
///   --art-rows N       art square height in terminal rows (default 6);
///                      the panel is N rows x 2N cols = (2N)x(2N) px
///   --player NAME      pin one player instead of the preference list
///   --theme NAME       built-in theme name (default catppuccin-mocha-pink)
///   --bar-width N      bar width in columns (default 2)
///   --bar-spacing N    bar spacing in columns (default 1)
///   --shape NAME       block | half | dot | line (default block)
///   --art-width N      accepted for compatibility; ignored
struct Cli {
    art_enabled: bool,
    art_rows: usize,
    player: Option<String>,
    theme: Option<String>,
    width: Option<usize>,
    spacing: Option<usize>,
    shape: Option<Shape>,
    extra: Vec<String>,
}

/// Parse our own flags from argv; unrecognized args land in `Cli::extra`.
fn parse_cli() -> Cli {
    let mut cli = Cli {
        art_enabled: true,
        art_rows: DEFAULT_ART_ROWS,
        player: None,
        theme: None,
        width: None,
        spacing: None,
        shape: None,
        extra: Vec::new(),
    };
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--art" => cli.art_enabled = true,
            "--no-art" => cli.art_enabled = false,
            "--art-rows" => {
                if let Some(v) = args.next() {
                    cli.art_rows = v.parse().unwrap_or(DEFAULT_ART_ROWS).clamp(1, 20);
                }
            }
            "--player" => {
                if let Some(v) = args.next() {
                    cli.player = Some(v);
                }
            }
            "--theme" => {
                if let Some(v) = args.next() {
                    cli.theme = Some(v);
                }
            }
            "--bar-width" => {
                if let Some(v) = args.next() {
                    cli.width = v.parse().ok().map(|n: usize| n.clamp(1, 8));
                }
            }
            "--bar-spacing" => {
                if let Some(v) = args.next() {
                    cli.spacing = v.parse().ok().map(|n: usize| n.clamp(0, 8));
                }
            }
            "--shape" => {
                if let Some(v) = args.next() {
                    match Shape::from_name(&v) {
                        Some(shape) => cli.shape = Some(shape),
                        None => eprintln!("cava-np: warning: unknown shape '{v}', using block"),
                    }
                }
            }
            "--art-width" => {
                let _ = args.next(); // superseded by --art-rows; ignore value
            }
            _ => cli.extra.push(arg),
        }
    }
    cli
}

/// Resolve a theme name to a Theme, warning and falling back to the default
/// when the name is unknown.
fn named_theme(name: &str, home: &str) -> Theme {
    match resolve_theme(name, home) {
        Some(stops) => Theme {
            name: name.to_string(),
            stops,
        },
        None => {
            eprintln!("cava-np: warning: unknown theme '{name}', falling back to {DEFAULT_THEME}");
            default_theme()
        }
    }
}

/// Resolve the startup theme: --theme NAME > theme in
/// ~/.config/cava-np/config > theme in ~/.config/cava/config [color] >
/// gradient_color_* in the cava config > built-in default.
fn resolve_theme_choice(cli: &Cli, np_config: &str, user_config: &str, home: &str) -> Theme {
    if let Some(name) = &cli.theme {
        return named_theme(name, home);
    }
    if let Some(name) = theme_name_from_config(np_config) {
        return named_theme(&name, home);
    }
    if let Some(name) = theme_name_from_config(user_config) {
        return named_theme(&name, home);
    }
    let stops = collect_stops(user_config);
    if stops.is_empty() {
        default_theme()
    } else {
        Theme {
            name: "custom".to_string(),
            stops,
        }
    }
}

/// Resolve the startup bar style: --bar-width/--bar-spacing/--shape flags >
/// ~/.config/cava-np/config > ~/.config/cava/config [general] > defaults.
fn resolve_style(cli: &Cli, np_config: &str, bars: &Bars) -> BarStyle {
    BarStyle {
        width: cli
            .width
            .or_else(|| cfg_value(np_config, "bar_width").and_then(|v| v.parse().ok()))
            .unwrap_or(bars.width)
            .clamp(1, 8),
        spacing: cli
            .spacing
            .or_else(|| cfg_value(np_config, "bar_spacing").and_then(|v| v.parse().ok()))
            .unwrap_or(bars.spacing)
            .clamp(0, 8),
        shape: cli
            .shape
            .or_else(|| cfg_value(np_config, "bar_shape").and_then(|v| Shape::from_name(&v)))
            .unwrap_or(Shape::Block),
    }
}

/// cava's stereo output requires an EVEN bar count; computed from the active
/// style so the bars fill the available columns.
fn bar_count_for(cols: usize, style: &BarStyle) -> usize {
    ((cols / (style.width + style.spacing).max(1)) / 2 * 2).max(2)
}

/// Take over a freshly spawned cava child: store it in CAVA_CHILD, drain its
/// stderr, and return the piped stdout for the frame reader.
fn adopt_child(mut child: Child) -> ChildStdout {
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take();
    *CAVA_CHILD.lock().unwrap() = Some(child);
    if let Some(err) = stderr {
        drain_cava_stderr(err);
    }
    stdout
}

/// Respawn cava with a bar count recomputed from the current width, after a
/// b/g keypress changed the bar geometry.
fn respawn_cava(cols: usize, user_config: &str) {
    let style = STYLE.lock().unwrap().unwrap();
    let count = bar_count_for(cols, &style);
    let Some(path) = TEMP_CONFIG.lock().unwrap().clone() else {
        return;
    };
    let _ = write_temp_config(count, user_config); // same path rewritten in place
    let extra = EXTRA_ARGS.lock().unwrap().clone();
    if let Some(mut old) = CAVA_CHILD.lock().unwrap().take() {
        let _ = old.kill();
    }
    if let Some(child) = spawn_cava(&path, &extra) {
        let stdout = adopt_child(child);
        read_frames(stdout, count);
        eprintln!("cava-np: respawned cava with bars = {count}");
    }
}

/// Startup assertion: the cava child must still be alive after 2s and must
/// have produced at least one parsed frame within 5s; otherwise dump cava's
/// stderr and exit with an error instead of rendering an empty screen forever.
fn wait_for_first_frame(config_path: &Path) {
    thread::sleep(Duration::from_secs(2));
    if let Some(status) = child_status() {
        eprintln!("cava-np: ERROR: cava exited during startup (status {status})");
        dump_cava_err();
        let _ = fs::remove_file(config_path);
        std::process::exit(1);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if FRAMES_SEEN.load(Ordering::SeqCst) > 0 {
            break;
        }
        if Instant::now() >= deadline {
            eprintln!("cava-np: ERROR: no frame received from cava within 5s of startup");
            dump_cava_err();
            kill_cava();
            let _ = fs::remove_file(config_path);
            std::process::exit(1);
        }
        // bail early if the child died while we were waiting for a frame
        if let Some(status) = child_status() {
            eprintln!("cava-np: ERROR: cava exited while waiting for first frame (status {status})");
            dump_cava_err();
            let _ = fs::remove_file(config_path);
            std::process::exit(1);
        }
        thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "cava-np: cava startup OK ({} frame(s) parsed, child alive)",
        FRAMES_SEEN.load(Ordering::SeqCst)
    );
}

/// Resolve the startup theme and bar style from CLI flags and config files,
/// log both, store them in the shared THEME/STYLE slots, and return the style.
fn apply_startup_settings(cli: &Cli, home: &str, user_config: &str, np_config: &str, bars: &Bars) -> BarStyle {
    let theme = resolve_theme_choice(cli, np_config, user_config, home);
    eprintln!("cava-np: theme: {}", theme.name);
    *THEME.lock().unwrap() = Some(theme);

    let style = resolve_style(cli, np_config, bars);
    eprintln!(
        "cava-np: style: {} {}+{}",
        style.shape.name(),
        style.width,
        style.spacing
    );
    *STYLE.lock().unwrap() = Some(style);
    style
}

/// Log the artUrl resolved during startup.
fn log_startup_art_url(art_enabled: bool) {
    let art_url = NOW
        .lock()
        .ok()
        .and_then(|n| n.as_ref().map(|m| m.art_url.clone()))
        .unwrap_or_default();
    eprintln!("cava-np: startup: art_enabled={art_enabled} artUrl={art_url}");
}

/// Hide the cursor and render frames until q/Ctrl-C ends the process.
fn run_render_loop(cli: &Cli, kitty: bool, user_config: &str, bars: &Bars) {
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[?25l"); // hide cursor
    let _ = out.flush();

    let mut size = term_size();
    let mut last_check = Instant::now();
    loop {
        // Re-check the terminal size once a second and adapt.
        if last_check.elapsed() >= Duration::from_secs(1) {
            let fresh = term_size();
            if fresh != size {
                size = fresh;
                let _ = out.write_all(b"\x1b[2J"); // clear stale content on resize
            }
            last_check = Instant::now();
        }
        // A bar width/spacing change (keys b/g) requests a cava respawn with
        // a bar count recomputed from the available columns.
        if PENDING_RESPAWN.swap(0, Ordering::SeqCst) == 1 {
            respawn_cava(size.0, user_config);
        }
        render(&mut out, size.0, size.1, cli.art_enabled, cli.art_rows, kitty, bars);
        thread::sleep(Duration::from_millis(16)); // ~60 fps
    }
}

/// Log the resolved flags and layout to stderr at startup.
fn log_startup(cli: &Cli, kitty: bool, cols: usize, lines: usize) {
    eprintln!(
        "cava-np: flags: art_enabled={} art_rows={} player={} theme={} kitty={kitty} extra={:?}",
        cli.art_enabled,
        cli.art_rows,
        cli.player.as_deref().unwrap_or("<auto>"),
        cli.theme.as_deref().unwrap_or("<auto>"),
        cli.extra
    );
    eprintln!(
        "cava-np: layout: cols={cols} lines={lines} bar_top=5 (max(5,art_rows) when art on) bar_area_rows={} art_rows={} art_enabled={} kitty={kitty}",
        lines.saturating_sub(5),
        cli.art_rows,
        cli.art_enabled
    );
}

fn main() {
    clean_stale_temp_files(); // remove stale temp files from previous runs
    let cli = parse_cli();
    *EXTRA_ARGS.lock().unwrap() = cli.extra.clone();
    let kitty = in_kitty();
    let (cols, lines) = term_size();
    log_startup(&cli, kitty, cols, lines);

    // Bar geometry from the user's cava config.
    let home = env::var("HOME").unwrap_or_default();
    let user_config = read_user_config();
    let bars = parse_user_cfg(&user_config);
    let np_config = fs::read_to_string(format!("{home}/.config/cava-np/config")).unwrap_or_default();
    let style = apply_startup_settings(&cli, &home, &user_config, &np_config, &bars);

    let bar_count = bar_count_for(cols, &style);
    let Some(config_path) = write_temp_config(bar_count, &user_config) else {
        eprintln!("cava-np: could not write temp cava config");
        std::process::exit(1);
    };
    let Some(child) = spawn_cava(&config_path, &cli.extra) else {
        eprintln!("cava-np: failed to spawn cava (is it installed?)");
        let _ = fs::remove_file(&config_path);
        std::process::exit(1);
    };
    *TEMP_CONFIG.lock().unwrap() = Some(config_path.clone());
    let cava_stdout = adopt_child(child);

    // Ctrl-C / q: kill cava, restore the terminal, exit cleanly.
    ctrlc::set_handler(|| quit_clean()).expect("cava-np: failed to set Ctrl-C handler");

    read_frames(cava_stdout, bar_count);
    poll_player(cli.art_enabled, cli.player.clone(), cli.art_rows, kitty);
    enable_raw_mode(); // stdin cbreak for j/k/b/g/s/q keys (best effort)
    watch_keys();

    wait_for_first_frame(&config_path);
    log_startup_art_url(cli.art_enabled);
    run_render_loop(&cli, kitty, &user_config, &bars);
}
