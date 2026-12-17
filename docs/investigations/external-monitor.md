# Plugging in an external monitor (2026-12-16)

## What was seen

With makiwm 0.4.13 running on the MacBook's built-in display, plugging in a SAMSUNG 1080p
monitor (arranged to the right of the laptop in System Settings) left things in a mess:

- Windows were shuffled around, some showed up on the external monitor, and a sliver of a
  parked window peeked out at the bottom of the external monitor.
- Windows on the laptop screen were the wrong size.
- There was no way to treat the external monitor as a workspace "row" reached with
  `Option+K` (`focus-window-or-workspace-up`).

## What was going on

`makiwm msg outputs` listed a single output, `"Built-in Retina Display": 1800x1169`, while
macOS (`system_profiler SPDisplaysDataType`, and a probe asking `NSScreen` and CoreGraphics)
had two:

| display  | CoreGraphics bounds (pt)      |
|----------|-------------------------------|
| built-in | `0,0 1512x982` (main)         |
| SAMSUNG  | `1512,0 1920x1080`            |

So makiwm **never noticed the monitor**. Worse, plugging it in had changed the built-in
display's scaled resolution from 1800x1169 to 1512x982 points, which makiwm didn't notice
either. Every symptom follows from that:

- makiwm kept tiling for an 1800-point-wide laptop screen. Columns it thought were on screen
  between x=1512 and x=1800 were really on the SAMSUNG, and windows were sized for a screen
  bigger than the real one.
- Windows it parked at the laptop screen's "bottom-right corner" (1799, 1168) landed on or
  next to the SAMSUNG.

**Why it didn't notice:** makiwm learned about display changes only from
`NSApplicationDidChangeScreenParametersNotification`. AppKit posts that notification when
`-[NSApplication sendEvent:]` handles its screen-changed event, which happens only in an app
running `[NSApp run]`. makiwm runs a bare `CFRunLoopRun()` and never pumps AppKit events, so
the notification never came. (Displays were read only at startup, which is why a restart
"fixed" it.)

A second problem showed up once the displays were known: with a monitor to the **right**,
niri's half-visible "peek" column at the laptop's right edge (for example a column at
x=1510, 732 pt wide) draws its other 730 pt on the external monitor, over its windows. On a
single display that part is simply off screen.

## Changes

### Display changes are picked up while running

- `src/platform/displays.rs`
  - `displays()` now takes each display's frame from CoreGraphics (`CGGetActiveDisplayList`
    + `CGDisplayBounds`), which the WindowServer keeps current, and its scale from the
    display mode (`CGDisplayCopyDisplayMode`: pixel width / point width).
  - `NSScreen` still supplies the display's name and its menu bar / Dock insets, but only when
    its size matches CoreGraphics'. If AppKit hasn't caught up yet, the insets last seen for
    that display are reused, and a display AppKit doesn't list yet gets a fallback name
    (`Built-in Retina Display` for the built-in panel, `Display <id>` otherwise). Names are
    cached per display id, so an output keeps its name while connected.
  - `watch_reconfiguration()` registers a `CGDisplayRegisterReconfigurationCallback`. Unlike
    the AppKit notification it works on a bare `CFRunLoop`. `take_reconfigured()` reports a
    change once.
  - `signature()`: the displays' ids and bounds, cheap to compare.
- `src/platform/ffi.rs`: bindings for the CoreGraphics display functions above.
- `src/daemon.rs`
  - `poll_displays()`, called on every tick: re-syncs the outputs when the callback fired, and
    also once a second compares `signature()` with the last one as a safety net, so a change
    is picked up within a second even if no callback arrives.
  - `sync_displays()` records the signature and logs
    `display "…" changed to WxH at X,Y @ S (work …)` when a known display's geometry changes.
    Before, only added displays were logged.
  - The callback is registered at startup, before the window observers.
- The old AppKit notification observer stays; it's harmless.

With this, plugging in a monitor adds its output, resizes the laptop output to its new
geometry (re-tiling its windows), and restores the layout saved for that set of displays
(`restore-layout`, unchanged).

### Windows don't spill onto a neighboring monitor

