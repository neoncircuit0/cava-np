//! Frame rasterization: header, bars (block/half/dot/line shapes), art overprint.

use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use crate::art::{base64, draw_art_row, Art, ART_PNG, ART_PIXELS, KITTY_ACTIVE_ID, KITTY_PLACE_LOGGED};
use crate::cava::LATEST_FRAME;
use crate::config::Bars;
use crate::gradient::{bg, build_lut, fg, vis_len};
use crate::player::{fmt_time, NowPlaying, NOW};
use crate::themes::{builtin_theme, Theme, DEFAULT_THEME, THEME};

// ---------- Catppuccin Mocha palette (now-playing header) ----------

/// Mauve: "♪ now playing" title and the filled part of the progress bar.
pub(crate) const MAUVE: (u8, u8, u8) = (0xcb, 0xa6, 0xf7);

/// Pink: track title.
pub(crate) const PINK: (u8, u8, u8) = (0xf5, 0xc2, 0xe7);

/// Text: progress icon and time.
pub(crate) const TEXT: (u8, u8, u8) = (0xcd, 0xd6, 0xf4);

/// Subtext: artist — album line.
pub(crate) const SUBTEXT: (u8, u8, u8) = (0xa6, 0xad, 0xc8);

/// Overlay: right-aligned key hints and the empty part of the progress bar.
pub(crate) const OVERLAY: (u8, u8, u8) = (0x93, 0x99, 0xb2);

// ---------- Bar style (live: keys b/g/s) ----------

/// Bar glyph shapes, switchable live with the s key.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Shape {
    /// █ plus ▁▂▃▄▅▆▇ partials (cava-style).
    Block,
    /// ▀ half-blocks with fg/bg gradient colors.
    Half,
    /// ▪ partial / • full.
    Dot,
    /// │ thin.
    Line,
}

impl Shape {
    /// Lowercase name used in configs and logs.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Shape::Block => "block",
            Shape::Half => "half",
            Shape::Dot => "dot",
            Shape::Line => "line",
        }
    }

    /// Parse a shape name from a config value; None when unknown.
    pub(crate) fn from_name(s: &str) -> Option<Shape> {
        match s.trim().trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase().as_str() {
            "block" => Some(Shape::Block),
            "half" => Some(Shape::Half),
            "dot" => Some(Shape::Dot),
            "line" => Some(Shape::Line),
            _ => None,
        }
    }

    /// Next shape in the cycle block -> half -> dot -> line -> block.
    pub(crate) fn next(&self) -> Shape {
        match self {
            Shape::Block => Shape::Half,
            Shape::Half => Shape::Dot,
            Shape::Dot => Shape::Line,
            Shape::Line => Shape::Block,
        }
    }
}

/// Live bar geometry: columns per bar, gap between bars, glyph shape.
#[derive(Clone, Copy)]
pub(crate) struct BarStyle {
    pub(crate) width: usize,
    pub(crate) spacing: usize,
    pub(crate) shape: Shape,
}

impl Default for BarStyle {
    /// The built-in default: width 2, spacing 1, block shape.
    fn default() -> Self {
        BarStyle {
            width: 2,
            spacing: 1,
            shape: Shape::Block,
        }
    }
}

/// The active bar style, set at startup and changed by the b/g/s keys.
pub(crate) static STYLE: Mutex<Option<BarStyle>> = Mutex::new(None);

/// Screen layout for one frame: where the bar area starts and how the art
/// square (if any) carves out the top-left corner.
struct View {
    bar_top: usize,
    /// Bar-area rows.
    rows: usize,
    /// Art square height in terminal rows (0 when hidden).
    art_rows: usize,
    show_art: bool,
    /// First header column when art is shown.
    text_off: usize,
    /// Kitty: never write into the art rectangle's cells.
    protect: bool,
}

