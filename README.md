<h1 align="center">makiwm</h1>

<p align="center">Niri's little brother, a scrollable-tiling window manager for macOS, written in Rust.</p>

<p align="center">
  <a href="https://github.com/chauveaul/makiwm/releases"><img src="https://img.shields.io/github/v/release/chauveaul/makiwm?include_prereleases" alt="Latest release"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/github/license/chauveaul/makiwm" alt="GPL-3.0 license"></a>
  <img src="https://img.shields.io/badge/macOS-Apple%20Silicon-000000" alt="macOS Apple Silicon">
  <img src="https://img.shields.io/badge/built%20with-Rust-dea584" alt="Built with Rust">
</p>

makiwm (*maki* / 巻 — a Japanese hand-scroll) brings [niri](https://github.com/YaLTeR/niri)'s infinite horizontal scrolling columns and dynamic vertical workspaces to macOS. Instead of re-implementing niri's layout rules from scratch, makiwm vendors and ports niri's own Rust layout engine, KDL configuration parser, and JSON-lines IPC protocol directly to macOS.

It is a single native Rust binary with zero Electron or scripting-runtime overhead, live config hot-reload, a CoreAnimation focus ring, an interactive Overview mode, and optional SIP-off acceleration through the Dock scripting addition.

## Features

- **Faithful niri layout engine.** Infinite horizontal strip of columns per workspace, dynamic vertical workspaces per monitor, `center-focused-column` (`never` / `always` / `on-overflow`), preset widths and heights, tabbed columns, consume/expel, floating windows, fullscreen/maximized modes, and spring/easing animations.
- **100% niri KDL config compatibility.** Bring your existing Linux `niri/config.kdl` directly to macOS, customize every keybind, mouse button, and scroll-wheel action, and save to hot-reload without restarting.
- **Proportional seam resizing.** Includes `adjust-column-seam` to slide the divider between two visible columns while keeping their combined width locked to the viewport.
- **Layout-aware global keybinds.** `CGEventTap` with Carbon `UCKeyTranslate` translates macOS virtual keycodes to X11 keysyms on any keyboard layout (QWERTY, AZERTY, QWERTZ, Dvorak, Colemak).
- **Visual focus ring.** Transparent, click-through CoreAnimation overlay tracking the active window at 120fps, respecting your `focus-ring` width, color, and `geometry-corner-radius`.
- **Interactive live Overview (`Mod+O`).** Captures live window thumbnails via SkyLight and renders your zoomed-out workspace strip on a dimmed per-monitor backdrop with full keyboard navigation and click-to-focus.
- **Non-blocking per-app movers.** Dedicated per-PID coalescing worker threads prevent a single slow Electron/Xcode window from stalling animations across the rest of your desktop.
- **Optional Dock scripting addition (SIP off).** Automatically attaches to a yabai-compatible Dock scripting addition for instant SkyLight moves and true off-screen columns with zero edge peeking; falls back cleanly to Accessibility when unavailable.
- **niri-compatible IPC.** Speaks `niri-ipc` JSON-lines over `$MAKIWM_SOCKET` (also exported as `$NIRI_SOCKET`), with full `makiwm msg` CLI support.

## Install

**Homebrew** (macOS Apple Silicon):

```bash
brew install chauveaul/tap/makiwm
```

**From source** (Rust 1.88 or later):

```bash
git clone https://github.com/chauveaul/makiwm.git
cd makiwm
cargo build --release
```

The binary is built at `./target/release/makiwm`.

## Getting started

1. Stop any other tiling window manager or hotkey daemon (`yabai`, `skhd`, AeroSpace) so they don't compete over windows or keybinds.
2. Grant **Accessibility** and **Input Monitoring** permissions to your terminal (or `makiwm`) in **System Settings → Privacy & Security**. *(Screen Recording is also recommended for live Overview thumbnails.)*
3. Run a read-only check first—this enumerates your real displays and windows without moving anything:
   ```bash
   makiwm --dry-run
   ```
4. Start the daemon:
   ```bash
   makiwm
   ```

On first launch, makiwm writes a macOS-adapted default config to `~/.config/makiwm/config.kdl` with **`Mod` mapped to Option (`Alt`)** so native macOS `Cmd` shortcuts keep working. Edit the file anytime—changes hot-reload automatically.

To run makiwm in the background via Homebrew:

```bash
brew services start makiwm
```

## Commands

| Command | What it does |
| --- | --- |
| `makiwm` | Run the window manager daemon |
| `makiwm --dry-run` | Enumerate real displays & windows and print computed placements without moving anything |
| `makiwm validate` | Validate `~/.config/makiwm/config.kdl` (or `--config <path>`) |
| `makiwm default-config` | Print the built-in macOS default KDL config to stdout |
| `makiwm sa-status` | Check SIP status, Dock scripting addition handshake, and setup instructions |
| `makiwm msg outputs` / `workspaces` / `windows` | Query live state (add `--json` for machine-readable output) |
| `makiwm msg focused-output` / `focused-window` | Inspect the currently focused display or window |
| `makiwm msg action <action>` | Trigger any niri action (e.g. `focus-column-right`, `set-column-width +10%`, `adjust-column-seam +5%`, `toggle-overview`) |

## Configuration

makiwm reads `$MAKIWM_CONFIG`, or `~/.config/makiwm/config.kdl` by default, using standard niri KDL syntax plus an optional top-level `macos { }` block:

```kdl
input {
    // Option (Alt) is the default on macOS; switch to "Super" for Command.
    mod-key "Alt"
}

macos {
    // Enable instant SkyLight moves & true off-screen columns (requires SIP partially off + SA loaded):
    // scripting-addition

    hide-corner "bottom-right" // or "bottom-left"
    off-screen-peek 1          // px kept on-screen when SA is not loaded
    animation-fps 120
}

binds {
    Mod+H { focus-column-left; }
    Mod+L { focus-column-right; }
    Mod+Shift+A { adjust-column-seam "-5%"; }
    Mod+Shift+D { adjust-column-seam "+5%"; }
    Mod+O { toggle-overview; }
}
```

## Optional Dock scripting addition

Without the Dock scripting addition, macOS's WindowServer clamps Accessibility moves so at least 1px of a window stays on-screen; makiwm tucks scrolled columns cleanly on their left/right edge and parks inactive workspaces in `hide-corner`.

If you have SIP partially disabled and want true off-screen columns and zero-AX-latency moves, run `makiwm sa-status` for the exact commands to load a yabai-compatible Dock scripting addition, then uncomment `scripting-addition` in `config.kdl`. makiwm automatically detects and attaches to the socket without restarting.

## Architecture

| Crate / Path | Role |
| --- | --- |
| `crates/niri-ipc` | Upstream `niri-ipc` protocol and `clap` action definitions |
| `crates/makiwm-config` | Pure-Rust macOS port of `niri-config` (`xkeysym` instead of `smithay`, plus `macos { }`) |
| `crates/makiwm-layout` | Headless port of niri's scrolling/floating/workspace layout and animation engine (`window_placements()`) |
| `src/platform/` | macOS Accessibility, SkyLight focus & capture, `CGEventTap` + Carbon keymap, per-PID movers, CoreAnimation focus ring & Overview |
| `src/daemon.rs` | Event loop bridging macOS events, `makiwm-layout`, IPC server, and config hot-reload |

## License

[GNU General Public License v3.0](./LICENSE) (matching upstream [niri](https://github.com/YaLTeR/niri)).
