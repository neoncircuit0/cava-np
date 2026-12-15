//! Album art: fetch/decode/cache, Kitty graphics protocol, half-block fallback.

use std::env;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicU32;
use std::sync::Mutex;

use crate::gradient::{bg, fg};

/// Downscaled cover art ready for the panel: RGB8 pixels of `w` x `h`,
/// where `h` = 2 * panel terminal rows (a ▀ half-block is 2 px per row).
#[derive(Clone)]
pub(crate) struct Art {
    pub(crate) w: usize,
    pub(crate) h: usize,
    pub(crate) rgb: Vec<u8>,
}

/// The decoded cover art for the current track, if one loaded.
pub(crate) static ART_PIXELS: Mutex<Option<Art>> = Mutex::new(None);

/// Pending Kitty payload: (image id, 128x128 PNG) transmitted on next frame.
pub(crate) static ART_PNG: Mutex<Option<(u32, Vec<u8>)>> = Mutex::new(None);

/// Next Kitty graphics image id to assign.
pub(crate) static KITTY_IMG_ID: AtomicU32 = AtomicU32::new(1);

/// Kitty image id currently displayed (0 = none).
pub(crate) static KITTY_ACTIVE_ID: AtomicU32 = AtomicU32::new(0);

/// Last image id whose placement was logged, so we log once per image.
pub(crate) static KITTY_PLACE_LOGGED: AtomicU32 = AtomicU32::new(0);

/// Default art panel height in terminal rows (--art-rows N). The panel is a
/// square: N rows x 2N columns of ▀ half-blocks = (2N)x(2N) pixels.
pub(crate) const DEFAULT_ART_ROWS: usize = 6;

/// True when running inside Kitty.
pub(crate) fn in_kitty() -> bool {
    env::var_os("KITTY_WINDOW_ID").is_some()
}

/// Base64-encode bytes (for Kitty graphics protocol payloads).
pub(crate) fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Percent-decode a `file://` URL into a filesystem path.
pub(crate) fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?.as_bytes();
    let mut path = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == b'%' && i + 2 < rest.len() {
            let hex = std::str::from_utf8(&rest[i + 1..i + 3]).ok()?;
            path.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            path.push(rest[i]);
            i += 1;
        }
    }
    Some(PathBuf::from(String::from_utf8_lossy(&path).into_owned()))
}

/// Cover-fit an image into a `size` x `size` square: scale to fill, center-crop.
fn cover_fit_square(img: &image::RgbImage, size: u32) -> image::RgbImage {
    let scale = (size as f32 / img.width() as f32).max(size as f32 / img.height() as f32);
    let w = ((img.width() as f32 * scale).ceil() as u32).max(size);
    let h = ((img.height() as f32 * scale).ceil() as u32).max(size);
    let big = image::imageops::resize(img, w, h, image::imageops::FilterType::Lanczos3);
    let ox = ((w - size) / 2) as i64;
    let oy = ((h - size) / 2) as i64;
    let mut square = image::RgbImage::new(size, size);
    for y in 0..size {
        for x in 0..size {
            square.put_pixel(x, y, *big.get_pixel((x as i64 + ox) as u32, (y as i64 + oy) as u32));
        }
    }
    square
}

/// Build the Kitty graphics payload: decode the cover, cover-crop it to a
/// 128x128 square, and PNG-encode it into memory.
pub(crate) fn kitty_png_128(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?.to_rgb8();
    let square = cover_fit_square(&img, 128);
    let mut cur = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(square)
        .write_to(&mut cur, image::ImageFormat::Png)
        .ok()?;
    Some(cur.into_inner())
}

/// Decode art from raw bytes (never re-read the cache file), cover-fit it into
/// the (2N)x(2N) pixel panel box, cache it as a PNG under /tmp/cava-np-art-<pid>,
/// and return the RGB pixels for rendering.
pub(crate) fn load_art_bytes(bytes: &[u8], art_rows: usize) -> Option<Art> {
    let img = image::load_from_memory(bytes).ok()?.to_rgb8();
    eprintln!("cava-np: art: decoded {}x{}", img.width(), img.height());
    let size = (art_rows * 2) as u32;
    let square = cover_fit_square(&img, size);
    let cache = env::temp_dir().join(format!("cava-np-art-{}", std::process::id()));
    let _ = image::DynamicImage::ImageRgb8(square.clone())
        .save_with_format(&cache, image::ImageFormat::Png);
    eprintln!("cava-np: art: panel {}x{} at x=0", art_rows * 2, art_rows);
    Some(Art {
        w: size as usize,
        h: size as usize,
        rgb: square.into_raw(),
    })
}

/// Download cover art bytes over http(s) via curl.
pub(crate) fn fetch_art_bytes(url: &str) -> Option<Vec<u8>> {
    let out = Command::new("curl")
        .args(["-sSfL", "--max-time", "5", url])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Append one art-panel row: each terminal cell is a ▀ half-block whose
/// foreground is the top pixel color and background the bottom pixel color.
pub(crate) fn draw_art_row(buf: &mut String, art: &Art, row: usize, panel_w: usize) {
    let y0 = row * 2;
    if y0 + 1 >= art.h {
        for _ in 0..panel_w {
            buf.push(' ');
        }
        return;
    }
    let w = panel_w.min(art.w);
    for x in 0..w {
        buf.push_str(&fg(art.px(x, y0)));
        buf.push_str(&bg(art.px(x, y0 + 1)));
        buf.push('▀');
    }
    for _ in w..panel_w {
        buf.push(' ');
    }
    buf.push_str("\x1b[0m");
}

impl Art {
    /// RGB pixel at (x, y).
    pub(crate) fn px(&self, x: usize, y: usize) -> (u8, u8, u8) {
        let i = (y * self.w + x) * 3;
        (self.rgb[i], self.rgb[i + 1], self.rgb[i + 2])
    }
}
