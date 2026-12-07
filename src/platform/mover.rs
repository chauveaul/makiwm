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

/// Computes the physical target rectangle and whether a window is off-screen/hidden on macOS.
///
/// - When the scripting addition (`sa_active`) is active, hidden windows park truly off-screen
///   at `output_right + 2000` (with opacity 0).
/// - Without it, macOS clamps Accessibility positions to keep ≥ 1 px on-screen, so scrolled
///   columns on the active workspace tuck neatly on the left/right edge by `peek` px, and hidden
///   windows park in `hide_corner`.
pub fn placement_target_rect(
    rect: CGRect,
    visible: bool,
    on_active_ws: bool,
    output_rect: CGRect,
    sa_active: bool,
    peek: f64,
    hide_corner: HideCorner,
) -> (CGRect, bool) {
    let w = rect.size.width.max(1.0);
    let h = rect.size.height.max(1.0);

    if visible {
        let mut r = CGRect::new(rect.origin.x, rect.origin.y, w, h);
        let mut is_off = false;
        if !sa_active {
            let min_x = output_rect.origin.x - w + peek;
            let max_x = output_rect.origin.x + output_rect.size.width - peek;
            if r.origin.x < min_x {
                r.origin.x = min_x;
                is_off = true;
            } else if r.origin.x > max_x {
                r.origin.x = max_x;
                is_off = true;
            }
        }
        return (r, is_off);
    }

    if sa_active {
        return (
            CGRect::new(
                output_rect.origin.x + output_rect.size.width + 2000.0,
                output_rect.origin.y,
                w,
                h,
            ),
            true,
        );
    }

    let out_left = output_rect.origin.x;
    let out_right = output_rect.origin.x + output_rect.size.width;
    if on_active_ws && rect.origin.x + w <= out_left + 0.5 {
        (CGRect::new(out_left - w + peek, rect.origin.y, w, h), true)
    } else if on_active_ws && rect.origin.x >= out_right - 0.5 {
        (CGRect::new(out_right - peek, rect.origin.y, w, h), true)
    } else {
        let x = match hide_corner {
            HideCorner::BottomRight => out_right - peek,
            HideCorner::BottomLeft => out_left - w + peek,
        };
        let y = output_rect.origin.y + output_rect.size.height - peek;
        (CGRect::new(x, y, w, h), true)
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

    #[test]
    fn placement_target_parks_offscreen_with_sa_and_tucks_or_corners_without_sa() {
        let out = CGRect::new(0.0, 0.0, 1440.0, 900.0);
        let left_off = CGRect::new(-500.0, 25.0, 400.0, 800.0);
        let right_off = CGRect::new(1600.0, 25.0, 400.0, 800.0);
        let hidden_ws = CGRect::new(100.0, 25.0, 400.0, 800.0);

        // With SA: any non-visible window parks far off-screen.
        let (r, off) = placement_target_rect(
            hidden_ws,
            false,
            false,
            out,
            true,
            1.0,
            HideCorner::BottomRight,
        );
        assert!(off);
        assert!(r.origin.x > out.size.width + 1000.0);

        // Without SA: active-workspace scrolled windows tuck on their side by `peek` px.
        let (r, off) = placement_target_rect(
            left_off,
            false,
            true,
            out,
            false,
            2.0,
            HideCorner::BottomRight,
        );
        assert!(off);
        assert_eq!(r.origin.x, -400.0 + 2.0);
        let (r, off) = placement_target_rect(
            right_off,
            false,
            true,
            out,
            false,
            2.0,
            HideCorner::BottomRight,
        );
        assert!(off);
        assert_eq!(r.origin.x, 1440.0 - 2.0);

        // Without SA: inactive-workspace windows park in hide_corner.
        let (r, off) = placement_target_rect(
            hidden_ws,
            false,
            false,
            out,
            false,
            1.0,
            HideCorner::BottomLeft,
        );
        assert!(off);
        assert_eq!(r.origin.x, -400.0 + 1.0);
        assert_eq!(r.origin.y, 900.0 - 1.0);

        // Visible window inside bounds stays untouched.
        let (r, off) = placement_target_rect(
            hidden_ws,
            true,
            true,
            out,
            false,
            1.0,
            HideCorner::BottomRight,
        );
        assert!(!off);
        assert_eq!(r.origin.x, 100.0);
    }
}
