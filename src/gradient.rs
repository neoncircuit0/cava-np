//! Color math: ANSI truecolor escapes, visible-width counting, and the
//! cava-style gradient LUT.

/// Format an ANSI truecolor foreground escape for an RGB color.
pub(crate) fn fg(c: (u8, u8, u8)) -> String {
    format!("\x1b[38;2;{};{};{}m", c.0, c.1, c.2)
}

/// Format an ANSI truecolor background escape for an RGB color.
pub(crate) fn bg(c: (u8, u8, u8)) -> String {
    format!("\x1b[48;2;{};{};{}m", c.0, c.1, c.2)
}

/// Count the visible terminal cells of a string that may contain SGR escapes.
pub(crate) fn vis_len(s: &str) -> usize {
    let mut n = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c2 in chars.by_ref() {
                if c2 == 'm' {
                    break;
                }
            }
        } else {
            n += 1;
        }
    }
    n
}

// ---------- cava-style gradient (ported from output/terminal_ncurses.c) ----------

/// Build the gradient LUT exactly like cava: `size` colors interpolated in
/// linear RGB between the theme's gradient stops. Index 0 is the bottom of
/// the bar area (gradient_color_1), the last index is the top.
pub(crate) fn build_lut(stops: &[(u8, u8, u8)], size: usize) -> Vec<(u8, u8, u8)> {
    let n = stops.len();
    if n == 0 || size == 0 {
        return Vec::new();
    }
    if n == 1 || size == 1 {
        return vec![stops[0]; size];
    }
    let mut lut = Vec::with_capacity(size);
    for i in 0..size {
        let seg = (i as f64 / (size - 1) as f64) * (n - 1) as f64;
        let j = (seg as usize).min(n - 2);
        let t = seg - j as f64;
        let (a, b) = (stops[j], stops[j + 1]);
        let lerp = |x: u8, y: u8| (x as f64 + (y as f64 - x as f64) * t).round() as u8;
        lut.push((lerp(a.0, b.0), lerp(a.1, b.1), lerp(a.2, b.2)));
    }
    lut
}

/// Parse `#rrggbb` into RGB; surrounding quotes and the leading `#` are optional.
pub(crate) fn parse_hex(s: &str) -> Option<(u8, u8, u8)> {
    let h = s
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}
