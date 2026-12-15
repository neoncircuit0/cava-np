//! Spawning the cava child, draining its stderr, and reading raw frames.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;

// ---------- Shared state between threads ----------

/// The running cava child, killed on quit and respawned on style changes.
pub(crate) static CAVA_CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// Path of our generated temp cava config, removed on quit.
pub(crate) static TEMP_CONFIG: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Capped copy of the cava child's stderr, dumped by the startup assertion.
pub(crate) static CAVA_STDERR: Mutex<String> = Mutex::new(String::new());

/// Number of frames the reader thread has parsed so far.
pub(crate) static FRAMES_SEEN: AtomicUsize = AtomicUsize::new(0);

/// Latest parsed cava frame (bar heights, 0..1000 each).
pub(crate) static LATEST_FRAME: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Spawn cava with our temp config, forwarding any extra CLI args to it.
/// Both stdout (raw frames) and stderr (startup diagnostics) are piped.
pub(crate) fn spawn_cava(config_path: &Path, extra: &[String]) -> Option<Child> {
    Command::new("cava")
        .arg("-p")
        .arg(config_path)
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()
}

/// Drain the cava child's stderr on a background thread: log every line to
/// our own stderr and keep a capped copy in CAVA_STDERR for the startup
/// assertion to dump on failure.
pub(crate) fn drain_cava_stderr(stderr: impl std::io::Read + Send + 'static) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                eprintln!("cava-np: cava stderr: {trimmed}");
                if let Ok(mut log) = CAVA_STDERR.lock() {
                    if log.len() < 8192 {
                        log.push_str(trimmed);
                        log.push('\n');
                    }
                }
            }
            line.clear();
        }
    });
}

/// Print the captured cava stderr (used by the startup assertion on failure).
pub(crate) fn dump_cava_err() {
    if let Ok(log) = CAVA_STDERR.lock() {
        let text = log.trim_end();
        if !text.is_empty() {
            eprintln!("cava-np: --- cava stderr ---\n{text}\n------------------------");
        }
    }
}

/// Byte-wise state machine that strips ANSI escape sequences — OSC
/// (`ESC ]` … `BEL` or `ESC \`) and any other `ESC` / CSI sequence — from
/// cava's raw stream, yielding one line per frame delimiter (`\n`).
struct EscapeStripper {
    state: u8, // 0 normal, 1 saw ESC, 2 in OSC, 3 OSC saw ESC, 4 in CSI
    line: Vec<u8>,
}

impl EscapeStripper {
    fn new() -> Self {
        EscapeStripper { state: 0, line: Vec::new() }
    }

    /// Feed one byte; returns the completed frame line when `\n` arrives.
    fn feed(&mut self, byte: u8) -> Option<Vec<u8>> {
        match self.state {
            0 => match byte {
                0x1b => self.state = 1,
                b'\n' => return Some(std::mem::take(&mut self.line)),
                _ => self.line.push(byte),
            },
            1 => match byte {
                b']' => self.state = 2, // OSC
                b'[' => self.state = 4, // CSI
                0x1b => self.state = 1, // repeated ESC
                _ => self.state = 0,    // 2-byte escape complete, drop
            },
            2 => match byte {
                0x07 => self.state = 0, // OSC terminated by BEL
                0x1b => self.state = 3, // maybe ESC \ terminator
                _ => {}
            },
            3 => match byte {
                b'\\' | 0x07 => self.state = 0, // OSC terminated by ESC \ (or BEL)
                _ => self.state = 2,
            },
            4 => {
                if (0x40..=0x7e).contains(&byte) {
                    self.state = 0; // CSI final byte
                }
            }
            _ => self.state = 0,
        }
        None
    }
}

/// Parse one frame line (bar_delimiter `;`, values as u16), count it, log
/// the first few frames, and publish it as the latest frame.
fn handle_frame(bytes: &[u8], expected_bars: usize, parsed_logs: &mut u32) {
    let text = String::from_utf8_lossy(bytes);
    let frame: Vec<u16> = text
        .split(';')
        .filter_map(|v| v.trim().parse::<u16>().ok())
        .collect();
    if frame.is_empty() {
        return;
    }
    FRAMES_SEEN.fetch_add(1, Ordering::SeqCst);
    if *parsed_logs < 5 {
        let min = frame.iter().min().copied().unwrap_or(0);
        let max = frame.iter().max().copied().unwrap_or(0);
        eprintln!(
            "cava-np: parsed frame #{}: {} values (expected ~{expected_bars}), min={min}, max={max}{}",
            parsed_logs,
            frame.len(),
            if max == 0 {
                "  <-- ALL ZEROS: child config problem, not drawing"
            } else {
                ""
            }
        );
        *parsed_logs += 1;
    }
    *LATEST_FRAME.lock().unwrap() = frame.iter().map(|&v| v as u32).collect();
}

/// Read cava's raw bar stream on a background thread, stripping any terminal
/// escape sequences (e.g. the OSC title `ESC ] 0 ; cava BEL`) before parsing
/// frames. Frames are split on frame_delimiter 10, bars on bar_delimiter 59.
/// Logs the first raw bytes and the first few parsed frames to stderr so we
/// can tell "child emits zeros" apart from "drawing is broken".
pub(crate) fn read_frames(stdout: impl std::io::Read + Send + 'static, expected_bars: usize) {
    thread::spawn(move || {
        let mut reader = stdout;
        let mut stripper = EscapeStripper::new();
        let mut raw_head: Vec<u8> = Vec::new();
        let mut logged_raw = false;
        let mut parsed_logs = 0u32;
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break; // cava exited / pipe closed
            }
            if raw_head.len() < 256 {
                let take = (256 - raw_head.len()).min(n);
                raw_head.extend_from_slice(&buf[..take]);
            }
            if !logged_raw {
                logged_raw = true;
                eprintln!(
                    "cava-np: first raw bytes from cava ({} bytes): {:?}",
                    raw_head.len(),
                    String::from_utf8_lossy(&raw_head)
                );
            }
            for &byte in &buf[..n] {
                if let Some(line) = stripper.feed(byte) {
                    handle_frame(&line, expected_bars, &mut parsed_logs);
                }
            }
        }
        eprintln!("cava-np: cava stdout closed (EOF), reader thread exiting");
        if let Ok(mut guard) = CAVA_CHILD.lock() {
            if let Some(child) = guard.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => eprintln!("cava-np: cava exit status: {status}"),
                    Ok(None) => eprintln!("cava-np: cava still running at EOF"),
                    Err(e) => eprintln!("cava-np: try_wait failed: {e}"),
                }
            }
        }
    });
}
