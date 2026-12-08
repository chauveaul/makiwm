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

use std::collections::{HashMap, HashSet, VecDeque};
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
    /// True when no layout animation is running. Without the scripting addition macOS keeps a
    /// ~30 pt strip of a window on screen when it's pushed under the bottom edge, so `Below`
    /// parking is only used while windows slide; at rest they tuck into the bottom-right corner
    /// where at most a sliver shows.
    pub at_rest: bool,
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
            HideCorner::Below if ctx.has_display_below || ctx.at_rest => HideCorner::BottomRight,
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

struct AppWorker {
    state: Arc<(Mutex<WorkerState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl AppWorker {
    fn spawn(
        pid: pid_t,
        sa: Arc<ScriptingAddition>,
        last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
        switch_trace: Arc<Mutex<Option<WorkspaceSwitchTrace>>>,
    ) -> Self {
        let state = Arc::new((Mutex::new(WorkerState::default()), Condvar::new()));
        let state_bg = Arc::clone(&state);

        let handle = thread::Builder::new()
            .name(format!("makiwm-mover-{pid}"))
            .spawn(move || {
                worker_loop(pid, state_bg, sa, last_applied, switch_trace);
            })
            .ok();

        Self { state, handle }
    }

    fn enqueue(&self, mut req: MoveRequest) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock().unwrap();
        guard.next_seq = guard.next_seq.wrapping_add(1);
        req.seq = guard.next_seq;
        // Preserve `newly_visible` and `size_changed` if a previous unapplied request for the same
        // window had them set, so coalescing never drops a resize or a first-visible wake-up.
        if let Some(prev) = guard.pending.get(&req.wid) {
            req.newly_visible |= prev.newly_visible && !req.off_screen;
            req.size_changed |= prev.size_changed;
            req.frame_changed |= prev.frame_changed;
            req.shadow_changed |= prev.shadow_changed;
        }
        guard.pending.insert(req.wid, req);
        cvar.notify_one();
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
}

/// Manages per-PID mover threads and tracks recently applied rects to ignore echo notifications.
pub struct WindowMover {
    sa: Arc<ScriptingAddition>,
    workers: HashMap<pid_t, AppWorker>,
    last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
    switch_trace: Arc<Mutex<Option<WorkspaceSwitchTrace>>>,
    /// Last submitted target frame, opacity, shadow, animation, and off-screen state per window so
    /// we don't re-send identical updates on every tick and can detect off-screen → visible wakes.
    last_submitted: HashMap<CGWindowID, SubmittedState>,
}

impl WindowMover {
    pub fn new(sa: Arc<ScriptingAddition>) -> Self {
        Self {
            sa,
            workers: HashMap::new(),
            last_applied: Arc::new(Mutex::new(HashMap::new())),
            switch_trace: Arc::new(Mutex::new(None)),
            last_submitted: HashMap::new(),
        }
    }

    fn worker_for(&mut self, pid: pid_t) -> &AppWorker {
        self.workers.entry(pid).or_insert_with(|| {
            AppWorker::spawn(
                pid,
                Arc::clone(&self.sa),
                Arc::clone(&self.last_applied),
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

    /// Submits a target frame, opacity, and shadow flag for `(pid, wid)`. No-op if all match the
    /// last submitted values (except promoting a pending animated move to settled when animations
    /// finish).
    #[allow(clippy::too_many_arguments)]
    pub fn set_frame(
        &mut self,
        pid: pid_t,
        wid: CGWindowID,
        element: AxElement,
        target: CGRect,
        opacity: f32,
        shadow: bool,
        options: MoveOptions,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        let (frame_changed, size_changed, shadow_changed, newly_visible) =
            match self.last_submitted.get_mut(&wid) {
                Some(prev) => {
                    let frame_changed = !rects_close(prev.rect, target);
                    let opacity_changed = (prev.opacity - opacity).abs() > 0.001;
                    let shadow_changed = prev.shadow != shadow;
                    let newly_visible = prev.off_screen && !options.off_screen;
                    if !frame_changed && !opacity_changed && !shadow_changed {
                        let settled_now = prev.is_animating && !options.is_animating;
                        prev.is_animating = options.is_animating;
                        prev.off_screen = options.off_screen;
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
                    let size_changed = (prev.rect.size.width - target.size.width).abs() > 0.5
                        || (prev.rect.size.height - target.size.height).abs() > 0.5;
                    (frame_changed, size_changed, shadow_changed, newly_visible)
                }
                None => (true, true, !shadow, !options.off_screen),
            };
        self.last_submitted.insert(
            wid,
            SubmittedState {
                rect: target,
                opacity,
                shadow,
                is_animating: options.is_animating,
                off_screen: options.off_screen,
            },
        );

        self.worker_for(pid).enqueue(MoveRequest {
            wid,
            element,
            target,
            frame_changed,
            size_changed,
            opacity,
            shadow,
            shadow_changed,
            priority: options.priority,
            is_animating: options.is_animating,
            off_screen: options.off_screen,
            newly_visible,
            seq: 0,
        });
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
        } else {
            self.last_submitted.insert(
                wid,
                SubmittedState {
                    rect,
                    opacity: 1.0,
                    shadow: true,
                    is_animating: false,
                    off_screen: false,
                },
            );
        }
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

fn worker_loop(
    pid: pid_t,
    state: Arc<(Mutex<WorkerState>, Condvar)>,
    sa: Arc<ScriptingAddition>,
    last_applied: Arc<Mutex<HashMap<CGWindowID, (CGRect, Instant)>>>,
    switch_trace: Arc<Mutex<Option<WorkspaceSwitchTrace>>>,
) {
    let app_el = AxElement::application(pid);
    let (lock, cvar) = &*state;
    let mut ema_ax_ms: f64 = 0.0;
    let mut last_ax_ms: f64 = 0.0;
    let mut last_ax_at: Option<Instant> = None;

    loop {
        let job = {
            let mut guard = lock.lock().unwrap();
            loop {
                if guard.shutdown {
                    return;
                }
                if let Some(action) = guard.actions.pop_front() {
                    break WorkerJob::Action(action);
                }
                if let Some(wid) = peek_next_move_wid(&guard.pending) {
                    let cooldown = adaptive_cooldown(last_ax_ms, ema_ax_ms, &guard.pending[&wid]);
                    if !cooldown.is_zero() {
                        if let Some(prev_at) = last_ax_at {
                            if let Some(remaining) = cooldown.checked_sub(prev_at.elapsed()) {
                                let (g, _) = cvar.wait_timeout(guard, remaining).unwrap();
                                guard = g;
                                continue;
                            }
                        }
                    }
                    let req = pop_next_move(&mut guard.pending).unwrap();
                    break WorkerJob::Move(req);
                }
                guard = cvar.wait(guard).unwrap();
            }
        };

        match job {
            WorkerJob::Action(action) => apply_focus_action(pid, action),
            WorkerJob::Move(req) => {
                let outcome = apply_move(pid, &app_el, &sa, &req, ema_ax_ms);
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

fn apply_focus_action(pid: pid_t, action: FocusAction) {
    let t0 = Instant::now();
    match action {
        FocusAction::Focus {
            wid,
            element,
            raise,
        } => {
            let _ = element.set_bool("AXMain", true);
            if raise {
                element.perform("AXRaise");
            }
            tracing::debug!(
                "ax focus pid={pid} wid={wid} raise={raise} total={:.2}ms",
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
    sa: &ScriptingAddition,
    req: &MoveRequest,
    ema_ax_ms: f64,
) -> MoveOutcome {
    let t0 = Instant::now();
    let target = req.target;

    // Opacity / shadow-only update (e.g. toggle-window-rule-opacity or focus-rule change).
    if !req.frame_changed {
        if sa.is_active() {
            let _ = sa.set_opacity(req.wid, req.opacity, 0.0);
            if req.shadow_changed {
                let _ = sa.set_shadow(req.wid, req.shadow);
            }
        }
        return MoveOutcome {
            used_ax: false,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        };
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
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        tracing::debug!(
            "sa move pid={pid} wid={} total={elapsed_ms:.2}ms anim={}",
            req.wid,
            req.is_animating
        );
        return MoveOutcome {
            used_ax: false,
            elapsed_ms,
        };
    }

    // Electron / Chromium / Firefox animate AX resizes slowly when AXEnhancedUserInterface is on.
    // Only read/toggle it for resizes; skipping it on position-only moves removes 1–3 synchronous
    // AX round trips per window per animation frame.
    let (had_enhanced_ui, eui_disable_ms) = if req.size_changed {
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
    let size = CGSize {
        width: target.size.width.round().max(1.0),
        height: target.size.height.round().max(1.0),
    };

    let mut size_ms = 0.0;
    if req.size_changed {
        let t_sz = Instant::now();
        req.element.set_size(size);
        size_ms += t_sz.elapsed().as_secs_f64() * 1000.0;
    }

    let t_pos = Instant::now();
    let moved_via_sa = sa.is_active() && sa.move_window(req.wid, pos.x as i32, pos.y as i32);
    if moved_via_sa {
        let _ = sa.set_opacity(req.wid, req.opacity, 0.0);
        if req.shadow_changed {
            let _ = sa.set_shadow(req.wid, req.shadow);
        }
    } else {
        req.element.set_position(pos);
    }
    let pos_ms = t_pos.elapsed().as_secs_f64() * 1000.0;

    if req.size_changed {
        // Second set_size pass handles macOS clamping size to the previous display before move.
        let t_sz2 = Instant::now();
        req.element.set_size(size);
        size_ms += t_sz2.elapsed().as_secs_f64() * 1000.0;
    }

    let mut eui_ms = eui_disable_ms;
    if had_enhanced_ui {
        let t_eui = Instant::now();
        app_el.set_bool("AXEnhancedUserInterface", true);
        eui_ms += t_eui.elapsed().as_secs_f64() * 1000.0;
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    tracing::debug!(
        "ax move pid={pid} wid={} prio={:?} anim={} size_changed={} total={elapsed_ms:.2}ms \
         pos={pos_ms:.2}ms size={size_ms:.2}ms eui={eui_ms:.2}ms ema={ema_ax_ms:.2}ms",
        req.wid,
        req.priority,
        req.is_animating,
        req.size_changed
    );

    MoveOutcome {
        used_ax: !moved_via_sa || req.size_changed,
        elapsed_ms,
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
            at_rest: false,
        }
    }

    #[test]
    fn below_parking_tucks_into_the_corner_at_rest_without_sa() {
        let out = CGRect::new(0.0, 0.0, 1440.0, 900.0);
        let below_ws = CGRect::new(100.0, 950.0, 400.0, 800.0);

        // While a switch animates, the window slides straight down at its own x...
        let (r, off) =
            placement_target_rect(below_ws, false, ctx(out, false, false, HideCorner::Below));
        assert!(off);
        assert_eq!(r.origin.x, 100.0);

        // ...and once nothing animates it goes to the corner, not a strip across the bottom.
        let mut c = ctx(out, false, false, HideCorner::Below);
        c.at_rest = true;
        let (r, off) = placement_target_rect(below_ws, false, c);
        assert!(off);
        assert_eq!(r.origin.x, 1440.0 - 1.0);
        assert_eq!(r.origin.y, 900.0 - 1.0);

        // With the scripting addition windows park fully off screen, so nothing changes at rest.
        let mut c = ctx(out, false, true, HideCorner::Below);
        c.at_rest = true;
        let (r, _) = placement_target_rect(below_ws, false, c);
        assert_eq!(r.origin.x, 100.0);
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
            frame_changed: true,
            size_changed: false,
            opacity: 1.0,
            shadow: true,
            shadow_changed: false,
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
        let sa = Arc::new(ScriptingAddition::new(false));
        let mut mover = WindowMover::new(sa);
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
            1.0,
            true,
            MoveOptions {
                priority: MovePriority::FocusedVisible,
                is_animating: false,
                off_screen: false,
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
}
