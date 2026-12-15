//! Stdin watcher (j/k/b/g/s/q) and tty cbreak mode.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;

use crate::config::persist_config;
use crate::quit_clean;
use crate::render::STYLE;
use crate::themes::cycle_theme;

/// Set to 1 by the key watcher when b/g changed the bar geometry and cava must
/// be respawned with a recomputed bar count.
pub(crate) static PENDING_RESPAWN: AtomicUsize = AtomicUsize::new(0);

/// Saved `stty -g` state of /dev/tty, restored on quit.
pub(crate) static STTY_SAVED: Mutex<Option<String>> = Mutex::new(None);

/// Run `stty <args> < /dev/tty` and return its output.
fn run_stty(args: &str) -> Option<std::process::Output> {
    Command::new("sh")
        .args(["-c", &format!("stty {args} < /dev/tty")])
        .output()
        .ok()
}

/// Put the tty in cbreak mode (saving old settings) so keypresses arrive
/// unbuffered. We must NOT use full `stty raw` — raw disables OPOST, so "\n"
/// would no longer imply carriage return and every rendered row would start
/// where the previous one ended (the "sparse blocks" bug).
/// `-icanon -echo` keeps output post-processing (ONLCR) intact.
/// Returns false if /dev/tty is unavailable.
pub(crate) fn enable_raw_mode() -> bool {
    let Some(saved) = run_stty("-g")
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
    else {
        return false;
    };
    let applied = run_stty("-icanon -echo min 1 time 0")
        .map(|o| o.status.success())
        .unwrap_or(false);
    if applied {
        *STTY_SAVED.lock().unwrap() = Some(saved);
    }
    applied
}

/// Restore the tty settings saved by enable_raw_mode.
pub(crate) fn restore_tty() {
    let Some(saved) = STTY_SAVED.lock().unwrap().take() else {
        return;
    };
    let _ = run_stty(&saved);
}

/// Cycle bar width (1,2,3) or spacing (0,1,2), or rotate the shape.
/// Width/spacing changes request a cava respawn with a recomputed bar count.
pub(crate) fn cycle_style(key: u8) {
    let style = {
        let mut guard = STYLE.lock().unwrap();
        let mut style = guard.unwrap_or_default();
        match key {
            b'b' => {
                style.width = match style.width {
                    1 => 2,
                    2 => 3,
                    _ => 1,
                };
                PENDING_RESPAWN.store(1, Ordering::SeqCst);
            }
            b'g' => {
                style.spacing = match style.spacing {
                    0 => 1,
                    1 => 2,
                    _ => 0,
                };
                PENDING_RESPAWN.store(1, Ordering::SeqCst);
            }
            b's' => style.shape = style.shape.next(),
            _ => {}
        }
        *guard = Some(style);
        style
    }; // STYLE guard dropped before persist_config (which locks THEME/STYLE)
    eprintln!(
        "cava-np: style: {} {}+{}",
        style.shape.name(),
        style.width,
        style.spacing
    );
    persist_config();
}

/// Handle one keypress from stdin: j/k cycle the theme, b/g/s the bar style,
/// q (or the Ctrl-C byte in cbreak mode) quits. Everything else is a no-op.
fn handle_key(key: u8) {
    match key {
        b'j' => cycle_theme(1),
        b'k' => cycle_theme(-1),
        b'b' | b'g' | b's' => cycle_style(key),
        b'q' | 0x03 => quit_clean(),
        _ => {}
    }
}

/// Watch stdin byte-by-byte (cbreak mode) and dispatch keypresses.
pub(crate) fn watch_keys() {
    thread::spawn(|| {
        use std::io::Read;
        let mut stdin = std::io::stdin();
        let mut byte = [0u8; 1];
        while let Ok(1) = stdin.read(&mut byte) {
            handle_key(byte[0]);
        }
    });
}
