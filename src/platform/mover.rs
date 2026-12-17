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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use niri_config::macos::HideCorner;

use super::ax::AxElement;
use super::dock_plugin::{DirectMoves, NoDirectMoves};
use super::ffi::{kAXErrorSuccess, pid_t, CGPoint, CGRect, CGSize, CGWindowID};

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
    /// True when another display sits directly right of `output_rect`: a window hugging the
    /// right edge (or parked in the bottom-right corner) would show on it.
    pub has_display_right: bool,
    /// Same, for a display directly left of `output_rect`.
    pub has_display_left: bool,
    pub peek: f64,
    pub hide_corner: HideCorner,
    /// True when no layout animation is running. macOS keeps a
    /// ~30 pt strip of a window on screen when it's pushed under the bottom edge, so `Below`
    /// parking is only used while windows slide; at rest they tuck into the bottom-right corner
    /// where at most a sliver shows.
    pub at_rest: bool,
    /// True when windows can be moved directly (makiwm's Dock plug-in is loaded): no Accessibility
    /// clamping, so hidden windows park fully off screen and visible ones go exactly where the
    /// layout puts them.
    pub direct_moves: bool,
    /// True when the loaded Dock plug-in supports visual transform slides (`CAP_SLIDE`), allowing
    /// animated frames to glide cleanly above the menu bar (`y < vis_top`) without AppKit snap-back.
    pub can_slide: bool,
}

/// Computes the physical target rectangle and whether a window is off-screen/hidden on macOS.
///
/// When `ctx.direct_moves` is true (makiwm's Dock plug-in is loaded):
/// - Hidden windows (`!visible`) park at the 1 px bottom-right corner (`out_right - 1,
///   out_bottom - 1`) where AppKit/Electron never snaps them back into view, and are hidden with
///   `SLSSetWindowAlpha(0.0)` so zero pixels show on screen.
/// - Visible windows go directly to their exact layout coordinates (clamped only to `y >= vis_top`
///   so AppKit doesn't snap windows above the menu bar back into view).
pub fn placement_target_rect(rect: CGRect, visible: bool, ctx: PlacementContext) -> (CGRect, bool) {
    if ctx.direct_moves {
        return park_directly(rect, visible, ctx);
    }
    placement_target_rect_ax(rect, visible, ctx)
}

fn placement_target_rect_ax(rect: CGRect, visible: bool, ctx: PlacementContext) -> (CGRect, bool) {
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
        return (r, is_off);
    }

    // Scrolled-away columns hug the side they left by, ready to slide back in, unless another
    // display sits on that side: they'd show on it, so they're tucked into a corner instead.
    if ctx.on_active_ws && !ctx.has_display_left && rect.origin.x + w <= out_left + 0.5 {
        (CGRect::new(min_x, rect.origin.y, w, h), true)
    } else if ctx.on_active_ws && !ctx.has_display_right && rect.origin.x >= out_right - 0.5 {
        (CGRect::new(max_x, rect.origin.y, w, h), true)
    } else {
        let effective_corner = match ctx.hide_corner {
            HideCorner::Below if ctx.has_display_below || ctx.at_rest => HideCorner::BottomRight,
            other => other,
        };
        let effective_corner = match effective_corner {
            HideCorner::BottomRight if ctx.has_display_right && !ctx.has_display_left => {
                HideCorner::BottomLeft
            }
            HideCorner::BottomLeft if ctx.has_display_left && !ctx.has_display_right => {
                HideCorner::BottomRight
            }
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

fn park_directly(rect: CGRect, visible: bool, ctx: PlacementContext) -> (CGRect, bool) {
    let w = rect.size.width.max(1.0);
    let h = rect.size.height.max(1.0);
    let out = ctx.output_rect;
    let (left, right) = (out.origin.x, out.origin.x + out.size.width);
    let (top, bottom) = (out.origin.y, out.origin.y + out.size.height);
    let vis_top = ctx.visible_rect.origin.y.max(top);

    let on_screen = rect.origin.x < right
        && rect.origin.x + w > left
        && rect.origin.y < bottom
        && rect.origin.y + h > top;

    if !visible || !on_screen {
        // Park at the 1 px bottom-right corner (where AppKit/Electron never snaps the window
        // back onto the screen) and let the mover hide it with `SLSSetWindowAlpha(0.0)`.
        let corner_x = right - ctx.peek.max(1.0);
        let corner_y = bottom - ctx.peek.max(1.0);
        return (CGRect::new(corner_x, corner_y, w, h), true);
    }

    // During an active animation with transform slides (`can_slide`), preserve the exact
    // unclamped Y (including above the menu bar) so workspaces glide smoothly off/onto the top
    // edge. At rest (or without transform slides), clamp Y to `vis_top` so AppKit never snaps
    // backing bounds back down.
    let y = if ctx.can_slide && !ctx.at_rest {
        rect.origin.y
    } else {
        rect.origin.y.max(vis_top)
    };
    (CGRect::new(rect.origin.x, y, w, h), false)
}

/// Scheduling priority for queued window moves within a single application's worker thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MovePriority {
    /// Focused visible window on the active workspace — always moves first.
    FocusedVisible = 0,
    /// Any other visible window (incoming workspace columns, sibling columns).
    Visible = 1,
    /// Off-screen / parked / outgoing hidden window — moves last.
    Hidden = 2,
}

/// Hints passed alongside [`WindowMover::set_frame`] to prioritize incoming windows and pace
/// intermediate animation frames for slow apps.
#[derive(Debug, Clone, Copy)]
pub struct MoveOptions {
    pub priority: MovePriority,
    /// True while layout animations are ongoing; false once the window reaches its resting frame.
    pub is_animating: bool,
    /// True when the physical target rect is parked off-screen/hidden.
    pub off_screen: bool,
    /// Effective opacity when visible (`0.0..=1.0`, from `window-rule { opacity ... }`).
    pub opacity: f32,
    /// Effective drop-shadow state when visible (`false` for `window-rule { shadow { off; }; }`).
    pub shadow: bool,
    /// Display visible frame (below menu bar / above Dock), used as a safe on-screen origin when
    /// resizing a window via Accessibility before placing it at a partially off-screen scroll X.
    pub visible_rect: Option<CGRect>,
}

#[derive(Debug, Clone)]
pub struct MoveRequest {
    pub wid: CGWindowID,
    pub element: AxElement,
    pub target: CGRect,
    pub visible_rect: Option<CGRect>,
    pub opacity: f32,
    pub shadow: bool,
    pub frame_changed: bool,
    pub size_changed: bool,
    pub off_screen_changed: bool,
    pub priority: MovePriority,
    pub is_animating: bool,
    pub off_screen: bool,
    /// True when this request transitions the window from parked/off-screen to on-screen.
    pub newly_visible: bool,
    pub seq: u64,
}

#[derive(Debug, Clone)]
enum FocusAction {
    Focus {
        wid: CGWindowID,
        element: AxElement,
        raise: bool,
    },
    Raise {
        wid: CGWindowID,
        element: AxElement,
    },
}

impl FocusAction {
    fn wid(&self) -> CGWindowID {
        match self {
            Self::Focus { wid, .. } | Self::Raise { wid, .. } => *wid,
        }
    }
}

#[derive(Default)]
struct WorkerState {
    actions: VecDeque<FocusAction>,
    pending: HashMap<CGWindowID, MoveRequest>,
    next_seq: u64,
    shutdown: bool,
}

/// Tracks end-to-end timing from a workspace switch until the last incoming window finishes its
/// settled placement (logged at `debug` level).
struct WorkspaceSwitchTrace {
    started_at: Instant,
    total_windows: usize,
    remaining: HashSet<CGWindowID>,
    first_visible_ms: Option<f64>,
}

impl WorkspaceSwitchTrace {
    fn new(started_at: Instant, incoming: HashSet<CGWindowID>) -> Option<Self> {
        if incoming.is_empty() {
            return None;
        }
        Some(Self {
            started_at,
            total_windows: incoming.len(),
            remaining: incoming,
            first_visible_ms: None,
        })
    }

    fn on_window_placed(
        &mut self,
        wid: CGWindowID,
        off_screen: bool,
        settled: bool,
        now: Instant,
    ) -> Option<(usize, f64, Option<f64>)> {
        if !self.remaining.contains(&wid) {
            return None;
        }
        let elapsed_ms = now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0;
        if !off_screen && self.first_visible_ms.is_none() {
            self.first_visible_ms = Some(elapsed_ms);
        }
        if settled {
            self.remaining.remove(&wid);
            if self.remaining.is_empty() {
                return Some((self.total_windows, elapsed_ms, self.first_visible_ms));
            }
        }
        None
    }
}

fn record_switch_progress(
    trace_lock: &Mutex<Option<WorkspaceSwitchTrace>>,
    wid: CGWindowID,
    off_screen: bool,
    settled: bool,
) {
    let Ok(mut guard) = trace_lock.lock() else {
        return;
    };
    let done = guard
        .as_mut()
        .and_then(|t| t.on_window_placed(wid, off_screen, settled, Instant::now()));
    if let Some((count, total_ms, first_vis_ms)) = done {
        *guard = None;
        tracing::debug!(
            "workspace switch complete: {count} window(s) placed in {total_ms:.1}ms \
             (first visible at {:.1}ms)",
            first_vis_ms.unwrap_or(total_ms)
        );
    }
}

/// Opacity at or above which WindowServer renders a window at full thumbnail opacity (no need to
/// bump alpha before `CGWindowListCreateImage`).
const OPAQUE_THRESHOLD: f32 = 0.99;

#[derive(Default)]
struct OpacityState {
    /// Authoritative WindowServer alpha per window as last decided by `WindowMover` (`0.0` when
    /// parked off-screen, or `effective_opacity()` when visible).
    desired: HashMap<CGWindowID, f32>,
    /// Number of active thumbnail captures temporarily holding a window at `alpha = 1.0`.
    in_flight: HashMap<CGWindowID, usize>,
}

/// Shared opacity coordinator between [`WindowMover`] and background thumbnail capture.
///
/// Parked off-screen windows are hidden at `SLSSetWindowAlpha(0.0)` and windows with
/// `window-rule { opacity ... }` may sit below `1.0`, both of which cause
/// `CGWindowListCreateImage` to return transparent or dimmed thumbnails. The thumbnail worker
/// uses this handle to temporarily raise a window's alpha to `1.0` during capture and restore
/// the mover's **current** desired opacity afterwards—synchronized under a lock so a concurrent
/// reveal (e.g. closing Overview to focus that window) can never be overwritten with `0.0`, and
/// an in-flight mover hide never blanks out an active capture.
#[derive(Clone)]
pub struct CaptureOpacity {
    direct: Arc<dyn DirectMoves>,
    state: Arc<Mutex<OpacityState>>,
}

impl CaptureOpacity {
    pub fn new(direct: Arc<dyn DirectMoves>) -> Self {
        Self {
            direct,
            state: Arc::default(),
        }
    }

    #[cfg(test)]
    pub fn noop() -> Self {
        Self::new(Arc::new(NoDirectMoves))
    }

    /// Records the mover's latest authoritative WindowServer opacity for `wid`.
    pub fn record_desired(&self, wid: CGWindowID, opacity: f32) {
        if let Ok(mut state) = self.state.lock() {
            state.desired.insert(wid, opacity.clamp(0.0, 1.0));
        }
    }

    /// Drops tracked opacity state for a closed window.
    pub fn forget(&self, wid: CGWindowID) {
        if let Ok(mut state) = self.state.lock() {
            state.desired.remove(&wid);
            state.in_flight.remove(&wid);
        }
    }

    /// Applies `opacity` via the Dock plug-in, synchronized with active thumbnail captures.
    ///
    /// If a capture is currently holding `wid` at `1.0` and `opacity < OPAQUE_THRESHOLD`, the
    /// WindowServer write is deferred until [`CaptureGuard`] drops (which applies the latest
    /// `desired` opacity). Reveals (`>= OPAQUE_THRESHOLD`) always apply immediately.
    pub fn apply_opacity(&self, wid: CGWindowID, opacity: f32) -> bool {
        if !self.direct.can_set_opacity() {
            return false;
        }
        let opacity = opacity.clamp(0.0, 1.0);
        let Ok(state) = self.state.lock() else {
            return false;
        };
        if opacity < OPAQUE_THRESHOLD && state.in_flight.get(&wid).copied().unwrap_or(0) > 0 {
            return true;
        }
        self.direct.set_opacity(wid, opacity)
    }

    /// Restores every window in `wids` to `1.0` (used on clean daemon exit).
    pub fn restore_all_opaque(&self, wids: impl IntoIterator<Item = CGWindowID>) {
        if !self.direct.can_set_opacity() {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            for wid in wids {
                state.desired.insert(wid, 1.0);
                self.direct.set_opacity(wid, 1.0);
            }
        }
    }

    /// Temporarily raises `wid` to `alpha = 1.0` if it is currently hidden or translucent
    /// (according to either the mover's `desired` state or WindowServer's `live_alpha`).
    ///
    /// Dropping the returned [`CaptureGuard`] restores the mover's **current** desired opacity
    /// (or `live_alpha` if untracked) once no other captures of `wid` remain in flight.
    pub fn begin_capture(&self, wid: CGWindowID, live_alpha: Option<f32>) -> CaptureGuard {
        if !self.direct.can_set_opacity() {
            return CaptureGuard::noop();
        }
        let Ok(mut state) = self.state.lock() else {
            return CaptureGuard::noop();
        };
        let tracked = state.desired.get(&wid).copied();
        let needs_reveal = tracked.is_some_and(|a| a < OPAQUE_THRESHOLD)
            || live_alpha.is_some_and(|a| a < OPAQUE_THRESHOLD);
        if !needs_reveal {
            return CaptureGuard::noop();
        }
        let fallback = tracked.or(live_alpha).unwrap_or(1.0);
        let entry = state.in_flight.entry(wid).or_insert(0);
        let ok = if *entry == 0 {
            self.direct.set_opacity(wid, 1.0)
        } else {
            true
        };
        if !ok {
            if *entry == 0 {
                state.in_flight.remove(&wid);
            }
            return CaptureGuard::noop();
        }
        *entry += 1;
        CaptureGuard {
            opacity: Some(self.clone()),
            wid,
            fallback,
        }
    }
}

/// RAII guard returned by [`CaptureOpacity::begin_capture`].
///
/// Restores `wid` to the mover's latest authoritative opacity on drop so a capture can never
/// leave a parked window visible or clobber a newly revealed window with `0.0`.
pub struct CaptureGuard {
    opacity: Option<CaptureOpacity>,
    wid: CGWindowID,
    fallback: f32,
}

impl CaptureGuard {
    fn noop() -> Self {
        Self {
            opacity: None,
            wid: 0,
            fallback: 1.0,
        }
    }

    /// True when this guard temporarily raised a hidden/translucent window's opacity to `1.0`.
    pub fn revealed(&self) -> bool {
        self.opacity.is_some()
    }
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        let Some(ref opacity) = self.opacity else {
            return;
        };
        let Ok(mut state) = opacity.state.lock() else {
            return;
        };
        if let Some(count) = state.in_flight.get_mut(&self.wid) {
            *count = count.saturating_sub(1);
            if *count > 0 {
                return;
            }
            state.in_flight.remove(&self.wid);
        }
        if !opacity.direct.can_set_opacity() {
            return;
        }
        let restore = state
            .desired
            .get(&self.wid)
            .copied()
            .unwrap_or(self.fallback)
            .clamp(0.0, 1.0);
        if (restore - 1.0).abs() > 0.001 {
            opacity.direct.set_opacity(self.wid, restore);
        }
    }
}

