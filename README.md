# cava-np

A terminal music visualizer with a now-playing header: cava's spectrum bars under a live track/progress line, album art in the corner, hotkey-driven themes and bar styles. Built for kitty (pixel-crisp art via the Kitty graphics protocol) with a half-block fallback for other terminals.

## Screenshots

![catppuccin-mocha-pink](docs/screenshot-pink.png)
![nord](docs/screenshot-nord.png)
![gruvbox](docs/screenshot-gruvbox.png)

## Features

- Spectrum bars driven by [cava](https://github.com/karlstav/cava) (spawned as a subprocess)
- Now-playing header: ♪ title, artist, progress bar, elapsed/total (via playerctl)
- Album art top-left (Kitty graphics protocol in kitty; ▀ half-blocks elsewhere)
- 11 built-in themes (catppuccin variants, dracula, nord, gruvbox, tokyo-night, rose-pine, everforest) plus cava config `gradient_color_*` fallback
- Live hotkeys (no restart):

| Key | Action |
| --- | --- |
| `j` / `k` | next / previous theme |
| `b` / `g` / `s` | cycle bar width / gap / shape |
| `q` | quit |

- Persists theme + bar style to `~/.config/cava-np/config`; honors `~/.config/cava/config` for cava settings

## Requirements

- Rust toolchain (via [rustup](https://rustup.rs) or your distro's `rust`/`cargo` package)
- [cava](https://github.com/karlstav/cava) and [playerctl](https://github.com/altdesktop/playerctl) installed and on PATH
- [kitty](https://sw.kovidgoyal.net/kitty/) terminal for crisp album art (optional)

## Install

Clone and install from source:

```sh
git clone https://github.com/neoncircuit0/cava-np
cd cava-np
cargo install --path .
```

Or install directly from git in one step:

```sh
cargo install --git https://github.com/neoncircuit0/cava-np
```

## Usage

```sh
cava-np                 # run
cava-np --theme nord    # start with a specific theme
cava-np --no-art        # disable album art
```

Config: `~/.config/cava-np/config` (theme, bar_width, bar_spacing, bar_shape), e.g.:

```ini
theme = catppuccin-mocha-pink
bar_width = 2
bar_spacing = 1
bar_shape = block
```

Cava itself is configured as usual in `~/.config/cava/config`.

### Support

[![ko-fi](https://ko-fi.com/img/githubbutton_sm.svg)](https://ko-fi.com/U1U82AQ6S8)

## License

GPL-3.0, see [LICENSE](LICENSE). cava-np runs cava as a separate process; cava is GPL-3.0 as well.
