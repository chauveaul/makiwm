# MAKI-53: why Option+Tab misses windows and switching feels inconsistent

Investigation only, no fix. Done on 2026-12-08 against `main` @ `e785bf4` (v0.4.2 + Mod+J/K),
with the installed makiwm running on the built-in display. Evidence comes from the code, from
`~/Library/Logs/makiwm/makiwm.log`, and from small probes in [`maki-53-probes/`](maki-53-probes/)
(build one with `swiftc -O <file>.swift -F /System/Library/PrivateFrameworks -framework SkyLight`).

> **Status:** the branch `maki-53-switcher-investigation` fixes R2 (MAKI-54), R4 (MAKI-56) and
> R9 (MAKI-61); see "Fixed on this branch" at the end. R3 (MAKI-55), R5 (MAKI-57), R6
> (MAKI-58), R8 (MAKI-60) and R10 (MAKI-62) are fixed later; see "Fixed afterwards". R1 and R7
> (MAKI-59) are still open.

## TL;DR

The switcher lists only windows **in makiwm's layout** (`Wm::switcher_entries` walks
`layout.workspaces()`). A window is missing whenever makiwm never adopted it or has dropped it.
On this machine the main reason is macOS desktops: there are **11 desktops, and almost every
window is on its own**. macOS only shows makiwm windows on the desktop you're on, so a window on
a desktop you haven't visited since makiwm started isn't in the list. A fullscreen window (Zen
playing YouTube fullscreen) is dropped on purpose.

Switching feels bad for three separate reasons:

1. Picking a window on another desktop makes macOS slide to that desktop.
2. The switcher's idea of "the current window" goes stale whenever focus is on a window makiwm
   doesn't manage, so the preselected entry is off by one.
3. Main-thread AX calls with long or missing timeouts stall the event tap. macOS disabled it 28
   times since yesterday 17:21, and while it's disabled Option+Tab/Option-release keystrokes go
   to the app or get lost.

## What was observed live

| Check | Result |
| --- | --- |
| `makiwm msg windows` | 4 managed windows (Slack, Aster Mail, kitty, Obsidian), all in workspace 1. **Zen is not managed** although it's running with one `AXStandardWindow` (wid 4623). |
| `spacetypes` (SkyLight) | 1 display, **11 user desktops** (Space ids 4–14, type 0) + Space 257 (type 4 = native fullscreen), which is the current one. |
| `spaceprobe` | Zen 4623 is alone on fullscreen Space 257 (`AXFullScreen = true`). Each managed window sits on a **different** desktop: kitty→5, Slack→6, Aster→7, Obsidian→11; Notion→9, Tailscale→4, 2nd kitty→8 aren't managed. |
| AX on Space 257 | `AXWindows` of Slack / kitty / Obsidian / Aster returned **no windows**: macOS only reports windows on the current Space. |
| Log | 110× `not moving N managed window(s) that macOS has on other desktops`, the set changing on every focus change; 28× `CGEventTap disabled by macOS (type=0xfffffffe)` (= disabled by **timeout**), 5 of them this morning; 35 daemon starts. |
| `enumtime` | One full `enumerate_all_windows`-equivalent pass takes **~555 ms**, consistently: one kitty process and Notion don't answer AX and each costs the full 250 ms `SETUP_TIMEOUT`. |
| `defaults read com.apple.dock mru-spaces` | Key absent ⇒ default **on**: macOS reorders desktops by recent use. |

## Part 1: why windows are missing from the switcher

### 1.1 Windows on other macOS desktops are invisible until you visit them (main cause here)

- `enumerate_all_windows` / `enumerate_app_windows` (`src/platform/windows.rs`) use `AXWindows`,
  which only lists the app's windows on the **current** Space (confirmed above).
- makiwm adopts other-desktop windows only when that desktop is shown (`WindowEvent::SpaceChanged`
  re-enumerates) or when one of them gets focus (`focus_external_window`). A window on a desktop
  you haven't visited since makiwm (re)started isn't in the layout, so it isn't in the switcher.
  makiwm restarted 5 times this morning, which resets this each time.
- The README already says "Use one macOS desktop", but this setup has 11, with windows spread
  one per desktop. `notify_other_spaces_once` warns only once per install (marker file), so the
  problem is easy to miss later.

### 1.2 Native-fullscreen windows are dropped on purpose (Zen right now)