struct AppWorker {
    state: Arc<(Mutex<WorkerState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl AppWorker {
    fn spawn(
        pid: pid_t,
        direct: Arc<dyn DirectMoves>,
        opacity: CaptureOpacity,
        last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
        applied: Arc<Mutex<AppliedVisuals>>,
        switch_trace: Arc<Mutex<Option<WorkspaceSwitchTrace>>>,
    ) -> Self {
        let state = Arc::new((Mutex::new(WorkerState::default()), Condvar::new()));
        let state_bg = Arc::clone(&state);

        let handle = thread::Builder::new()
            .name(format!("makiwm-mover-{pid}"))
            .spawn(move || {
                worker_loop(
                    pid,
                    state_bg,
                    direct,
                    opacity,
                    last_applied,
                    applied,
                    switch_trace,
                );
            })
            .ok();

        Self { state, handle }
    }

    fn enqueue(&self, mut req: MoveRequest) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.next_seq = guard.next_seq.wrapping_add(1);
        req.seq = guard.next_seq;
        // Preserve `newly_visible`, `size_changed`, `frame_changed`, and `off_screen_changed` if
        // a previous unapplied request for the same window had them set, so coalescing never drops
        // a resize or an alpha 0 <-> 1 visibility transition during 120 fps scrolls.
        if let Some(prev) = guard.pending.get(&req.wid) {
            req.newly_visible |= prev.newly_visible && !req.off_screen;
            req.size_changed |= prev.size_changed;
            req.frame_changed |= prev.frame_changed;
            req.off_screen_changed |= prev.off_screen_changed;
        }
        guard.pending.insert(req.wid, req);
        cvar.notify_one();
    }

    /// Drops any queued (not yet started) move for `wid` after a fresher synchronous direct move
    /// has already been applied on the main thread.
    fn cancel_pending_move(&self, wid: CGWindowID) {
        let (lock, _) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.pending.remove(&wid);
        }
    }