impl View {
    fn new(cols: usize, lines: usize, art: &Option<Art>, art_on: bool, art_rows_cfg: usize, kitty: bool) -> View {
        // Art: a square of N terminal rows x 2N columns = (2N)x(2N) pixels at
        // the TOP-LEFT (rows 0..N-1, cols 0..2N-1), only when enabled and a
        // cover was loaded. Header text starts at column 2N+1 then; bars
        // always use the full width.
        let detected = art.as_ref().map(|a| a.h / 2).unwrap_or(0); // actual art rows
        let show_art = art_on && detected > 0 && cols > 2 * art_rows_cfg + 2;
        let art_rows = if show_art { detected } else { 0 };
        let text_off = if show_art { 2 * art_rows + 1 } else { 0 };
        // In Kitty, graphics are deleted when their cells are erased, so while
        // art is active we must NEVER emit anything for cols 0..2N-1 on rows
        // 0..N-1 (no spaces, no \x1b[K over them) — those rows are positioned
        // absolutely past the art rectangle instead.
        let protect = kitty && show_art;
        // Rows 0..4 are reserved (header text rows 0..3, one blank separator
        // row 4, art rectangle rows 0..N-1 in cols 0..2N-1): the bar area starts
        // strictly below at 0-based row bar_top = max(5, art_rows) when art is
        // on (the art rectangle is art_rows tall, so its bottom row would
        // otherwise collide with the first bar row), else 5. No bar glyph may
        // ever appear on rows 0..bar_top-1 outside the art rectangle.
        const BAR_TOP_MIN: usize = 5;
        let bar_top = if show_art { BAR_TOP_MIN.max(art_rows) } else { BAR_TOP_MIN };
        let rows = lines.saturating_sub(bar_top).max(1); // bar-area rows
        View {
            bar_top,
            rows,
            art_rows,
            show_art,
            text_off,
            protect,
        }
    }
}

/// Draw one frame with plain ANSI escapes. Paint order per frame:
/// BARS first, then HEADER, then ART LAST (absolute cursor positioning),
/// so the art overprints any bar that reaches the top-left corner.
pub(crate) fn render(
    out: &mut impl Write,
    cols: usize,
    lines: usize,
    art_on: bool,
    art_rows_cfg: usize,
    kitty: bool,
    bars: &Bars,
) {
    let frame = LATEST_FRAME.lock().unwrap().clone();
    let now = NOW.lock().unwrap().clone();
    let art = ART_PIXELS.lock().unwrap().clone();
    let theme = THEME
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| Theme {
            name: DEFAULT_THEME.to_string(),
            stops: builtin_theme(DEFAULT_THEME).unwrap(),
        });
    let style = STYLE.lock().unwrap().unwrap_or_default();
    let view = View::new(cols, lines, &art, art_on, art_rows_cfg, kitty);

    let mut buf = String::with_capacity(64 * 1024);
    draw_bars(&mut buf, &frame, &style, &view, cols, bars, &theme.stops);
    draw_header(&mut buf, &now, &theme, &view, cols);
    draw_art(&mut buf, &art, &view, kitty);
    let _ = out.write_all(buf.as_bytes());
    let _ = out.flush();
}

/// LUT index for a bar-area cell at row r (0 = top of the bar area); index 0
/// of the LUT is the bottom row.
fn lut_index(rows: usize, r: usize, lut_len: usize) -> usize {
    if lut_len <= 1 {
        0
    } else {
        (rows - 1 - r) * (lut_len - 1) / (rows - 1).max(1)
    }
}

/// Draw the cava bars, full width, starting at terminal row bar_top+1
/// (1-based). Ported from cava's terminal_ncurses.c:
///  - gradient LUT of gradient_size = bar-area rows (cap 64), linear-RGB
///    interpolation between the theme stops, index 0 = bottom row;
///  - each bar drawn bottom-aligned with the 8-level glyphs
///    ▁▂▃▄▅▆▇█ chosen by the bar's fractional height in its top cell
///    (8x vertical resolution); bar height = value/ascii_max_range(1000)
///    * rows cells, absolute (NOT per-frame max);
///  - row color taken from the LUT at that cell's vertical position,
///    foreground only, background default.
fn draw_bars(
    buf: &mut String,
    frame: &[u32],
    style: &BarStyle,
    view: &View,
    cols: usize,
    bars: &Bars,
    stops: &[(u8, u8, u8)],
) {
    // clear the separator rows between header and bar area (0-based rows
    // 4..bar_top-1) without touching the art rect
    for sep in 4..view.bar_top {
        if view.protect && sep < view.art_rows {
            buf.push_str(&format!("\x1b[{};{}H\x1b[K", sep + 1, 2 * view.art_rows + 1));
        } else {
            buf.push_str(&format!("\x1b[{};1H\x1b[K", sep + 1));
        }
    }
    buf.push_str(&format!("\x1b[{};1H", view.bar_top + 1)); // first bar row (1-based)
    let ctx = BarCtx {
        style,
        view,
        bars,
        lut: &build_lut(stops, view.rows.min(64)), // gradient_size
        glyphs: &[' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'],
    };
    for r in 0..view.rows {
        draw_bar_row(buf, r, frame, cols, &ctx);
    }
    // \x1b[J here only clears BELOW the cursor (bottom row) — the art rect at
    // the top is above the cursor, so kitty keeps the graphic.
    buf.push_str("\x1b[J");
}