- `src/daemon.rs`
  - `DisplayNeighbors::of()` (replaces `display_has_below`) works out whether another display
    touches each display's bottom, right and left edge.
  - `spills_onto_other_display()`: whether part of a window outside its output lands on
    another display (more than 2 pt of it).
  - In `apply_placements`, a tiled window that would spill onto another display is placed as
    hidden, like any scrolled-away column, during animations too. The first version only did
    this at rest, and testing showed columns flying across the external monitor while
    scrolling left and right. The focused window stays shown at rest (it only spills when it's
    wider than the screen), and floating windows go where they're put. A column scrolling in
    from the edge next to another display therefore appears once it's fully on its own
    display.
- `src/platform/mover.rs` (Accessibility path, without the Dock plug-in)
  - `PlacementContext` gains `has_display_right` / `has_display_left`.
  - Scrolled-away columns no longer hug an edge that has a display on the other side (they'd
    show on it); they go to a corner instead.
  - `hide-corner "bottom-right"` turns into bottom-left when a display sits to the right (and
    the other way round), unless displays are on both sides.
  - Test: `side_by_side_displays_park_away_from_the_neighbor`.

### `own-workspace`: a monitor as one more workspace row

New option on `output` sections:

```kdl
output "SAMSUNG" {
    own-workspace "above"   // or "below"
}
```

- `crates/makiwm-config/src/output.rs`: `Output::own_workspace: Option<WorkspaceRow>`
  (`Above` / `Below`), parsed from `"above"` / `"below"`; anything else is a config error.
  Test: `parse_own_workspace`.
- `crates/makiwm-layout/src/layout/monitor.rs`: `Monitor::workspace_count()` and
  `Monitor::workspace_has_windows(idx)`, read-only helpers. niri's layout logic itself is
  unchanged.
- `src/daemon.rs`: `apply_own_workspace_rows()` matches each connected display against the
  `output` sections, as the other per-output settings are matched, and hands the result to the
  core on display changes and config reloads.