    fn enqueue_action(&self, action: FocusAction) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        let wid = action.wid();
        guard.actions.retain(|existing| existing.wid() != wid);
        guard.actions.push_back(action);
        cvar.notify_one();
    }

    /// Marks any still-pending move for `wid` as settled (`is_animating = false`) and wakes the
    /// worker immediately. Returns `true` if a pending move existed (and will report completion).
    fn promote_settled(&self, wid: CGWindowID) -> bool {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        if let Some(req) = guard.pending.get_mut(&wid) {
            req.is_animating = false;
            cvar.notify_one();
            return true;
        }
        false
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

#[derive(Debug, Clone, Copy)]
struct SubmittedState {
    rect: CGRect,
    opacity: f32,
    shadow: bool,
    is_animating: bool,
    off_screen: bool,
    /// True when a size change was skipped because the window was off-screen; forces
    /// `size_changed = true` as soon as the window becomes visible.
    pending_resize: bool,
}

/// Manages per-PID mover threads and tracks recently applied rects to ignore echo notifications.
pub struct WindowMover {
    /// Moves windows without Accessibility when makiwm's Dock plug-in is loaded.
    direct: Arc<dyn DirectMoves>,
    /// Shared opacity coordinator used by both mover workers and background thumbnail capture.
    opacity: CaptureOpacity,
    workers: HashMap<pid_t, AppWorker>,
    last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
    applied: Arc<Mutex<AppliedVisuals>>,
    switch_trace: Arc<Mutex<Option<WorkspaceSwitchTrace>>>,
    /// Last submitted target frame, opacity, shadow, animation, and off-screen state per window so
    /// we don't re-send identical updates on every tick and can detect off-screen → visible wakes.
    last_submitted: HashMap<CGWindowID, SubmittedState>,
}

impl Default for WindowMover {
    fn default() -> Self {
        Self::with_direct_moves(Arc::new(NoDirectMoves))
    }
}

impl WindowMover {
    /// Tries `direct` first for every move, falling back to Accessibility.
    pub fn with_direct_moves(direct: Arc<dyn DirectMoves>) -> Self {
        let opacity = CaptureOpacity::new(Arc::clone(&direct));
        Self {
            direct,
            opacity,
            workers: HashMap::new(),
            last_applied: Arc::default(),
            applied: Arc::default(),
            switch_trace: Arc::default(),
            last_submitted: HashMap::new(),
        }
    }

    /// Returns a handle shared with background thumbnail capturers so hidden/translucent windows
    /// can be temporarily revealed during `CGWindowListCreateImage` without racing window moves.
    pub fn capture_opacity(&self) -> CaptureOpacity {
        self.opacity.clone()
    }

    /// Forgets every submitted frame so the next placement pass re-sends all of them (when
    /// direct moves become available or go away, windows must be re-parked).
    pub fn invalidate_all(&mut self) {
        self.last_submitted.clear();
    }

    /// Restores opacity (1.0), shadows (on), and identity transforms on every window tracked by
    /// the mover (called on clean daemon exit so no window is ever left invisible, translucent,
    /// shadowless, or mid-slide).
    pub fn restore_all_visuals(&self) {
        let transformed: Vec<CGWindowID> = self
            .applied
            .lock()
            .map(|a| a.transformed.iter().copied().collect())
            .unwrap_or_default();
        if self.direct.is_active() {
            for wid in transformed {
                if let Some(sub) = self.last_submitted.get(&wid) {
                    self.direct.move_window(
                        wid,
                        sub.rect.origin.x.round() as i32,
                        sub.rect.origin.y.max(38.0).round() as i32,
                    );
                }
            }
        }
        self.opacity
            .restore_all_opaque(self.last_submitted.keys().copied());
        if self.direct.can_set_shadow() {
            for &wid in self.last_submitted.keys() {
                self.direct.set_shadow(wid, true);
            }
        }
    }

    fn is_transformed(&self, wid: CGWindowID) -> bool {
        self.applied
            .lock()
            .is_ok_and(|a| a.transformed.contains(&wid))
    }

    fn worker_for(&mut self, pid: pid_t) -> &AppWorker {
        self.workers.entry(pid).or_insert_with(|| {
            AppWorker::spawn(
                pid,
                Arc::clone(&self.direct),
                self.opacity.clone(),
                Arc::clone(&self.last_applied),
                Arc::clone(&self.applied),
                Arc::clone(&self.switch_trace),
            )
        })
    }

    /// Starts timing a workspace switch until all `incoming_wids` finish their settled placement.
    pub fn begin_workspace_switch(&self, incoming_wids: HashSet<CGWindowID>) {
        if let Ok(mut guard) = self.switch_trace.lock() {
            *guard = WorkspaceSwitchTrace::new(Instant::now(), incoming_wids);
        }
    }

    /// Dispatches `AXMain = true` (and `AXRaise` when `raise` is true) asynchronously on `pid`'s
    /// mover worker thread so makiwm's main loop never blocks on a busy or napping app.
    pub fn focus_window_ax(
        &mut self,
        pid: pid_t,
        wid: CGWindowID,
        element: AxElement,
        raise: bool,
    ) {
        self.worker_for(pid).enqueue_action(FocusAction::Focus {
            wid,
            element,
            raise,
        });
    }

    /// Dispatches `AXRaise` asynchronously on `pid`'s mover worker thread (used to wake and lift
    /// unfocused incoming workspace windows above the outgoing workspace without stealing focus).
    pub fn raise_window_ax(&mut self, pid: pid_t, wid: CGWindowID, element: AxElement) {
        self.worker_for(pid)
            .enqueue_action(FocusAction::Raise { wid, element });
    }

    /// Submits a target frame for `(pid, wid)`. No-op if it matches the last submitted one
    /// (except promoting a pending animated move to settled when animations finish).
    pub fn set_frame(
        &mut self,
        pid: pid_t,
        wid: CGWindowID,
        element: AxElement,
        target: CGRect,
        options: MoveOptions,
    ) {
        let opacity = options.opacity.clamp(0.0, 1.0);
        let desired_alpha = if options.off_screen { 0.0 } else { opacity };
        self.opacity.record_desired(wid, desired_alpha);
        let shadow = options.shadow;
        let settling_slide = !options.is_animating && self.is_transformed(wid);
        let (frame_changed, size_changed, off_screen_changed, newly_visible, pending_resize) =
            match self.last_submitted.get_mut(&wid) {
                Some(prev) => {
                    let frame_changed = !rects_close(prev.rect, target);
                    let off_screen_changed = prev.off_screen != options.off_screen;
                    let newly_visible = prev.off_screen && !options.off_screen;
                    let opacity_changed = (prev.opacity - opacity).abs() > 0.001;
                    let shadow_changed = prev.shadow != shadow;
                    let size_diff = (prev.rect.size.width - target.size.width).abs() > 0.5
                        || (prev.rect.size.height - target.size.height).abs() > 0.5;
                    let size_changed = size_diff || (!options.off_screen && prev.pending_resize);
                    if !frame_changed
                        && !off_screen_changed
                        && !size_changed
                        && !opacity_changed
                        && !shadow_changed
                        && !settling_slide
                    {
                        let settled_now = prev.is_animating && !options.is_animating;
                        prev.is_animating = options.is_animating;
                        if settled_now {
                            let still_pending = self
                                .workers
                                .get(&pid)
                                .is_some_and(|w| w.promote_settled(wid));
                            if !still_pending {
                                record_switch_progress(
                                    &self.switch_trace,
                                    wid,
                                    options.off_screen,
                                    true,
                                );
                            }
                        }
                        return;
                    }
                    let pending_resize = if options.off_screen {
                        prev.pending_resize || size_diff
                    } else {
                        false
                    };
                    (
                        frame_changed,
                        size_changed,
                        off_screen_changed,
                        newly_visible,
                        pending_resize,
                    )
                }
                None => (true, true, true, !options.off_screen, options.off_screen),
            };
        self.last_submitted.insert(
            wid,
            SubmittedState {
                rect: target,
                opacity,
                shadow,
                is_animating: options.is_animating,
                off_screen: options.off_screen,
                pending_resize,
            },
        );

        let req = MoveRequest {
            wid,
            element,
            target,
            visible_rect: options.visible_rect,
            opacity,
            shadow,
            frame_changed,
            size_changed,
            off_screen_changed,
            priority: options.priority,
            is_animating: options.is_animating,
            off_screen: options.off_screen,
            newly_visible,
            seq: 0,
        };

        // Fast path: pure SkyLight direct moves (position/opacity/shadow without an AX resize)
        // take ~0.04 ms over the local Dock socket and never touch the target app. Running them
        // synchronously here keeps 120 fps animations frame-locked with the white focus ring,
        // prevents `AXRaise`/`AXMain` on a slow app's worker thread from starving animation
        // frames, and ensures a newly focused window is already on-screen & opaque before
        // `sync_focus_to_macos()` runs.
        if self.try_apply_direct_sync(pid, &req) {
            return;
        }

        self.worker_for(pid).enqueue(req);
    }

    fn try_apply_direct_sync(&self, pid: pid_t, req: &MoveRequest) -> bool {
        if !self.direct.is_active() {
            return false;
        }
        let target_size = CGSize {
            width: req.target.size.width.round().max(1.0),
            height: req.target.size.height.round().max(1.0),
        };
        let desired_alpha = if req.off_screen {
            0.0
        } else {
            req.opacity.clamp(0.0, 1.0)
        };
        let prev = self
            .applied
            .lock()
            .map(|a| a.snapshot(req.wid))
            .unwrap_or_default();
        let need_size = !req.off_screen && prev.size.is_none_or(|s| !sizes_close(s, target_size));
        if need_size {
            return false;
        }
        let need_alpha = req.off_screen_changed
            || prev
                .opacity
                .is_none_or(|p| (p - desired_alpha).abs() > 0.001);
        let need_shadow = !req.off_screen && prev.shadow.unwrap_or(true) != req.shadow;
        let need_commit_backing = (!req.is_animating || req.off_screen) && prev.transformed;

        if !req.frame_changed && !need_alpha && !need_shadow && !need_commit_backing {
            record_switch_progress(
                &self.switch_trace,
                req.wid,
                req.off_screen,
                !req.is_animating,
            );
            return true;
        }

        if let Some(worker) = self.workers.get(&pid) {
            worker.cancel_pending_move(req.wid);
        }
        if let Ok(mut map) = self.last_applied.lock() {
            map.insert(req.wid, (req.target, Instant::now()));
        }

        let visual_x = req.target.origin.x.round() as i32;
        let visual_y = req.target.origin.y.round() as i32;
        let mut new_opacity = None;
        let mut new_shadow = None;
        let mut new_transformed = None;
        let ok = if req.off_screen {
            if need_alpha && self.opacity.apply_opacity(req.wid, 0.0) {
                new_opacity = Some(0.0);
            }
            if req.frame_changed || prev.transformed {
                let moved = self.direct.move_window(req.wid, visual_x, visual_y);
                if moved {
                    new_transformed = Some(false);
                }
                moved
            } else {
                true
            }
        } else if req.is_animating && self.direct.can_slide() {
            // While animating, keep backing bounds safely on-screen and drive every 120 fps frame
            // via WindowServer transform (`slide_window`) so windows glide above the menu bar and
            // past screen edges with zero AppKit snap-back, zero 32 px bottom strip, and zero
            // `AXMoved` echoes.
            let was_hidden = prev.opacity.is_none_or(|p| p <= 0.001);
            let mut placed_backing = true;
            if was_hidden {
                let safe = safe_ax_resize_origin(
                    CGPoint {
                        x: req.target.origin.x.round(),
                        y: req.target.origin.y.round(),
                    },
                    target_size,
                    req.visible_rect,
                );
                placed_backing = self
                    .direct
                    .move_window(req.wid, safe.x as i32, safe.y as i32);
            }
            let slid = placed_backing && self.direct.slide_window(req.wid, visual_x, visual_y);
            if slid {
                new_transformed = Some(true);
                if need_alpha && self.opacity.apply_opacity(req.wid, desired_alpha) {
                    new_opacity = Some(desired_alpha);
                }
                if need_shadow
                    && self.direct.can_set_shadow()
                    && self.direct.set_shadow(req.wid, req.shadow)
                {
                    new_shadow = Some(req.shadow);
                }
            }
            slid
        } else {
            let moved = if req.frame_changed || prev.transformed {
                let m = self.direct.move_window(req.wid, visual_x, visual_y);
                if m {
                    new_transformed = Some(false);
                }
                m
            } else {
                true
            };
            if moved {
                if need_alpha && self.opacity.apply_opacity(req.wid, desired_alpha) {
                    new_opacity = Some(desired_alpha);
                }
                if need_shadow
                    && self.direct.can_set_shadow()
                    && self.direct.set_shadow(req.wid, req.shadow)
                {
                    new_shadow = Some(req.shadow);
                }
            }
            moved
        };

        if let Ok(mut applied) = self.applied.lock() {
            if let Some(alpha) = new_opacity {
                applied.opacity.insert(req.wid, alpha);
            }
            if let Some(shadow) = new_shadow {
                applied.shadow.insert(req.wid, shadow);
            }
            if let Some(is_transformed) = new_transformed {
                if is_transformed {
                    applied.transformed.insert(req.wid);
                } else {
                    applied.transformed.remove(&req.wid);
                }
            }
        }
        if let Ok(mut map) = self.last_applied.lock() {
            map.insert(req.wid, (req.target, Instant::now()));
        }
        if ok {
            record_switch_progress(
                &self.switch_trace,
                req.wid,
                req.off_screen,
                !req.is_animating,
            );
        }
        ok
    }

    /// Records that `wid` was moved or resized externally (e.g. a floating window dragged by its
    /// native macOS titlebar or resized by an edge) so the subsequent `apply_placements` pass does
    /// not echo an `AXPosition`/`AXSize` call back and fight the user's cursor.
    ///
    /// Does not stamp `last_applied`, so subsequent live drag notifications continue to arrive.
    pub fn sync_external_frame(&mut self, wid: CGWindowID, rect: CGRect) {
        if let Some(prev) = self.last_submitted.get_mut(&wid) {
            prev.rect = rect;
            prev.is_animating = false;
            prev.off_screen = false;
            prev.pending_resize = false;
            self.opacity.record_desired(wid, prev.opacity);
        } else {
            self.last_submitted.insert(
                wid,
                SubmittedState {
                    rect,
                    opacity: 1.0,
                    shadow: true,
                    is_animating: false,
                    off_screen: false,
                    pending_resize: false,
                },
            );
            self.opacity.record_desired(wid, 1.0);
        }
    }

    /// Clears the cached last-submitted rect for `wid` so the next `set_frame` call forces an
    /// immediate move/resize (used to snap tiled windows back after unauthorized manual drags,
    /// titlebar double-click zooms, or native fullscreen exits).
    pub fn invalidate_window(&mut self, wid: CGWindowID) {
        self.last_submitted.remove(&wid);
        if let Ok(mut applied) = self.applied.lock() {
            applied.size.remove(&wid);
        }
    }

    /// Like [`Self::invalidate_window`], for a window that didn't take its last resize: the
    /// next one first asks for a size [`NUDGE`] smaller, then the real one, so an app that
    /// ignored it (see `AppliedVisuals::nudge`) applies it.
    pub fn resize_again(&mut self, wid: CGWindowID) {
        self.last_submitted.remove(&wid);
        if let Ok(mut applied) = self.applied.lock() {
            applied.size.remove(&wid);
            applied.nudge.insert(wid);
        }
    }

    /// Drops cached state for a destroyed window.
    pub fn forget_window(&mut self, wid: CGWindowID) {
        self.last_submitted.remove(&wid);
        self.opacity.forget(wid);
        if let Ok(mut map) = self.last_applied.lock() {
            map.remove(&wid);
        }
        if let Ok(mut applied) = self.applied.lock() {
            applied.remove(wid);
        }
    }

    /// Shuts down the mover thread for a terminated application.
    pub fn remove_app(&mut self, pid: pid_t) {
        self.workers.remove(&pid);
    }

    /// Returns `true` if `wid` was recently moved/resized by makiwm itself (within 250ms), so
    /// incoming AX `Moved`/`Resized` echo notifications on tiled windows are not treated as manual
    /// drags.
    pub fn is_recent_self_move(&self, wid: CGWindowID) -> bool {
        let Ok(map) = self.last_applied.lock() else {
            return false;
        };
        map.get(&wid)
            .is_some_and(|(_, ts)| ts.elapsed() < Duration::from_millis(250))
    }

    /// Returns `true` if `current_frame` matches a frame makiwm itself applied to `wid` within
    /// 250ms. Unlike [`Self::is_recent_self_move`], a manual drag of a floating window that
    /// diverges from what makiwm applied is never dropped even immediately after `Option+V`.
    pub fn is_self_move_echo(&self, wid: CGWindowID, current_frame: CGRect) -> bool {
        let Ok(map) = self.last_applied.lock() else {
            return false;
        };
        map.get(&wid).is_some_and(|&(applied, ts)| {
            ts.elapsed() < Duration::from_millis(250) && rects_close(applied, current_frame)
        })
    }
}

fn sizes_close(a: CGSize, b: CGSize) -> bool {
    (a.width - b.width).abs() <= 0.5 && (a.height - b.height).abs() <= 0.5
}

fn safe_ax_resize_origin(pos: CGPoint, size: CGSize, visible_rect: Option<CGRect>) -> CGPoint {
    let Some(vis) = visible_rect else {
        return pos;
    };
    let min_x = vis.origin.x;
    let max_x = (vis.origin.x + vis.size.width - size.width).max(min_x);
    let min_y = vis.origin.y;
    let max_y = (vis.origin.y + vis.size.height - size.height).max(min_y);
    CGPoint {
        x: pos.x.clamp(min_x, max_x).round(),
        y: pos.y.clamp(min_y, max_y).round(),
    }
}

fn rects_close(a: CGRect, b: CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() <= 0.5
        && (a.origin.y - b.origin.y).abs() <= 0.5
        && (a.size.width - b.size.width).abs() <= 0.5
        && (a.size.height - b.size.height).abs() <= 0.5
}

/// Ordering key used to pick the highest-priority pending move for an app worker:
/// focused visible first, then other visible windows (preferring newly-visible wakes and settled
/// final frames), then hidden/outgoing windows last.
fn move_sort_key(req: &MoveRequest) -> (MovePriority, bool, bool, u64) {
    (req.priority, !req.newly_visible, req.is_animating, req.seq)
}

fn peek_next_move_wid(pending: &HashMap<CGWindowID, MoveRequest>) -> Option<CGWindowID> {
    pending
        .iter()
        .min_by_key(|(_, req)| move_sort_key(req))
        .map(|(&wid, _)| wid)
}

fn pop_next_move(pending: &mut HashMap<CGWindowID, MoveRequest>) -> Option<MoveRequest> {
    let wid = peek_next_move_wid(pending)?;
    pending.remove(&wid)
}

/// AX call duration (ms) above which an app is considered slow enough that back-to-back
/// intermediate animation moves would starve its main thread from rendering frames.
const SLOW_AX_THRESHOLD_MS: f64 = 12.0;
const MAX_ADAPTIVE_COOLDOWN_MS: f64 = 40.0;

/// Computes how long a per-app worker should pause before sending the next *intermediate*
/// animation move so a slow app's main thread has free time to composite and paint frames.
///
/// Always returns zero for fast apps, settled final frames (`!is_animating`), and newly-visible
/// waking windows (`newly_visible`).
fn adaptive_cooldown(last_ax_ms: f64, ema_ax_ms: f64, next: &MoveRequest) -> Duration {
    if !next.is_animating || next.newly_visible {
        return Duration::ZERO;
    }
    let slow_ms = ema_ax_ms.max(last_ax_ms);
    if slow_ms < SLOW_AX_THRESHOLD_MS {
        return Duration::ZERO;
    }
    let ms = (slow_ms * 0.75).clamp(SLOW_AX_THRESHOLD_MS, MAX_ADAPTIVE_COOLDOWN_MS);
    Duration::from_secs_f64(ms / 1000.0)
}

enum WorkerJob {
    Action(FocusAction),
    Move(MoveRequest),
}

struct MoveOutcome {
    used_ax: bool,
    elapsed_ms: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct AppliedWindowState {
    opacity: Option<f32>,
    shadow: Option<bool>,
    size: Option<CGSize>,
    transformed: bool,
    nudge: bool,
}

/// How much smaller than its target a window is asked to be first when its resize is sent
/// again (see `AppliedVisuals::nudge`). Enough for kitty to leave its current grid size.
const NUDGE: f64 = 48.0;

#[derive(Default)]
struct AppliedVisuals {
    /// Actual last WindowServer alpha applied per window (0.0 when parked off-screen, or the
    /// window's effective rule opacity when visible).
    opacity: HashMap<CGWindowID, f32>,
    /// Actual last drop-shadow state applied per window (macOS default is `true`).
    shadow: HashMap<CGWindowID, bool>,
    /// Actual last AX size applied per window. Off-screen windows skip AX resizes while parked
    /// in the corner, so when they become visible we always resize them if their applied size
    /// doesn't match `target.size`.
    size: HashMap<CGWindowID, CGSize>,
    /// Windows currently rendered at an animation offset via `slide_window` whose backing bounds
    /// must be committed via `move_window` once the animation settles.
    transformed: HashSet<CGWindowID>,
    /// Windows whose next resize first asks for a smaller size ([`NUDGE`]). Some apps ignore a
    /// resize close to the size they think they have: kitty snaps to its character grid and
    /// stays put unless asked for clearly less, and AppKit skips a frame it believes the window
    /// already has, which goes stale when macOS resizes it behind the app's back (displays
    /// rearranged). The detour makes the real resize a change they act on.
    nudge: HashSet<CGWindowID>,
}

impl AppliedVisuals {
    fn snapshot(&self, wid: CGWindowID) -> AppliedWindowState {
        AppliedWindowState {
            opacity: self.opacity.get(&wid).copied(),
            shadow: self.shadow.get(&wid).copied(),
            size: self.size.get(&wid).copied(),
            transformed: self.transformed.contains(&wid),
            nudge: self.nudge.contains(&wid),
        }
    }

    fn remove(&mut self, wid: CGWindowID) {
        self.opacity.remove(&wid);
        self.shadow.remove(&wid);
        self.size.remove(&wid);
        self.transformed.remove(&wid);
        self.nudge.remove(&wid);
    }
}

/// Picks the next job for an `AppWorker`. Pending **visible** moves run before focus/raise actions
/// so `AXMain`/`AXRaise` never runs while a waking window is still parked off-screen at alpha 0.0
/// (and a slow `AXRaise` never starves animation moves behind it).
fn pick_next_worker_job(
    guard: &mut WorkerState,
    last_ax_ms: f64,
    ema_ax_ms: f64,
    last_ax_at: Option<Instant>,
) -> Result<Option<WorkerJob>, Duration> {
    if let Some(wid) = peek_next_move_wid(&guard.pending) {
        let req = &guard.pending[&wid];
        if !req.off_screen {
            let cooldown = adaptive_cooldown(last_ax_ms, ema_ax_ms, req);
            if !cooldown.is_zero() {
                if let Some(prev_at) = last_ax_at {
                    if let Some(remaining) = cooldown.checked_sub(prev_at.elapsed()) {
                        return Err(remaining);
                    }
                }
            }
            return Ok(pop_next_move(&mut guard.pending).map(WorkerJob::Move));
        }
    }
    if let Some(action) = guard.actions.pop_front() {
        return Ok(Some(WorkerJob::Action(action)));
    }
    if let Some(wid) = peek_next_move_wid(&guard.pending) {
        let cooldown = adaptive_cooldown(last_ax_ms, ema_ax_ms, &guard.pending[&wid]);
        if !cooldown.is_zero() {
            if let Some(prev_at) = last_ax_at {
                if let Some(remaining) = cooldown.checked_sub(prev_at.elapsed()) {
                    return Err(remaining);
                }
            }
        }
        return Ok(pop_next_move(&mut guard.pending).map(WorkerJob::Move));
    }
    Ok(None)
}

fn worker_loop(
    pid: pid_t,
    state: Arc<(Mutex<WorkerState>, Condvar)>,
    direct: Arc<dyn DirectMoves>,
    opacity: CaptureOpacity,
    last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
    applied: Arc<Mutex<AppliedVisuals>>,
    switch_trace: Arc<Mutex<Option<WorkspaceSwitchTrace>>>,
) {
    let app_el = AxElement::application(pid);
    let (lock, cvar) = &*state;
    let mut ema_ax_ms: f64 = 0.0;
    let mut last_ax_ms: f64 = 0.0;
    let mut last_ax_at: Option<Instant> = None;
    let mut recently_revealed: Option<CGWindowID> = None;

    loop {
        let job = {
            let mut guard = lock.lock().unwrap();
            loop {
                if guard.shutdown {
                    return;
                }
                match pick_next_worker_job(&mut guard, last_ax_ms, ema_ax_ms, last_ax_at) {
                    Ok(Some(job)) => break job,
                    Err(remaining) => {
                        let (g, _) = cvar.wait_timeout(guard, remaining).unwrap();
                        guard = g;
                    }
                    Ok(None) => {
                        guard = cvar.wait(guard).unwrap();
                    }
                }
            }
        };

        match job {
            WorkerJob::Action(action) => {
                let reassert_front = matches!(
                    action,
                    FocusAction::Focus { wid, .. } if recently_revealed == Some(wid)
                );
                if reassert_front {
                    recently_revealed = None;
                }
                apply_focus_action(pid, action, reassert_front);
            }
            WorkerJob::Move(req) => {
                // Stamp `last_applied` *before* moving so an `AXMoved` notification delivered by
                // WindowServer while `apply_move` is still waiting on the socket reply is never
                // misread as a manual drag (which would call `invalidate_window`, force
                // `size_changed = true`, and let `AXSize` clamp an off-screen window back under
                // the menu bar).
                if let Ok(mut map) = last_applied.lock() {
                    map.insert(req.wid, (req.target, Instant::now()));
                }
                let prev_state = applied
                    .lock()
                    .map(|a| a.snapshot(req.wid))
                    .unwrap_or_default();
                let mut local = AppliedVisuals::default();
                if let Some(op) = prev_state.opacity {
                    local.opacity.insert(req.wid, op);
                }
                if let Some(sh) = prev_state.shadow {
                    local.shadow.insert(req.wid, sh);
                }
                if let Some(sz) = prev_state.size {
                    local.size.insert(req.wid, sz);
                }
                if prev_state.transformed {
                    local.transformed.insert(req.wid);
                }
                if prev_state.nudge {
                    local.nudge.insert(req.wid);
                }
                let outcome = apply_move(
                    pid,
                    &app_el,
                    direct.as_ref(),
                    &opacity,
                    &req,
                    ema_ax_ms,
                    &mut local,
                );
                if let Ok(mut shared) = applied.lock() {
                    if let Some(&op) = local.opacity.get(&req.wid) {
                        shared.opacity.insert(req.wid, op);
                    }
                    if let Some(&sh) = local.shadow.get(&req.wid) {
                        shared.shadow.insert(req.wid, sh);
                    }
                    if let Some(&sz) = local.size.get(&req.wid) {
                        shared.size.insert(req.wid, sz);
                    }
                    if local.transformed.contains(&req.wid) {
                        shared.transformed.insert(req.wid);
                    } else {
                        shared.transformed.remove(&req.wid);
                    }
                    if prev_state.nudge && !local.nudge.contains(&req.wid) {
                        shared.nudge.remove(&req.wid);
                    }
                }
                if req.newly_visible && !req.off_screen {
                    recently_revealed = Some(req.wid);
                }
                if outcome.used_ax {
                    last_ax_ms = outcome.elapsed_ms;
                    ema_ax_ms = if ema_ax_ms == 0.0 {
                        outcome.elapsed_ms
                    } else {
                        ema_ax_ms * 0.7 + outcome.elapsed_ms * 0.3
                    };
                    last_ax_at = Some(Instant::now());
                } else {
                    last_ax_ms = 0.0;
                    last_ax_at = None;
                }
                if let Ok(mut map) = last_applied.lock() {
                    map.insert(req.wid, (req.target, Instant::now()));
                }
                record_switch_progress(&switch_trace, req.wid, req.off_screen, !req.is_animating);
            }
        }
    }
}

fn apply_focus_action(pid: pid_t, action: FocusAction, reassert_front: bool) {
    let t0 = Instant::now();
    match action {
        FocusAction::Focus {
            wid,
            element,
            raise,
        } => {
            if reassert_front {
                // Window just finished moving on-screen & revealing alpha = 1.0 on this worker;
                // re-assert SkyLight front/key now that it is visible so macOS/Firefox accepts it.
                let _ = super::focus::focus_window_fast(pid, wid, raise);
            }
            let _ = element.set_bool("AXMain", true);
            if raise {
                element.perform("AXRaise");
            }
            tracing::debug!(
                "ax focus pid={pid} wid={wid} raise={raise} reassert={reassert_front} total={:.2}ms",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
        FocusAction::Raise { wid, element } => {
            element.perform("AXRaise");
            tracing::debug!(
                "ax raise pid={pid} wid={wid} total={:.2}ms",
                t0.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}

fn apply_move(
    pid: pid_t,
    app_el: &AxElement,
    direct: &dyn DirectMoves,
    opacity: &CaptureOpacity,
    req: &MoveRequest,
    ema_ax_ms: f64,
    applied: &mut AppliedVisuals,
) -> MoveOutcome {
    let t0 = Instant::now();
    let target = req.target;
    let target_size = CGSize {
        width: target.size.width.round().max(1.0),
        height: target.size.height.round().max(1.0),
    };
    let desired_alpha = if req.off_screen {
        0.0
    } else {
        req.opacity.clamp(0.0, 1.0)
    };
    let need_alpha = req.off_screen_changed
        || applied
            .opacity
            .get(&req.wid)
            .is_none_or(|&prev| (prev - desired_alpha).abs() > 0.001);
    let need_shadow =
        !req.off_screen && applied.shadow.get(&req.wid).copied().unwrap_or(true) != req.shadow;
    let need_size = !req.off_screen
        && applied
            .size
            .get(&req.wid)
            .is_none_or(|&prev| !sizes_close(prev, target_size));

    if !req.frame_changed && !need_alpha && !need_shadow && !need_size {
        return MoveOutcome {
            used_ax: false,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        };
    }

    // Hiding a window: fade to alpha 0.0 *first*, then park its backing frame in the 1 px
    // bottom-right corner — zero flash, zero Slack edge sliver, zero AppKit snap-back.
    if req.off_screen {
        if need_alpha && opacity.apply_opacity(req.wid, 0.0) {
            applied.opacity.insert(req.wid, 0.0);
        }
        if req.frame_changed
            && direct.move_window(
                req.wid,
                target.origin.x.round() as i32,
                target.origin.y.round() as i32,
            )
        {
            return MoveOutcome {
                used_ax: false,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            };
        }
        if !req.frame_changed {
            return MoveOutcome {
                used_ax: false,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            };
        }
    }

    // Visible position/opacity/shadow-only move: skip Accessibility completely.
    if !need_size && direct.is_active() {
        let mut ok = true;
        if req.frame_changed {
            ok = direct.move_window(
                req.wid,
                target.origin.x.round() as i32,
                target.origin.y.round() as i32,
            );
        }
        if ok {
            if need_alpha && opacity.apply_opacity(req.wid, desired_alpha) {
                applied.opacity.insert(req.wid, desired_alpha);
            }
            if need_shadow && direct.can_set_shadow() && direct.set_shadow(req.wid, req.shadow) {
                applied.shadow.insert(req.wid, req.shadow);
            }
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            tracing::debug!(
                "direct move pid={pid} wid={} total={elapsed_ms:.2}ms anim={} off_screen={}",
                req.wid,
                req.is_animating,
                req.off_screen
            );
            return MoveOutcome {
                used_ax: false,
                elapsed_ms,
            };
        }
    }

    // Electron / Chromium / Firefox animate AX resizes slowly when AXEnhancedUserInterface is on.
    // Only read/toggle it for resizes; skipping it on position-only moves removes 1–3 synchronous
    // AX round trips per window per animation frame.
    let (had_enhanced_ui, eui_disable_ms) = if need_size {
        let t_eui = Instant::now();
        let had = app_el.bool("AXEnhancedUserInterface").unwrap_or(false);
        if had {
            app_el.set_bool("AXEnhancedUserInterface", false);
        }
        (had, t_eui.elapsed().as_secs_f64() * 1000.0)
    } else {
        (false, 0.0)
    };

    let pos = CGPoint {
        x: target.origin.x.round(),
        y: target.origin.y.round(),
    };

    // Move AppKit synchronously to a safe origin inside `visible_rect` before calling `AXSize`
    // so windows waking from the 1 px corner or sliding in across a screen edge aren't clamped
    // by AppKit/Electron/Firefox against their stale position or the display boundary.
    let ax_pos = if need_size && direct.is_active() {
        safe_ax_resize_origin(pos, target_size, req.visible_rect)
    } else {
        pos
    };

    let mut size_ms = 0.0;
    let mut size_ok = !need_size;
    if need_size {
        let t_sz = Instant::now();
        req.element.set_position(ax_pos);
        if applied.nudge.remove(&req.wid) {
            req.element.set_size(CGSize {
                width: (target_size.width - NUDGE).max(1.0),
                height: (target_size.height - NUDGE).max(1.0),
            });
        }
        let err = req.element.set_size(target_size);
        size_ok = err == kAXErrorSuccess;
        size_ms += t_sz.elapsed().as_secs_f64() * 1000.0;
    }

    let t_pos = Instant::now();
    let direct_used = if !req.off_screen && req.is_animating && direct.can_slide() {
        let moved = direct.move_window(req.wid, ax_pos.x as i32, ax_pos.y as i32);
        let slid = moved && direct.slide_window(req.wid, pos.x as i32, pos.y as i32);
        if slid {
            applied.transformed.insert(req.wid);
        }
        slid
    } else {
        let moved = direct.move_window(req.wid, pos.x as i32, pos.y as i32);
        if moved {
            applied.transformed.remove(&req.wid);
        }
        moved
    };
    if !direct_used {
        req.element.set_position(pos);
    }
    let pos_ms = t_pos.elapsed().as_secs_f64() * 1000.0;

    if need_size && !direct_used {
        // AX-only fallback: second set_size pass handles macOS clamping size to the previous
        // display before move.
        let t_sz2 = Instant::now();
        let err2 = req.element.set_size(target_size);
        size_ok = size_ok || err2 == kAXErrorSuccess;
        size_ms += t_sz2.elapsed().as_secs_f64() * 1000.0;
    }

    if need_size && size_ok {
        applied.size.insert(req.wid, target_size);
    }

    if !req.off_screen && need_alpha && opacity.apply_opacity(req.wid, desired_alpha) {
        applied.opacity.insert(req.wid, desired_alpha);
    }
    if need_shadow && direct.can_set_shadow() && direct.set_shadow(req.wid, req.shadow) {
        applied.shadow.insert(req.wid, req.shadow);
    }

    let mut eui_ms = eui_disable_ms;
    if had_enhanced_ui {
        let t_eui = Instant::now();
        app_el.set_bool("AXEnhancedUserInterface", true);
        eui_ms += t_eui.elapsed().as_secs_f64() * 1000.0;
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    tracing::debug!(
        "ax move pid={pid} wid={} prio={:?} anim={} size_changed={} need_size={} total={elapsed_ms:.2}ms \
         pos={pos_ms:.2}ms size={size_ms:.2}ms eui={eui_ms:.2}ms ema={ema_ax_ms:.2}ms",
        req.wid,
        req.priority,
        req.is_animating,
        req.size_changed,
        need_size
    );

    MoveOutcome {
        used_ax: true,
        elapsed_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(out: CGRect, on_active_ws: bool, hide_corner: HideCorner) -> PlacementContext {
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
            has_display_right: false,
            has_display_left: false,
            peek: 1.0,
            hide_corner,
            at_rest: false,
            direct_moves: false,
            can_slide: false,
        }
    }

    #[test]
    fn direct_moves_park_hidden_in_corner_and_place_visible_exactly() {
        let out = CGRect::new(0.0, 0.0, 1440.0, 900.0);
        let mut c = ctx(out, false, HideCorner::Below);
        c.direct_moves = true;
        c.at_rest = true;

        // Hidden windows (other workspaces or scrolled-away columns) park at the 1 px corner
        // (where AppKit never snaps them back); alpha=0 hides them completely.
        for rect in [
            CGRect::new(100.0, 950.0, 400.0, 800.0),
            CGRect::new(100.0, -850.0, 400.0, 800.0),
            CGRect::new(-500.0, 40.0, 400.0, 800.0),
            CGRect::new(1600.0, 40.0, 400.0, 800.0),
        ] {
            let (r, off) = placement_target_rect(rect, false, c);
            assert!(off);
            assert_eq!((r.origin.x, r.origin.y), (1439.0, 899.0));
        }

        // Visible windows go to their exact layout X and clamp Y only at vis_top (38).
        let (r, off) = placement_target_rect(CGRect::new(100.0, 54.0, 400.0, 800.0), true, c);
        assert!(!off);
        assert_eq!((r.origin.x, r.origin.y), (100.0, 54.0));

        let (r, off) = placement_target_rect(CGRect::new(100.0, -300.0, 400.0, 800.0), true, c);
        assert!(!off);
        assert_eq!((r.origin.x, r.origin.y), (100.0, 38.0));

        let (_, off) = placement_target_rect(CGRect::new(100.0, -900.0, 400.0, 800.0), true, c);
        assert!(off);
    }

    /// Records direct moves, slides, opacity, and shadow changes; succeeds only while `active`.
    struct FakeDirect {
        active: bool,
        can_slide: bool,
        moves: Mutex<Vec<(CGWindowID, i32, i32)>>,
        slides: Mutex<Vec<(CGWindowID, i32, i32)>>,
        opacities: Mutex<Vec<(CGWindowID, f32)>>,
        shadows: Mutex<Vec<(CGWindowID, bool)>>,
    }

    impl FakeDirect {
        fn new(active: bool) -> Self {
            Self {
                active,
                can_slide: false,
                moves: Mutex::new(Vec::new()),
                slides: Mutex::new(Vec::new()),
                opacities: Mutex::new(Vec::new()),
                shadows: Mutex::new(Vec::new()),
            }
        }

        fn with_slide() -> Self {
            Self {
                can_slide: true,
                ..Self::new(true)
            }
        }
    }

    impl DirectMoves for FakeDirect {
        fn is_active(&self) -> bool {
            self.active
        }

        fn move_window(&self, wid: CGWindowID, x: i32, y: i32) -> bool {
            if self.active {
                self.moves.lock().unwrap().push((wid, x, y));
            }
            self.active
        }

        fn can_set_opacity(&self) -> bool {
            self.active
        }

        fn set_opacity(&self, wid: CGWindowID, opacity: f32) -> bool {
            if self.active {
                self.opacities.lock().unwrap().push((wid, opacity));
            }
            self.active
        }

        fn can_set_shadow(&self) -> bool {
            self.active
        }

        fn set_shadow(&self, wid: CGWindowID, shadow: bool) -> bool {
            if self.active {
                self.shadows.lock().unwrap().push((wid, shadow));
            }
            self.active
        }

        fn can_slide(&self) -> bool {
            self.active && self.can_slide
        }

        fn slide_window(&self, wid: CGWindowID, x: i32, y: i32) -> bool {
            if self.active && self.can_slide {
                self.slides.lock().unwrap().push((wid, x, y));
                true
            } else {
                false
            }
        }
    }

    #[test]
    fn position_only_moves_use_direct_moves_and_skip_accessibility() {
        let direct = Arc::new(FakeDirect::new(true));
        let opacity = CaptureOpacity::new(Arc::clone(&direct) as Arc<dyn DirectMoves>);
        let mut applied = AppliedVisuals::default();
        applied.size.insert(
            7,
            CGSize {
                width: 800.0,
                height: 600.0,
            },
        );
        let mut req = dummy_req(7, MovePriority::Visible, false, false, 1);
        req.target = CGRect::new(-1767.4, 54.6, 800.0, 600.0);
        let app = AxElement::system_wide();
        let outcome = apply_move(1, &app, direct.as_ref(), &opacity, &req, 0.0, &mut applied);
        assert!(!outcome.used_ax);
        assert_eq!(*direct.moves.lock().unwrap(), vec![(7, -1767, 55)]);
    }

    #[test]
    fn off_screen_moves_use_direct_moves_even_when_size_changed() {
        let direct = Arc::new(FakeDirect::new(true));
        let opacity = CaptureOpacity::new(Arc::clone(&direct) as Arc<dyn DirectMoves>);
        let mut applied = AppliedVisuals::default();
        let mut req = dummy_req(9, MovePriority::Hidden, false, false, 1);
        req.size_changed = true;
        req.off_screen = true;
        req.target = CGRect::new(16.0, -1299.0, 1768.0, 1099.0);
        let app = AxElement::system_wide();
        let outcome = apply_move(1, &app, direct.as_ref(), &opacity, &req, 0.0, &mut applied);
        assert!(!outcome.used_ax);
        assert!(!applied.size.contains_key(&9));
        assert_eq!(*direct.moves.lock().unwrap(), vec![(9, 16, -1299)]);
        assert_eq!(*direct.opacities.lock().unwrap(), vec![(9, 0.0)]);
    }

    #[test]
    fn window_discovered_off_screen_still_resizes_when_it_becomes_visible() {
        let direct = Arc::new(FakeDirect::new(true));
        let opacity = CaptureOpacity::new(Arc::clone(&direct) as Arc<dyn DirectMoves>);
        let mut applied = AppliedVisuals::default();
        let app = AxElement::system_wide();

        // First move: parked off-screen with desired size 876x1099 -> direct move only, no AX resize.
        let mut hide = dummy_req(12, MovePriority::Hidden, false, false, 1);
        hide.size_changed = true;
        hide.off_screen = true;
        hide.off_screen_changed = true;
        hide.target = CGRect::new(1799.0, 1168.0, 876.0, 1099.0);
        let out_hide = apply_move(1, &app, direct.as_ref(), &opacity, &hide, 0.0, &mut applied);
        assert!(!out_hide.used_ax);
        assert!(!applied.size.contains_key(&12));

        // Later scroll brings window 12 on-screen with the same target size (even if `size_changed`
        // were false): `applied.size` never recorded 876x1099, so it MUST run the AX resize path.
        let mut show = dummy_req(12, MovePriority::Visible, true, true, 2);
        show.size_changed = false;
        show.off_screen = false;
        show.off_screen_changed = true;
        show.target = CGRect::new(16.0, 54.0, 876.0, 1099.0);
        let out_show = apply_move(1, &app, direct.as_ref(), &opacity, &show, 0.0, &mut applied);
        assert!(out_show.used_ax);
        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(12, 0.0), (12, 1.0)]
        );
    }

    #[test]
    fn safe_ax_resize_origin_clamps_partially_off_screen_windows_inside_visible_rect() {
        let vis = CGRect::new(0.0, 38.0, 1800.0, 1131.0);
        let full = CGSize {
            width: 1768.0,
            height: 1099.0,
        };
        // Window entering from the right edge at x=1750 gets a safe origin (32, 54) so AXSize
        // isn't clamped by AppKit against the right display boundary.
        let p = safe_ax_resize_origin(CGPoint { x: 1750.0, y: 54.0 }, full, Some(vis));
        assert_eq!((p.x, p.y), (32.0, 54.0));

        // Window already inside bounds keeps its exact origin.
        let p_in = safe_ax_resize_origin(CGPoint { x: 16.0, y: 54.0 }, full, Some(vis));
        assert_eq!((p_in.x, p_in.y), (16.0, 54.0));

        // Window entering from the left edge at x=-400 clamps to vis.origin.x (0).
        let p_left = safe_ax_resize_origin(
            CGPoint { x: -400.0, y: 54.0 },
            CGSize {
                width: 876.0,
                height: 1099.0,
            },
            Some(vis),
        );
        assert_eq!((p_left.x, p_left.y), (0.0, 54.0));
    }

    #[test]
    fn visibility_transition_always_restores_opacity_even_if_flag_was_coalesced() {
        let direct = Arc::new(FakeDirect::new(true));
        let opacity = CaptureOpacity::new(Arc::clone(&direct) as Arc<dyn DirectMoves>);
        let mut applied = AppliedVisuals::default();
        applied.size.insert(
            5,
            CGSize {
                width: 800.0,
                height: 600.0,
            },
        );
        let app = AxElement::system_wide();

        // Hide window 5.
        let mut hide = dummy_req(5, MovePriority::Hidden, false, false, 1);
        hide.off_screen = true;
        hide.off_screen_changed = true;
        hide.target = CGRect::new(1799.0, 1168.0, 800.0, 600.0);
        apply_move(1, &app, direct.as_ref(), &opacity, &hide, 0.0, &mut applied);

        // Next applied move is visible with `off_screen_changed = false` (as if frame 1 was
        // overwritten by frame 2 during a 120 fps scroll): opacity 1.0 MUST still be restored.
        let mut show = dummy_req(5, MovePriority::Visible, true, false, 2);
        show.off_screen = false;
        show.off_screen_changed = false;
        show.target = CGRect::new(16.0, 54.0, 800.0, 600.0);
        apply_move(1, &app, direct.as_ref(), &opacity, &show, 0.0, &mut applied);

        // Steady visible frame sends no redundant opacity call.
        let mut steady = dummy_req(5, MovePriority::Visible, true, false, 3);
        steady.off_screen = false;
        steady.off_screen_changed = false;
        steady.target = CGRect::new(20.0, 54.0, 800.0, 600.0);
        apply_move(
            1,
            &app,
            direct.as_ref(),
            &opacity,
            &steady,
            0.0,
            &mut applied,
        );

        assert_eq!(*direct.opacities.lock().unwrap(), vec![(5, 0.0), (5, 1.0)]);
    }

    #[test]
    fn window_rule_opacity_and_shadow_apply_and_survive_off_screen_parking() {
        let direct = Arc::new(FakeDirect::new(true));
        let opacity = CaptureOpacity::new(Arc::clone(&direct) as Arc<dyn DirectMoves>);
        let mut applied = AppliedVisuals::default();
        applied.size.insert(
            21,
            CGSize {
                width: 800.0,
                height: 600.0,
            },
        );
        let app = AxElement::system_wide();

        // Apply opacity 0.85 and shadow off on a visible window without moving it.
        let mut styled = dummy_req(21, MovePriority::FocusedVisible, false, false, 1);
        styled.frame_changed = false;
        styled.opacity = 0.85;
        styled.shadow = false;
        let out = apply_move(
            1,
            &app,
            direct.as_ref(),
            &opacity,
            &styled,
            0.0,
            &mut applied,
        );
        assert!(!out.used_ax);

        // Park it off-screen: alpha drops to 0.0, shadow isn't touched unnecessarily.
        let mut hide = dummy_req(21, MovePriority::Hidden, false, false, 2);
        hide.off_screen = true;
        hide.off_screen_changed = true;
        hide.opacity = 0.85;
        hide.shadow = false;
        hide.target = CGRect::new(1799.0, 1168.0, 800.0, 600.0);
        apply_move(1, &app, direct.as_ref(), &opacity, &hide, 0.0, &mut applied);

        // Bring it back on-screen: restores rule opacity 0.85 (not 1.0!).
        let mut show = dummy_req(21, MovePriority::FocusedVisible, false, true, 3);
        show.off_screen = false;
        show.off_screen_changed = true;
        show.opacity = 0.85;
        show.shadow = false;
        apply_move(1, &app, direct.as_ref(), &opacity, &show, 0.0, &mut applied);

        // Toggle opacity rule off (1.0) and re-enable shadow (true) without moving.
        let mut toggled = dummy_req(21, MovePriority::FocusedVisible, false, false, 4);
        toggled.frame_changed = false;
        toggled.opacity = 1.0;
        toggled.shadow = true;
        apply_move(
            1,
            &app,
            direct.as_ref(),
            &opacity,
            &toggled,
            0.0,
            &mut applied,
        );

        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(21, 0.85), (21, 0.0), (21, 0.85), (21, 1.0)]
        );
        assert_eq!(
            *direct.shadows.lock().unwrap(),
            vec![(21, false), (21, true)]
        );
    }

    #[test]
    fn capture_opacity_reveals_parked_and_translucent_windows_and_restores_safely() {
        let direct = Arc::new(FakeDirect::new(true));
        let opacity = CaptureOpacity::new(Arc::clone(&direct) as Arc<dyn DirectMoves>);

        // 1. Parked window (0.0): raised to 1.0 during capture, restored to 0.0 on drop.
        opacity.record_desired(42, 0.0);
        {
            let guard = opacity.begin_capture(42, Some(0.0));
            assert!(guard.revealed());
            assert_eq!(*direct.opacities.lock().unwrap(), vec![(42, 1.0)]);
        }
        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(42, 1.0), (42, 0.0)]
        );

        // 2. Window revealed by mover mid-capture (e.g. Overview closed to focus it):
        //    guard drop MUST NOT overwrite the reveal with 0.0.
        direct.opacities.lock().unwrap().clear();
        opacity.record_desired(42, 0.0);
        {
            let guard = opacity.begin_capture(42, Some(0.0));
            assert!(guard.revealed());
            opacity.record_desired(42, 1.0);
            assert!(opacity.apply_opacity(42, 1.0));
        }
        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(42, 1.0), (42, 1.0)]
        );

        // 3. Delayed mover hide (0.0) arriving mid-capture is deferred until capture finishes.
        direct.opacities.lock().unwrap().clear();
        opacity.record_desired(55, 0.0);
        {
            let guard = opacity.begin_capture(55, Some(0.0));
            assert!(guard.revealed());
            assert!(opacity.apply_opacity(55, 0.0));
            // Still at 1.0 while capture is in flight.
            assert_eq!(*direct.opacities.lock().unwrap(), vec![(55, 1.0)]);
        }
        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(55, 1.0), (55, 0.0)]
        );

        // 4. Translucent window-rule opacity (0.85) is raised to 1.0 and restored to 0.85.
        direct.opacities.lock().unwrap().clear();
        opacity.record_desired(77, 0.85);
        {
            let guard = opacity.begin_capture(77, Some(0.85));
            assert!(guard.revealed());
        }
        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(77, 1.0), (77, 0.85)]
        );

        // 5. Already-opaque visible window makes zero Dock plug-in calls.
        direct.opacities.lock().unwrap().clear();
        opacity.record_desired(88, 1.0);
        {
            let guard = opacity.begin_capture(88, Some(1.0));
            assert!(!guard.revealed());
        }
        assert!(direct.opacities.lock().unwrap().is_empty());

        // 6. Nested concurrent captures of the same window only restore when the last finishes.
        direct.opacities.lock().unwrap().clear();
        opacity.record_desired(99, 0.0);
        let g1 = opacity.begin_capture(99, Some(0.0));
        let g2 = opacity.begin_capture(99, Some(1.0));
        assert!(g1.revealed() && g2.revealed());
        drop(g1);
        assert_eq!(*direct.opacities.lock().unwrap(), vec![(99, 1.0)]);
        drop(g2);
        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(99, 1.0), (99, 0.0)]
        );
    }

    #[test]
    fn below_parking_tucks_into_the_corner_at_rest() {
        let out = CGRect::new(0.0, 0.0, 1440.0, 900.0);
        let below_ws = CGRect::new(100.0, 950.0, 400.0, 800.0);

        // While a switch animates, the window slides straight down at its own x...
        let (r, off) = placement_target_rect(below_ws, false, ctx(out, false, HideCorner::Below));
        assert!(off);
        assert_eq!(r.origin.x, 100.0);

        // ...and once nothing animates it goes to the corner, not a strip across the bottom.
        let mut c = ctx(out, false, HideCorner::Below);
        c.at_rest = true;
        let (r, off) = placement_target_rect(below_ws, false, c);
        assert!(off);
        assert_eq!(r.origin.x, 1440.0 - 1.0);
        assert_eq!(r.origin.y, 900.0 - 1.0);
    }

    #[test]
    fn placement_target_tucks_scrolled_columns_and_corners_hidden_workspaces() {
        let out = CGRect::new(0.0, 0.0, 1440.0, 900.0);
        let left_off = CGRect::new(-500.0, 40.0, 400.0, 800.0);
        let right_off = CGRect::new(1600.0, 40.0, 400.0, 800.0);
        let hidden_below = CGRect::new(100.0, 950.0, 400.0, 800.0);

        // active-workspace scrolled windows tuck on their side by `peek` px.
        let mut c = ctx(out, true, HideCorner::Below);
        c.peek = 2.0;
        let (r, off) = placement_target_rect(left_off, false, c);
        assert!(off);
        assert_eq!(r.origin.x, -400.0 + 2.0);
        assert_eq!(r.origin.y, 40.0);
        let (r, off) = placement_target_rect(right_off, false, c);
        assert!(off);
        assert_eq!(r.origin.x, 1440.0 - 2.0);
        assert_eq!(r.origin.y, 40.0);

        // explicit BottomLeft still parks in the bottom-left corner.
        let (r, off) =
            placement_target_rect(hidden_below, false, ctx(out, false, HideCorner::BottomLeft));
        assert!(off);
        assert_eq!(r.origin.x, -400.0 + 1.0);
        assert_eq!(r.origin.y, 900.0 - 1.0);

        // Visible window inside bounds stays untouched.
        let visible_win = CGRect::new(100.0, 50.0, 400.0, 800.0);
        let (r, off) = placement_target_rect(visible_win, true, ctx(out, true, HideCorner::Below));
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
                placement_target_rect(below_ws, false, ctx(out, false, HideCorner::Below));
            assert!(off);
            assert_eq!(r.origin.x, win_x);
            assert_eq!(r.origin.y, out.origin.y + out.size.height - 1.0);

            // Hidden tab in a tabbed column on the active workspace also parks below at its own X.
            let (r, off) =
                placement_target_rect(hidden_tab, false, ctx(out, true, HideCorner::Below));
            assert!(off);
            assert_eq!(r.origin.x, win_x);
            assert_eq!(r.origin.y, out.origin.y + out.size.height - 1.0);

            // Upward-sliding window clamps Y to the menu bar without moving X sideways.
            let sliding_up = CGRect::new(win_x, out.origin.y - 200.0, 800.0, 900.0);
            let (r, off) =
                placement_target_rect(sliding_up, true, ctx(out, false, HideCorner::Below));
            assert!(!off);
            assert_eq!(r.origin.x, win_x);
            assert_eq!(r.origin.y, out.origin.y + 38.0);
        }

        // Stacked monitor (another display sits directly below): falls back to BottomRight so the
        // parked window doesn't bleed into the lower display.
        let upper = CGRect::new(0.0, -1440.0, 2560.0, 1440.0);
        let mut stacked_ctx = ctx(upper, false, HideCorner::Below);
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

    #[test]
    fn side_by_side_displays_park_away_from_the_neighbor() {
        // A laptop with an external display to its right: windows must not hang off the right
        // edge, where they'd show on the external display.
        let laptop = CGRect::new(0.0, 0.0, 1512.0, 982.0);
        let mut c = ctx(laptop, true, HideCorner::BottomRight);
        c.has_display_right = true;

        // A column scrolled away to the right goes to the bottom-left corner, not the edge.
        let (r, off) = placement_target_rect(CGRect::new(1600.0, 40.0, 700.0, 900.0), false, c);
        assert!(off);
        assert_eq!(r.origin.x, -700.0 + 1.0);
        assert_eq!(r.origin.y, 982.0 - 1.0);

        // One scrolled away to the left still hugs the left edge (no display there).
        let (r, off) = placement_target_rect(CGRect::new(-800.0, 40.0, 700.0, 900.0), false, c);
        assert!(off);
        assert_eq!(r.origin.x, -700.0 + 1.0);
        assert_eq!(r.origin.y, 40.0);

        // Displays on both sides: the configured corner stays (nothing better).
        c.has_display_left = true;
        let (r, _) = placement_target_rect(CGRect::new(1600.0, 40.0, 700.0, 900.0), false, c);
        assert_eq!(r.origin.x, 1512.0 - 1.0);
    }

    fn dummy_req(
        wid: CGWindowID,
        priority: MovePriority,
        is_animating: bool,
        newly_visible: bool,
        seq: u64,
    ) -> MoveRequest {
        MoveRequest {
            wid,
            element: AxElement::system_wide(),
            target: CGRect::new(0.0, 0.0, 800.0, 600.0),
            visible_rect: None,
            opacity: 1.0,
            shadow: true,
            frame_changed: true,
            size_changed: false,
            off_screen_changed: false,
            priority,
            is_animating,
            off_screen: priority == MovePriority::Hidden,
            newly_visible,
            seq,
        }
    }

    #[test]
    fn worker_pops_focused_and_newly_visible_moves_before_hidden_outgoing_windows() {
        let mut pending = HashMap::new();
        pending.insert(1, dummy_req(1, MovePriority::Hidden, true, false, 1));
        pending.insert(2, dummy_req(2, MovePriority::Visible, true, false, 2));
        pending.insert(3, dummy_req(3, MovePriority::Visible, true, true, 3));
        pending.insert(4, dummy_req(4, MovePriority::FocusedVisible, true, true, 4));
        pending.insert(5, dummy_req(5, MovePriority::Visible, false, false, 5));

        let order: Vec<CGWindowID> = std::iter::from_fn(|| pop_next_move(&mut pending))
            .map(|r| r.wid)
            .collect();
        // 4 (FocusedVisible) -> 3 (Visible + newly_visible) -> 5 (Visible + settled) ->
        // 2 (Visible + animating) -> 1 (Hidden/outgoing).
        assert_eq!(order, vec![4, 3, 5, 2, 1]);
    }

    #[test]
    fn adaptive_cooldown_paces_only_slow_intermediate_frames() {
        let fast_anim = dummy_req(1, MovePriority::Visible, true, false, 1);
        assert_eq!(adaptive_cooldown(2.0, 3.0, &fast_anim), Duration::ZERO);

        // Slow app on an intermediate frame gets a bounded breathing window (12..=40ms).
        let slow_cd = adaptive_cooldown(24.0, 20.0, &fast_anim);
        assert!(slow_cd >= Duration::from_millis(12));
        assert!(slow_cd <= Duration::from_millis(40));

        // Very slow app is capped at 40ms.
        assert_eq!(
            adaptive_cooldown(120.0, 90.0, &fast_anim),
            Duration::from_millis(40)
        );

        // Settled final frame and newly-visible wake-up NEVER wait on cooldown.
        let settled = dummy_req(2, MovePriority::Visible, false, false, 2);
        assert_eq!(adaptive_cooldown(80.0, 80.0, &settled), Duration::ZERO);

        let waking = dummy_req(3, MovePriority::FocusedVisible, true, true, 3);
        assert_eq!(adaptive_cooldown(80.0, 80.0, &waking), Duration::ZERO);
    }

    #[test]
    fn workspace_switch_trace_completes_when_last_incoming_window_settles() {
        let t0 = Instant::now();
        let mut trace = WorkspaceSwitchTrace::new(t0, HashSet::from([10, 20])).unwrap();

        // Intermediate visible frame records first_visible_ms without finishing the switch.
        assert!(trace
            .on_window_placed(10, false, false, t0 + Duration::from_millis(10))
            .is_none());
        assert!(trace.first_visible_ms.is_some());

        // Settling the first window leaves one remaining.
        assert!(trace
            .on_window_placed(10, false, true, t0 + Duration::from_millis(200))
            .is_none());

        // Unrelated outgoing window does not affect completion.
        assert!(trace
            .on_window_placed(99, true, true, t0 + Duration::from_millis(210))
            .is_none());

        // Settling the last incoming window finishes the trace.
        let done = trace.on_window_placed(20, false, true, t0 + Duration::from_millis(240));
        let (count, total_ms, first_vis_ms) = done.expect("trace should complete");
        assert_eq!(count, 2);
        assert!(total_ms >= 239.0);
        assert!(first_vis_ms.unwrap() <= 15.0);
    }

    #[test]
    fn sync_external_frame_suppresses_echo_move_and_preserves_drag_detection() {
        let mut mover = WindowMover::default();
        let dragged = CGRect::new(240.0, 160.0, 500.0, 400.0);

        // Syncing an external drag updates `last_submitted` without spawning a worker or stamping
        // `last_applied`.
        mover.sync_external_frame(42, dragged);
        assert!(!mover.is_recent_self_move(42));
        assert!(!mover.is_self_move_echo(42, dragged));

        // Subsequent `set_frame` for the exact same rect is a no-op (no worker spawned).
        mover.set_frame(
            1234,
            42,
            AxElement::system_wide(),
            dragged,
            MoveOptions {
                priority: MovePriority::FocusedVisible,
                is_animating: false,
                off_screen: false,
                opacity: 1.0,
                shadow: true,
                visible_rect: None,
            },
        );
        assert!(mover.workers.is_empty());

        // Self-move echo detection matches only when the reported frame is close to what makiwm
        // applied; a user drag away from that frame is never suppressed.
        let applied = CGRect::new(100.0, 100.0, 500.0, 400.0);
        mover
            .last_applied
            .lock()
            .unwrap()
            .insert(42, (applied, Instant::now()));
        assert!(mover.is_self_move_echo(42, CGRect::new(100.2, 99.8, 500.0, 400.0)));
        assert!(!mover.is_self_move_echo(42, dragged));
    }

    #[test]
    fn direct_position_moves_run_synchronously_without_spawning_worker() {
        let direct = Arc::new(FakeDirect::new(true));
        let mut mover = WindowMover::with_direct_moves(direct.clone());
        // Seed window 77 as already sized to 800x600.
        mover.applied.lock().unwrap().size.insert(
            77,
            CGSize {
                width: 800.0,
                height: 600.0,
            },
        );
        // Park off-screen -> runs synchronously, zero worker thread spawned.
        mover.set_frame(
            555,
            77,
            AxElement::system_wide(),
            CGRect::new(1799.0, 1168.0, 800.0, 600.0),
            MoveOptions {
                priority: MovePriority::Hidden,
                is_animating: false,
                off_screen: true,
                opacity: 1.0,
                shadow: true,
                visible_rect: None,
            },
        );
        // Slide back on-screen at the same size -> runs synchronously, already visible & opaque
        // before `sync_focus_to_macos()` runs!
        mover.set_frame(
            555,
            77,
            AxElement::system_wide(),
            CGRect::new(16.0, 54.0, 800.0, 600.0),
            MoveOptions {
                priority: MovePriority::FocusedVisible,
                is_animating: true,
                off_screen: false,
                opacity: 0.9,
                shadow: false,
                visible_rect: None,
            },
        );
        assert!(mover.workers.is_empty());
        assert_eq!(
            *direct.moves.lock().unwrap(),
            vec![(77, 1799, 1168), (77, 16, 54)]
        );
        assert_eq!(
            *direct.opacities.lock().unwrap(),
            vec![(77, 0.0), (77, 0.9)]
        );
        assert_eq!(*direct.shadows.lock().unwrap(), vec![(77, false)]);
    }

    #[test]
    fn worker_runs_visible_moves_before_focus_actions_and_focus_before_hidden_moves() {
        let mut state = WorkerState::default();
        state
            .pending
            .insert(1, dummy_req(1, MovePriority::Hidden, false, false, 1));
        state
            .pending
            .insert(2, dummy_req(2, MovePriority::FocusedVisible, true, true, 2));
        state.actions.push_back(FocusAction::Focus {
            wid: 2,
            element: AxElement::system_wide(),
            raise: true,
        });

        // 1. Visible waking move runs FIRST so the window is on-screen & opaque before AXRaise.
        let first = pick_next_worker_job(&mut state, 0.0, 0.0, None).unwrap();
        assert!(matches!(first, Some(WorkerJob::Move(r)) if r.wid == 2));

        // 2. Focus action runs SECOND (before hidden outgoing moves).
        let second = pick_next_worker_job(&mut state, 0.0, 0.0, None).unwrap();
        assert!(matches!(
            second,
            Some(WorkerJob::Action(FocusAction::Focus { wid: 2, .. }))
        ));

        // 3. Hidden outgoing move runs LAST.
        let third = pick_next_worker_job(&mut state, 0.0, 0.0, None).unwrap();
        assert!(matches!(third, Some(WorkerJob::Move(r)) if r.wid == 1));
    }

    #[test]
    fn slide_window_animates_above_menu_bar_and_commits_backing_on_settle() {
        let direct = Arc::new(FakeDirect::with_slide());
        let mut mover = WindowMover::with_direct_moves(direct.clone());
        let vis = CGRect::new(0.0, 38.0, 1800.0, 1131.0);
        mover.applied.lock().unwrap().size.insert(
            99,
            CGSize {
                width: 1768.0,
                height: 1099.0,
            },
        );
        // Start parked off-screen at the corner.
        mover.set_frame(
            42,
            99,
            AxElement::system_wide(),
            CGRect::new(1799.0, 1168.0, 1768.0, 1099.0),
            MoveOptions {
                priority: MovePriority::Hidden,
                is_animating: false,
                off_screen: true,
                opacity: 1.0,
                shadow: true,
                visible_rect: Some(vis),
            },
        );
        // Mid-animation frame sliding down from above the menu bar (y = -400):
        // places backing bounds safely on-screen ONCE (at y=38), then slides visually to (16, -400).
        mover.set_frame(
            42,
            99,
            AxElement::system_wide(),
            CGRect::new(16.0, -400.0, 1768.0, 1099.0),
            MoveOptions {
                priority: MovePriority::FocusedVisible,
                is_animating: true,
                off_screen: false,
                opacity: 1.0,
                shadow: true,
                visible_rect: Some(vis),
            },
        );
        // Next animation frame at (16, 54): pure slide, zero backing move.
        mover.set_frame(
            42,
            99,
            AxElement::system_wide(),
            CGRect::new(16.0, 54.0, 1768.0, 1099.0),
            MoveOptions {
                priority: MovePriority::FocusedVisible,
                is_animating: true,
                off_screen: false,
                opacity: 1.0,
                shadow: true,
                visible_rect: Some(vis),
            },
        );
        // Settled frame at the exact same (16, 54): MUST commit backing bounds via move_window
        // and clear `transformed` even though `rect` didn't change!
        mover.set_frame(
            42,
            99,
            AxElement::system_wide(),
            CGRect::new(16.0, 54.0, 1768.0, 1099.0),
            MoveOptions {
                priority: MovePriority::FocusedVisible,
                is_animating: false,
                off_screen: false,
                opacity: 1.0,
                shadow: true,
                visible_rect: Some(vis),
            },
        );

        assert!(mover.workers.is_empty());
        assert!(!mover.is_transformed(99));
        assert_eq!(
            *direct.moves.lock().unwrap(),
            vec![(99, 1799, 1168), (99, 16, 38), (99, 16, 54)]
        );
        assert_eq!(
            *direct.slides.lock().unwrap(),
            vec![(99, 16, -400), (99, 16, 54)]
        );
    }
}
