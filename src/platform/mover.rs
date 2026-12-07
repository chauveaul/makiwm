//! Per-application asynchronous window mover threads.
//!
//! Moving/resizing windows via macOS Accessibility (`AXUIElementSetAttributeValue`) is a
//! synchronous IPC round-trip into the target app's main thread. Doing that synchronously on
//! makiwm's run loop would stall animations whenever a single slow app (e.g., Electron, Xcode)
//! takes 20ms to respond.
//!
//! Instead, we spawn one lightweight worker thread per PID. Each worker holds a coalesced map of
//! pending target frames per `CGWindowID`: if animations push 120 updates/sec and an app can only
//! process 30, intermediate positions are automatically skipped and only the freshest frame is
//! applied.
//!
//! When the Dock scripting addition (`sa`) is active, position-only moves go directly through
//! SkyLight (`SLSMoveWindowWithGroup`), avoiding AX latency and allowing truly off-screen columns.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use niri_config::macos::HideCorner;

use super::ax::AxElement;
use super::ffi::{pid_t, CGPoint, CGRect, CGSize, CGWindowID};
use super::sa::ScriptingAddition;

/// Context describing the display and parking mode for [`placement_target_rect`].
#[derive(Debug, Clone, Copy)]
pub struct PlacementContext {
    pub output_rect: CGRect,
    /// Display visible frame (below the menu bar and above the Dock).
    pub visible_rect: CGRect,
    pub on_active_ws: bool,
    /// True when another display sits directly below `output_rect`, so parking under the bottom
    /// edge would bleed onto the lower display.
    pub has_display_below: bool,
    pub sa_active: bool,
    pub peek: f64,
    pub hide_corner: HideCorner,
}

/// Computes the physical target rectangle and whether a window is off-screen/hidden on macOS.
///
/// - When the scripting addition (`sa_active`) is active, hidden windows park truly off-screen
///   in their natural direction (horizontally for scrolled columns, vertically above/below at
///   their own `x` for inactive workspaces and tabs).
/// - Without it, macOS clamps Accessibility positions to keep ≥ 1 px on-screen and below the menu
///   bar, so scrolled columns tuck at the left/right edges and inactive workspaces / tabs park
///   straight below the bottom edge at their own `x` (`HideCorner::Below`, the default) so
///   vertical moves never sweep sideways across the screen.
pub fn placement_target_rect(rect: CGRect, visible: bool, ctx: PlacementContext) -> (CGRect, bool) {
    let w = rect.size.width.max(1.0);
    let h = rect.size.height.max(1.0);
    let out_left = ctx.output_rect.origin.x;
    let out_right = out_left + ctx.output_rect.size.width;
    let out_top = ctx.output_rect.origin.y;
    let out_bottom = out_top + ctx.output_rect.size.height;
    let vis_top = ctx.visible_rect.origin.y.max(out_top);
    let min_x = out_left - w + ctx.peek;
    let max_x = out_right - ctx.peek;
    let max_y = out_bottom - ctx.peek;

    if visible {
        let mut r = CGRect::new(rect.origin.x, rect.origin.y, w, h);
        let mut is_off = false;
        if !ctx.sa_active {
            if r.origin.x < min_x {
                r.origin.x = min_x;
                is_off = true;
            } else if r.origin.x > max_x {
                r.origin.x = max_x;
                is_off = true;
            }
            if r.origin.y < vis_top {
                r.origin.y = vis_top;
            } else if r.origin.y > max_y {
                r.origin.y = max_y;
                is_off = true;
            }
        }
        return (r, is_off);
    }

    if ctx.sa_active {
        if ctx.on_active_ws && rect.origin.x + w <= out_left + 0.5 {
            return (CGRect::new(out_left - w - 200.0, rect.origin.y, w, h), true);
        }
        if ctx.on_active_ws && rect.origin.x >= out_right - 0.5 {
            return (CGRect::new(out_right + 200.0, rect.origin.y, w, h), true);
        }
        let y = if rect.origin.y + h <= out_top + 0.5 {
            out_top - h - 200.0
        } else {
            out_bottom + 200.0
        };
        return (CGRect::new(rect.origin.x, y, w, h), true);
    }

    if ctx.on_active_ws && rect.origin.x + w <= out_left + 0.5 {
        (CGRect::new(min_x, rect.origin.y, w, h), true)
    } else if ctx.on_active_ws && rect.origin.x >= out_right - 0.5 {
        (CGRect::new(max_x, rect.origin.y, w, h), true)
    } else {
        let effective_corner = match ctx.hide_corner {
            HideCorner::Below if ctx.has_display_below => HideCorner::BottomRight,
            other => other,
        };
        let x = match effective_corner {
            HideCorner::Below => rect.origin.x.clamp(min_x, max_x),
            HideCorner::BottomRight => max_x,
            HideCorner::BottomLeft => min_x,
        };
        (CGRect::new(x, max_y, w, h), true)
    }
}

