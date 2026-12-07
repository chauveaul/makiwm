# makiwm

A [niri](https://github.com/YaLTeR/niri)-faithful scrollable-tiling window manager for macOS, written in Rust.

*maki* (巻 / *makimono*) is a Japanese hand-scroll — matching niri's infinite horizontal strip of columns per vertical workspace.

## Architecture

`makiwm` vendors and ports niri's core Rust crates so layout semantics, KDL configuration, and IPC match upstream niri directly:

- `crates/niri-ipc`: Upstream `niri-ipc` JSON-lines protocol and `clap` action CLI (unchanged).
- `crates/makiwm-config`: Headless macOS port of `niri-config` (pure-Rust `xkeysym` instead of `smithay`), preserving 100% niri KDL syntax plus an optional top-level `macos { }` section.
- `crates/makiwm-layout`: Headless port of niri's scrollable-tiling layout engine and spring/easing animations (columns, view-offset centering, preset widths/heights, tabbed columns, floating space, fullscreen/maximized modes, dynamic vertical workspaces, multi-monitor, overview zoom math, and `Layout::window_placements()`).
- `src/`: macOS daemon and CLI (`CGEventTap` global hotkeys with Carbon layout-aware `UCKeyTranslate` keycode→keysym mapping, `AXUIElement` / `AXObserver` / `NSWorkspace` window tracking, per-PID async coalescing mover threads, SkyLight window focus, visual CoreAnimation focus-ring overlay, interactive live Overview overlay via SkyLight window capture, optional yabai-compatible Dock scripting addition client, Unix socket IPC server, and mtime config hot-reload).

## Installation

### Homebrew (Apple Silicon)

```bash
brew install chauveaul/tap/makiwm
```

### Building & Testing from Source

```bash
cargo build --release
cargo test --workspace
```

(The repository includes `.cargo/config.toml` setting `-C symbol-mangling-version=v0` on macOS so `knuffel`/`chumsky` parser symbols link cleanly under Apple `ld_prime`.)

## Usage

Before running `makiwm` live, stop any other tiling window manager or hotkey daemon (such as `yabai` or `skhd`) so they don't compete over windows or keybinds.

### 1. Read-only dry run (safe check)

Enumerates your real displays and windows, runs them through the niri layout engine, and prints computed placements without moving or focusing anything:

```bash
./target/release/makiwm --dry-run
```

### 2. Run the daemon

```bash
./target/release/makiwm
```

On first launch, `makiwm` creates `~/.config/makiwm/config.kdl` from the built-in macOS default config (or you can inspect it with `makiwm default-config` and validate edits with `makiwm validate`). Editing the config file hot-reloads binds, layout options, and animations automatically.

### 3. IPC (`makiwm msg`)

`makiwm` listens on `$MAKIWM_SOCKET` (default `/tmp/makiwm-<uid>.sock`) and exports both `MAKIWM_SOCKET` and `NIRI_SOCKET` to spawned apps:

```bash
makiwm msg outputs
makiwm msg workspaces
makiwm msg windows
makiwm msg focused-window
makiwm msg action focus-column-right
makiwm msg action set-column-width +10%
makiwm msg action toggle-column-tabbed-display
makiwm msg action toggle-overview
```

## Permissions & Optional SIP-Off Acceleration

- **Accessibility** (*System Settings → Privacy & Security → Accessibility*): Required to read, move, resize, and observe windows.
- **Input Monitoring** (*System Settings → Privacy & Security → Input Monitoring*): Required for global `CGEventTap` keybinds and mouse/wheel binds.
- **Optional Dock Scripting Addition (SIP partially disabled)**:
  Without SIP disabled, macOS clamps windows so at least 1px remains on-screen; `makiwm` parks off-screen / inactive-workspace windows neatly in the configured corner (`hide-corner` + `off-screen-peek`).
  If you have SIP partially disabled and a yabai-compatible Dock scripting addition loaded (`/tmp/yabai-sa_<user>.socket`), enable it in `config.kdl`:

```kdl
macos {
    scripting-addition
    hide-corner "bottom-right" // or "bottom-left"
    off-screen-peek 1
    animation-fps 120
}
```

When active, `makiwm` uses `SLSMoveWindowWithGroup` via the scripting addition for instant, zero-AX-roundtrip moves and true off-screen column positioning. If the socket is unavailable, it automatically falls back to Accessibility.

## Default Keybinds

By default, `Mod` is mapped to **Option (`Alt`)** in `crates/resources/default-config.kdl` (`input { mod-key "Alt" }`) so standard macOS `Cmd` shortcuts remain untouched. Change it to `"Super"` if you prefer Command as `Mod`.

All niri KDL keybind features are supported (custom key combos, `Shift`/`Ctrl`/`Alt`/`Super`/`Mod`, mouse & scroll-wheel binds, `cooldown-ms`, `repeat=false`, `spawn`, `spawn-sh`, press/release bindings, and every layout/workspace/monitor action).

## License

GPL-3.0-or-later (matching upstream [niri](https://github.com/YaLTeR/niri), see [LICENSE](LICENSE)).
