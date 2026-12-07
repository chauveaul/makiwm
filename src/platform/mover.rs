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

use super::ax::AxElement;
use super::ffi::{pid_t, CGPoint, CGRect, CGSize, CGWindowID};
use super::sa::ScriptingAddition;

#[derive(Debug, Clone)]
pub struct MoveRequest {
    pub wid: CGWindowID,
    pub element: AxElement,
    pub target: CGRect,
    pub frame_changed: bool,
    pub size_changed: bool,
    pub opacity: f32,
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
    /// Last submitted target frame and opacity per window so we don't re-send identical updates
    /// on every tick.
    last_submitted: HashMap<CGWindowID, (CGRect, f32)>,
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

    /// Submits a target frame and opacity for `(pid, wid)`. No-op if both match the last
    /// submitted values.
    pub fn set_frame(
        &mut self,
        pid: pid_t,
        wid: CGWindowID,
        element: AxElement,
        target: CGRect,
        opacity: f32,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        let (frame_changed, size_changed) = match self.last_submitted.get(&wid) {
            Some(&(prev_rect, prev_opacity)) => {
                let frame_changed = !rects_close(prev_rect, target);
                let opacity_changed = (prev_opacity - opacity).abs() > 0.001;
                if !frame_changed && !opacity_changed {
                    return;
                }
                let size_changed = (prev_rect.size.width - target.size.width).abs() > 0.5
                    || (prev_rect.size.height - target.size.height).abs() > 0.5;
                (frame_changed, size_changed)
            }
            None => (true, true),
        };
        self.last_submitted.insert(wid, (target, opacity));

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

    // Opacity-only update (e.g. toggle-window-rule-opacity or focus-rule opacity change).
    if !req.frame_changed {
        if sa.is_active() {
            let _ = sa.set_opacity(req.wid, req.opacity, 0.0);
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