- Discovery skips `is_native_fullscreen`, and `handle_moved_or_resized` removes a window from the
  layout as soon as it goes fullscreen (`src/daemon.rs`). Zen playing a YouTube video fullscreen
  therefore disappears from Option+Tab.
- `Wm::remove_window` also calls `focus_history.forget(id)`. When the window leaves fullscreen it
  comes back as a **new** window, appended at a new layout position with no recent-use timestamp.
  From the user's side it "moved" and lost its place in the recent order.

### 1.3 Minimized windows and hidden apps are dropped too

- `AXWindowMiniaturized` → `remove_window`; `AppHidden` (Cmd+H) → `remove_windows_for_pid`. Both
  leave the switcher and lose their recent-use history. On macOS, users expect Option/Cmd+Tab-style
  switchers to offer these (AltTab and Cmd+Tab both do). Coming back means re-adoption at a new
  position.

### 1.4 Apps that don't answer AX lose windows silently

- `enumerate_app_windows` returns nothing on `kAXErrorCannotComplete` (busy or napping app,
  250 ms timeout) and logs only at debug level. `WindowWatcher::retry_unresponsive` retries only
  apps whose *observer* setup failed, not this path. Electron apps in App Nap (Notion, measured
  above) can be skipped on a Space change and only show up after they get focus.

### 1.5 Windows rejected at creation time are never re-checked

- On `AXWindowCreated`, `inspect_window` runs once. If the window isn't ready yet (size < 50 px,
  subrole not set yet, `AXPosition` not settable yet, app slow to answer), it's dropped, and only
  a later focus change or Space change finds it again. Browsers (Gecko / Chromium) create windows
  in stages, so they're likely to hit this. Inferred from the code, not reproduced.

### 1.6 The scope sticks between openings

- `last_switcher_scope` (`src/wm.rs`) reopens the switcher with the scope it last closed with
  (niri does the same). One press of `W` or `O` and every later Option+Tab shows only "This
  workspace" or "This display". The label says so, but it's easy to read as "windows are missing".

### 1.7 Checked and ruled out (for AppKit apps): `AXUIElementDestroyed` on child elements

- Suspected cause: `AXUIElementDestroyed` is registered on the *application* element, so it fires
  for child elements too, and `_AXUIElementGetWindow` on a child returns its window's id. That
  would make `WindowDestroyed` remove the whole window.
- Test (`churnapp` + `destroyprobe`): a test window that adds and removes a button every 200 ms
  produced 9 destroyed events. None resolved to the window: destroyed elements can't be read any
  more, and the handler then falls back to element equality. **Not a cause for AppKit apps.**
- **Gecko (Zen/Firefox) is still unverified.** Gecko builds its own AX tree, and Zen sent no events
  during two passive watches (3 s and 15 s). Makiwm only logs "removing window … no longer exists",
  so the log can't tell why Zen left the layout at 09:32. The fullscreen video (1.2) is the likely
  reason. See R9 for the logging that would settle it.

## Part 2: why switching feels inconsistent

### 2.1 Picking a window on another desktop slides macOS to that desktop

- makiwm keeps every adopted window as a column of one makiwm workspace, but it can't move
  windows that are on other desktops. `apply_placements` skips `other_spaces.managed`, which is
  where the 110 "not moving …" log lines come from.
- On confirm, `focus_window_fast` calls `_SLPSSetFrontProcessWithOptions`, and macOS answers by
  **sliding to that window's desktop** (~0.5 s), not by scrolling makiwm's strip.
  `SpaceChanged` then re-enumerates and the set of "movable" windows flips. Every switch moves you
  between desktops, and makiwm's layout (scroll position, focus ring) doesn't match what's on
  screen.
- With "Automatically rearrange Spaces based on most recent use" on (the default), the desktop
  order itself changes as you switch.

### 2.2 The switcher's "current window" goes stale, so the preselection is off by one

- `mru_advance` assumes the first entry, the layout's focused window, is the window you're in,
  and preselects the next one (`keep_first` only when the layout has no focus).
- When macOS focus moves to a window makiwm doesn't manage (fullscreen Zen, a window on an
  unvisited desktop, a hidden app's window), `focus_external_window` returns early and **layout
  focus stays on the previous managed window**.
- Example: you're in fullscreen Zen, kitty was the last managed window. Tap Option+Tab and the
  switcher preselects the *second* most recent window, skipping kitty. Recent-use timestamps also
  miss all time spent in unmanaged windows.

### 2.3 Main-thread stalls make macOS disable the event tap