- `src/wm.rs`: `Wm::step_across_workspace_rows()` runs before an action's usual handling for
  `focus-workspace-up/down`, `focus-window-or-workspace-up/down`,
  `move-column-to-workspace-up/down` and `move-window-to-workspace-up/down`:
  - The rows, top to bottom: `above` outputs in config order, then the workspaces of the active
    ordinary output (or the one focused last), then `below` outputs.
  - At the first workspace of an output (going up) or its last (going down), the action goes on
    to the next row's output: focus moves there, or the column/window is moved there.
    `focus-window-or-workspace-*` first tries the window above or below in the column, as niri
    does.
  - Entering a stack from above lands on its first workspace; from below, on its last
    workspace with windows.
  - An own-workspace output counts its last workspace with windows as its last row, so the
    empty workspace niri keeps after it is never reached this way. With nothing further in
    that direction, the action does nothing there.
  - Not affected: workspace actions by index or name, the `*-under-mouse` variants, trackpad
    gestures, the Overview (while it's open, actions behave as in niri).
  - Tests: `own_workspace_above_is_the_row_over_the_first_workspace`,
    `focus_window_or_workspace_moves_within_the_column_first`,
    `columns_move_across_own_workspace_rows`,
    `own_workspace_below_is_the_row_under_the_last_workspace`,
    `without_own_workspace_outputs_workspace_actions_stay_on_the_output`.

### Rings and other overlays stay on their monitor

After the SAMSUNG was dragged above the laptop in System Settings → Displays, the focus ring
of a window on the SAMSUNG was drawn on the laptop screen. The per-display overlay window for
the SAMSUNG (1920x1080, layer 3) sat at `0,0` instead of `-221,-1080`, so its rings showed up
on the laptop, offset as if they were on the SAMSUNG.

Cause: when displays are rearranged, macOS moves windows left off every screen onto one. That
included makiwm's overlay, still at the SAMSUNG's old spot. AppKit only learns its window
moved from events makiwm never dispatches (bare `CFRunLoop`), so its cached frame stays
wrong. A probe showed that after an outside move, `-[NSWindow setFrame:display:]` with the
frame AppKit thinks the window already has does nothing: the window stays where macOS put it.

- `src/platform/panel.rs`: `pin_window_origin()` asks the WindowServer where one of makiwm's
  windows really is (`SLSGetWindowBounds`) and, if that isn't the wanted origin, moves it there
  with `SLSMoveWindow` on makiwm's own connection (a probe showed such a move sticks).
  `OverlayWindow` calls it after every `set_frame` and `show`; `OverlayWindow::repin()` exposes
  it.
- `src/overlays.rs`: `Overlays::repin_windows()` repins the overlays that stay up: rings and
  borders (`DecorationsOverlay::repin`), tab indicators (`TabIndicatorOverlay::repin`) and the
  Overview backdrops while open (`OverviewOverlay::repin`). The daemon calls it once a second
  from `poll_displays()`. Transient overlays (HUD, banner, switcher, hotkey overlay) are pinned
  when shown.
- `src/platform/focus_ring.rs`: `cg_to_ns_rect()` takes the primary display's height from
  CoreGraphics instead of `NSScreen`.
- `src/platform/ffi.rs`: `SLSMoveWindow` binding.

The repair after a real rearrangement couldn't be checked by hand: the WindowServer doesn't
let another process move makiwm's windows, so the macOS relocation can't be faked.

### Windows that don't take their size

After plugging in the monitor, Aster Mail and Discord overlapped on the laptop although their
focus rings had the right size, and `maximize-column` didn't help. Comparing the layout with
the real window bounds (`CGWindowListCopyWindowInfo`):

| window     | layout      | real                           |
|------------|-------------|--------------------------------|
| Aster Mail | 732 x 912   | 900 x 912                      |
| Discord    | 732 x 912   | 800 x 912                      |
| kitty      | 1888 x 1010 | 1888 x 1056 (on the SAMSUNG)   |

Two causes:

- **Minimum sizes.** Aster Mail and Discord won't go narrower than 900 and 800 pt, so a
  half-width column on the 1512-pt laptop is too narrow and they spill over the next column.
  niri widens a column to its windows' minimum size, but makiwm's `MacWindow::min_size()`
  was always 0 (macOS has no size hints for other apps' windows), and its size is whatever
  makiwm last asked for, never what the app did.
- **Resizes that never landed.** The mover records a resize as applied when Accessibility
  returns success and never sends it again. kitty kept a height from before noren reserved its
  bar: probes showed it ignores a resize close to the size it thinks it has (it snaps to its
  character grid; 1056 -> 1040, 1026 or 1010 did nothing, 980 -> 1010 worked), and AppKit apps
  skip a frame they believe they already have.

Changes:

- `src/daemon.rs`: `audit_window_sizes()`, once a second while nothing animates (and no drag,
  Overview or pending topology restore): for each tiled, non-fullscreen window on screen (not
  spilling onto another display), compares the real bounds with the layout's size (2 pt
  tolerance). A mismatch gets the resize sent again, up to twice a second apart (kitty and
  Electron apps resize asynchronously). If the window then still stays more than 24 pt wider
  than asked, that width becomes its minimum, so a terminal rounding to its grid doesn't count.
  Heights are never learned: apps end up taller than asked for other reasons, and a tile taller
  than its screen would spill onto the next display. Learned minimums are logged
  (`window … won't go below …: sizing its column to fit`), and so are re-sends.
- `src/mac_window.rs`: `learned_min_size`, returned by `min_size()`, raised by
  `learn_min_size()`. niri's column sizing already clamps a column to its windows' minimum
  width, and `Layout::update_window` re-runs it.
- `src/platform/mover.rs`: `WindowMover::resize_again()` clears the cached size like
  `invalidate_window` and marks the window to be **nudged**: its next resize first asks for a
  size 48 pt smaller, then the real one, so kitty and AppKit apps act on it. The flag
  (`AppliedVisuals::nudge`) is carried through the worker's local state.

Checked live: Discord's 800-pt minimum was learned and its column widened. kitty went from
1056 to 1010 after one nudged re-send; before the nudge, two plain re-sends did nothing.
Learned minimums only last until makiwm restarts.

### Docs

- `README.md`: new "Multiple monitors" section and a troubleshooting entry.
- `crates/resources/default-config.kdl`: commented-out `own-workspace` example.

## Not verified yet

- The hot-plug path itself (plugging the monitor in and out while makiwm runs) needs a manual
  test on the real hardware: the log should show `adding display "SAMSUNG"` and
  `display "Built-in Retina Display" changed to 1512x982 …`.
- Whether `NSScreen` catches up on its own in a bare `CFRunLoop` is unknown. If it doesn't, the
  built-in display's menu-bar inset after a resolution change comes from the cached value (the
  same in points), and a newly plugged monitor's insets start as one menu-bar height at the top
  when it has a menu bar (it's the main display, or "Displays have separate Spaces" is on) and
  none otherwise; its Dock, if any, isn't accounted for until AppKit reports it.
  A debug log line (`NSScreen hasn't caught up with display …`) says when that happens.