/// Per-frame context shared by every bar row.
struct BarCtx<'a> {
    style: &'a BarStyle,
    view: &'a View,
    bars: &'a Bars,
    lut: &'a [(u8, u8, u8)],
    glyphs: &'a [char; 9],
}

/// Draw one row of bars at bar-area row r (0 = top): position the cursor, pick
/// the row color from the gradient LUT, draw the bars, then pad the row to
/// the full terminal width so no stale pixels remain.
fn draw_bar_row(buf: &mut String, r: usize, frame: &[u32], cols: usize, ctx: &BarCtx) {
    let unit = ctx.style.width + ctx.style.spacing;
    let row = ctx.view.bar_top + r; // 0-based screen row of this bar row
    let in_art = ctx.view.protect && row < ctx.view.art_rows;
    if in_art {
        // skip the art rectangle: position past it, never touch cols 0..2N-1
        buf.push_str(&format!("\x1b[{};{}H", row + 1, 2 * ctx.view.art_rows + 1));
    }
    // bar count recomputed from the available columns every frame
    let avail_w = if in_art { cols - 2 * ctx.view.art_rows } else { cols };
    let count = frame.len().min(avail_w / unit.max(1));
    // LUT index for this cell's vertical position (screen-space gradient)
    let li = lut_index(ctx.view.rows, r, ctx.lut.len());
    let color = if ctx.lut.is_empty() { ctx.bars.solid } else { ctx.lut[li] };
    buf.push_str(&fg(color));
    let base = (ctx.view.rows - 1 - r) * 8; // eighth-units below this cell
    for &v in frame.iter().take(count) {
        match ctx.style.shape {
            Shape::Block | Shape::Dot | Shape::Line => {
                push_bar(buf, ctx.style.shape, v as usize, ctx.view.rows, base, ctx.style.width, ctx.glyphs)
            }
            Shape::Half => {
                push_half_bar(buf, v as usize, ctx.view.rows, r, ctx.style.width, ctx.lut, ctx.bars.solid)
            }
        }
        for _ in 0..ctx.style.spacing {
            buf.push(' ');
        }
    }
    let drawn = if in_art {
        2 * ctx.view.art_rows + count * unit
    } else {
        count * unit
    };
    for _ in drawn..cols {
        buf.push(' ');
    }
    buf.push_str("\x1b[0m\n");
}

/// Append `ch` `width` times.
fn fill(buf: &mut String, ch: char, width: usize) {
    for _ in 0..width {
        buf.push(ch);
    }
}

/// Append one full-cell bar (block/dot/line shapes): height in 1/8 cells,
/// full █ when the bar fills the whole cell, a partial glyph for the
/// remainder, blank above.
fn push_bar(
    buf: &mut String,
    shape: Shape,
    value: usize,
    rows: usize,
    base: usize,
    width: usize,
    glyphs: &[char; 9],
) {
    // h8 = round(value/1000 * rows * 8): height in 1/8 cells
    let h8 = ((value * rows * 8 + 500) / 1000).min(rows * 8);
    let level = h8.saturating_sub(base).min(8);
    let g = match shape {
        Shape::Block => glyphs[level],
        Shape::Dot => match level {
            0 => ' ',
            8 => '•',
            _ => '▪',
        },
        Shape::Line => {
            if level >= 1 {
                '│'
            } else {
                ' '
            }
        }
        Shape::Half => unreachable!(),
    };
    fill(buf, g, width);
}

/// Append one half-block bar (▀): 2 vertical pixels per cell, py measured from
/// the BOTTOM (r=rows-1 -> py=0), so a bottom-anchored bar fills the pixels
/// with py < hp2.
fn push_half_bar(
    buf: &mut String,
    value: usize,
    rows: usize,
    r: usize,
    width: usize,
    lut: &[(u8, u8, u8)],
    solid: (u8, u8, u8),
) {
    let hp2 = ((value * rows * 2 + 500) / 1000).min(rows * 2); // height in half-pixels
    let py_bot = (rows - 1 - r) * 2; // lower pixel of the cell
    let py_top = py_bot + 1; // upper pixel of the cell
    let fb = py_bot < hp2;
    let ft = py_top < hp2;
    // LUT index for a pixel row (0 = bottom of bar area)
    let li_px = |py: usize| {
        if lut.len() <= 1 {
            0
        } else {
            py * (lut.len() - 1) / (rows * 2 - 1).max(1)
        }
    };
    let cbot = if lut.is_empty() { solid } else { lut[li_px(py_bot)] };
    let ctop = if lut.is_empty() { solid } else { lut[li_px(py_top)] };
    match (ft, fb) {
        (true, true) => {
            buf.push_str(&fg(ctop));
            buf.push_str(&bg(cbot));
            fill(buf, '▀', width);
            buf.push_str("\x1b[0m");
        }
        (false, true) => {
            buf.push_str(&fg(cbot));
            fill(buf, '▄', width);
            buf.push_str("\x1b[0m");
        }
        (true, false) => {
            buf.push_str(&fg(ctop));
            buf.push_str(&bg((0, 0, 0)));
            fill(buf, '▀', width);
            buf.push_str("\x1b[0m");
        }
        (false, false) => fill(buf, ' ', width),
    }
}