`type=0xfffffffe` is `kCGEventTapDisabledByTimeout`: the main run loop didn't service the tap in
time. While that happens, Option+Tab's Tab can reach the focused app, the Option release that
confirms can be lost (the switcher stays open or confirms late), and binds feel flaky. Main-thread
AX work with long timeouts:

- `AxElement::system_wide()` sets **no timeout**, and elements returned from a query don't inherit
  their parent's timeout. So `system_focused_window_is_native_fullscreen()` (called through
  `refresh_native_fullscreen_focus` on **every** `AppActivated`, `FocusedWindowChanged` and
  `SpaceChanged`) can block for macOS's default AX timeout if the focused app is busy. Measured
  with `maki-53-probes/globaltimeout.swift`, that default is **~1.5 s per call** on macOS 27,
  and these paths make several calls in a row.
- Likewise `AxElement::application(pid).focused_window()` in `AppActivated` gives back a window
  element with the default timeout. Only `inspect_window` caps its element at 0.5 s, and it makes
  about 10 calls, so a hung app can still cost several seconds.
- `SpaceChanged` runs a full `enumerate_all_windows` synchronously. That's 555 ms here just from
  two unresponsive apps, and with this many desktops a Space change happens on almost every
  switch.
- Action handling runs inside the tap callback (`handle_tap_event` → `dispatch_action` →
  `commit_and_sync`), so any of the above that runs in the same turn holds the tap.

The log timing fits this: at 09:25:19.29 the other-desktop set changes (a Space change), and the
tap is disabled at 09:25:19.91.

### 2.4 Fixed 750 ms echo guards don't match Space slides or slow apps

- `FocusSyncTracker` treats macOS focus notifications as echoes of makiwm's own request only
  within `PENDING_TIMEOUT` / `ECHO_GUARD` = 750 ms.
- A Space slide plus a slow Electron app (Slack, Notion, Obsidian here) can confirm later than
  that. The late echo is then taken as a real user focus change (`Follow`), and the layout jumps
  to whatever macOS focused.
- The reverse also happens: inside the 750 ms, a real Cmd+Tab or click to another workspace gets
  overridden (`Reassert`).

### 2.5 Recent-use history is easy to lose

- `FocusHistory` lives only in memory. `session.rs` saves the focused window but no timestamps, so
  every restart (5 this morning) resets the order to layout order.
- Hide, minimize, fullscreen and other-desktop removals also `forget` the timestamp (see 1.2, 1.3).

## Recommendations (ordered by payoff / effort)