#[derive(Debug, Clone)]
pub struct MoveRequest {
    pub wid: CGWindowID,
    pub element: AxElement,
    pub target: CGRect,
    pub frame_changed: bool,
    pub size_changed: bool,
    pub opacity: f32,
    pub shadow: bool,
    pub shadow_changed: bool,
}

#[derive(Default)]
struct WorkerState {
    pending: HashMap<CGWindowID, MoveRequest>,
    shutdown: bool,
}

struct AppWorker {
    state: Arc<(Mutex<WorkerState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl AppWorker {
    fn spawn(
        pid: pid_t,
        sa: Arc<ScriptingAddition>,
        last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
    ) -> Self {
        let state = Arc::new((Mutex::new(WorkerState::default()), Condvar::new()));
        let state_bg = Arc::clone(&state);

        let handle = thread::Builder::new()
            .name(format!("makiwm-mover-{pid}"))
            .spawn(move || {
                worker_loop(pid, state_bg, sa, last_applied);
            })
            .ok();

        Self { state, handle }
    }

    fn enqueue(&self, req: MoveRequest) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.pending.insert(req.wid, req);
        cvar.notify_one();
    }
}

impl Drop for AppWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Manages per-PID mover threads and tracks recently applied rects to ignore echo notifications.
pub struct WindowMover {
    sa: Arc<ScriptingAddition>,
    workers: HashMap<pid_t, AppWorker>,
    last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
    /// Last submitted target frame, opacity, and shadow flag per window so we don't re-send
    /// identical updates on every tick.
    last_submitted: HashMap<CGWindowID, (CGRect, f32, bool)>,
}

impl WindowMover {
    pub fn new(sa: Arc<ScriptingAddition>) -> Self {
        Self {
            sa,
            workers: HashMap::new(),
            last_applied: Arc::new(Mutex::new(HashMap::new())),
            last_submitted: HashMap::new(),
        }
    }

    /// Submits a target frame, opacity, and shadow flag for `(pid, wid)`. No-op if all match the
    /// last submitted values.
    pub fn set_frame(
        &mut self,
        pid: pid_t,
        wid: CGWindowID,
        element: AxElement,
        target: CGRect,
        opacity: f32,
        shadow: bool,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        let (frame_changed, size_changed, shadow_changed) = match self.last_submitted.get(&wid) {
            Some(&(prev_rect, prev_opacity, prev_shadow)) => {
                let frame_changed = !rects_close(prev_rect, target);
                let opacity_changed = (prev_opacity - opacity).abs() > 0.001;
                let shadow_changed = prev_shadow != shadow;
                if !frame_changed && !opacity_changed && !shadow_changed {
                    return;
                }
                let size_changed = (prev_rect.size.width - target.size.width).abs() > 0.5
                    || (prev_rect.size.height - target.size.height).abs() > 0.5;
                (frame_changed, size_changed, shadow_changed)
            }
            None => (true, true, !shadow),
        };
        self.last_submitted.insert(wid, (target, opacity, shadow));

        let worker = self.workers.entry(pid).or_insert_with(|| {
            AppWorker::spawn(pid, Arc::clone(&self.sa), Arc::clone(&self.last_applied))
        });
        worker.enqueue(MoveRequest {
            wid,
            element,
            target,
            frame_changed,
            size_changed,
            opacity,
            shadow,
            shadow_changed,
        });
    }

    /// Clears the cached last-submitted rect for `wid` so the next `set_frame` call forces an
    /// immediate move/resize (used to snap tiled windows back after unauthorized manual drags or
    /// titlebar double-click zooms).
    pub fn invalidate_window(&mut self, wid: CGWindowID) {
        self.last_submitted.remove(&wid);
    }

    /// Clears cached targets for all windows (e.g. when the Dock scripting addition attaches).
    pub fn invalidate_all(&mut self) {
        self.last_submitted.clear();
    }

    /// Drops cached state for a destroyed window.
    pub fn forget_window(&mut self, wid: CGWindowID) {
        self.last_submitted.remove(&wid);
        if let Ok(mut map) = self.last_applied.lock() {
            map.remove(&wid);
        }
    }

    /// Shuts down the mover thread for a terminated application.
    pub fn remove_app(&mut self, pid: pid_t) {
        self.workers.remove(&pid);
    }