/// Truncate a string to at most `avail` chars.
fn truncate(s: &str, avail: usize) -> String {
    s.chars().take(avail).collect()
}

/// Write one header row at an absolute position: when the row intersects the
/// art rectangle (Kitty), start at col text_off+1 and use \x1b[K only (never
/// write into cols 0..2N-1); otherwise pad from column 0 as usual.
fn put_header_row(buf: &mut String, row: usize, content: &str, view: &View, cols: usize) {
    if view.protect && row < view.art_rows {
        buf.push_str(&format!("\x1b[{};{}H", row + 1, view.text_off + 1));
        buf.push_str(content);
        buf.push_str("\x1b[K\n");
    } else {
        buf.push_str(&format!("\x1b[{};1H", row + 1));
        let mut used = 0;
        if view.show_art {
            for _ in 0..view.text_off {
                buf.push(' ');
            }
            used = view.text_off;
        }
        buf.push_str(content);
        used += vis_len(content);
        for _ in used..cols {
            buf.push(' ');
        }
        buf.push_str("\x1b[K\n");
    }
}

/// Right-aligned header label: "theme · hints" when it fits, just the hints
/// otherwise, left-truncated on narrow windows so it never collides with
/// the title.
fn header_label(theme_name: &str, avail: usize) -> String {
    const HINTS: &str = "j/k b/g/s q";
    let full = format!("{theme_name} · {HINTS}");
    let label = if full.chars().count() <= avail {
        full
    } else {
        HINTS.to_string()
    };
    label
        .chars()
        .skip(label.chars().count().saturating_sub(avail))
        .collect()
}

/// Header row 0: "♪ now playing" left in mauve, right-aligned dim label.
fn title_row(avail: usize, label: &str) -> String {
    let title_max = avail.saturating_sub(label.chars().count() + 1).max(1);
    let title: String = "♪ now playing".chars().take(title_max).collect();
    let mut line = String::new();
    line.push_str(&fg(MAUVE));
    line.push_str(&title);
    let pad = avail
        .saturating_sub(vis_len(&title) + label.chars().count())
        .max(1);
    for _ in 0..pad {
        line.push(' ');
    }
    line.push_str(&fg(OVERLAY));
    line.push_str(label);
    line.push_str("\x1b[0m");
    line
}

/// Header row 1: track title, bold pink.
fn track_title_row(title: &str, avail: usize) -> String {
    let mut line = String::new();
    line.push_str("\x1b[1m");
    line.push_str(&fg(PINK));
    line.push_str(&truncate(title, avail));
    line.push_str("\x1b[0m");
    line
}

/// Header row 2: "artist — album", subtext.
fn track_sub_row(artist: &str, album: &str, avail: usize) -> String {
    let sub = [artist, album]
        .iter()
        .filter(|x| !x.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" — ");
    let mut line = String::new();
    line.push_str(&fg(SUBTEXT));
    line.push_str(&truncate(&sub, avail));
    line.push_str("\x1b[0m");
    line
}