| # | Fix | Addresses | Size |
| --- | --- | --- | --- |
| R1 | **Now, user side:** move all windows onto one desktop in Mission Control, remove the extra desktops, turn off *Automatically rearrange Spaces based on most recent use*. Product side: show a persistent menubar warning while windows sit on other desktops, not a once-per-install notification. | 1.1, 2.1 | S |
| R2 | Set a **global AX timeout** at startup (`AXUIElementSetMessagingTimeout` on the system-wide element sets the default for every element, e.g. 0.3 s). Skip pids known to be unresponsive in `enumerate_all_windows`. Debounce `SpaceChanged` enumeration. Log a warning when one main-thread handler takes > 100 ms. | 2.3 | S |
| R3 | Return from the tap callback at once: queue `TapEvent`s and handle them on the next run-loop turn (CFRunLoopPerformBlock or a source), so slow handling never holds the tap. | 2.3 | M |
| R4 | Track **actual macOS focus** for the switcher, separate from layout focus. When focus is on an unmanaged window, open the switcher with the most recent managed window preselected, and stamp that time in history. | 2.2 | S |
| R5 | Keep **minimized, hidden and fullscreen** windows as switcher entries outside the layout, with timestamps kept (don't `forget` on reversible removals). On confirm, unminimize / unhide / switch to the fullscreen Space. When they come back, put them where they were. | 1.2, 1.3, 2.5 | M |
| R6 | Re-inspect windows rejected at `AXWindowCreated` a few times (100 ms / 500 ms / 2 s). Retry `enumerate_app_windows` for apps that timed out. | 1.4, 1.5 | S |
| R7 | List windows on **other desktops** in the switcher: ids and titles from `CGWindowListCopyWindowInfo` + SkyLight Spaces, thumbnails via SLS capture. On confirm, switch Space and then focus. AltTab gets AX elements for those windows through `_AXUIElementCreateWithRemoteToken`; makiwm could do the same to manage them fully. Only worth it if multi-desktop setups should be supported. | 1.1 | L |
| R8 | Make the echo guard depend on the situation: extend it while a Space change is in progress (`NSWorkspaceActiveSpaceDidChangeNotification`) or for apps known to be slow. Never `Reassert` over a focus change that came from user input (keyboard or mouse in the tap). | 2.4 | M |
| R9 | Log at **info** why a window leaves the layout (destroyed / minimized / hidden / fullscreen / other desktop / vanished) and why `inspect_window` rejects one. Use it to settle the Gecko `AXUIElementDestroyed` question (1.7). | diagnosability | S |
| R10 | Save `FocusHistory` order in the session snapshot. Consider reopening the switcher in "All" scope unless a bind asks for a scope (deviates from niri). | 2.5, 1.6 | S |

Suggested order: R1 (today, no code), then R2 + R4 + R9 (small, and they remove most of the
flakiness), then R3, R5, R6, R8. R7 is a product decision.

## Fixed on this branch

- **R2 / MAKI-54: main-thread stalls.**
  - `run_daemon` sets a process-wide AX timeout of 0.5 s (`AxElement::set_global_timeout`).
    Elements without their own timeout, such as the focused window, no longer wait ~1.5 s per call.
  - Window scans skip apps known not to answer. An app that misses a scan is marked unresponsive
    and retried with backoff (`WindowWatcher::mark_unresponsive`), and its windows are adopted
    once it answers.
  - `SpaceChanged` scans once, 150 ms after the last change, instead of on every notification.
  - Any window event, tap event or frame tick that keeps the main thread busy for ≥ 100 ms is
    logged as `main thread busy for N ms handling …`.
- **R4 / MAKI-56: stale focus.**
  - The core tracks when macOS focus is on a window outside the layout (`Wm::set_focus_outside_layout`).
  - When it is, Option+Tab preselects the window used last instead of the one before it, and time
    spent outside counts as leaving that window in the history.
  - Picking the layout's own focused window now really focuses it in macOS (`take_refocus_request`).
  - `focus-window-previous` follows the same rules.
- **R9 / MAKI-61: logging.** Every removal logs `window N (app "title") left the layout: <reason>`,
  where the reason is one of: closed, minimized, entered native fullscreen, its app was hidden,
  its app quit, or the window server no longer lists it. A standard window that
  `inspect_window` turns down is logged once at info, with the reason.
  For the Gecko question (1.7): a destroy notification that resolves to a window whose element
  still answers is logged as "an element resolving to it was destroyed, but the window still
  answers". If Zen windows disappear with that reason, 1.7 is confirmed.

## Fixed afterwards

- **R3 / MAKI-55: the tap callback returns at once.** It only matches binds and decides what to
  swallow. Events are queued (`TapQueue`, pointer updates coalesced) and handled by a run-loop
  source on the next turn, or by the frame tick if the state is busy. This keeps makiwm's own work
  from holding the event that started it. A main-thread stall still delays the events that come
  in during it, so R2 still matters.
- **R5 / MAKI-57: minimized, hidden and full-screen windows stay in the switcher.** They leave
  the layout but stay in `Wm::away`, keeping their recent-use stamp and their spot. The switcher
  lists them with "(minimized)", "(hidden)" or "(full screen)". Picking one unminimizes it,
  unhides its app or shows its full-screen Space. When it comes back, it returns to its spot and
  gets focus. Windows already minimized or in full screen at startup are listed too, without a
  spot. A full-screen window that has focus counts as the current window, so Option+Tab from it
  goes back to the previous one.
- **R6 / MAKI-58: windows that weren't ready get another look.** `try_inspect_window` tells a
  window still being set up (no role or subrole yet, position locked, no frame, under 50×50)
  apart from one makiwm never manages. The daemon looks again about 100 ms, 600 ms and 2.6 s
  later. Apps that time out during a scan were already retried by MAKI-54.
- **R8 / MAKI-60: guards adapt.** Each focus request has a deadline: 750 ms, or 1.5× how long the
  app last took to confirm (up to 2.5 s), extended to 1 s past any Space change. A late
  confirmation is recognized and teaches the app's latency. A click or Command shortcut that went
  to macOS makes the next focus change the user's, so it's never re-asserted.
- **R10 / MAKI-62:** the layout snapshot saves the recent-use order and restores it. The switcher
  reopens on all windows unless `macos { switcher-keep-scope true }` is set.