    /// Returns `true` if `wid` was recently moved/resized by makiwm itself (within 250ms), so
    /// incoming AX `Moved`/`Resized` echo notifications should not be treated as manual drags.
    pub fn is_recent_self_move(&self, wid: CGWindowID) -> bool {
        let Ok(map) = self.last_applied.lock() else {
            return false;
        };
        map.get(&wid)
            .is_some_and(|(_, ts)| ts.elapsed() < Duration::from_millis(250))
    }
}

fn rects_close(a: CGRect, b: CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() <= 0.5
        && (a.origin.y - b.origin.y).abs() <= 0.5
        && (a.size.width - b.size.width).abs() <= 0.5
        && (a.size.height - b.size.height).abs() <= 0.5
}

fn worker_loop(
    pid: pid_t,
    state: Arc<(Mutex<WorkerState>, Condvar)>,
    sa: Arc<ScriptingAddition>,
    last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
) {
    let app_el = AxElement::application(pid);
    let (lock, cvar) = &*state;

    loop {
        let batch: Vec<MoveRequest> = {
            let mut guard = lock.lock().unwrap();
            while guard.pending.is_empty() && !guard.shutdown {
                guard = cvar.wait(guard).unwrap();
            }
            if guard.shutdown {
                return;
            }
            guard.pending.drain().map(|(_, v)| v).collect()
        };

        for req in batch {
            apply_move(&app_el, &sa, &req);
            if let Ok(mut map) = last_applied.lock() {
                map.insert(req.wid, (req.target, Instant::now()));
            }
        }
    }
}

fn apply_move(app_el: &AxElement, sa: &ScriptingAddition, req: &MoveRequest) {
    let target = req.target;

    // Opacity / shadow-only update (e.g. toggle-window-rule-opacity or focus-rule change).
    if !req.frame_changed {
        if sa.is_active() {
            let _ = sa.set_opacity(req.wid, req.opacity, 0.0);
            if req.shadow_changed {
                let _ = sa.set_shadow(req.wid, req.shadow);
            }
        }
        return;
    }

    // Fast path: if only position changed and the Dock scripting addition is active,
    // move directly through SkyLight (instant + allows fully off-screen coordinates).
    if !req.size_changed
        && sa.is_active()
        && sa.move_window(
            req.wid,
            target.origin.x.round() as i32,
            target.origin.y.round() as i32,
        )
    {
        let _ = sa.set_opacity(req.wid, req.opacity, 0.0);
        if req.shadow_changed {
            let _ = sa.set_shadow(req.wid, req.shadow);
        }
        return;
    }

    // Electron / Chromium / Firefox animate AX resizes slowly when AXEnhancedUserInterface is on.
    // Temporarily disable it while mutating size/position, then restore it.
    let had_enhanced_ui = app_el.bool("AXEnhancedUserInterface").unwrap_or(false);
    if had_enhanced_ui {
        app_el.set_bool("AXEnhancedUserInterface", false);
    }

    let pos = CGPoint {
        x: target.origin.x.round(),
        y: target.origin.y.round(),
    };
    let size = CGSize {
        width: target.size.width.round().max(1.0),
        height: target.size.height.round().max(1.0),
    };

    if req.size_changed {
        req.element.set_size(size);
    }

    let moved_via_sa = sa.is_active() && sa.move_window(req.wid, pos.x as i32, pos.y as i32);
    if moved_via_sa {
        let _ = sa.set_opacity(req.wid, req.opacity, 0.0);
        if req.shadow_changed {
            let _ = sa.set_shadow(req.wid, req.shadow);
        }
    } else {
        req.element.set_position(pos);
    }

    if req.size_changed {
        // Second set_size pass handles macOS clamping size to the previous display before move.
        req.element.set_size(size);
    }

    if had_enhanced_ui {
        app_el.set_bool("AXEnhancedUserInterface", true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(
        out: CGRect,
        on_active_ws: bool,
        sa_active: bool,
        hide_corner: HideCorner,
    ) -> PlacementContext {
        PlacementContext {
            output_rect: out,
            visible_rect: CGRect::new(
                out.origin.x,
                out.origin.y + 38.0,
                out.size.width,
                out.size.height - 38.0,
            ),
            on_active_ws,
            has_display_below: false,
            sa_active,
            peek: 1.0,
            hide_corner,
        }
    }

    #[test]
    fn placement_target_parks_offscreen_with_sa_and_tucks_or_corners_without_sa() {
        let out = CGRect::new(0.0, 0.0, 1440.0, 900.0);
        let left_off = CGRect::new(-500.0, 40.0, 400.0, 800.0);
        let right_off = CGRect::new(1600.0, 40.0, 400.0, 800.0);
        let hidden_below = CGRect::new(100.0, 950.0, 400.0, 800.0);
        let hidden_above = CGRect::new(100.0, -850.0, 400.0, 800.0);

        // With SA: inactive workspaces park purely vertically at their own X (never sideways).
        let (r, off) = placement_target_rect(
            hidden_below,
            false,
            ctx(out, false, true, HideCorner::Below),
        );
        assert!(off);
        assert_eq!(r.origin.x, 100.0);
        assert!(r.origin.y > out.size.height);

        let (r, off) = placement_target_rect(
            hidden_above,
            false,
            ctx(out, false, true, HideCorner::Below),
        );
        assert!(off);
        assert_eq!(r.origin.x, 100.0);
        assert!(r.origin.y + r.size.height < out.origin.y);

        // With SA: active-workspace scrolled columns still park horizontally at their own Y.
        let (r, off) =
            placement_target_rect(right_off, false, ctx(out, true, true, HideCorner::Below));
        assert!(off);
        assert!(r.origin.x > out.size.width);
        assert_eq!(r.origin.y, 40.0);

        // Without SA: active-workspace scrolled windows tuck on their side by `peek` px.
        let mut c = ctx(out, true, false, HideCorner::Below);
        c.peek = 2.0;
        let (r, off) = placement_target_rect(left_off, false, c);
        assert!(off);
        assert_eq!(r.origin.x, -400.0 + 2.0);
        assert_eq!(r.origin.y, 40.0);
        let (r, off) = placement_target_rect(right_off, false, c);
        assert!(off);
        assert_eq!(r.origin.x, 1440.0 - 2.0);
        assert_eq!(r.origin.y, 40.0);

        // Without SA: explicit BottomLeft still parks in the bottom-left corner.
        let (r, off) = placement_target_rect(
            hidden_below,
            false,
            ctx(out, false, false, HideCorner::BottomLeft),
        );
        assert!(off);
        assert_eq!(r.origin.x, -400.0 + 1.0);
        assert_eq!(r.origin.y, 900.0 - 1.0);

        // Visible window inside bounds stays untouched.
        let visible_win = CGRect::new(100.0, 50.0, 400.0, 800.0);
        let (r, off) =
            placement_target_rect(visible_win, true, ctx(out, true, false, HideCorner::Below));
        assert!(!off);
        assert_eq!(r.origin.x, 100.0);
        assert_eq!(r.origin.y, 50.0);
    }

    #[test]
    fn placement_target_parks_vertically_at_own_x_on_builtin_and_external_displays() {
        // Primary display + offset external display to the right.
        for out in [
            CGRect::new(0.0, 0.0, 1800.0, 1169.0),
            CGRect::new(1800.0, 0.0, 2560.0, 1440.0),
        ] {
            let win_x = out.origin.x + 220.0;
            let below_ws = CGRect::new(win_x, out.origin.y + out.size.height + 50.0, 800.0, 900.0);
            let hidden_tab = CGRect::new(win_x, out.origin.y + 50.0, 800.0, 900.0);

            // Hidden window on workspace below parks straight under the bottom edge at its own X.
            let (r, off) =
                placement_target_rect(below_ws, false, ctx(out, false, false, HideCorner::Below));
            assert!(off);
            assert_eq!(r.origin.x, win_x);
            assert_eq!(r.origin.y, out.origin.y + out.size.height - 1.0);

            // Hidden tab in a tabbed column on the active workspace also parks below at its own X.
            let (r, off) =
                placement_target_rect(hidden_tab, false, ctx(out, true, false, HideCorner::Below));
            assert!(off);
            assert_eq!(r.origin.x, win_x);
            assert_eq!(r.origin.y, out.origin.y + out.size.height - 1.0);

            // Upward-sliding window clamps Y to the menu bar without moving X sideways.
            let sliding_up = CGRect::new(win_x, out.origin.y - 200.0, 800.0, 900.0);
            let (r, off) =
                placement_target_rect(sliding_up, true, ctx(out, false, false, HideCorner::Below));
            assert!(!off);
            assert_eq!(r.origin.x, win_x);
            assert_eq!(r.origin.y, out.origin.y + 38.0);
        }

        // Stacked monitor (another display sits directly below): falls back to BottomRight so the
        // parked window doesn't bleed into the lower display.
        let upper = CGRect::new(0.0, -1440.0, 2560.0, 1440.0);
        let mut stacked_ctx = ctx(upper, false, false, HideCorner::Below);
        stacked_ctx.has_display_below = true;
        let (r, off) = placement_target_rect(
            CGRect::new(200.0, -2000.0, 800.0, 900.0),
            false,
            stacked_ctx,
        );
        assert!(off);
        assert_eq!(r.origin.x, 2560.0 - 1.0);
        assert_eq!(r.origin.y, -1.0);
    }
}
