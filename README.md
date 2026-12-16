<h1 align="center">makiwm</h1>

<p align="center">Niri's little brother, a scrollable-tiling window manager for macOS, written in Rust.</p>

<p align="center">
  <a href="https://github.com/chauveaul/makiwm/actions/workflows/ci.yml"><img src="https://github.com/chauveaul/makiwm/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/chauveaul/makiwm/releases"><img src="https://img.shields.io/github/v/release/chauveaul/makiwm?include_prereleases" alt="Latest release"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/github/license/chauveaul/makiwm" alt="GPL-3.0 license"></a>
  <img src="https://img.shields.io/badge/macOS-Apple%20Silicon-000000" alt="macOS Apple Silicon">
  <img src="https://img.shields.io/badge/built%20with-Rust-dea584" alt="Built with Rust">
</p>

makiwm (*maki* / 巻 — a Japanese hand-scroll) brings [niri](https://github.com/YaLTeR/niri)'s infinite horizontal scrolling columns and dynamic vertical workspaces to macOS. Instead of re-implementing niri's layout rules from scratch, makiwm vendors and ports niri's own Rust layout engine, KDL configuration parser, and JSON-lines IPC protocol directly to macOS.

It is a single native Rust binary with zero Electron or scripting-runtime overhead, live config hot-reload, a CoreAnimation focus ring, and an interactive Overview mode. It is fully self-contained: no other window manager, plug-in or SIP change needed.

## Features

- **Faithful niri layout engine.** Infinite horizontal strip of columns per workspace, dynamic vertical workspaces per monitor, `center-focused-column` (`never` / `always` / `on-overflow`), preset widths and heights, tabbed columns, consume/expel, floating windows, fullscreen/maximized modes, and spring/easing animations.
- **niri KDL config compatibility.** Bring your existing Linux `niri/config.kdl` directly to macOS, customize every keybind, mouse button, and scroll-wheel action, and save to hot-reload without restarting. Binds that can't work on macOS (screenshots, VT switching, screencasting) are listed by `makiwm validate` and logged on load, never silently dropped.
- **Proportional seam resizing.** Includes `adjust-column-seam` to slide the divider between two visible columns while keeping their combined width locked to the viewport.
- **Layout-aware global keybinds.** `CGEventTap` with Carbon `UCKeyTranslate` translates macOS virtual keycodes to X11 keysyms on any keyboard layout (QWERTY, AZERTY, QWERTZ, Dvorak, Colemak).
- **Visual focus ring, borders & insert hint.** Transparent, click-through CoreAnimation overlays tracking visible windows at 120fps, respecting your `focus-ring`, `border`, `insert-hint` (while dragging with `Mod+Drag`), `tab-indicator`, and `geometry-corner-radius` settings.
- **Interactive live Overview (`Mod+O`).** Captures live window thumbnails via SkyLight and renders your zoomed-out workspace strip on a dimmed per-monitor backdrop with full keyboard navigation and click-to-focus.
- **Non-blocking per-app movers.** Dedicated per-PID coalescing worker threads prevent a single slow Electron/Xcode window from stalling animations across the rest of your desktop.
- **Recent-windows switcher (`Option+Tab`).** niri's Alt-Tab switcher with live thumbnails, most recently used first. Hold `Option` and tap `Tab` (`Shift+Tab` goes back), then release to switch. niri's `` Option+` `` (only the focused app's windows) is off by default because it types grave accents on macOS; uncomment it in the `recent-windows` section of your config to use it. While it's open, `A`/`W`/`O` show all windows, this workspace or this display, `Esc` cancels, and your close-window key closes the selected window. Each opening starts on all windows (set `switcher-keep-scope` to keep the last scope, as niri does). Minimized windows, hidden apps' windows and native full-screen windows stay in the list; picking one unminimizes it, unhides its app or shows its full-screen Space, and a window that comes back returns to its old column. The order survives a makiwm restart. Configure it with niri's `recent-windows { }` section.
- **Important Hotkeys overlay (`Mod+Shift+/`).** Lists your key binds using macOS modifier names; shown once at startup unless `hotkey-overlay { skip-at-startup }` is set, and closed by any key press or click.
- **No stranded windows.** If makiwm quits, is stopped or crashes, a small watchdog moves every window left parked at a screen edge or off-screen back onto the main display. Run `makiwm rescue` to do the same by hand.
- **Trackpad 3/4-finger swipe gestures.** 3-finger horizontal swipes scroll columns 1:1 with niri rubber-band physics, 3-finger swipe up toggles Overview (same as `Mod+O`), 3-finger swipe down closes Overview, and 4-finger vertical swipes switch workspaces.
- **Interactive drag move & resize.** Hold `Mod + Left Drag` to reorder columns or move windows across monitors, and `Mod + Right Drag` to resize from the nearest corner. Accidental titlebar drags or double-click zooms snap tiled windows cleanly back into place.
- **Native menu bar strip & live `EventStream` IPC.** Speaks `niri-ipc` JSON-lines over `$MAKIWM_SOCKET` (also exported as `$NIRI_SOCKET`), including `makiwm msg event-stream` for SketchyBar/Übersicht, alongside a minimal native menu bar workspace indicator.

## Install

**Homebrew Cask (recommended — installs `/Applications/makiwm.app` + `makiwm` CLI, keeping a stable app path across upgrades):**

```bash
brew install --cask chauveaul/tap/makiwm
```

**Homebrew Formula (CLI + `brew services`):**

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

```bash
makiwm setup
```

Setup checks **Accessibility**, **Input Monitoring**, and **Screen Recording** permissions, opens the exact System Settings panes if any are missing, creates `~/.config/makiwm/config.kdl` if needed, and checks for competing window managers (`yabai`, `skhd`, AeroSpace).

If you toggle permissions while `makiwm` is already running, it hot-attaches automatically—no restart required.

> **Keep permissions across upgrades (optional):** Because public pre-releases are ad-hoc signed, macOS resets Accessibility/Input Monitoring on upgrade unless the app is signed with a persistent certificate. Run `makiwm setup --sign` once: it creates a self-signed Code Signing certificate named `makiwm-cert` in your login keychain (macOS asks for your password to trust it, and may ask once to let `codesign` use the key: choose **Always Allow**), then signs `/Applications/makiwm.app` with it. Grant the permissions one last time afterwards. From then on, `brew upgrade --cask chauveaul/tap/makiwm` re-signs the app with the same certificate; if permissions ever reset after an upgrade, run `makiwm setup --sign` again.
>
> **First launch:** builds aren't notarized, so macOS may refuse to open the app the first time. Right-click `makiwm.app` → **Open**, or allow it in System Settings → Privacy & Security.

Start `makiwm` in the foreground, or run it on login via Homebrew:

```bash
makiwm
# or
brew services start chauveaul/tap/makiwm
```

By default, **`Mod` is mapped to Option (`Alt`)** so native macOS `Cmd` shortcuts keep working. Edit `~/.config/makiwm/config.kdl` anytime—changes hot-reload automatically.

> **Use one macOS desktop.** makiwm's workspaces replace macOS Spaces, and macOS only lets makiwm see windows on the desktop you're on. Windows left on other desktops aren't tiled and don't appear in the switcher, so move them onto one desktop in Mission Control.

## Commands

| Command | What it does |
| --- | --- |
| `makiwm` | Run the window manager daemon |
| `makiwm setup` | Interactive first-run permission check, System Settings prompts, and default config creation (supports `--sign`, `--autostart`, `--no-autostart`) |
| `makiwm doctor` | Print a single diagnostic report (version, signing, permissions, config, live daemon, logs) |
| `makiwm plugin status` | Check whether this Mac can load makiwm's Dock plug-in and whether it's connected |
| `makiwm --dry-run` | Enumerate real displays & windows and print computed placements without moving anything |
| `makiwm validate` | Validate `~/.config/makiwm/config.kdl` (or `--config <path>`) and list any binds makiwm will ignore on macOS |
| `makiwm default-config` | Print the built-in macOS default KDL config to stdout |
| `makiwm rescue` | Move every window that is out of reach (parked at a screen edge or off-screen) back onto the main display |
| `makiwm msg outputs` / `workspaces` / `windows` | Query live state (add `--json` for machine-readable output) |
| `makiwm msg focused-output` / `focused-window` | Inspect the currently focused display or window |
| `makiwm msg event-stream` | Stream live `niri-ipc` events (`WorkspacesChanged`, `WindowsChanged`, `WindowFocusChanged`, `OverviewOpenedOrClosed`) |
| `makiwm msg action <action>` | Trigger any niri action (e.g. `focus-column-right`, `set-column-width +10%`, `adjust-column-seam +5%`, `toggle-overview`) |

### Status bars: reserving space

A bar can keep windows from tiling under it, the way a layer-shell exclusive zone does on Wayland. On its IPC connection it sends, per output:

```json
{"SetExclusiveZone": {"output": "Built-in Retina Display", "top": 46}}
```

`top`, `right`, `bottom` and `left` are distances in points from that edge of the output (any you leave out are 0). They overlap the menu bar and Dock insets rather than adding to them, and `layout { struts { } }` and `gaps` still apply inside what's left. The reservation lasts as long as the connection: resend to change it, send zeros to drop it, and makiwm releases it when the bar disconnects or crashes. [noren](https://github.com/chauveaul/Noren) does this for every bar with `"exclusive": true` (its default).

## Configuration

makiwm reads `$MAKIWM_CONFIG`, or `~/.config/makiwm/config.kdl` by default, using standard niri KDL syntax plus an optional top-level `macos { }` block:

```kdl
input {
    // Option (Alt) is the default on macOS; switch to "Super" for Command.
    mod-key "Alt"
}

macos {
    hide-corner "below"        // "below" (vertical), "bottom-right", or "bottom-left"
    off-screen-peek 1          // px of a parked window kept on screen
    animation-fps 120
    restore-layout true        // put windows back after a restart, and when re-docking (per display set)
    restart-on-crash true      // relaunch makiwm.app after a crash (3 tries a minute)
    workspace-switch "auto"    // "animated" / "instant"; auto = instant (smoothest for Electron apps)
    menubar true               // show the native menu bar workspace strip & dropdown
    banner-position "top-center" // "top-right" / "bottom-center" if a notch utility covers banners
    switcher-keep-scope false  // true: Option+Tab reopens with the scope (W/O) it closed with, as in niri
}

binds {
    Mod+H { focus-column-left; }
    Mod+L { focus-column-right; }
    Mod+Shift+A { adjust-column-seam "-5%"; }
    Mod+Shift+D { adjust-column-seam "+5%"; }
    Mod+O { toggle-overview; }
}
```

## Multiple monitors

Each monitor gets its own vertical stack of workspaces, as in niri, and `focus-monitor-*`, `move-column-to-monitor-*` and friends move between them. makiwm follows monitors being plugged in or out, resolution and arrangement changes while it runs: the outputs resize, windows re-tile to the new size, and with `restore-layout` the layout last used with that set of displays comes back.

To make a monitor one more row of workspaces instead, give it `own-workspace`:

```kdl
output "SAMSUNG" {          // names from `makiwm msg outputs`
    own-workspace "above"   // or "below"
}
```

It then keeps a single workspace. `focus-workspace-up` / `focus-window-or-workspace-up` past the first workspace of your other monitor go onto it, and `focus-workspace-down` from it comes back to that first workspace; `move-column-to-workspace-up` / `-down` and `move-window-to-workspace-up` / `-down` carry the column or window across the same way. With `"below"` it sits after the other monitor's last workspace (niri's empty workspace at the end is still reached first). Several monitors on the same side are stacked in the order of their `output` sections. Other workspace actions (by index, gestures, the Overview) still see the monitor's own stack.

When monitors sit side by side, a column half out of view isn't left peeking onto the neighboring monitor: once the layout is at rest it's hidden like any scrolled-away column, and parked windows are tucked away from the side another display is on.

## How windows are moved

makiwm moves every window through macOS Accessibility (a synchronous round trip into each app's main thread). macOS's WindowServer keeps part of a window on screen, so makiwm tucks scrolled columns on their left/right edge, and parks inactive workspaces straight below the screen while they slide, then in `hide-corner` at rest. Window opacity and shadow rules (`window-rule { opacity ... }`, `shadow { off; }`, `toggle-window-rule-opacity`) can't take effect: macOS only lets the Dock change another app's windows that way.

makiwm needs no other window manager, plug-in or SIP change. A `scripting-addition` line left in an older config is ignored with a warning.

### makiwm's own Dock plug-in

Only the Dock can move other apps' windows without those limits. makiwm ships an optional Dock plug-in (`crates/makiwm-dock`, no yabai): with it loaded, hidden windows park fully off screen, workspace switches slide all the way up and down, and moves skip the round trip into each app. It needs SIP partly disabled (debugging restrictions off) and, on Apple Silicon, the `-arm64e_preview_abi` boot argument.

Build and load it with:
```sh
crates/makiwm-dock/build.sh          # builds arm64e libmakiwm_dock.dylib next to makiwm
sudo makiwm plugin load              # injects into Dock.app via lldb + dlopen
sudo makiwm plugin sudoers --install # optional: passwordless auto-reload when the Dock restarts
```

makiwm looks for the plug-in on `~/Library/Application Support/makiwm/dock.sock` and falls back to Accessibility whenever it's missing. `makiwm plugin status` shows requirements, connection, and auto-reload status; `makiwm plugin unload` drops it cleanly; `macos { dock-plugin false; }` stops makiwm from ever contacting it.

## Troubleshooting

- **Windows take a moment to paint after switching workspaces.** Electron/Chromium apps (Slack, Discord, Obsidian, Notion) and browsers may throttle or enter macOS App Nap while parked on another workspace. For apps that wake slowly, disable App Nap per app:
  ```sh
  defaults write <bundle-id> NSAppSleepDisabled -bool YES
  ```
  (for example `com.tinyspeck.slackmacgap`, `com.hnc.Discord`, `md.obsidian`, `app.zen-browser.zen`; costs slightly more battery while idle) and restart that app. Running with `RUST_LOG=makiwm=debug makiwm` logs per-app Accessibility move durations and total workspace-switch placement times.

- **Windows stuck off-screen.** makiwm parks windows of other workspaces at a screen corner. If makiwm stops, its watchdog brings them back; run `makiwm rescue` to do it by hand.
- **Windows are the wrong size or spill onto another monitor after plugging one in.** Check `makiwm msg outputs`: every connected display should be listed with its current size. makiwm picks up display changes within a second; the log (`~/Library/Logs/makiwm/makiwm.log`) has an `adding display` or `display … changed to` line for each.
- **A window is missing from the layout or the switcher.** It's probably on another macOS desktop (see Getting started); move it to the current one.
- **Blank previews in the switcher or Overview.** Grant Screen Recording to makiwm in System Settings → Privacy & Security.
- **Some windows aren't tiled, or a window's column is empty.** makiwm's workspaces replace macOS desktops (Spaces), and it can only place windows on the desktop you're on. Windows on other desktops are adopted when you switch there, and left alone (not moved) while their desktop isn't shown; the log lists them. For the smoothest experience, keep your windows on one desktop: drag them over in Mission Control.
- **Keybinds stopped working after an upgrade.** macOS resets Accessibility and Input Monitoring for ad-hoc signed apps; re-enable them, then run `makiwm setup --sign` so the next upgrade keeps them.
- **makiwm crashed or did something odd.** It logs to `~/Library/Logs/makiwm/makiwm.log` (warnings, errors and every crash with a backtrace, plus a pointer to macOS's crash report if it died outright). For more detail, run it from a terminal with `RUST_LOG=makiwm=debug makiwm`.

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