/// Header row 3: status icon + progress bar + m:ss/m:ss.
fn progress_row(meta: &NowPlaying, cols: usize) -> String {
    let icon = match meta.status.to_ascii_lowercase().as_str() {
        "playing" => "▶",
        "paused" => "⏸",
        _ => "⏹",
    };
    let bar_w = (cols / 4).clamp(10, 40);
    let frac = if meta.length > 0.0 {
        (meta.position / meta.length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = (frac * bar_w as f64) as usize;
    let mut line = String::new();
    line.push_str(&fg(TEXT));
    line.push_str(icon);
    line.push(' ');
    line.push_str(&fg(MAUVE));
    for _ in 0..filled {
        line.push('█');
    }
    line.push_str(&fg(OVERLAY));
    for _ in filled..bar_w {
        line.push('░');
    }
    line.push_str(&fg(TEXT));
    line.push(' ');
    line.push_str(&format!(
        "{}/{}",
        fmt_time(meta.position),
        fmt_time(meta.length)
    ));
    line.push_str("\x1b[0m");
    line
}

/// Header row for the no-player case: dim "nothing playing".
fn placeholder_row(text: &str, avail: usize) -> String {
    let mut line = String::new();
    line.push_str(&fg(SUBTEXT));
    line.push_str(&truncate(text, avail));
    line.push_str("\x1b[0m");
    line
}

/// Draw the 4-line now-playing header (rows 0..3).
fn draw_header(buf: &mut String, now: &Option<NowPlaying>, theme: &Theme, view: &View, cols: usize) {
    let avail = cols.saturating_sub(view.text_off).max(1);
    let label = header_label(&theme.name, avail);
    put_header_row(buf, 0, &title_row(avail, &label), view, cols);
    match now {
        Some(m) => {
            put_header_row(buf, 1, &track_title_row(&m.title, avail), view, cols);
            put_header_row(buf, 2, &track_sub_row(&m.artist, &m.album, avail), view, cols);
            put_header_row(buf, 3, &progress_row(m, cols), view, cols);
        }
        None => {
            put_header_row(buf, 1, &placeholder_row("nothing playing", avail), view, cols);
            put_header_row(buf, 2, "", view, cols);
            put_header_row(buf, 3, "", view, cols);
        }
    }
}

/// Draw the art square LAST, overprinting the top-left (rows 0..N-1,
/// cols 0..2N-1): the Kitty graphics protocol inside Kitty, else ▀ half-blocks.
fn draw_art(buf: &mut String, art: &Option<Art>, view: &View, kitty: bool) {
    if !view.show_art {
        return;
    }
    if kitty {
        transmit_kitty(buf, view.art_rows);
        pin_kitty(buf, view.art_rows);
    } else if let Some(art) = art {
        for r in 0..view.art_rows {
            buf.push_str(&format!("\x1b[{};1H", r + 1));
            draw_art_row(buf, art, r, 2 * view.art_rows);
        }
    }
}

/// Transmit the pending Kitty image (APC: ESC _ G ... ESC \) in <=4096-byte
/// base64 chunks, deleting the previous graphic first. Per the kitty spec the
/// placement keys c/r are the SIZE of the placement in cells and the position
/// is the current cursor, so we move the cursor to the top-left cell first.
/// q=2 suppresses responses; continuations m=1, final chunk m=0.
fn transmit_kitty(buf: &mut String, art_rows: usize) {
    let Some((id, png)) = ART_PNG.lock().unwrap().take() else {
        return;
    };
    let old = KITTY_ACTIVE_ID.swap(id, Ordering::SeqCst);
    if old != 0 {
        eprintln!("cava-np: kitty APC delete i={old}");
        buf.push_str(&format!("\x1b_Ga=d,d=i,i={old},q=2\x1b\\"));
    }
    let b64 = base64(&png);
    let art_cols = 2 * art_rows;
    buf.push_str("\x1b[1;1H"); // cursor to top-left cell
    let bytes = b64.as_bytes();
    let nchunks = bytes.len().div_ceil(4096);
    for (ci, part) in bytes.chunks(4096).enumerate() {
        let m = if ci + 1 == nchunks { 0 } else { 1 };
        let part = std::str::from_utf8(part).unwrap();
        if ci == 0 {
            eprintln!(
                "cava-np: kitty APC transmit i={id} chunk 1/{nchunks} m={m} ({} b64 bytes)",
                part.len()
            );
            buf.push_str(&format!(
                "\x1b_Ga=T,f=100,s=128,v=128,i={id},c={art_cols},r={art_rows},q=2,m={m};{part}\x1b\\"
            ));
        } else {
            eprintln!(
                "cava-np: kitty APC transmit i={id} chunk {}/{nchunks} m={m} ({} b64 bytes)",
                ci + 1,
                part.len()
            );
            buf.push_str(&format!("\x1b_Gm={m};{part}\x1b\\"));
        }
    }
}

/// Re-pin the current Kitty placement every frame so the image stays on top
/// at the top-left even if something cleared it.
fn pin_kitty(buf: &mut String, art_rows: usize) {
    let id = KITTY_ACTIVE_ID.load(Ordering::SeqCst);
    if id == 0 {
        return;
    }
    // log the placement once per image id, not 60x/second
    if KITTY_PLACE_LOGGED.swap(id, Ordering::SeqCst) != id {
        eprintln!("cava-np: kitty APC place i={id} c={} r={} z=999", 2 * art_rows, art_rows);
    }
    buf.push_str(&format!(
        "\x1b[1;1H\x1b_Ga=p,i={id},c={},r={},z=999,q=2\x1b\\",
        2 * art_rows,
        art_rows
    ));
}
