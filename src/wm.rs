//! The window manager's platform-free core: the niri layout, outputs, focus history, the
//! recent-windows switcher and the hotkey overlay's open state, and every action that works on
//! them alone.
//!
//! `DaemonState` wraps a `Wm<MacWindow>` and adds macOS: Accessibility, moving windows, overlays,
//! IPC. Keeping this part free of macOS lets tests drive real actions through the real layout
//! engine with stand-in windows and outputs.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use makiwm_layout::geometry::{Logical, Point, Rectangle, Size};
use makiwm_layout::{
    ActivateWindow, AddWindowTarget, Clock, Layout, LayoutElement, Output, ResizeEdge,
    ResolvedWindowRules, ScrollDirection, WindowPlacement, WorkspaceId,
};
use niri_config::binds::Action;
use niri_config::output::WorkspaceRow;
use niri_config::window_rule::Match;
use niri_config::{Config, MruDirection, MruFilter, MruScope, PresetSize, WorkspaceReference};

use crate::mru::{sort_by_recency, AwayReason, FocusHistory, Switcher, SwitcherEntry};
use crate::platform::gestures::GestureEvent;
use crate::session::LayoutSpot;

/// Inputs to `compute_window_rules`, free of macOS types so rules can be unit-tested.
#[derive(Debug, Clone, Copy)]
pub struct WindowRuleInput<'a> {
    pub app_id: &'a str,
    pub title: &'a str,
    pub is_active: bool,
    pub is_active_in_column: bool,
    pub is_floating: bool,
    pub is_urgent: bool,
    pub is_at_startup: bool,
}

/// Evaluates `config.window_rules` against `input`.
pub fn compute_window_rules(config: &Config, input: WindowRuleInput<'_>) -> ResolvedWindowRules {
    ResolvedWindowRules::compute(&config.window_rules, input.is_at_startup, |m: &Match| {
        if let Some(ref re) = m.app_id {
            if !re.0.is_match(input.app_id) {
                return false;
            }
        }
        if let Some(ref re) = m.title {
            if !re.0.is_match(input.title) {
                return false;
            }
        }
        if let Some(v) = m.is_active {
            if v != input.is_active {
                return false;
            }
        }
        if let Some(v) = m.is_focused {
            if v != input.is_active {
                return false;
            }
        }
        if let Some(v) = m.is_active_in_column {
            if v != input.is_active_in_column {
                return false;
            }
        }
        if let Some(v) = m.is_floating {
            if v != input.is_floating {
                return false;
            }
        }
        if let Some(v) = m.is_urgent {
            if v != input.is_urgent {
                return false;
            }
        }
        true
    })
}

/// What the core needs to know about a window beyond its layout.
pub trait WindowInfo {
    fn app_id(&self) -> Option<&str>;
    fn title(&self) -> &str;
    fn pid(&self) -> Option<i32> {
        None
    }
    fn is_floating(&self) -> bool {
        false
    }
    fn set_urgent(&mut self, _urgent: bool) {}
    fn set_initial_size(&mut self, _size: Size<i32, Logical>) {}
    fn set_current_size(&mut self, _size: Size<i32, Logical>) -> bool {
        false
    }
}

/// Active Mod+Drag interactive move or resize state.
#[derive(Debug, Clone, Copy)]
pub enum ActiveDrag {
    Move {
        window_id: u64,
        start_x: f64,
        start_y: f64,
    },
    Resize {
        window_id: u64,
        start_x: f64,
        start_y: f64,
    },
}

/// A window out of the layout that the switcher still offers: see [`Wm::set_away`].
#[derive(Debug, Clone)]
pub struct AwayWindow {
    pub reason: AwayReason,
    pub pid: i32,
    pub app_id: Option<String>,
    pub title: String,
    pub size: Size<i32, Logical>,
    /// Where it sat in the layout, to put it back there when it returns.
    pub spot: Option<LayoutSpot>,
}

/// Snapshot of a window's identity and placement used by [`FocusSyncTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusTarget {
    pub window_id: u64,
    pub pid: i32,
    pub workspace_id: Option<u64>,
    pub output_name: Option<String>,
}

/// How the daemon should react to a macOS `AppActivated` / `FocusedWindowChanged` notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalFocusAction {
    /// macOS confirmed the window makiwm asked for; clear pending request without touching layout.
    Confirmed,
    /// Stale or repeated echo; drop without changing layout or re-focusing.
    Ignore,
    /// Echo from another window of the same app or another workspace while makiwm's focus change
    /// is settling; keep the layout untouched and re-assert this window once.
    Reassert(u64),
    /// Genuine external focus change (Cmd-Tab, Dock click, notification, click on another window).
    Follow,
}

#[derive(Debug, Clone)]
struct PendingFocus {
    target: FocusTarget,
    prev_window_id: Option<u64>,
    requested_at: Instant,
    /// Until when the request stays authoritative; see [`FocusSyncTracker::timeout_for`].
    deadline: Instant,
    reasserted: bool,
}

#[derive(Debug, Clone)]
struct RecentFocus {
    target: FocusTarget,
    requested_at: Instant,
    deadline: Instant,
    reasserted: bool,
}

#[derive(Debug, Clone, Copy)]
struct EmptyGuard {
    prev_window_id: u64,
    set_at: Instant,
    deadline: Instant,
}

/// Tracks makiwm's own macOS focus requests so late or wrong-window echoes from multi-window and
/// slow (Electron) apps never yank the layout to another column or workspace.
///
/// The guards aren't fixed (MAKI-60): a Space change in flight extends them, since macOS only
/// confirms focus once its slide is over; each app's guard grows to fit how long it took to
/// confirm before; and a focus change that follows a click or Command shortcut the user made
/// is always followed, never overridden.
#[derive(Debug, Default)]
pub struct FocusSyncTracker {
    pending: Option<PendingFocus>,
    recent: Option<RecentFocus>,
    /// Set when makiwm switches to an empty workspace so focus echoes from the previously focused
    /// window (which remains macOS's frontmost window while parked off-screen) don't yank the
    /// layout straight back to the previous workspace.
    empty_guard: Option<EmptyGuard>,
    /// The last request that ran out unconfirmed, to recognize its late confirmation.
    expired: Option<PendingFocus>,
    /// How long each app (by pid) took to confirm the last request makiwm made to it.
    confirm_latency: HashMap<i32, Duration>,
    /// When the user last clicked or pressed a Command shortcut that macOS got.
    user_input_at: Option<Instant>,
}

impl FocusSyncTracker {
    /// How long a makiwm focus request stays authoritative while waiting for macOS confirmation,
    /// for an app that confirms quickly.
    pub const PENDING_TIMEOUT: Duration = Duration::from_millis(750);
    /// Guard window after a makiwm focus switch during which a same-app bounce to another
    /// workspace or monitor is treated as an echo rather than a user action.
    pub const ECHO_GUARD: Duration = Duration::from_millis(750);
    /// The longest a slow app's guard grows to.
    pub const MAX_TIMEOUT: Duration = Duration::from_millis(2500);
    /// After a Space change, how long the guards last at least: the slide takes about half a
    /// second, then the app confirms.
    pub const SPACE_CHANGE_GRACE: Duration = Duration::from_millis(1000);
    /// How late a confirmation of an expired request is still recognized as one.
    const LATE_CONFIRMATION: Duration = Duration::from_secs(4);

    /// How long to wait for `pid` to confirm a request: the base timeout, or half again as long
    /// as it took last time, up to [`Self::MAX_TIMEOUT`].
    pub fn timeout_for(&self, pid: i32) -> Duration {
        self.confirm_latency
            .get(&pid)
            .map_or(Self::PENDING_TIMEOUT, |&took| {
                (took * 3 / 2).clamp(Self::PENDING_TIMEOUT, Self::MAX_TIMEOUT)
            })
    }

    /// Records that makiwm just asked macOS to focus `target` (replacing `prev_window_id`).
    pub fn record_request(
        &mut self,
        now: Instant,
        target: FocusTarget,
        prev_window_id: Option<u64>,
    ) {
        let timeout = self.timeout_for(target.pid);
        self.empty_guard = None;
        self.expired = None;
        self.pending = Some(PendingFocus {
            target: target.clone(),
            prev_window_id,
            requested_at: now,
            deadline: now + timeout,
            reasserted: false,
        });
        self.recent = Some(RecentFocus {
            target,
            requested_at: now,
            deadline: now + timeout.max(Self::ECHO_GUARD),
            reasserted: false,
        });
    }

    /// Records that makiwm switched to an empty workspace (no target window), leaving
    /// `prev_window_id` focused in macOS. Ignore echoes from `prev_window_id` briefly so they
    /// don't snap the layout back to the previous workspace mid-switch.
    pub fn record_empty_focus(&mut self, now: Instant, prev_window_id: Option<u64>) {
        self.pending = None;
        self.expired = None;
        self.recent = None;
        self.empty_guard = prev_window_id.map(|id| EmptyGuard {
            prev_window_id: id,
            set_at: now,
            deadline: now + Self::PENDING_TIMEOUT,
        });
    }

    /// The active Space changed (a slide between desktops or into a full-screen app). macOS
    /// confirms focus only after it, so guards still running last at least
    /// [`Self::SPACE_CHANGE_GRACE`] from now.
    pub fn note_space_change(&mut self, now: Instant) {
        let until = now + Self::SPACE_CHANGE_GRACE;
        if let Some(p) = self.pending.as_mut().filter(|p| now < p.deadline) {
            p.deadline = p.deadline.max(until);
        }
        if let Some(r) = self.recent.as_mut().filter(|r| now < r.deadline) {
            r.deadline = r.deadline.max(until);
        }
        if let Some(g) = self.empty_guard.as_mut().filter(|g| now < g.deadline) {
            g.deadline = g.deadline.max(until);
        }
    }

    /// The user clicked or pressed a Command shortcut that went to macOS: a focus change after
    /// it is theirs, not an echo of makiwm's request.
    pub fn note_user_input(&mut self, now: Instant) {
        self.user_input_at = Some(now);
    }

    fn user_acted_since(&self, since: Instant) -> bool {
        self.user_input_at.is_some_and(|at| at >= since)
    }

    /// Returns the PID of an in-flight makiwm focus request if it's still authoritative.
    pub fn pending_pid(&self, now: Instant) -> Option<i32> {
        self.pending
            .as_ref()
            .filter(|p| now < p.deadline)
            .map(|p| p.target.pid)
    }

    /// Evaluates an incoming macOS focus notification against makiwm's authoritative focus state.
    pub fn on_external_focus(
        &mut self,
        now: Instant,
        incoming: &FocusTarget,
    ) -> ExternalFocusAction {
        if let Some(guard) = self.empty_guard {
            if now < guard.deadline {
                if incoming.window_id == guard.prev_window_id
                    && !self.user_acted_since(guard.set_at)
                {
                    return ExternalFocusAction::Ignore;
                }
            } else {
                self.empty_guard = None;
            }
        }
        if self.pending.as_ref().is_some_and(|p| now >= p.deadline) {
            self.expired = self.pending.take();
        }

        if let Some(ref mut pending) = self.pending {
            if incoming.window_id == pending.target.window_id {
                let took = now.saturating_duration_since(pending.requested_at);
                self.confirm_latency.insert(pending.target.pid, took);
                self.pending = None;
                return ExternalFocusAction::Confirmed;
            }
            if self
                .user_input_at
                .is_some_and(|at| at >= pending.requested_at)
            {
                // The user clicked or Cmd+Tabbed elsewhere while the request was in flight.
                self.pending = None;
                self.recent = None;
                return ExternalFocusAction::Follow;
            }
            if pending.prev_window_id == Some(incoming.window_id) {
                return ExternalFocusAction::Ignore;
            }
            let same_app = incoming.pid == pending.target.pid;
            let crosses_workspace_or_output = incoming.workspace_id != pending.target.workspace_id
                || incoming.output_name != pending.target.output_name;
            if same_app || crosses_workspace_or_output {
                if !pending.reasserted {
                    pending.reasserted = true;
                    return ExternalFocusAction::Reassert(pending.target.window_id);
                }
                return ExternalFocusAction::Ignore;
            }
            // Different app on the same workspace & monitor (e.g. clicking a sibling column).
            self.pending = None;
            return ExternalFocusAction::Follow;
        }

        // Only the very next notification can be the late confirmation: once another window
        // got focus, the layout may have followed it.
        if let Some(expired) = self.expired.take() {
            let took = now.saturating_duration_since(expired.requested_at);
            if incoming.window_id == expired.target.window_id && took < Self::LATE_CONFIRMATION {
                // A slow app confirming late: remember, so its next request waits long enough.
                // The layout already has this window focused.
                tracing::debug!(
                    "pid {} confirmed focus after {} ms",
                    expired.target.pid,
                    took.as_millis()
                );
                self.confirm_latency.insert(expired.target.pid, took);
                return ExternalFocusAction::Confirmed;
            }
        }

        let user_acted = self
            .recent
            .as_ref()
            .is_some_and(|r| self.user_acted_since(r.requested_at));
        if let Some(ref mut recent) = self.recent {
            if now < recent.deadline && !user_acted {
                let same_app = incoming.pid == recent.target.pid;
                let crosses_workspace_or_output = incoming.workspace_id
                    != recent.target.workspace_id
                    || incoming.output_name != recent.target.output_name;
                if same_app
                    && incoming.window_id != recent.target.window_id
                    && crosses_workspace_or_output
                {
                    if !recent.reasserted {
                        recent.reasserted = true;
                        return ExternalFocusAction::Reassert(recent.target.window_id);
                    }
                    return ExternalFocusAction::Ignore;
                }
            } else {
                self.recent = None;
            }
        }

        ExternalFocusAction::Follow
    }
}

/// Whether `action` moves focus to a window or workspace of the layout. Run while a native
/// full-screen app has focus, such an action takes the user back to the tiled desktop (MAKI-71),
/// even when the layout's own focus doesn't change (it already sits on the window to go back to).
pub fn leaves_native_fullscreen(action: &Action) -> bool {
    matches!(
        action,
        Action::FocusWindow(_)
            | Action::FocusWindowInColumn(_)
            | Action::FocusWindowPrevious(..)
            | Action::FocusColumnLeft
            | Action::FocusColumnLeftUnderMouse
            | Action::FocusColumnRight
            | Action::FocusColumnRightUnderMouse
            | Action::FocusColumnFirst
            | Action::FocusColumnLast
            | Action::FocusColumnRightOrFirst
            | Action::FocusColumnLeftOrLast
            | Action::FocusColumn(_)
            | Action::FocusWindowOrMonitorUp
            | Action::FocusWindowOrMonitorDown
            | Action::FocusColumnOrMonitorLeft
            | Action::FocusColumnOrMonitorRight
            | Action::FocusWindowDown
            | Action::FocusWindowUp
            | Action::FocusWindowDownOrColumnLeft
            | Action::FocusWindowDownOrColumnRight
            | Action::FocusWindowUpOrColumnLeft
            | Action::FocusWindowUpOrColumnRight
            | Action::FocusWindowOrWorkspaceDown
            | Action::FocusWindowOrWorkspaceUp
            | Action::FocusWindowTop
            | Action::FocusWindowBottom
            | Action::FocusWindowDownOrTop
            | Action::FocusWindowUpOrBottom
            | Action::FocusWorkspaceDown
            | Action::FocusWorkspaceDownUnderMouse
            | Action::FocusWorkspaceUp
            | Action::FocusWorkspaceUpUnderMouse
            | Action::FocusWorkspace(_)
            | Action::FocusWorkspacePrevious
            | Action::FocusMonitorLeft
            | Action::FocusMonitorRight
            | Action::FocusMonitorDown
            | Action::FocusMonitorUp
            | Action::FocusMonitorPrevious
            | Action::FocusMonitorNext
            | Action::FocusMonitor(_)
            | Action::FocusFloating
            | Action::FocusTiling
            | Action::MruConfirm
    )
}

/// Whether `focus-follows-mouse` may focus a window whose activation scrolls the view by
/// `scroll_amount` (a fraction of the view width), given `max-scroll-amount`. As in niri.
pub fn focus_follows_mouse_allows(
    ffm: &niri_config::input::FocusFollowsMouse,
    scroll_amount: f64,
) -> bool {
    ffm.max_scroll_amount
        .is_none_or(|max| scroll_amount <= max.0)
}

/// Where `warp-mouse-to-focus` moves the pointer for a newly focused window at `rect`, or
/// `None` to leave it. As in niri: by default only the axes on which the pointer is outside
/// the window are centered; `center-xy` centers both when the pointer is outside;
/// `center-xy-always` always centers.
pub fn warp_target(
    mode: Option<niri_config::input::WarpMouseToFocusMode>,
    rect: Rectangle<f64, Logical>,
    pointer: (f64, f64),
) -> Option<(f64, f64)> {
    use niri_config::input::WarpMouseToFocusMode as Mode;
    let center = (
        rect.loc.x + rect.size.w / 2.0,
        rect.loc.y + rect.size.h / 2.0,
    );
    let (px, py) = pointer;
    let outside_x = px < rect.loc.x || px >= rect.loc.x + rect.size.w;
    let outside_y = py < rect.loc.y || py >= rect.loc.y + rect.size.h;
    match mode {
        Some(Mode::CenterXyAlways) => Some(center),
        Some(Mode::CenterXy) => (outside_x || outside_y).then_some(center),
        None => (outside_x || outside_y).then_some((
            if outside_x { center.0 } else { px },
            if outside_y { center.1 } else { py },
        )),
    }
}

/// Finds the topmost visible window placement containing `(x, y)`.
pub fn hit_placement(
    placements: &[WindowPlacement<u64>],
    x: f64,
    y: f64,
) -> Option<&WindowPlacement<u64>> {
    placements.iter().rev().find(|p| {
        p.visible
            && x >= p.rect.loc.x
            && x <= p.rect.loc.x + p.rect.size.w
            && y >= p.rect.loc.y
            && y <= p.rect.loc.y + p.rect.size.h
    })
}

/// Picks which horizontal and vertical edges of `rect` a pointer at `(x, y)` should resize.
pub fn resize_edges_for_point(rect: Rectangle<f64, Logical>, x: f64, y: f64) -> ResizeEdge {
    let mut edges = ResizeEdge::empty();
    edges |= if x < rect.loc.x + rect.size.w * 0.5 {
        ResizeEdge::LEFT
    } else {
        ResizeEdge::RIGHT
    };
    edges |= if y < rect.loc.y + rect.size.h * 0.5 {
        ResizeEdge::TOP
    } else {
        ResizeEdge::BOTTOM
    };
    edges
}

pub struct Wm<W: LayoutElement<Id = u64>> {
    pub layout: Layout<W>,
    /// Connected outputs by name.
    pub outputs: HashMap<String, Output>,
    pub focus_history: FocusHistory,
    /// Windows marked urgent (via IPC actions); focusing a window clears its urgency.
    pub urgent: HashSet<u64>,
    last_focused_for_urgency: Option<u64>,
    /// The recent-windows switcher, while it is open.
    pub switcher: Option<Switcher>,
    /// Scope the switcher had when it last closed; it reopens with it when
    /// `macos { switcher-keep-scope }` is on.
    last_switcher_scope: MruScope,
    /// macOS focus is on a window makiwm doesn't manage (native fullscreen, another desktop,
    /// an app with no windows): the layout's focused window is then only the one focused last.
    focus_outside_layout: bool,
    /// A window was picked while focus was outside the layout, so the platform must focus it
    /// even if it's already the layout's focused window.
    refocus_requested: bool,
    /// While focus is outside the layout: the window macOS focused, if makiwm knows it.
    outside_window: Option<u64>,
    /// Windows out of the layout that the switcher still offers (MAKI-57).
    pub away: HashMap<u64, AwayWindow>,
    /// A window picked in the switcher that's away: the platform brings it back.
    restore_requested: Option<u64>,
    pub hotkey_overlay_open: bool,
    pub active_drag: Option<ActiveDrag>,
    /// Outputs with `own-workspace`, by name: whether their row sits above or below the other
    /// outputs' workspaces, and their place among the `output` sections (rows on the same
    /// side are stacked in config order).
    own_workspace_rows: HashMap<String, (WorkspaceRow, usize)>,
    /// The output without `own-workspace` focused last: the workspace stack the own-workspace
    /// rows are stepped to from and back to.
    last_stack_output: Option<String>,
}

/// One row in the up/down order of workspaces across outputs (see `own-workspace`).
#[derive(Debug, Clone, PartialEq)]
enum WorkspaceRowSlot {
    /// An output with `own-workspace`: one row.
    Own(Output),
    /// The workspace stack of an ordinary output: as many rows as it has workspaces.
    Stack(Output),
}

/// The workspace up/down actions that step across `own-workspace` rows.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RowNav {
    Focus,
    FocusWindowOr,
    MoveColumn(bool),
    MoveWindow(bool),
}

impl<W: LayoutElement<Id = u64> + WindowInfo> Wm<W> {
    /// Applies the config to the layout. Without direct window moves (`direct_moves`, never
    /// available today), makiwm moves every window through Accessibility on each animation
    /// frame, which slower apps (Electron) can't keep up with, and windows can't slide above the
    /// menu bar. So unless `macos { workspace-switch }` asks for the slide, workspace switches
    /// are made instant by turning their animation off.
    pub fn apply_config(&mut self, config: &Config, direct_moves: bool) {
        let animated = config.macos.workspace_switch.animated(direct_moves);
        self.layout.update_config_with(config, |options| {
            if !animated {
                options.animations.workspace_switch.0.off = true;
            }
        });
    }

    pub fn new(clock: Clock, config: &Config) -> Self {
        Self {
            layout: Layout::new(clock, config),
            outputs: HashMap::new(),
            focus_history: FocusHistory::default(),
            urgent: HashSet::new(),
            last_focused_for_urgency: None,
            switcher: None,
            last_switcher_scope: MruScope::All,
            focus_outside_layout: false,
            refocus_requested: false,
            outside_window: None,
            away: HashMap::new(),
            restore_requested: None,
            hotkey_overlay_open: !config.hotkey_overlay.skip_at_startup,
            active_drag: None,
            own_workspace_rows: HashMap::new(),
            last_stack_output: None,
        }
    }

    /// Sets which outputs have `own-workspace` (by output name), and where their row sits and
    /// in what config order. Outputs not listed are ordinary workspace stacks.
    pub fn set_own_workspace_rows(&mut self, rows: HashMap<String, (WorkspaceRow, usize)>) {
        self.own_workspace_rows = rows;
    }

    /// Whether `output` keeps a single workspace of its own (`own-workspace`).
    pub fn has_own_workspace(&self, output: &str) -> bool {
        self.own_workspace_rows.contains_key(output)
    }

    /// Adds a new output to the layout.
    pub fn add_output(
        &mut self,
        output: Output,
        layout_override: Option<niri_config::layout::LayoutPart>,
    ) {
        self.layout.add_output(output.clone(), layout_override);
        self.outputs.insert(output.name(), output);
    }

    pub fn remove_output(&mut self, name: &str) {
        if let Some(out) = self.outputs.remove(name) {
            self.layout.remove_output(&out);
        }
    }

    pub fn ensure_named_workspaces(&mut self, config: &Config) {
        for ws_cfg in &config.workspaces {
            self.layout.ensure_named_workspace(ws_cfg);
        }
    }

    /// Adopts a newly discovered window into the layout according to its resolved `window-rule`s:
    /// `open-on-workspace`, `open-on-output`, `open-floating` (defaulting to `is_dialog`),
    /// `open-maximized`, `open-maximized-to-edges`, `open-fullscreen`, `default-column-width`,
    /// `default-window-height`, and `open-focused`.
    ///
    /// Returns `false` if a window with the same id is already in the layout.
    pub fn adopt_window(&mut self, mut win: W, is_dialog: bool, is_at_startup: bool) -> bool {
        let id = *win.id();
        if self.layout.has_window(&id) {
            return false;
        }
        let rules = win.rules().clone();

        let is_floating = rules.open_floating.unwrap_or(is_dialog);
        let full_width = rules.open_maximized.unwrap_or(false);
        let open_fullscreen = rules.open_fullscreen.unwrap_or(false);
        let open_maximized_to_edges = rules.open_maximized_to_edges.unwrap_or(false);

        let target_ws_id = rules
            .open_on_workspace
            .as_deref()
            .and_then(|name| self.layout.find_workspace_by_name(name))
            .map(|(_, ws)| ws.id());
        let target_out = rules
            .open_on_output
            .iter()
            .find_map(|name| self.outputs.get(name).cloned());

        let target_ws = target_ws_id
            .and_then(|ws_id| self.layout.find_workspace_by_id(ws_id).map(|(_, ws)| ws))
            .or_else(|| {
                target_out
                    .as_ref()
                    .and_then(|o| self.layout.monitor_for_output(o))
                    .map(|m| m.active_workspace_ref())
            })
            .or_else(|| self.layout.active_workspace());

        let default_width =
            target_ws.and_then(|ws| ws.resolve_default_width(rules.default_width, is_floating));
        let default_height =
            target_ws.and_then(|ws| ws.resolve_default_height(rules.default_height, is_floating));

        // Pre-size the window to its initial configured size before adding it, matching upstream
        // niri so a wide remembered macOS size doesn't scroll existing columns off-screen.
        if let Some(ws) = target_ws {
            let eff_width = if full_width {
                Some(PresetSize::Proportion(1.0))
            } else {
                default_width
            };
            let configured = ws.new_window_size(
                eff_width,
                default_height,
                is_floating,
                &rules,
                (win.min_size(), win.max_size()),
            );
            let mut sz = win.size();
            if configured.w > 0 {
                sz.w = configured.w;
            }
            if configured.h > 0 {
                sz.h = configured.h;
            }
            win.set_initial_size(sz);
        }

        let target = if let Some(ws_id) = target_ws_id {
            AddWindowTarget::Workspace(ws_id)
        } else if let Some(ref out) = target_out {
            AddWindowTarget::Output(out)
        } else {
            AddWindowTarget::Auto
        };

        let ws_has_windows = target_ws.is_some_and(|ws| ws.has_windows());
        let activate = match rules.open_focused {
            Some(true) => ActivateWindow::Yes,
            Some(false) => ActivateWindow::No,
            None => {
                if is_at_startup && ws_has_windows {
                    ActivateWindow::No
                } else {
                    ActivateWindow::Smart
                }
            }
        };

        self.layout.add_window(
            win,
            target,
            default_width,
            default_height,
            full_width,
            is_floating,
            activate,
        );

        if open_fullscreen {
            self.layout.set_fullscreen(&id, true);
        } else if open_maximized_to_edges {
            self.layout.set_maximized(&id, true);
        }
        true
    }

    /// Applies one trackpad gesture event to the layout. Returns whether OS focus should sync.
    pub fn apply_gesture(&mut self, ev: GestureEvent) -> bool {
        match ev {
            GestureEvent::ViewOffsetBegin => {
                if let Some(out) = self.layout.active_output().cloned() {
                    self.layout.view_offset_gesture_begin(&out, None, true);
                }
                false
            }
            GestureEvent::ViewOffsetUpdate { delta_x, timestamp } => {
                self.layout
                    .view_offset_gesture_update(delta_x, timestamp, true);
                false
            }
            GestureEvent::ViewOffsetEnd => {
                self.layout.view_offset_gesture_end(Some(true));
                true
            }
            GestureEvent::WorkspaceBegin => {
                if let Some(out) = self.layout.active_output().cloned() {
                    self.layout.workspace_switch_gesture_begin(&out, true);
                }
                false
            }
            GestureEvent::WorkspaceUpdate { delta_y, timestamp } => {
                self.layout
                    .workspace_switch_gesture_update(delta_y, timestamp, true);
                false
            }
            GestureEvent::WorkspaceEnd => {
                self.layout.workspace_switch_gesture_end(Some(true));
                true
            }
            GestureEvent::ToggleOverview => {
                self.layout.toggle_overview();
                true
            }
            GestureEvent::CloseOverview => {
                if self.layout.is_overview_open() {
                    self.layout.close_overview();
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn begin_move(
        &mut self,
        win_id: u64,
        out: &Output,
        local_pt: Point<f64, Logical>,
        x: f64,
        y: f64,
    ) -> bool {
        if self.layout.interactive_move_begin(win_id, out, local_pt) {
            self.active_drag = Some(ActiveDrag::Move {
                window_id: win_id,
                start_x: x,
                start_y: y,
            });
            true
        } else {
            false
        }
    }

    pub fn update_move(
        &mut self,
        out: Output,
        local_pt: Point<f64, Logical>,
        x: f64,
        y: f64,
    ) -> bool {
        let Some(ActiveDrag::Move {
            window_id,
            start_x,
            start_y,
        }) = self.active_drag
        else {
            return false;
        };
        let delta = Point::from((x - start_x, y - start_y));
        self.layout
            .interactive_move_update(&window_id, delta, out, local_pt);
        true
    }

    pub fn end_move(&mut self) -> bool {
        let Some(ActiveDrag::Move { window_id, .. }) = self.active_drag.take() else {
            return false;
        };
        self.layout.interactive_move_end(&window_id);
        true
    }

    pub fn begin_resize(
        &mut self,
        win_id: u64,
        rect: Rectangle<f64, Logical>,
        x: f64,
        y: f64,
    ) -> bool {
        let edges = resize_edges_for_point(rect, x, y);
        if self.layout.interactive_resize_begin(win_id, edges) {
            self.active_drag = Some(ActiveDrag::Resize {
                window_id: win_id,
                start_x: x,
                start_y: y,
            });
            true
        } else {
            false
        }
    }

    pub fn update_resize(&mut self, x: f64, y: f64) -> bool {
        let Some(ActiveDrag::Resize {
            window_id,
            start_x,
            start_y,
        }) = self.active_drag
        else {
            return false;
        };
        let delta = Point::from((x - start_x, y - start_y));
        self.layout.interactive_resize_update(&window_id, delta);
        true
    }

    pub fn end_resize(&mut self) -> bool {
        let Some(ActiveDrag::Resize { window_id, .. }) = self.active_drag.take() else {
            return false;
        };
        self.layout.interactive_resize_end(&window_id);
        true
    }

    /// Syncs an externally dragged or resized floating window's global frame (from macOS
    /// `AXMoved`/`AXResized` or live `CGWindowBounds` polling) into `makiwm-layout` without
    /// starting move animations.
    ///
    /// Handles cross-monitor drags (when `target_output` differs from the window's current
    /// output), border-offset compensation (`tile.window_loc()`), and edge resizes that change
    /// both origin and size. Returns `false` if `id` is missing or tiled.
    pub fn sync_floating_frame(
        &mut self,
        id: u64,
        global_rect: Rectangle<f64, Logical>,
        target_output: Option<&Output>,
    ) -> bool {
        let Some((win, current_output)) = self.layout.find_window_and_output(&id) else {
            return false;
        };
        if !win.is_floating() {
            return false;
        }
        let current_output = current_output.cloned();

        let active_output = match (target_output, current_output) {
            (Some(target), Some(cur)) if target != &cur => {
                self.layout
                    .move_to_output(Some(&id), target, None, ActivateWindow::Smart);
                Some(target.clone())
            }
            (_, cur) => cur,
        };

        let new_sz = Size::from((
            global_rect.size.w.round().max(1.0) as i32,
            global_rect.size.h.round().max(1.0) as i32,
        ));
        let mut resized = false;
        self.layout.with_windows_mut(|w, _| {
            if *w.id() == id && w.set_current_size(new_sz) {
                resized = true;
            }
        });
        if resized {
            self.layout.update_window(&id, None);
        }

        let Some(output) = active_output.or_else(|| {
            self.layout
                .find_window_and_output(&id)
                .and_then(|(_, o)| o.cloned())
        }) else {
            return resized;
        };

        let mut window_loc = Point::from((0.0, 0.0));
        for (_, _, ws) in self.layout.workspaces() {
            for (tile, _) in ws.floating_space().tiles_with_offsets() {
                if *tile.window().id() == id {
                    window_loc = tile.window_loc();
                }
            }
        }
        let work_origin = output.working_area().loc.to_f64();
        let x = global_rect.loc.x - work_origin.x - window_loc.x;
        let y = global_rect.loc.y - work_origin.y - window_loc.y;
        self.layout.move_floating_window(
            Some(&id),
            niri_ipc::PositionChange::SetFixed(x),
            niri_ipc::PositionChange::SetFixed(y),
            false,
        );
        true
    }

    /// Removes a window from the layout and from the recently-used history.
    pub fn remove_window(&mut self, id: u64) {
        self.layout
            .remove_window(&id, makiwm_layout::Transaction::new());
        self.focus_history.forget(id);
        self.urgent.remove(&id);
        self.away.remove(&id);
        if self.outside_window == Some(id) {
            self.outside_window = None;
        }
        if let Some(switcher) = &mut self.switcher {
            switcher.remove(id);
        }
    }

    /// Takes window `id` out of the layout for a reason it comes back from (minimized, hidden,
    /// full screen), keeping it in the switcher and in the recent-use order, and remembering
    /// where it sat (MAKI-57). Returns `false` if it wasn't in the layout.
    pub fn set_away(&mut self, id: u64, reason: AwayReason) -> bool {
        let spot = self.layout_spot(id);
        let Some((win, _)) = self.layout.find_window_and_output(&id) else {
            return false;
        };
        let away = AwayWindow {
            reason,
            pid: win.pid().unwrap_or_default(),
            app_id: win.app_id().map(str::to_owned),
            title: win.title().to_owned(),
            size: win.size(),
            spot,
        };
        self.layout
            .remove_window(&id, makiwm_layout::Transaction::new());
        self.urgent.remove(&id);
        self.away.insert(id, away);
        true
    }

    /// Records a window found already outside the layout (minimized, its app hidden, or in
    /// full screen when makiwm first saw it), so the switcher offers it. One already away keeps
    /// the spot it left.
    pub fn add_away(&mut self, id: u64, away: AwayWindow) {
        if self.layout.has_window(&id) {
            return;
        }
        self.away
            .entry(id)
            .and_modify(|a| {
                a.reason = away.reason;
                a.title.clone_from(&away.title);
            })
            .or_insert(away);
    }

    /// Window `id` is back in the layout (or gone): it's no longer away. Returns what was known
    /// about it, its spot included.
    pub fn take_away(&mut self, id: u64) -> Option<AwayWindow> {
        self.away.remove(&id)
    }

    /// A picked window that's away, for the platform to bring back. Clears the request.
    pub fn take_restore_request(&mut self) -> Option<u64> {
        self.restore_requested.take()
    }

    pub fn is_urgent(&self, id: u64) -> bool {
        self.urgent.contains(&id)
    }

    pub fn set_window_urgent(&mut self, id: u64, urgent: bool) -> bool {
        if urgent && !self.layout.has_window(&id) {
            return false;
        }
        let changed = if urgent {
            self.urgent.insert(id)
        } else {
            self.urgent.remove(&id)
        };
        if changed {
            self.layout.with_windows_mut(|w, _| {
                if *w.id() == id {
                    w.set_urgent(urgent);
                }
            });
        }
        changed
    }

    pub fn toggle_window_urgent(&mut self, id: u64) -> bool {
        let next = !self.urgent.contains(&id);
        self.set_window_urgent(id, next)
    }

    pub fn is_focus_outside_layout(&self) -> bool {
        self.focus_outside_layout
    }

    /// Records whether macOS focus is on a window outside the layout. The layout keeps its
    /// focused window either way, as the one to go back to.
    pub fn set_focus_outside_layout(&mut self, outside: bool) {
        self.focus_outside_layout = outside;
        if !outside {
            self.outside_window = None;
        }
    }

    /// While focus is outside the layout, the window macOS focused. When it's one the switcher
    /// offers (a full-screen window), it counts as the current window for the recent-use order.
    pub fn set_outside_window(&mut self, id: Option<u64>) {
        self.outside_window = id;
    }

    /// The window the user is in for the recent-use order and the switcher: the layout's
    /// focused window, or an away window macOS focused (a full-screen one).
    pub fn current_window(&self) -> Option<u64> {
        if self.focus_outside_layout {
            self.outside_window.filter(|id| self.away.contains_key(id))
        } else {
            self.layout.focus_window_id().copied()
        }
    }

    /// Whether a window was picked that the platform must focus even if the layout's focus
    /// didn't change. Clears the request.
    pub fn take_refocus_request(&mut self) -> bool {
        std::mem::take(&mut self.refocus_requested)
    }

    /// Focuses a window picked by the user (switcher, `focus-window-previous`). With focus
    /// outside the layout, the pick may be the layout's focused window already, so ask the
    /// platform to focus it anyway.
    fn activate_picked(&mut self, id: u64) {
        if !self.layout.has_window(&id) {
            return;
        }
        self.layout.activate_window(&id);
        if self.focus_outside_layout {
            self.focus_outside_layout = false;
            self.refocus_requested = true;
        }
    }

    /// Records the current focus in the recently-used history and applies a debounced stamp
    /// that is due. Also clears urgency when focus moves onto an urgent window.
    pub fn track_focus(&mut self, config: &Config, now: Instant) {
        let debounce = Duration::from_millis(u64::from(config.recent_windows.debounce_ms));
        let focused = self.current_window();
        if focused != self.last_focused_for_urgency {
            self.last_focused_for_urgency = focused;
            if let Some(id) = focused {
                if self.urgent.contains(&id) {
                    self.set_window_urgent(id, false);
                }
            }
        }
        self.focus_history.focus_changed(focused, now, debounce);
        self.focus_history.tick(now);
    }

    /// Runs `action` if it only needs the core. Returns it when the platform must handle it
    /// (`quit`, `spawn`, closing a window, reloading config) or when makiwm doesn't support it;
    /// `close-window` and `mru-close-current-window` come back as `close-window-by-id`.
    pub fn dispatch(&mut self, action: Action, config: &Config, now: Instant) -> Option<Action> {
        if self.step_across_workspace_rows(&action) {
            return None;
        }
        match action {
            Action::Quit(_)
            | Action::Spawn(_)
            | Action::SpawnSh(_)
            | Action::CloseWindowById(_)
            | Action::LoadConfigFile(_) => return Some(action),
            Action::CloseWindow => {
                return self
                    .layout
                    .focus_window_id()
                    .map(|id| Action::CloseWindowById(*id));
            }
            Action::FocusWindowPrevious(scope, filter) => self.focus_window_previous(scope, filter),

            // Recent-windows switcher
            Action::MruAdvance {
                direction,
                scope,
                filter,
            } => self.mru_advance(direction, scope, filter, config, now),
            Action::MruConfirm => {
                if let Some(id) = self.close_switcher().and_then(|s| s.current()) {
                    if self.away.contains_key(&id) {
                        self.restore_requested = Some(id);
                    } else {
                        self.activate_picked(id);
                    }
                }
            }
            Action::MruCancel => {
                self.close_switcher();
            }
            Action::MruCloseCurrentWindow => {
                return self
                    .switcher
                    .as_ref()
                    .and_then(|s| s.current())
                    .map(Action::CloseWindowById);
            }
            Action::MruFirst => self.with_switcher(Switcher::first),
            Action::MruLast => self.with_switcher(Switcher::last),
            Action::MruSetScope(scope) => self.with_switcher(|s| s.set_scope(scope)),
            Action::MruCycleScope => self.with_switcher(Switcher::cycle_scope),

            Action::ShowHotkeyOverlay => self.hotkey_overlay_open = true,

            Action::FullscreenWindow => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.toggle_fullscreen(&id);
                }
            }
            Action::FullscreenWindowById(id) => self.layout.toggle_fullscreen(&id),
            Action::SetWindowFullscreen => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.set_fullscreen(&id, true);
                }
            }
            Action::SetWindowFullscreenById(id) => self.layout.set_fullscreen(&id, true),
            Action::UnsetWindowFullscreen => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.set_fullscreen(&id, false);
                }
            }
            Action::UnsetWindowFullscreenById(id) => self.layout.set_fullscreen(&id, false),
            Action::ToggleWindowedFullscreen => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.toggle_windowed_fullscreen(&id);
                }
            }
            Action::ToggleWindowedFullscreenById(id) => self.layout.toggle_windowed_fullscreen(&id),
            Action::SetWindowedFullscreen => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.set_windowed_fullscreen(&id, true);
                }
            }
            Action::SetWindowedFullscreenById(id) => self.layout.set_windowed_fullscreen(&id, true),
            Action::UnsetWindowedFullscreen => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.set_windowed_fullscreen(&id, false);
                }
            }
            Action::UnsetWindowedFullscreenById(id) => {
                self.layout.set_windowed_fullscreen(&id, false)
            }
            Action::MaximizeColumn => self.layout.toggle_full_width(),
            Action::MaximizeWindowToEdges => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.toggle_maximized(&id);
                }
            }
            Action::MaximizeWindowToEdgesById(id) => self.layout.toggle_maximized(&id),
            Action::SetWindowMaximizedToEdges => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.set_maximized(&id, true);
                }
            }
            Action::SetWindowMaximizedToEdgesById(id) => self.layout.set_maximized(&id, true),
            Action::UnsetWindowMaximizedToEdges => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.set_maximized(&id, false);
                }
            }
            Action::UnsetWindowMaximizedToEdgesById(id) => self.layout.set_maximized(&id, false),
            Action::ExpandColumnToAvailableWidth => self.layout.expand_column_to_available_width(),

            // Focus navigation
            Action::FocusWindow(id) => self.layout.activate_window(&id),
            Action::FocusColumnLeft | Action::FocusColumnLeftUnderMouse => self.layout.focus_left(),
            Action::FocusColumnRight | Action::FocusColumnRightUnderMouse => {
                self.layout.focus_right()
            }
            Action::FocusColumnFirst => self.layout.focus_column_first(),
            Action::FocusColumnLast => self.layout.focus_column_last(),
            Action::FocusColumnRightOrFirst => self.layout.focus_column_right_or_first(),
            Action::FocusColumnLeftOrLast => self.layout.focus_column_left_or_last(),
            Action::FocusColumn(idx) => self.layout.focus_column(idx.saturating_sub(1)),
            Action::FocusWindowInColumn(idx) => self.layout.focus_window_in_column(idx),
            Action::FocusWindowDown => self.layout.focus_down(),
            Action::FocusWindowUp => self.layout.focus_up(),
            Action::FocusWindowDownOrColumnLeft => self.layout.focus_down_or_left(),
            Action::FocusWindowDownOrColumnRight => self.layout.focus_down_or_right(),
            Action::FocusWindowUpOrColumnLeft => self.layout.focus_up_or_left(),
            Action::FocusWindowUpOrColumnRight => self.layout.focus_up_or_right(),
            Action::FocusWindowOrWorkspaceDown => self.layout.focus_window_or_workspace_down(),
            Action::FocusWindowOrWorkspaceUp => self.layout.focus_window_or_workspace_up(),
            Action::FocusWindowTop => self.layout.focus_window_top(),
            Action::FocusWindowBottom => self.layout.focus_window_bottom(),
            Action::FocusWindowDownOrTop => self.layout.focus_window_down_or_top(),
            Action::FocusWindowUpOrBottom => self.layout.focus_window_up_or_bottom(),
            Action::FocusFloating => self.layout.focus_floating(),
            Action::FocusTiling => self.layout.focus_tiling(),
            Action::SwitchFocusBetweenFloatingAndTiling => {
                self.layout.switch_focus_floating_tiling()
            }

            // Moving columns / windows
            Action::MoveColumnLeft(focus) => self.layout.move_left(focus),
            Action::MoveColumnRight(focus) => self.layout.move_right(focus),
            Action::MoveColumnToFirst(focus) => self.layout.move_column_to_first(focus),
            Action::MoveColumnToLast(focus) => self.layout.move_column_to_last(focus),
            // The index is 1-based, and the layout converts it itself.
            Action::MoveColumnToIndex(idx, focus) => self.layout.move_column_to_index(idx, focus),
            Action::MoveWindowDown(focus) => self.layout.move_down(focus),
            Action::MoveWindowUp(focus) => self.layout.move_up(focus),
            Action::MoveWindowDownOrToWorkspaceDown => self.layout.move_down_or_to_workspace_down(),
            Action::MoveWindowUpOrToWorkspaceUp => self.layout.move_up_or_to_workspace_up(),
            Action::ConsumeOrExpelWindowLeft => self.layout.consume_or_expel_window_left(None),
            Action::ConsumeOrExpelWindowLeftById(id) => {
                self.layout.consume_or_expel_window_left(Some(&id))
            }
            Action::ConsumeOrExpelWindowRight => self.layout.consume_or_expel_window_right(None),
            Action::ConsumeOrExpelWindowRightById(id) => {
                self.layout.consume_or_expel_window_right(Some(&id))
            }
            Action::ConsumeWindowIntoColumn => self.layout.consume_into_column(),
            Action::ExpelWindowFromColumn => self.layout.expel_from_column(),
            Action::SwapWindowLeft(focus) => {
                self.layout
                    .swap_window_in_direction(ScrollDirection::Left, focus);
            }
            Action::SwapWindowRight(focus) => {
                self.layout
                    .swap_window_in_direction(ScrollDirection::Right, focus);
            }
            Action::ToggleColumnTabbedDisplay => self.layout.toggle_column_tabbed_display(),
            Action::SetColumnDisplay(d) => self.layout.set_column_display(d),
            Action::CenterColumn => self.layout.center_column(),
            Action::CenterWindow => self.layout.center_window(None),
            Action::CenterWindowById(id) => self.layout.center_window(Some(&id)),
            Action::CenterVisibleColumns => self.layout.center_visible_columns(),

            // Sizing & Floating
            Action::SetColumnWidth(change) => self.layout.set_column_width(change),
            Action::AdjustColumnSeam(change) => self.layout.adjust_column_seam(change),
            Action::SetWindowWidth(change) => self.layout.set_window_width(None, change),
            Action::SetWindowWidthById { id, change } => {
                self.layout.set_window_width(Some(&id), change)
            }
            Action::SetWindowHeight(change) => self.layout.set_window_height(None, change),
            Action::SetWindowHeightById { id, change } => {
                self.layout.set_window_height(Some(&id), change)
            }
            Action::ResetWindowHeight => self.layout.reset_window_height(None),
            Action::ResetWindowHeightById(id) => self.layout.reset_window_height(Some(&id)),
            Action::SwitchPresetColumnWidth => self.layout.toggle_width(true),
            Action::SwitchPresetColumnWidthBack => self.layout.toggle_width(false),
            Action::SwitchPresetWindowWidth => self.layout.toggle_window_width(None, true),
            Action::SwitchPresetWindowWidthBack => self.layout.toggle_window_width(None, false),
            Action::SwitchPresetWindowWidthById(id) => {
                self.layout.toggle_window_width(Some(&id), true)
            }
            Action::SwitchPresetWindowWidthBackById(id) => {
                self.layout.toggle_window_width(Some(&id), false)
            }
            Action::SwitchPresetWindowHeight => self.layout.toggle_window_height(None, true),
            Action::SwitchPresetWindowHeightBack => self.layout.toggle_window_height(None, false),
            Action::SwitchPresetWindowHeightById(id) => {
                self.layout.toggle_window_height(Some(&id), true)
            }
            Action::SwitchPresetWindowHeightBackById(id) => {
                self.layout.toggle_window_height(Some(&id), false)
            }
            Action::ToggleWindowFloating => self.layout.toggle_window_floating(None),
            Action::ToggleWindowFloatingById(id) => self.layout.toggle_window_floating(Some(&id)),
            Action::MoveWindowToFloating => self.layout.set_window_floating(None, true),
            Action::MoveWindowToFloatingById(id) => {
                self.layout.set_window_floating(Some(&id), true)
            }
            Action::MoveWindowToTiling => self.layout.set_window_floating(None, false),
            Action::MoveWindowToTilingById(id) => self.layout.set_window_floating(Some(&id), false),
            Action::MoveFloatingWindowById { id, x, y } => {
                self.layout.move_floating_window(id.as_ref(), x, y, true);
            }

            // Workspaces
            Action::FocusWorkspaceDown | Action::FocusWorkspaceDownUnderMouse => {
                self.layout.switch_workspace_down()
            }
            Action::FocusWorkspaceUp | Action::FocusWorkspaceUpUnderMouse => {
                self.layout.switch_workspace_up()
            }
            Action::FocusWorkspacePrevious => self.layout.switch_workspace_previous(),
            Action::FocusWorkspace(ws_ref) => match ws_ref {
                WorkspaceReference::Index(idx) => {
                    self.layout
                        .switch_workspace_auto_back_and_forth(usize::from(idx).saturating_sub(1));
                }
                WorkspaceReference::Name(name) => {
                    if let Some((idx, ws)) = self.layout.find_workspace_by_name(&name) {
                        if let Some(out) = ws.current_output().cloned() {
                            self.layout.focus_output(&out);
                        }
                        self.layout.switch_workspace_auto_back_and_forth(idx);
                    }
                }
                WorkspaceReference::Id(id) => {
                    if let Some((idx, ws)) =
                        self.layout.find_workspace_by_id(WorkspaceId::specific(id))
                    {
                        if let Some(out) = ws.current_output().cloned() {
                            self.layout.focus_output(&out);
                        }
                        self.layout.switch_workspace_auto_back_and_forth(idx);
                    }
                }
            },
            Action::MoveWindowToWorkspaceDown(focus) => self.layout.move_to_workspace_down(focus),
            Action::MoveWindowToWorkspaceUp(focus) => self.layout.move_to_workspace_up(focus),
            Action::MoveWindowToWorkspace(ws_ref, focus) => {
                if let Some(idx) = self.resolve_workspace_idx(&ws_ref) {
                    let act = if focus {
                        ActivateWindow::Yes
                    } else {
                        ActivateWindow::No
                    };
                    self.layout.move_to_workspace(None, idx, act);
                }
            }
            Action::MoveWindowToWorkspaceById {
                window_id,
                reference,
                focus,
            } => {
                if let Some(idx) = self.resolve_workspace_idx(&reference) {
                    let act = if focus {
                        ActivateWindow::Yes
                    } else {
                        ActivateWindow::No
                    };
                    self.layout.move_to_workspace(Some(&window_id), idx, act);
                }
            }
            Action::MoveColumnToWorkspaceDown(focus) => {
                self.layout.move_column_to_workspace_down(focus)
            }
            Action::MoveColumnToWorkspaceUp(focus) => {
                self.layout.move_column_to_workspace_up(focus)
            }
            Action::MoveColumnToWorkspace(ws_ref, focus) => {
                if let Some(idx) = self.resolve_workspace_idx(&ws_ref) {
                    self.layout.move_column_to_workspace(idx, focus);
                }
            }
            Action::MoveWindowToNewWorkspaceBelow(reference, focus) => {
                self.move_to_new_workspace(reference, true, focus, false)
            }
            Action::MoveWindowToNewWorkspaceAbove(reference, focus) => {
                self.move_to_new_workspace(reference, false, focus, false)
            }
            Action::MoveColumnToNewWorkspaceBelow(reference, focus) => {
                self.move_to_new_workspace(reference, true, focus, true)
            }
            Action::MoveColumnToNewWorkspaceAbove(reference, focus) => {
                self.move_to_new_workspace(reference, false, focus, true)
            }
            Action::MoveWorkspaceDown => self.layout.move_workspace_down(),
            Action::MoveWorkspaceUp => self.layout.move_workspace_up(),
            Action::MoveWorkspaceToIndex(idx) => {
                self.layout
                    .move_workspace_to_idx(None, idx.saturating_sub(1));
            }
            Action::MoveWorkspaceToIndexByRef { new_idx, reference } => {
                if let Some(r) = self.resolve_workspace_ref(&reference) {
                    self.layout
                        .move_workspace_to_idx(Some(r), new_idx.saturating_sub(1));
                }
            }
            Action::SetWorkspaceName(name) => self.layout.set_workspace_name(name, None),
            Action::SetWorkspaceNameByRef { name, reference } => {
                self.layout.set_workspace_name(name, Some(reference));
            }
            Action::UnsetWorkspaceName => self.layout.unset_workspace_name(None),
            Action::UnsetWorkSpaceNameByRef(r) => self.layout.unset_workspace_name(Some(r)),

            // Monitors
            Action::FocusMonitorLeft => self.focus_monitor_dir(-1, 0),
            Action::FocusMonitorRight => self.focus_monitor_dir(1, 0),
            Action::FocusMonitorUp => self.focus_monitor_dir(0, -1),
            Action::FocusMonitorDown => self.focus_monitor_dir(0, 1),
            Action::FocusMonitorNext => self.cycle_monitor(1),
            Action::FocusMonitorPrevious => self.cycle_monitor(-1),
            Action::FocusMonitor(name) => {
                if let Some(out) = self.outputs.get(&name).cloned() {
                    self.layout.focus_output(&out);
                }
            }
            Action::FocusColumnOrMonitorLeft => {
                if let Some(out) = self.neighbor_output(-1, 0) {
                    self.layout.focus_column_left_or_output(&out);
                } else {
                    self.layout.focus_left();
                }
            }
            Action::FocusColumnOrMonitorRight => {
                if let Some(out) = self.neighbor_output(1, 0) {
                    self.layout.focus_column_right_or_output(&out);
                } else {
                    self.layout.focus_right();
                }
            }
            Action::FocusWindowOrMonitorUp => {
                if let Some(out) = self.neighbor_output(0, -1) {
                    self.layout.focus_window_up_or_output(&out);
                } else {
                    self.layout.focus_up();
                }
            }
            Action::FocusWindowOrMonitorDown => {
                if let Some(out) = self.neighbor_output(0, 1) {
                    self.layout.focus_window_down_or_output(&out);
                } else {
                    self.layout.focus_down();
                }
            }
            Action::MoveColumnLeftOrToMonitorLeft => {
                if let Some(out) = self.neighbor_output(-1, 0) {
                    self.layout.move_column_left_or_to_output(&out);
                } else {
                    self.layout.move_left(true);
                }
            }
            Action::MoveColumnRightOrToMonitorRight => {
                if let Some(out) = self.neighbor_output(1, 0) {
                    self.layout.move_column_right_or_to_output(&out);
                } else {
                    self.layout.move_right(true);
                }
            }
            Action::MoveWindowToMonitorLeft => self.move_window_to_dir(None, -1, 0),
            Action::MoveWindowToMonitorRight => self.move_window_to_dir(None, 1, 0),
            Action::MoveWindowToMonitorUp => self.move_window_to_dir(None, 0, -1),
            Action::MoveWindowToMonitorDown => self.move_window_to_dir(None, 0, 1),
            Action::MoveWindowToMonitorNext => self.move_window_to_cycled(1),
            Action::MoveWindowToMonitorPrevious => self.move_window_to_cycled(-1),
            Action::MoveWindowToMonitor(name) => {
                if let Some(out) = self.outputs.get(&name).cloned() {
                    self.layout
                        .move_to_output(None, &out, None, ActivateWindow::Yes);
                }
            }
            Action::MoveWindowToMonitorById { id, output } => {
                if let Some(out) = self.outputs.get(&output).cloned() {
                    self.layout
                        .move_to_output(Some(&id), &out, None, ActivateWindow::Yes);
                }
            }
            Action::MoveColumnToMonitorLeft => self.move_column_to_dir(-1, 0),
            Action::MoveColumnToMonitorRight => self.move_column_to_dir(1, 0),
            Action::MoveColumnToMonitorUp => self.move_column_to_dir(0, -1),
            Action::MoveColumnToMonitorDown => self.move_column_to_dir(0, 1),
            Action::MoveColumnToMonitorNext => self.move_column_to_cycled(1),
            Action::MoveColumnToMonitorPrevious => self.move_column_to_cycled(-1),
            Action::MoveColumnToMonitor(name) => {
                if let Some(out) = self.outputs.get(&name).cloned() {
                    self.layout.move_column_to_output(&out, None, true);
                }
            }
            Action::MoveWorkspaceToMonitor(name) => {
                if let Some(out) = self.outputs.get(&name).cloned() {
                    self.layout.move_workspace_to_output(&out);
                }
            }
            Action::MoveWorkspaceToMonitorLeft => self.move_workspace_to_dir(-1, 0),
            Action::MoveWorkspaceToMonitorRight => self.move_workspace_to_dir(1, 0),
            Action::MoveWorkspaceToMonitorUp => self.move_workspace_to_dir(0, -1),
            Action::MoveWorkspaceToMonitorDown => self.move_workspace_to_dir(0, 1),
            Action::MoveWorkspaceToMonitorNext => {
                if let Some(out) = self.cycled_output(1) {
                    self.layout.move_workspace_to_output(&out);
                }
            }
            Action::MoveWorkspaceToMonitorPrevious => {
                if let Some(out) = self.cycled_output(-1) {
                    self.layout.move_workspace_to_output(&out);
                }
            }
            Action::MoveWorkspaceToMonitorByRef {
                output_name,
                reference,
            } => {
                let target = self.outputs.get(&output_name).cloned();
                if let (Some((old_output, old_idx)), Some(new_output)) =
                    (self.resolve_workspace_ref(&reference), target)
                {
                    self.layout
                        .move_workspace_to_output_by_id(old_idx, old_output, &new_output);
                }
            }

            // Urgency
            Action::SetWindowUrgent(id) => {
                self.set_window_urgent(id, true);
            }
            Action::UnsetWindowUrgent(id) => {
                self.set_window_urgent(id, false);
            }
            Action::ToggleWindowUrgent(id) => {
                self.toggle_window_urgent(id);
            }

            // Overview
            Action::ToggleOverview => self.layout.toggle_overview(),
            Action::OpenOverview => {
                self.layout.open_overview();
            }
            Action::CloseOverview => {
                self.layout.close_overview();
            }

            other => return Some(other),
        }
        None
    }

    /// niri's `focus-window-previous`: the most recently used other window in `scope`,
    /// optionally of the focused window's app.
    fn focus_window_previous(&mut self, scope: MruScope, filter: MruFilter) {
        // With focus outside the layout, the layout's focused window is the one to go back to.
        let current = self.current_window();
        let current_app = current
            .filter(|_| filter == MruFilter::AppId)
            .and_then(|id| self.layout.find_window_and_output(&id))
            .and_then(|(w, _)| w.app_id().map(str::to_owned));
        let active_output = self.layout.active_output().cloned();
        let active_ws = self.layout.active_workspace().map(|ws| ws.id());

        let mut best: Option<(Option<Instant>, u64)> = None;
        for (mon, ws_idx, ws) in self.layout.workspaces() {
            let on_output = mon.is_some_and(|m| Some(m.output()) == active_output.as_ref());
            let on_ws = on_output && mon.is_some_and(|m| m.active_workspace_idx() == ws_idx);
            let in_scope = match scope {
                MruScope::All => true,
                MruScope::Output => on_output,
                MruScope::Workspace => on_ws && Some(ws.id()) == active_ws,
            };
            if !in_scope {
                continue;
            }
            for win in ws.windows() {
                let id = *win.id();
                if Some(id) == current {
                    continue;
                }
                if current_app
                    .as_deref()
                    .is_some_and(|app| win.app_id() != Some(app))
                {
                    continue;
                }
                let stamp = self.focus_history.stamp(id);
                if best.is_none_or(|(best_stamp, _)| stamp > best_stamp) {
                    best = Some((stamp, id));
                }
            }
        }

        if let Some((_, id)) = best {
            // Commit the current window's pending stamp so repeating the action flips between
            // the two windows.
            self.focus_history.commit_pending();
            self.activate_picked(id);
        }
    }

    fn mru_advance(
        &mut self,
        direction: MruDirection,
        scope: Option<MruScope>,
        filter: Option<MruFilter>,
        config: &Config,
        now: Instant,
    ) {
        if let Some(switcher) = &mut self.switcher {
            switcher.advance(direction, filter);
            return;
        }
        if !config.recent_windows.on {
            return;
        }
        let Some(output) = self.layout.active_output().cloned() else {
            return;
        };

        self.focus_history.commit_pending();
        let entries = self.switcher_entries(&output);
        if entries.is_empty() {
            return;
        }
        let show_at = now + Duration::from_millis(u64::from(config.recent_windows.open_delay_ms));
        let mut switcher = Switcher::new(entries, output.name(), show_at);
        // A bind can ask for a scope. Otherwise it's "All windows", unless the config asks to
        // keep the last one as niri does (MAKI-62).
        let default_scope = if config.macos.switcher_keep_scope {
            self.last_switcher_scope
        } else {
            MruScope::All
        };
        switcher.set_scope(scope.unwrap_or(default_scope));
        if let Some(filter) = filter {
            switcher.set_filter(filter);
        }
        // The first entry is the focused window, so step to the next one. With nothing focused,
        // or focus on a window outside the layout (a fullscreen browser, another desktop), the
        // first entry is already the window to go back to.
        let keep_first = direction == MruDirection::Forward && self.current_window().is_none();
        if !keep_first {
            switcher.advance(direction, None);
        }
        tracing::debug!(
            "switcher opened: entries {:?}, visible {:?}, scope {:?}, filter {:?}",
            switcher.entries_debug(),
            switcher.visible().map(|e| e.id).collect::<Vec<_>>(),
            switcher.scope(),
            switcher.app_id_filter(),
        );
        self.switcher = Some(switcher);
    }

    fn switcher_entries(&self, active_output: &Output) -> Vec<SwitcherEntry> {
        let mut entries = Vec::new();
        for (mon, ws_idx, ws) in self.layout.workspaces() {
            let on_current_output = mon.is_some_and(|m| m.output() == active_output);
            let on_current_workspace =
                on_current_output && mon.is_some_and(|m| m.active_workspace_idx() == ws_idx);
            for win in ws.windows() {
                entries.push(SwitcherEntry {
                    id: *win.id(),
                    app_id: win.app_id().map(str::to_owned),
                    title: win.title().to_owned(),
                    on_current_output,
                    on_current_workspace,
                    away: None,
                });
            }
        }
        let active_ws = self.layout.active_workspace().map(|ws| ws.id());
        for (&id, away) in &self.away {
            let on_current_output = away
                .spot
                .as_ref()
                .is_some_and(|s| s.output() == active_output.name());
            let on_current_workspace = on_current_output
                && away
                    .spot
                    .as_ref()
                    .is_some_and(|s| Some(s.workspace()) == active_ws);
            entries.push(SwitcherEntry {
                id,
                app_id: away.app_id.clone(),
                title: away.title.clone(),
                on_current_output,
                on_current_workspace,
                away: Some(away.reason),
            });
        }
        sort_by_recency(&mut entries, &self.focus_history);
        entries
    }

    fn close_switcher(&mut self) -> Option<Switcher> {
        let switcher = self.switcher.take()?;
        self.last_switcher_scope = switcher.scope();
        Some(switcher)
    }

    fn with_switcher(&mut self, f: impl FnOnce(&mut Switcher)) {
        if let Some(switcher) = &mut self.switcher {
            f(switcher);
        }
    }

    fn resolve_workspace_idx(&self, ws_ref: &WorkspaceReference) -> Option<usize> {
        match ws_ref {
            WorkspaceReference::Index(idx) => Some(usize::from(*idx).saturating_sub(1)),
            WorkspaceReference::Name(name) => {
                self.layout.find_workspace_by_name(name).map(|(i, _)| i)
            }
            WorkspaceReference::Id(id) => self
                .layout
                .find_workspace_by_id(WorkspaceId::specific(*id))
                .map(|(i, _)| i),
        }
    }

    /// The rows of workspaces from top to bottom across outputs, when some output has
    /// `own-workspace`: those set `above`, in config order, then the stack of the active
    /// ordinary output (or the one focused last), then those set `below`. Empty otherwise.
    fn workspace_rows(&self) -> Vec<WorkspaceRowSlot> {
        if self.own_workspace_rows.is_empty() {
            return Vec::new();
        }
        let is_own = |o: &Output| self.own_workspace_rows.contains_key(&o.name());
        let active = self.layout.active_output().filter(|o| !is_own(o));
        let last = self
            .last_stack_output
            .as_ref()
            .and_then(|name| self.outputs.get(name))
            .filter(|o| !is_own(o));
        let stack = active.or(last).cloned().or_else(|| {
            let mut ordinary: Vec<&Output> = self.outputs.values().filter(|o| !is_own(o)).collect();
            ordinary.sort_by_key(|o| (o.geometry().loc.x, o.geometry().loc.y));
            ordinary.first().map(|o| (*o).clone())
        });

        let mut own: Vec<(WorkspaceRow, usize, Output)> = self
            .outputs
            .values()
            .filter_map(|o| {
                let (row, order) = self.own_workspace_rows.get(&o.name())?;
                Some((*row, *order, o.clone()))
            })
            .collect();
        own.sort_by_key(|(_, order, o)| (*order, o.name()));
        let side = |want: WorkspaceRow| {
            own.iter()
                .filter(move |(row, _, _)| *row == want)
                .map(|(_, _, o)| WorkspaceRowSlot::Own(o.clone()))
        };
        side(WorkspaceRow::Above)
            .chain(stack.map(WorkspaceRowSlot::Stack))
            .chain(side(WorkspaceRow::Below))
            .collect()
    }

    /// `focus-workspace-up`/`-down`, `focus-window-or-workspace-up`/`-down`,
    /// `move-column-to-workspace-up`/`-down` and `move-window-to-workspace-up`/`-down` with
    /// `own-workspace` outputs connected: past the first (or last) workspace of an output they
    /// go on to the next row, on another output. On an own-workspace output they never reach
    /// the empty workspace niri keeps below the last one. Returns false to let niri handle the
    /// action as usual.
    fn step_across_workspace_rows(&mut self, action: &Action) -> bool {
        let (up, nav) = match *action {
            Action::FocusWorkspaceUp => (true, RowNav::Focus),
            Action::FocusWorkspaceDown => (false, RowNav::Focus),
            Action::FocusWindowOrWorkspaceUp => (true, RowNav::FocusWindowOr),
            Action::FocusWindowOrWorkspaceDown => (false, RowNav::FocusWindowOr),
            Action::MoveColumnToWorkspaceUp(focus) => (true, RowNav::MoveColumn(focus)),
            Action::MoveColumnToWorkspaceDown(focus) => (false, RowNav::MoveColumn(focus)),
            Action::MoveWindowToWorkspaceUp(focus) => (true, RowNav::MoveWindow(focus)),
            Action::MoveWindowToWorkspaceDown(focus) => (false, RowNav::MoveWindow(focus)),
            _ => return false,
        };
        if self.own_workspace_rows.is_empty() || self.layout.is_overview_open() {
            return false;
        }
        let Some(mon) = self.layout.active_monitor_ref() else {
            return false;
        };
        let output = mon.output().clone();
        let own = self.has_own_workspace(&output.name());
        let idx = mon.active_workspace_idx();
        let count = mon.workspace_count();
        // An own-workspace output's last row is the last one with windows: the empty one niri
        // keeps after it isn't a row.
        let last = if own {
            (0..count)
                .rev()
                .find(|&i| mon.workspace_has_windows(i))
                .unwrap_or(0)
        } else {
            count.saturating_sub(1)
        };
        if !own {
            self.last_stack_output = Some(output.name());
        }
        let at_edge = if up { idx == 0 } else { idx >= last };
        if !at_edge {
            return false;
        }
        if nav == RowNav::FocusWindowOr {
            // A window above or below in the column comes first, as in niri.
            let before = self.layout.focus_window_id().copied();
            if up {
                self.layout.focus_up();
            } else {
                self.layout.focus_down();
            }
            if self.layout.focus_window_id().copied() != before {
                return true;
            }
        }

        let rows = self.workspace_rows();
        let here = rows.iter().position(|slot| match slot {
            WorkspaceRowSlot::Own(o) | WorkspaceRowSlot::Stack(o) => *o == output,
        });
        let next = here.and_then(|i| {
            let j = if up { i.checked_sub(1)? } else { i + 1 };
            rows.get(j).cloned()
        });
        let Some(next) = next else {
            // Nothing further that way: an own-workspace output stays put rather than going to
            // its empty workspace; an ordinary one does what niri does (nothing, at the edge).
            return own;
        };
        let (target, target_ws) = match next {
            WorkspaceRowSlot::Own(o) => (o, None),
            WorkspaceRowSlot::Stack(o) => {
                // Entering a stack from above lands on its first workspace, from below on its
                // last one with windows.
                let ws = self.layout.monitor_for_output(&o).map(|m| {
                    if up {
                        (0..m.workspace_count())
                            .rev()
                            .find(|&i| m.workspace_has_windows(i))
                            .unwrap_or(0)
                    } else {
                        0
                    }
                });
                (o, ws)
            }
        };
        match nav {
            RowNav::Focus | RowNav::FocusWindowOr => {
                self.layout.focus_output(&target);
                if let Some(ws) = target_ws {
                    self.layout.switch_workspace(ws);
                }
            }
            RowNav::MoveColumn(focus) => {
                self.layout.move_column_to_output(&target, target_ws, focus);
                if focus {
                    self.layout.focus_output(&target);
                }
            }
            RowNav::MoveWindow(focus) => {
                let activate = if focus {
                    ActivateWindow::Yes
                } else {
                    ActivateWindow::No
                };
                self.layout
                    .move_to_output(None, &target, target_ws, activate);
                if focus {
                    self.layout.focus_output(&target);
                }
            }
        }
        true
    }

    fn neighbor_output(&self, dx: i32, dy: i32) -> Option<Output> {
        let active = self.layout.active_output()?;
        let cur = active.geometry();
        let cur_cx = cur.loc.x + cur.size.w / 2;
        let cur_cy = cur.loc.y + cur.size.h / 2;

        self.outputs
            .values()
            .filter(|o| *o != active)
            .filter_map(|o| {
                let g = o.geometry();
                let cx = g.loc.x + g.size.w / 2;
                let cy = g.loc.y + g.size.h / 2;
                let rx = cx - cur_cx;
                let ry = cy - cur_cy;
                let matches = (dx < 0 && rx < 0)
                    || (dx > 0 && rx > 0)
                    || (dy < 0 && ry < 0)
                    || (dy > 0 && ry > 0);
                matches.then_some((rx * rx + ry * ry, o.clone()))
            })
            .min_by_key(|(dist, _)| *dist)
            .map(|(_, o)| o)
    }

    fn focus_monitor_dir(&mut self, dx: i32, dy: i32) {
        if let Some(out) = self.neighbor_output(dx, dy) {
            self.layout.focus_output(&out);
        }
    }

    /// The monitor `step` places away from the active one, ordered left-to-right then
    /// top-to-bottom and wrapping around. `None` with fewer than two monitors.
    fn cycled_output(&self, step: isize) -> Option<Output> {
        let mut outs: Vec<Output> = self.outputs.values().cloned().collect();
        outs.sort_by_key(|o| (o.geometry().loc.x, o.geometry().loc.y));
        if outs.len() <= 1 {
            return None;
        }
        let cur_idx = self
            .layout
            .active_output()
            .and_then(|a| outs.iter().position(|o| o == a))
            .unwrap_or(0);
        let next = (cur_idx as isize + step).rem_euclid(outs.len() as isize) as usize;
        Some(outs.swap_remove(next))
    }

    fn cycle_monitor(&mut self, step: isize) {
        if let Some(out) = self.cycled_output(step) {
            self.layout.focus_output(&out);
        }
    }

    fn move_window_to_cycled(&mut self, step: isize) {
        if let Some(out) = self.cycled_output(step) {
            self.layout
                .move_to_output(None, &out, None, ActivateWindow::Yes);
        }
    }

    fn move_column_to_cycled(&mut self, step: isize) {
        if let Some(out) = self.cycled_output(step) {
            self.layout.move_column_to_output(&out, None, true);
        }
    }

    fn move_workspace_to_dir(&mut self, dx: i32, dy: i32) {
        if let Some(out) = self.neighbor_output(dx, dy) {
            self.layout.move_workspace_to_output(&out);
        }
    }

    /// Resolves a workspace reference to its output and index on that output, the shape the
    /// layout's by-reference APIs take. An index reference means the active output (`None`).
    fn resolve_workspace_ref(
        &self,
        reference: &WorkspaceReference,
    ) -> Option<(Option<Output>, usize)> {
        match reference {
            WorkspaceReference::Index(i) => Some((None, usize::from(*i).saturating_sub(1))),
            WorkspaceReference::Name(name) => self
                .layout
                .find_workspace_by_name(name)
                .map(|(i, ws)| (ws.current_output().cloned(), i)),
            WorkspaceReference::Id(id) => self
                .layout
                .find_workspace_by_id(WorkspaceId::specific(*id))
                .map(|(i, ws)| (ws.current_output().cloned(), i)),
        }
    }

    fn move_to_new_workspace(
        &mut self,
        reference: Option<WorkspaceReference>,
        below: bool,
        focus: bool,
        column: bool,
    ) {
        let reference = match reference {
            Some(r) => match self.resolve_workspace_ref(&r) {
                Some(resolved) => Some(resolved),
                // niri ignores the action when the reference doesn't match a workspace.
                None => return,
            },
            None => None,
        };
        if column {
            self.layout
                .move_column_to_new_workspace(reference, below, focus);
        } else {
            self.layout.move_to_new_workspace(reference, below, focus);
        }
    }

    fn move_window_to_dir(&mut self, id: Option<&u64>, dx: i32, dy: i32) {
        if let Some(out) = self.neighbor_output(dx, dy) {
            self.layout
                .move_to_output(id, &out, None, ActivateWindow::Yes);
        }
    }

    fn move_column_to_dir(&mut self, dx: i32, dy: i32) {
        if let Some(out) = self.neighbor_output(dx, dy) {
            self.layout.move_column_to_output(&out, None, true);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    use makiwm_layout::geometry::{Logical, Rectangle, Size};
    use makiwm_layout::{AddWindowTarget, ResolvedWindowRules, SizingMode, Transaction};
    use niri_config::binds::Action;

    use super::*;

    /// A stand-in window that takes whatever size the layout asks for.
    #[derive(Debug)]
    pub(crate) struct TestWindow {
        id: u64,
        app_id: String,
        title: String,
        size: Cell<Size<i32, Logical>>,
        requested: Cell<Option<Size<i32, Logical>>>,
        sizing_mode: Cell<SizingMode>,
        is_floating: Cell<bool>,
        is_urgent: Cell<bool>,
        rules: ResolvedWindowRules,
    }

    impl LayoutElement for TestWindow {
        type Id = u64;

        fn id(&self) -> &u64 {
            &self.id
        }
        fn size(&self) -> Size<i32, Logical> {
            self.size.get()
        }
        fn request_size(
            &mut self,
            size: Size<i32, Logical>,
            mode: SizingMode,
            _animate: bool,
            _transaction: Option<Transaction>,
        ) {
            self.requested.set(Some(size));
            self.size.set(size);
            self.sizing_mode.set(mode);
        }
        fn min_size(&self) -> Size<i32, Logical> {
            Size::from((0, 0))
        }
        fn max_size(&self) -> Size<i32, Logical> {
            Size::from((0, 0))
        }
        fn sizing_mode(&self) -> SizingMode {
            self.sizing_mode.get()
        }
        fn pending_sizing_mode(&self) -> SizingMode {
            self.sizing_mode.get()
        }
        fn requested_size(&self) -> Option<Size<i32, Logical>> {
            self.requested.get()
        }
        fn is_windowed_fullscreen(&self) -> bool {
            false
        }
        fn is_pending_windowed_fullscreen(&self) -> bool {
            false
        }
        fn request_windowed_fullscreen(&mut self, _value: bool) {}
        fn rules(&self) -> &ResolvedWindowRules {
            &self.rules
        }
        fn is_urgent(&self) -> bool {
            self.is_urgent.get()
        }
        fn set_floating(&mut self, floating: bool) {
            self.is_floating.set(floating);
        }
        fn take_animation_snapshot(&mut self) -> Option<makiwm_layout::AnimationSnapshot> {
            None
        }
    }

    impl WindowInfo for TestWindow {
        fn app_id(&self) -> Option<&str> {
            Some(&self.app_id)
        }
        fn title(&self) -> &str {
            &self.title
        }
        fn is_floating(&self) -> bool {
            self.is_floating.get()
        }
        fn set_urgent(&mut self, urgent: bool) {
            self.is_urgent.set(urgent);
        }
        fn set_initial_size(&mut self, size: Size<i32, Logical>) {
            self.size.set(size);
        }
        fn set_current_size(&mut self, size: Size<i32, Logical>) -> bool {
            if self.size.get() == size {
                return false;
            }
            self.size.set(size);
            self.requested.set(None);
            true
        }
    }

    /// A core with `outputs` side by side (each 1000x800) and no animations.
    pub(crate) struct Harness {
        pub(crate) wm: Wm<TestWindow>,
        pub(crate) config: Config,
        pub(crate) now: Instant,
    }

    impl Harness {
        pub(crate) fn new(extra_kdl: &str, outputs: &[&str]) -> Self {
            let kdl = format!("animations {{ off; }}\n{extra_kdl}");
            let config = Config::parse_mem(&kdl).expect("test config parses");
            // Animations are off, so let them finish at once (the daemon does the same).
            let mut clock = Clock::with_time(Duration::ZERO);
            clock.set_complete_instantly(true);
            let mut wm = Wm::new(clock, &config);
            for (i, name) in outputs.iter().enumerate() {
                let geo = Rectangle::new((i as i32 * 1000, 0).into(), (1000, 800).into());
                wm.add_output(Output::new(*name, geo, 1.0), None);
            }
            wm.ensure_named_workspaces(&config);
            Self {
                wm,
                config,
                now: Instant::now(),
            }
        }

        /// Opens a window on the active workspace and focuses it.
        pub(crate) fn open(&mut self, id: u64, app: &str) {
            let win = TestWindow {
                id,
                app_id: app.to_string(),
                title: format!("{app} {id}"),
                size: Cell::new(Size::from((400, 600))),
                requested: Cell::new(None),
                sizing_mode: Cell::new(SizingMode::Normal),
                is_floating: Cell::new(false),
                is_urgent: Cell::new(false),
                rules: ResolvedWindowRules::default(),
            };
            self.wm.layout.add_window(
                win,
                AddWindowTarget::Auto,
                None,
                None,
                false,
                false,
                ActivateWindow::Yes,
            );
            self.settle();
        }

        /// Adopts a window through `compute_window_rules` + `Wm::adopt_window`, matching the
        /// real daemon's window-rule path.
        pub(crate) fn adopt(
            &mut self,
            id: u64,
            app: &str,
            title: &str,
            is_dialog: bool,
            is_at_startup: bool,
        ) {
            let rules = compute_window_rules(
                &self.config,
                WindowRuleInput {
                    app_id: app,
                    title,
                    is_active: false,
                    is_active_in_column: false,
                    is_floating: is_dialog,
                    is_urgent: false,
                    is_at_startup,
                },
            );
            let win = TestWindow {
                id,
                app_id: app.to_string(),
                title: title.to_string(),
                size: Cell::new(Size::from((1200, 700))),
                requested: Cell::new(None),
                sizing_mode: Cell::new(SizingMode::Normal),
                is_floating: Cell::new(is_dialog),
                is_urgent: Cell::new(false),
                rules,
            };
            self.wm.adopt_window(win, is_dialog, is_at_startup);
            self.settle();
        }

        /// Runs an action the way the daemon does, then lets time pass past any debounce.
        pub(crate) fn run(&mut self, action: Action) -> Option<Action> {
            let rest = self.wm.dispatch(action, &self.config, self.now);
            self.settle();
            rest
        }

        pub(crate) fn settle(&mut self) {
            self.wm.layout.advance_animations();
            self.wm.layout.refresh(true);
            self.wm.track_focus(&self.config, self.now);
            self.now += Duration::from_secs(1);
            self.wm.track_focus(&self.config, self.now);
        }

        pub(crate) fn focused(&self) -> Option<u64> {
            self.wm.layout.focus_window_id().copied()
        }

        /// Output name and workspace index holding window `id`.
        fn location(&self, id: u64) -> (String, usize) {
            self.wm
                .layout
                .workspaces()
                .find(|(_, _, ws)| ws.has_window(&id))
                .map(|(mon, idx, _)| (mon.unwrap().output_name().clone(), idx))
                .expect("window is in the layout")
        }

        fn active_output(&self) -> String {
            self.wm.layout.active_output().unwrap().name()
        }
    }

    /// A laptop with an external monitor whose workspace is a row of its own, `row` the
    /// laptop's stack. The laptop has window 1 on workspace 1 and window 2 on workspace 2; the
    /// external monitor has window 3. Focus ends on window 2.
    fn own_workspace_setup(row: WorkspaceRow) -> Harness {
        let mut h = Harness::new("", &["LAPTOP", "EXT"]);
        h.wm.set_own_workspace_rows(HashMap::from([("EXT".to_string(), (row, 0))]));
        let ext = h.wm.outputs["EXT"].clone();
        let laptop = h.wm.outputs["LAPTOP"].clone();
        h.wm.layout.focus_output(&ext);
        h.open(3, "slack");
        h.wm.layout.focus_output(&laptop);
        h.open(1, "term");
        // Plain niri behaviour inside the laptop's stack.
        h.run(Action::FocusWorkspaceDown);
        h.open(2, "browser");
        assert_eq!(h.location(2), ("LAPTOP".to_string(), 1));
        h
    }

    #[test]
    fn own_workspace_above_is_the_row_over_the_first_workspace() {
        let mut h = own_workspace_setup(WorkspaceRow::Above);

        h.run(Action::FocusWindowOrWorkspaceUp);
        assert_eq!(
            (h.active_output().as_str(), h.focused()),
            ("LAPTOP", Some(1))
        );
        h.run(Action::FocusWindowOrWorkspaceUp);
        assert_eq!((h.active_output().as_str(), h.focused()), ("EXT", Some(3)));
        // Nothing above it: stays.
        h.run(Action::FocusWindowOrWorkspaceUp);
        assert_eq!((h.active_output().as_str(), h.focused()), ("EXT", Some(3)));

        // Down never reaches the external monitor's empty workspace: it goes back to the
        // laptop's first workspace.
        h.run(Action::FocusWorkspaceDown);
        assert_eq!(
            (h.active_output().as_str(), h.focused()),
            ("LAPTOP", Some(1))
        );
        h.run(Action::FocusWindowOrWorkspaceDown);
        assert_eq!(
            (h.active_output().as_str(), h.focused()),
            ("LAPTOP", Some(2))
        );
    }

    #[test]
    fn focus_window_or_workspace_moves_within_the_column_first() {
        let mut h = own_workspace_setup(WorkspaceRow::Above);
        h.run(Action::FocusWorkspaceUp);
        h.open(4, "term");
        h.run(Action::ConsumeOrExpelWindowLeft);
        // Workspace 1 now has 1 over 4 in one column, 4 focused.
        assert_eq!(h.focused(), Some(4));
        h.run(Action::FocusWindowOrWorkspaceUp);
        assert_eq!(
            (h.active_output().as_str(), h.focused()),
            ("LAPTOP", Some(1))
        );
        h.run(Action::FocusWindowOrWorkspaceUp);
        assert_eq!(h.active_output(), "EXT");
    }

    #[test]
    fn columns_move_across_own_workspace_rows() {
        let mut h = own_workspace_setup(WorkspaceRow::Above);
        h.run(Action::FocusWorkspaceUp);
        assert_eq!(h.focused(), Some(1));

        h.run(Action::MoveColumnToWorkspaceUp(true));
        assert_eq!(h.location(1).0, "EXT");
        assert_eq!((h.active_output().as_str(), h.focused()), ("EXT", Some(1)));

        h.run(Action::MoveWindowToWorkspaceDown(true));
        assert_eq!(h.location(1), ("LAPTOP".to_string(), 0));
        assert_eq!(
            (h.active_output().as_str(), h.focused()),
            ("LAPTOP", Some(1))
        );
        // Window 3 stayed on the external monitor, on its one workspace.
        assert_eq!(h.location(3), ("EXT".to_string(), 0));
    }

    #[test]
    fn own_workspace_below_is_the_row_under_the_last_workspace() {
        let mut h = own_workspace_setup(WorkspaceRow::Below);
        // From workspace 2, down goes to the laptop's empty workspace 3 as in niri, then on to
        // the external monitor.
        h.run(Action::FocusWorkspaceDown);
        assert_eq!(h.active_output(), "LAPTOP");
        assert_eq!(
            h.wm.layout
                .active_monitor_ref()
                .unwrap()
                .active_workspace_idx(),
            2
        );
        h.run(Action::FocusWorkspaceDown);
        assert_eq!((h.active_output().as_str(), h.focused()), ("EXT", Some(3)));
        h.run(Action::FocusWorkspaceDown);
        assert_eq!(h.active_output(), "EXT");
        // Back up lands on the laptop's last workspace with windows.
        h.run(Action::FocusWorkspaceUp);
        assert_eq!(
            (h.active_output().as_str(), h.focused()),
            ("LAPTOP", Some(2))
        );
    }

    #[test]
    fn without_own_workspace_outputs_workspace_actions_stay_on_the_output() {
        let mut h = Harness::new("", &["LAPTOP", "EXT"]);
        h.open(1, "term");
        h.run(Action::FocusWorkspaceUp);
        h.run(Action::FocusWindowOrWorkspaceUp);
        assert_eq!(
            (h.active_output().as_str(), h.focused()),
            ("LAPTOP", Some(1))
        );
    }

    fn advance() -> Action {
        Action::MruAdvance {
            direction: MruDirection::Forward,
            scope: None,
            filter: None,
        }
    }

    #[test]
    fn layout_actions_run_in_the_core() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        assert_eq!(h.focused(), Some(2));

        assert_eq!(h.run(Action::FocusColumnLeft), None);
        assert_eq!(h.focused(), Some(1));
        h.run(Action::FocusColumnRight);
        assert_eq!(h.focused(), Some(2));
    }

    #[test]
    fn platform_and_unsupported_actions_come_back() {
        let mut h = Harness::new("", &["A"]);
        h.open(7, "term");
        assert_eq!(h.run(Action::CloseWindow), Some(Action::CloseWindowById(7)));
        assert_eq!(h.run(Action::Quit(true)), Some(Action::Quit(true)));
        assert!(matches!(
            h.run(Action::Spawn(vec!["x".into()])),
            Some(Action::Spawn(_))
        ));
        assert!(matches!(
            h.run(Action::ChangeVt(2)),
            Some(Action::ChangeVt(2))
        ));
    }

    #[test]
    fn move_column_to_monitor_next_wraps_around() {
        let mut h = Harness::new("", &["A", "B"]);
        h.open(1, "term");
        assert_eq!(h.location(1).0, "A");

        h.run(Action::MoveColumnToMonitorNext);
        assert_eq!(h.location(1).0, "B");
        assert_eq!(h.active_output(), "B", "focus follows the column");

        h.run(Action::MoveColumnToMonitorNext);
        assert_eq!(h.location(1).0, "A", "wraps back to the first monitor");
    }

    #[test]
    fn move_window_to_monitor_previous() {
        let mut h = Harness::new("", &["A", "B"]);
        h.open(1, "term");
        h.run(Action::MoveWindowToMonitorPrevious);
        assert_eq!(
            h.location(1).0,
            "B",
            "previous from the first wraps to the last"
        );
    }

    #[test]
    fn move_workspace_to_monitor_by_direction() {
        let mut h = Harness::new("", &["A", "B"]);
        h.open(1, "term");
        h.run(Action::MoveWorkspaceToMonitorRight);
        assert_eq!(h.location(1).0, "B");
        h.run(Action::MoveWorkspaceToMonitorLeft);
        assert_eq!(h.location(1).0, "A");
    }

    #[test]
    fn move_workspace_to_monitor_by_reference() {
        let mut h = Harness::new(r#"workspace "chat""#, &["A", "B"]);
        h.run(Action::FocusWorkspace(WorkspaceReference::Name(
            "chat".into(),
        )));
        h.open(1, "chat");
        h.run(Action::MoveWorkspaceToMonitorByRef {
            output_name: "B".into(),
            reference: WorkspaceReference::Name("chat".into()),
        });
        assert_eq!(h.location(1).0, "B");
    }

    #[test]
    fn move_window_to_new_workspace_below() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        let (_, start_ws) = h.location(2);

        h.run(Action::MoveWindowToNewWorkspaceBelow(None, true));
        assert_eq!(h.location(2).1, start_ws + 1);
        assert_eq!(h.location(1).1, start_ws, "other windows stay");
        assert_eq!(h.focused(), Some(2), "focus=true follows the window");
    }

    #[test]
    fn move_column_to_new_workspace_above_without_focus() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.run(Action::MoveColumnToNewWorkspaceAbove(None, false));
        assert_eq!(h.location(2).1, 0, "new workspace inserted above");
        assert_eq!(h.location(1).1, 1);
        assert_eq!(h.focused(), Some(1), "focus=false stays behind");
    }

    #[test]
    fn switcher_selects_previous_window_and_confirms() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "browser");
        h.open(3, "term");

        h.run(advance());
        let switcher = h.wm.switcher.as_ref().expect("switcher opened");
        assert_eq!(
            switcher.visible().map(|e| e.id).collect::<Vec<_>>(),
            [3, 2, 1],
            "most recently used first"
        );
        assert_eq!(switcher.current(), Some(2));

        h.run(advance());
        assert_eq!(h.wm.switcher.as_ref().unwrap().current(), Some(1));

        h.run(Action::MruConfirm);
        assert!(h.wm.switcher.is_none());
        assert_eq!(h.focused(), Some(1));
    }

    #[test]
    fn quick_alt_tab_flips_between_two_windows() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        for expected in [1, 2, 1] {
            h.run(advance());
            h.run(Action::MruConfirm);
            assert_eq!(h.focused(), Some(expected));
        }
    }

    #[test]
    fn switcher_preselects_last_window_when_focus_is_outside_layout() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "browser");
        h.open(3, "term");
        // macOS focus moves to a window makiwm doesn't manage (e.g. a fullscreen browser);
        // the layout keeps 3 as the window to go back to.
        h.wm.set_focus_outside_layout(true);
        h.settle();

        h.run(advance());
        let switcher = h.wm.switcher.as_ref().expect("switcher opened");
        assert_eq!(
            switcher.visible().map(|e| e.id).collect::<Vec<_>>(),
            [3, 2, 1]
        );
        assert_eq!(
            switcher.current(),
            Some(3),
            "the window used last, not the one before it"
        );

        h.run(Action::MruConfirm);
        assert_eq!(h.focused(), Some(3));
        assert!(!h.wm.is_focus_outside_layout());
        assert!(
            h.wm.take_refocus_request(),
            "3 is already the layout's focus, so the platform must focus it explicitly"
        );
        assert!(!h.wm.take_refocus_request(), "the request is taken once");
    }

    #[test]
    fn switcher_picking_another_window_from_outside_layout() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.wm.set_focus_outside_layout(true);
        h.settle();

        h.run(advance());
        h.run(advance());
        h.run(Action::MruConfirm);
        assert_eq!(h.focused(), Some(1));
        assert!(!h.wm.is_focus_outside_layout());
    }

    #[test]
    fn switcher_without_outside_focus_needs_no_refocus() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.run(advance());
        h.run(Action::MruConfirm);
        assert_eq!(h.focused(), Some(1));
        assert!(!h.wm.take_refocus_request());
    }

    #[test]
    fn focus_window_previous_from_outside_layout_returns_to_last_window() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.wm.set_focus_outside_layout(true);
        h.settle();

        h.run(Action::FocusWindowPrevious(MruScope::All, MruFilter::All));
        assert_eq!(h.focused(), Some(2), "back to the window used last");
        assert!(h.wm.take_refocus_request());
    }

    #[test]
    fn time_outside_layout_counts_as_leaving_the_window() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        let before = h.wm.focus_history.stamp(2);
        h.wm.set_focus_outside_layout(true);
        h.settle();
        h.wm.set_focus_outside_layout(false);
        h.settle();
        assert!(
            h.wm.focus_history.stamp(2) > before,
            "coming back to 2 from outside restamps it"
        );
    }

    fn columns(h: &Harness) -> Vec<Vec<u64>> {
        h.wm.layout
            .active_workspace()
            .unwrap()
            .scrolling()
            .columns()
            .map(|c| c.tiles().map(|(t, _)| *t.window().id()).collect())
            .collect()
    }

    #[test]
    fn minimized_window_stays_in_the_switcher_and_comes_back_to_its_spot() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "web");
        h.open(3, "chat");
        h.wm.layout.activate_window(&2);
        h.settle();
        h.wm.layout.activate_window(&3);
        h.settle();

        assert!(h.wm.set_away(2, AwayReason::Minimized));
        h.settle();
        assert!(!h.wm.layout.has_window(&2));
        assert_eq!(h.focused(), Some(3));

        h.run(advance());
        let sw = h.wm.switcher.as_ref().unwrap();
        assert_eq!(sw.visible().map(|e| e.id).collect::<Vec<_>>(), [3, 2, 1]);
        assert_eq!(
            sw.visible().find(|e| e.id == 2).unwrap().away,
            Some(AwayReason::Minimized)
        );
        assert_eq!(sw.current(), Some(2), "keeps its place in the recent order");
        // Same workspace as before it left, so it's listed in workspace scope too.
        assert!(
            sw.visible()
                .find(|e| e.id == 2)
                .unwrap()
                .on_current_workspace
        );

        h.run(Action::MruConfirm);
        assert_eq!(h.wm.take_restore_request(), Some(2));
        assert_eq!(h.wm.take_restore_request(), None);
        assert_eq!(h.focused(), Some(3), "the platform brings it back first");

        // It comes back as a new window at the end, then returns to where it was.
        h.open(2, "web");
        let away = h.wm.take_away(2).expect("still listed as away");
        h.wm.return_to_spot(2, away.spot.as_ref().unwrap(), &h.config, h.now);
        h.settle();
        assert_eq!(columns(&h), [vec![1], vec![2], vec![3]]);
        assert_eq!(h.focused(), Some(2));
        assert!(h.wm.away.is_empty());
    }

    #[test]
    fn full_screen_window_is_the_current_one_while_focused() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "web");
        h.wm.set_away(2, AwayReason::Fullscreen);
        h.wm.set_focus_outside_layout(true);
        h.wm.set_outside_window(Some(2));
        h.settle();
        assert_eq!(h.wm.current_window(), Some(2));

        // Option+Tab from the full-screen window goes back to the tiled one.
        h.run(advance());
        let sw = h.wm.switcher.as_ref().unwrap();
        assert_eq!(sw.visible().map(|e| e.id).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(sw.current(), Some(1));
        h.run(Action::MruConfirm);
        assert_eq!(h.wm.take_restore_request(), None);
        assert!(h.wm.take_refocus_request());

        // Closing it while away drops it from the switcher for good.
        h.wm.remove_window(2);
        assert!(h.wm.away.is_empty());
        assert_eq!(h.wm.current_window(), Some(1));
    }

    #[test]
    fn windows_found_away_are_listed_without_a_spot() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        let away = AwayWindow {
            reason: AwayReason::Hidden,
            pid: 7,
            app_id: Some("notes".into()),
            title: "Notes".into(),
            size: Size::from((800, 600)),
            spot: None,
        };
        h.wm.add_away(5, away.clone());
        // Seen again (say, minimized while its app was hidden): the reason follows.
        h.wm.add_away(
            5,
            AwayWindow {
                reason: AwayReason::Minimized,
                ..away.clone()
            },
        );
        // A window in the layout is never listed as away.
        h.wm.add_away(1, away);
        assert_eq!(h.wm.away.len(), 1);
        assert_eq!(h.wm.away[&5].reason, AwayReason::Minimized);

        h.run(advance());
        let sw = h.wm.switcher.as_ref().unwrap();
        assert_eq!(sw.visible().map(|e| e.id).collect::<Vec<_>>(), [1, 5]);
        let entry = sw.visible().find(|e| e.id == 5).unwrap();
        assert!(!entry.on_current_output && !entry.on_current_workspace);
    }

    #[test]
    fn switcher_cancel_keeps_focus() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.run(advance());
        h.run(Action::MruCancel);
        assert!(h.wm.switcher.is_none());
        assert_eq!(h.focused(), Some(2));
    }

    #[test]
    fn switcher_workspace_scope_and_close_current() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.run(Action::FocusWorkspaceDown);
        h.open(2, "term");
        h.open(3, "term");

        h.run(Action::MruAdvance {
            direction: MruDirection::Forward,
            scope: Some(MruScope::Workspace),
            filter: None,
        });
        let switcher = h.wm.switcher.as_ref().unwrap();
        assert_eq!(switcher.visible().map(|e| e.id).collect::<Vec<_>>(), [3, 2]);
        assert_eq!(
            h.run(Action::MruCloseCurrentWindow),
            Some(Action::CloseWindowById(2))
        );

        // The platform closes it; the switcher drops it and stays open.
        h.wm.remove_window(2);
        let switcher = h.wm.switcher.as_ref().unwrap();
        assert_eq!(switcher.visible().map(|e| e.id).collect::<Vec<_>>(), [3]);

        h.run(Action::MruCancel);
        h.run(advance());
        assert_eq!(
            h.wm.switcher.as_ref().unwrap().scope(),
            MruScope::All,
            "reopens showing every window"
        );
    }

    #[test]
    fn switcher_keeps_its_scope_when_configured() {
        let mut h = Harness::new("macos { switcher-keep-scope true; }", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.run(advance());
        h.run(Action::MruSetScope(MruScope::Output));
        h.run(Action::MruCancel);
        h.run(advance());
        assert_eq!(
            h.wm.switcher.as_ref().unwrap().scope(),
            MruScope::Output,
            "reopens with the last scope"
        );
        h.run(Action::MruCancel);
        // A bind's own scope still wins.
        h.run(Action::MruAdvance {
            direction: MruDirection::Forward,
            scope: Some(MruScope::All),
            filter: None,
        });
        assert_eq!(h.wm.switcher.as_ref().unwrap().scope(), MruScope::All);
    }

    #[test]
    fn switcher_off_does_nothing() {
        let mut h = Harness::new("recent-windows { off; }", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.run(advance());
        assert!(h.wm.switcher.is_none());
    }

    #[test]
    fn focus_window_previous_toggles_and_filters_by_app() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "browser");
        h.open(3, "term");

        h.run(Action::FocusWindowPrevious(MruScope::All, MruFilter::All));
        assert_eq!(h.focused(), Some(2));
        h.run(Action::FocusWindowPrevious(MruScope::All, MruFilter::All));
        assert_eq!(h.focused(), Some(3));

        h.run(Action::FocusWindowPrevious(MruScope::All, MruFilter::AppId));
        assert_eq!(h.focused(), Some(1), "skips the browser");
    }

    #[test]
    fn focus_debounce_keeps_passing_windows_out_of_the_order() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.open(3, "term");

        // Sweep left past 2 to 1 within the debounce; 2 must not count as recently used.
        let fast = |h: &mut Harness, action| {
            h.wm.dispatch(action, &h.config, h.now);
            h.wm.layout.refresh(true);
            h.now += Duration::from_millis(10);
            h.wm.track_focus(&h.config, h.now);
        };
        fast(&mut h, Action::FocusColumnLeft);
        fast(&mut h, Action::FocusColumnLeft);
        assert_eq!(h.focused(), Some(1));

        h.run(advance());
        let order: Vec<u64> =
            h.wm.switcher
                .as_ref()
                .unwrap()
                .visible()
                .map(|e| e.id)
                .collect();
        assert_eq!(order, [1, 3, 2]);
    }

    #[test]
    fn hotkey_overlay_shows_at_startup_unless_skipped() {
        let h = Harness::new("", &["A"]);
        assert!(h.wm.hotkey_overlay_open);

        let mut h = Harness::new("hotkey-overlay { skip-at-startup; }", &["A"]);
        assert!(!h.wm.hotkey_overlay_open);
        assert_eq!(h.run(Action::ShowHotkeyOverlay), None);
        assert!(h.wm.hotkey_overlay_open);
    }

    /// Two half-width columns on the first workspace and one window on the second, with the
    /// right column focused when leaving.
    fn two_columns_and_a_second_workspace() -> Harness {
        let mut h = Harness::new(
            "layout {\n    center-focused-column \"never\"\n    gaps 0\n    default-column-width { proportion 0.5; }\n}",
            &["A"],
        );
        h.open(1, "left");
        h.open(2, "right");
        h.run(Action::FocusWorkspaceDown);
        h.open(9, "other");
        h.run(Action::FocusWorkspaceUp);
        h
    }

    /// Where windows 1 and 2 are drawn, and whether they're visible.
    fn first_workspace_view(h: &Harness) -> Vec<(u64, i64, bool)> {
        let mut view: Vec<_> =
            h.wm.layout
                .window_placements()
                .into_iter()
                .filter(|p| p.id != 9)
                .map(|p| (p.id, p.rect.loc.x.round() as i64, p.visible))
                .collect();
        view.sort();
        view
    }

    #[test]
    fn returning_to_a_workspace_by_keybind_keeps_its_view() {
        let mut h = two_columns_and_a_second_workspace();
        let before = first_workspace_view(&h);
        assert!(before.iter().all(|&(_, _, visible)| visible));

        h.run(Action::FocusWorkspaceDown);
        assert_eq!(h.focused(), Some(9));
        h.run(Action::FocusWorkspaceUp);
        assert_eq!(h.focused(), Some(2));
        assert_eq!(first_workspace_view(&h), before);
    }

    #[test]
    fn returning_to_a_workspace_by_activating_a_window_keeps_its_view() {
        for (leave_on, come_back_to) in [(2, 2), (1, 2), (2, 1)] {
            let mut h = two_columns_and_a_second_workspace();
            h.wm.layout.activate_window(&leave_on);
            h.settle();
            let before = first_workspace_view(&h);

            // Cmd-Tab away and back: the daemon activates the app's focused window.
            h.wm.layout.activate_window(&9);
            h.settle();
            h.wm.layout.activate_window(&come_back_to);
            h.settle();
            assert_eq!(h.focused(), Some(come_back_to));
            assert_eq!(
                first_workspace_view(&h),
                before,
                "left on {leave_on}, came back to {come_back_to}"
            );
        }
    }

    #[test]
    fn returning_to_a_workspace_through_the_switcher_keeps_its_view() {
        let mut h = two_columns_and_a_second_workspace();
        let before = first_workspace_view(&h);
        h.wm.layout.activate_window(&9);
        h.settle();

        h.run(advance());
        h.run(Action::MruConfirm);
        assert_eq!(h.focused(), Some(2));
        assert_eq!(first_workspace_view(&h), before);
    }

    #[test]
    fn move_column_to_index_is_one_based() {
        let mut h = Harness::new("", &["A"]);
        for id in 1..=4 {
            h.open(id, "term");
        }
        let order = |h: &Harness| -> Vec<u64> {
            let ws = h.wm.layout.active_workspace().unwrap();
            ws.scrolling()
                .columns()
                .flat_map(|c| c.tiles().map(|(t, _)| *t.window().id()).collect::<Vec<_>>())
                .collect()
        };
        h.wm.layout.activate_window(&1);
        h.run(Action::MoveColumnToIndex(3, true));
        assert_eq!(order(&h), vec![2, 3, 1, 4]);
        h.run(Action::MoveColumnToIndex(1, true));
        assert_eq!(order(&h), vec![1, 2, 3, 4]);
    }

    #[test]
    fn workspace_switches_are_instant_without_direct_moves() {
        // (mode, direct window moves, switch animated)
        let cases = [
            ("auto", false, false),
            ("auto", true, true),
            ("animated", false, true),
            ("instant", true, false),
        ];
        for (mode, sa, animated) in cases {
            let config =
                Config::parse_mem(&format!("macos {{ workspace-switch \"{mode}\"; }}")).unwrap();
            // A clock that lets animations run, unlike the harness.
            let mut h = Harness::new("", &[]);
            h.wm = Wm::new(Clock::with_time(Duration::ZERO), &config);
            h.wm.apply_config(&config, sa);
            let geo = Rectangle::new((0, 0).into(), (1000, 800).into());
            h.wm.add_output(Output::new("A", geo, 1.0), None);
            h.config = config;
            // A window, so there is a second (empty) workspace to switch to.
            h.open(1, "term");
            let wm = &mut h.wm;
            wm.dispatch(Action::FocusWorkspaceDown, &h.config, h.now);
            // The clock doesn't move: an animated switch stays at its start, an instant one is
            // already done.
            wm.layout.advance_animations();
            // Mid-switch, the rendered position is still between the two workspaces.
            let render_idx = wm
                .layout
                .active_monitor_ref()
                .unwrap()
                .workspace_render_idx();
            assert_eq!(
                render_idx < 1.0,
                animated,
                "workspace-switch {mode:?}, direct moves {sa}: render idx {render_idx}"
            );
        }
    }

    #[test]
    fn tabbed_columns_have_a_tab_indicator() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.run(Action::ConsumeOrExpelWindowLeft);
        assert!(h.wm.layout.tab_indicator_placements().is_empty());

        h.run(Action::SetColumnDisplay(niri_ipc::ColumnDisplay::Tabbed));
        let tabs = h.wm.layout.tab_indicator_placements();
        assert_eq!(tabs.len(), 2);
        // Window 2 was consumed last and stays focused.
        assert_eq!(
            tabs.iter().map(|t| t.is_active_tab).collect::<Vec<_>>(),
            vec![false, true]
        );
        // Default position: a vertical strip just left of the column.
        let column_x =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 2)
                .unwrap()
                .rect
                .loc
                .x;
        for tab in &tabs {
            assert!(tab.rect.loc.x + tab.rect.size.w <= column_x);
            assert!(tab.rect.size.h > tab.rect.size.w);
        }

        h.run(Action::FocusWorkspaceDown);
        assert!(h.wm.layout.tab_indicator_placements().is_empty());
    }

    #[test]
    fn tab_indicator_honors_config_and_active_tab_changes() {
        let mut h = Harness::new(
            r#"
            layout {
                tab-indicator {
                    hide-when-single-tab
                    position "top"
                }
            }
            "#,
            &["A"],
        );
        h.open(1, "term");
        h.run(Action::SetColumnDisplay(niri_ipc::ColumnDisplay::Tabbed));
        assert!(
            h.wm.layout.tab_indicator_placements().is_empty(),
            "single tab hidden when hide-when-single-tab is set"
        );

        h.open(2, "term");
        h.run(Action::ConsumeOrExpelWindowLeft);
        let tabs = h.wm.layout.tab_indicator_placements();
        assert_eq!(tabs.len(), 2);
        assert_eq!(
            tabs.iter().map(|t| t.is_active_tab).collect::<Vec<_>>(),
            vec![false, true]
        );
        // Top position: horizontal bars above the column.
        let column_y =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 2)
                .unwrap()
                .rect
                .loc
                .y;
        for tab in &tabs {
            assert!(tab.rect.loc.y + tab.rect.size.h <= column_y);
            assert!(tab.rect.size.w > tab.rect.size.h);
        }

        h.run(Action::FocusWindowUp);
        let tabs = h.wm.layout.tab_indicator_placements();
        assert_eq!(
            tabs.iter().map(|t| t.is_active_tab).collect::<Vec<_>>(),
            vec![true, false]
        );

        h.run(Action::FullscreenWindow);
        h.wm.layout.update_window(&1, None);
        h.settle();
        assert!(
            h.wm.layout.tab_indicator_placements().is_empty(),
            "tab indicator hides while the column is fullscreen"
        );

        h.run(Action::FullscreenWindow);
        h.wm.layout.update_window(&1, None);
        h.settle();
        assert_eq!(h.wm.layout.tab_indicator_placements().len(), 2);
    }

    #[test]
    fn tab_indicator_off_produces_no_placements() {
        let mut h = Harness::new("layout {\n tab-indicator {\n off\n }\n}", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        h.run(Action::ConsumeOrExpelWindowLeft);
        h.run(Action::SetColumnDisplay(niri_ipc::ColumnDisplay::Tabbed));
        assert!(h.wm.layout.tab_indicator_placements().is_empty());
    }

    #[test]
    fn interactive_move_produces_an_insert_hint_placement() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "term");
        assert!(h.wm.layout.insert_hint_placement().is_none());

        let out = h.wm.outputs.get("A").unwrap().clone();
        assert!(h
            .wm
            .layout
            .interactive_move_begin(2, &out, (600.0, 400.0).into()));
        h.wm.layout
            .interactive_move_update(&2, (200.0, 400.0).into(), out, (200.0, 400.0).into());
        h.settle();
        let hint =
            h.wm.layout
                .insert_hint_placement()
                .expect("dragging a tiled window produces an insert hint");
        assert_eq!(hint.output_name, "A");
        assert!(hint.rect.size.w > 0.0 && hint.rect.size.h > 0.0);

        h.wm.layout.interactive_move_end(&2);
        h.settle();
        assert!(h.wm.layout.insert_hint_placement().is_none());
    }

    #[test]
    fn urgent_windows_set_unset_toggle_and_clear_on_focus() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        h.open(2, "chat");
        assert_eq!(h.focused(), Some(2));

        // Marking an unfocused window urgent sets urgency on the window and its workspace.
        h.run(Action::SetWindowUrgent(1));
        assert!(h.wm.is_urgent(1));
        assert!(h.wm.layout.active_workspace().unwrap().is_urgent());

        // Toggle flips it off and back on.
        h.run(Action::ToggleWindowUrgent(1));
        assert!(!h.wm.is_urgent(1));
        assert!(!h.wm.layout.active_workspace().unwrap().is_urgent());
        h.run(Action::ToggleWindowUrgent(1));
        assert!(h.wm.is_urgent(1));

        // Tab indicator carries the urgent flag for urgent tabs.
        h.run(Action::ConsumeOrExpelWindowLeft);
        h.run(Action::SetColumnDisplay(niri_ipc::ColumnDisplay::Tabbed));
        let tabs = h.wm.layout.tab_indicator_placements();
        assert_eq!(
            tabs.iter().map(|t| t.is_urgent).collect::<Vec<_>>(),
            vec![true, false]
        );

        // Moving focus onto the urgent window clears its urgency.
        h.run(Action::FocusWindowUp);
        assert_eq!(h.focused(), Some(1));
        assert!(!h.wm.is_urgent(1));
        assert!(!h.wm.layout.active_workspace().unwrap().is_urgent());

        // Unset on an already non-urgent or unknown window is a no-op.
        h.run(Action::SetWindowUrgent(999));
        assert!(!h.wm.is_urgent(999));
        h.run(Action::UnsetWindowUrgent(1));
        assert!(!h.wm.is_urgent(1));
    }

    #[test]
    fn adopt_window_rules_apply_output_workspace_floating_sizes_and_focus() {
        let mut h = Harness::new(
            r#"
            workspace "chat" { open-on-output "A"; }
            window-rule {
                match app-id="^chat$"
                open-on-workspace "chat"
            }
            window-rule {
                match app-id="^notes$"
                open-on-output "B"
            }
            window-rule {
                match app-id="^calc$"
                open-floating true
                open-focused false
            }
            window-rule {
                match app-id="^wide$"
                default-column-width { proportion 0.75; }
            }
            "#,
            &["A", "B"],
        );

        // First normal window on A's active workspace.
        h.adopt(1, "term", "Terminal", false, false);
        assert_eq!(h.focused(), Some(1));

        // Rule open-on-workspace "chat".
        h.adopt(2, "chat", "Slack", false, false);
        let (_, ws_chat) = h.wm.layout.find_workspace_by_name("chat").unwrap();
        assert!(ws_chat.has_window(&2));

        // Rule open-on-output "B".
        h.adopt(3, "notes", "Obsidian", false, false);
        assert_eq!(h.location(3).0, "B");

        // Rule open-floating true + open-focused false keeps focus on previous window.
        h.run(Action::FocusMonitorLeft);
        let before = h.focused();
        h.adopt(4, "calc", "Calculator", false, false);
        let p4 =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 4)
                .unwrap();
        assert!(p4.is_floating);
        assert_eq!(
            h.focused(),
            before,
            "open-focused false keeps previous focus"
        );

        // Dialogs default to floating even without an explicit window-rule.
        h.adopt(5, "dialog-app", "Save As", true, false);
        let p5 =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 5)
                .unwrap();
        assert!(p5.is_floating);

        // Rule default-column-width { proportion 0.75; } pre-sizes the window (~75% of 1000).
        h.adopt(6, "wide", "Editor", false, false);
        let p6 =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 6)
                .unwrap();
        assert!(p6.rect.size.w > 700.0 && p6.rect.size.w < 780.0);
    }

    #[test]
    fn adopt_window_rules_open_maximized_and_fullscreen() {
        let mut h = Harness::new(
            r#"
            window-rule {
                match app-id="^max$"
                open-maximized true
            }
            window-rule {
                match app-id="^fs$"
                open-fullscreen true
            }
            "#,
            &["A"],
        );

        h.adopt(1, "max", "Browser", false, false);
        let p1 =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 1)
                .unwrap();
        assert!(p1.rect.size.w > 950.0, "open-maximized fills output width");

        h.adopt(2, "fs", "Player", false, false);
        h.wm.layout.update_window(&2, None);
        h.settle();
        let p2 =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 2)
                .unwrap();
        assert!(p2.is_fullscreen, "open-fullscreen enters fullscreen mode");
    }

    #[test]
    fn hit_placement_and_resize_edges_pick_topmost_window_and_quadrant() {
        let mut h = Harness::new("", &["A"]);
        h.open(1, "term");
        let placements = h.wm.layout.window_placements();
        let p = &placements[0];
        let hit = hit_placement(&placements, p.rect.loc.x + 10.0, p.rect.loc.y + 10.0).unwrap();
        assert_eq!(hit.id, 1);
        assert!(hit_placement(&placements, -50.0, -50.0).is_none());

        let tl = resize_edges_for_point(p.rect, p.rect.loc.x + 5.0, p.rect.loc.y + 5.0);
        assert_eq!(tl, ResizeEdge::LEFT | ResizeEdge::TOP);
        let br = resize_edges_for_point(
            p.rect,
            p.rect.loc.x + p.rect.size.w - 5.0,
            p.rect.loc.y + p.rect.size.h - 5.0,
        );
        assert_eq!(br, ResizeEdge::RIGHT | ResizeEdge::BOTTOM);
    }

    #[test]
    fn warp_mouse_to_focus_modes() {
        use niri_config::input::WarpMouseToFocusMode as Mode;
        let rect = Rectangle::new((100.0, 100.0).into(), (400.0, 300.0).into());
        let inside = (150.0, 120.0);
        // Default: inside stays; outside only horizontally centers x and keeps y.
        assert_eq!(warp_target(None, rect, inside), None);
        assert_eq!(
            warp_target(None, rect, (900.0, 120.0)),
            Some((300.0, 120.0))
        );
        assert_eq!(
            warp_target(None, rect, (900.0, 900.0)),
            Some((300.0, 250.0))
        );
        // center-xy: inside stays, outside centers both axes.
        assert_eq!(warp_target(Some(Mode::CenterXy), rect, inside), None);
        assert_eq!(
            warp_target(Some(Mode::CenterXy), rect, (900.0, 120.0)),
            Some((300.0, 250.0))
        );
        // center-xy-always: always centers.
        assert_eq!(
            warp_target(Some(Mode::CenterXyAlways), rect, inside),
            Some((300.0, 250.0))
        );
    }

    #[test]
    fn focus_follows_mouse_max_scroll_amount() {
        let parse = |kdl: &str| {
            Config::parse_mem(kdl)
                .unwrap()
                .input
                .focus_follows_mouse
                .unwrap()
        };
        let any = parse("input { focus-follows-mouse; }");
        assert!(focus_follows_mouse_allows(&any, 0.9));
        let none = parse(r#"input { focus-follows-mouse max-scroll-amount="0%"; }"#);
        assert!(focus_follows_mouse_allows(&none, 0.0));
        assert!(!focus_follows_mouse_allows(&none, 0.1));

        // Three 400 pt columns on a 1000 pt display: the third is cut off, so focusing it
        // scrolls the view; the second is fully visible.
        let mut h = Harness::new("", &["A"]);
        h.open(1, "a");
        h.open(2, "b");
        h.open(3, "c");
        h.run(Action::FocusColumnFirst);
        assert_eq!(h.wm.layout.scroll_amount_to_activate(&2), 0.0);
        let to_third = h.wm.layout.scroll_amount_to_activate(&3);
        assert!(to_third > 0.0, "{to_third}");
        assert!(focus_follows_mouse_allows(&none, 0.0));
        assert!(!focus_follows_mouse_allows(&none, to_third));
    }

    #[test]
    fn empty_workspace_focus_ignores_echoes_from_previous_window() {
        let mut tracker = FocusSyncTracker::default();
        let t0 = Instant::now();
        tracker.record_empty_focus(t0, Some(10));

        let prev_win = FocusTarget {
            window_id: 10,
            pid: 200,
            workspace_id: Some(1),
            output_name: Some("A".into()),
        };
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(50), &prev_win),
            ExternalFocusAction::Ignore
        );
        // A different window (e.g. user Cmd-Tabs to another app) is still followed immediately.
        let other_win = FocusTarget {
            window_id: 30,
            pid: 300,
            workspace_id: Some(1),
            output_name: Some("A".into()),
        };
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(60), &other_win),
            ExternalFocusAction::Follow
        );
        // After PENDING_TIMEOUT, returning to the previous window is allowed again.
        assert_eq!(
            tracker.on_external_focus(
                t0 + FocusSyncTracker::PENDING_TIMEOUT + Duration::from_millis(1),
                &prev_win
            ),
            ExternalFocusAction::Follow
        );
    }

    #[test]
    fn focus_tracker_blocks_same_app_and_cross_workspace_echoes_and_allows_cmd_tab() {
        let mut tracker = FocusSyncTracker::default();
        let t0 = Instant::now();
        let target = FocusTarget {
            window_id: 20,
            pid: 100,
            workspace_id: Some(1),
            output_name: Some("A".into()),
        };
        tracker.record_request(t0, target.clone(), Some(10));

        // 1. Stale notification from the window we just left is ignored.
        let prev_win = FocusTarget {
            window_id: 10,
            pid: 200,
            workspace_id: Some(1),
            output_name: Some("A".into()),
        };
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(20), &prev_win),
            ExternalFocusAction::Ignore
        );

        // 2. Same app activates its *other* window on workspace 2 while our request is in flight:
        //    re-assert our window once, then ignore repeats.
        let same_app_other_ws = FocusTarget {
            window_id: 21,
            pid: 100,
            workspace_id: Some(2),
            output_name: Some("A".into()),
        };
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(80), &same_app_other_ws),
            ExternalFocusAction::Reassert(20)
        );
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(120), &same_app_other_ws),
            ExternalFocusAction::Ignore
        );

        // 3. macOS confirms our target window (even after >200ms, e.g. slow Electron app).
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(350), &target),
            ExternalFocusAction::Confirmed
        );

        // 4. Late same-app bounce to another workspace within ECHO_GUARD still re-asserts once.
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(500), &same_app_other_ws),
            ExternalFocusAction::Reassert(20)
        );

        // 5. Genuine Cmd-Tab to a *different* app on workspace 2 after confirmation follows.
        let cmd_tab_app = FocusTarget {
            window_id: 99,
            pid: 300,
            workspace_id: Some(2),
            output_name: Some("A".into()),
        };
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(520), &cmd_tab_app),
            ExternalFocusAction::Follow
        );

        // 6. After ECHO_GUARD expires, even another window of the same app is followed.
        assert_eq!(
            tracker.on_external_focus(t0 + Duration::from_millis(900), &same_app_other_ws),
            ExternalFocusAction::Follow
        );
    }

    fn target(window_id: u64, pid: i32, ws: u64) -> FocusTarget {
        FocusTarget {
            window_id,
            pid,
            workspace_id: Some(ws),
            output_name: Some("A".into()),
        }
    }

    #[test]
    fn focus_guard_lasts_through_a_space_change() {
        let mut tracker = FocusSyncTracker::default();
        let t0 = Instant::now();
        tracker.record_request(t0, target(20, 100, 1), Some(10));
        let ms = |n| t0 + Duration::from_millis(n);
        tracker.note_space_change(ms(600));
        assert_eq!(tracker.pending_pid(ms(1200)), Some(100));
        // Past the 750 ms base timeout, but the slide only just ended: still an echo.
        assert_eq!(
            tracker.on_external_focus(ms(1200), &target(21, 100, 2)),
            ExternalFocusAction::Reassert(20)
        );
        assert_eq!(
            tracker.on_external_focus(ms(1400), &target(20, 100, 1)),
            ExternalFocusAction::Confirmed
        );
        // A Space change after the guard ran out doesn't bring it back.
        tracker.record_request(ms(2000), target(30, 300, 1), Some(20));
        tracker.note_space_change(ms(3000));
        assert_eq!(tracker.pending_pid(ms(3001)), None);
    }

    #[test]
    fn focus_guard_grows_for_apps_that_confirm_late() {
        let mut tracker = FocusSyncTracker::default();
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        tracker.record_request(t0, target(20, 100, 1), Some(10));
        // Confirmed after the guard ran out: not a user's focus change, just slow.
        assert_eq!(
            tracker.on_external_focus(ms(1200), &target(20, 100, 1)),
            ExternalFocusAction::Confirmed
        );
        assert_eq!(tracker.timeout_for(100), Duration::from_millis(1800));
        assert_eq!(tracker.timeout_for(999), FocusSyncTracker::PENDING_TIMEOUT);

        // The next request to that app waits long enough.
        tracker.record_request(ms(5000), target(22, 100, 2), Some(20));
        assert_eq!(
            tracker.on_external_focus(ms(6200), &target(20, 100, 1)),
            ExternalFocusAction::Ignore
        );
        assert_eq!(
            tracker.on_external_focus(ms(6300), &target(21, 100, 1)),
            ExternalFocusAction::Reassert(22)
        );

        // A late notification for another window is a real change, not a confirmation.
        let mut tracker = FocusSyncTracker::default();
        tracker.record_request(t0, target(20, 100, 1), Some(10));
        assert_eq!(
            tracker.on_external_focus(ms(1200), &target(40, 400, 1)),
            ExternalFocusAction::Follow
        );
        assert_eq!(
            tracker.on_external_focus(ms(1300), &target(20, 100, 1)),
            ExternalFocusAction::Follow
        );
        // Capped, however slow.
        tracker.record_request(ms(2000), target(50, 500, 1), None);
        assert_eq!(
            tracker.on_external_focus(ms(5900), &target(50, 500, 1)),
            ExternalFocusAction::Confirmed
        );
        assert_eq!(tracker.timeout_for(500), FocusSyncTracker::MAX_TIMEOUT);
    }

    #[test]
    fn focus_changes_after_user_input_are_never_overridden() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);

        // Cmd+Tab to another workspace's window while makiwm's request is in flight.
        let mut tracker = FocusSyncTracker::default();
        tracker.record_request(t0, target(20, 100, 1), Some(10));
        tracker.note_user_input(ms(100));
        assert_eq!(
            tracker.on_external_focus(ms(200), &target(21, 100, 2)),
            ExternalFocusAction::Follow
        );

        // A click on the previous window after the request was confirmed.
        let mut tracker = FocusSyncTracker::default();
        tracker.record_request(t0, target(20, 100, 1), Some(10));
        assert_eq!(
            tracker.on_external_focus(ms(100), &target(20, 100, 1)),
            ExternalFocusAction::Confirmed
        );
        tracker.note_user_input(ms(300));
        assert_eq!(
            tracker.on_external_focus(ms(350), &target(21, 100, 2)),
            ExternalFocusAction::Follow
        );

        // Input from before the request doesn't count.
        let mut tracker = FocusSyncTracker::default();
        tracker.note_user_input(t0);
        tracker.record_request(ms(10), target(20, 100, 1), Some(10));
        assert_eq!(
            tracker.on_external_focus(ms(100), &target(21, 100, 2)),
            ExternalFocusAction::Reassert(20)
        );

        // Switching to an empty workspace, then clicking the window left behind.
        let mut tracker = FocusSyncTracker::default();
        tracker.record_empty_focus(t0, Some(10));
        tracker.note_user_input(ms(100));
        assert_eq!(
            tracker.on_external_focus(ms(150), &target(10, 200, 1)),
            ExternalFocusAction::Follow
        );
    }

    #[test]
    fn h_l_only_move_horizontally_and_j_k_only_move_within_column() {
        let mut h = Harness::new("", &["A", "B"]);
        h.open(1, "left");
        h.open(2, "right-top");
        h.open(3, "right-bot");
        // Put window 3 below window 2 in the second column.
        h.run(Action::ConsumeOrExpelWindowLeft);
        // Add a window on workspace 2 and on monitor B to ensure H/L/J/K never cross them.
        h.run(Action::FocusWorkspaceDown);
        h.open(9, "ws2");
        h.run(Action::FocusWorkspaceUp);
        h.run(Action::FocusMonitorRight);
        h.open(10, "monB");
        h.run(Action::FocusMonitorLeft);

        // Start on column 1 (single window 1).
        h.run(Action::FocusColumnFirst);
        assert_eq!(h.focused(), Some(1));
        // H at first column is a no-op (never changes workspace or monitor).
        h.run(Action::FocusColumnLeft);
        assert_eq!(h.focused(), Some(1));
        // J and K in a single-window column are no-ops (never change column or workspace).
        h.run(Action::FocusWindowDown);
        assert_eq!(h.focused(), Some(1));
        h.run(Action::FocusWindowUp);
        assert_eq!(h.focused(), Some(1));

        // L moves to column 2; L again at last column is a no-op (never crosses to monitor B).
        h.run(Action::FocusColumnRight);
        let col2_initial = h.focused().unwrap();
        assert!(col2_initial == 2 || col2_initial == 3);
        h.run(Action::FocusColumnRight);
        assert_eq!(h.focused(), Some(col2_initial));

        // J/K move strictly between windows 2 and 3 inside column 2.
        h.run(Action::FocusWindowUp);
        assert_eq!(h.focused(), Some(2));
        h.run(Action::FocusWindowUp);
        assert_eq!(h.focused(), Some(2));
        h.run(Action::FocusWindowDown);
        assert_eq!(h.focused(), Some(3));
        h.run(Action::FocusWindowDown);
        assert_eq!(h.focused(), Some(3));
    }

    #[test]
    fn sync_floating_frame_tracks_titlebar_drags_resizes_borders_and_monitor_changes() {
        // Test with border enabled (width 4) and a non-zero top working-area inset (menu bar)
        // so both border offset and working-area origin math are verified to the exact pixel.
        let mut h = Harness::new(
            "layout {\n    border {\n        on\n        width 4\n    }\n}",
            &["A", "B"],
        );
        let out_a = h.wm.outputs.get("A").unwrap().clone();
        out_a.set_working_area(Rectangle::new((0, 38).into(), (1000, 762).into()));
        h.wm.layout.update_output_size(&out_a);
        let out_b = h.wm.outputs.get("B").unwrap().clone();
        out_b.set_working_area(Rectangle::new((1000, 38).into(), (1000, 762).into()));
        h.wm.layout.update_output_size(&out_b);

        h.open(1, "kitty");
        // Tiled windows are ignored by sync_floating_frame.
        assert!(!h.wm.sync_floating_frame(
            1,
            Rectangle::new((200.0, 200.0).into(), (400.0, 500.0).into()),
            Some(&out_a),
        ));

        // Option+V: toggle floating.
        h.run(Action::ToggleWindowFloating);
        assert!(h
            .wm
            .layout
            .find_window_and_output(&1)
            .unwrap()
            .0
            .is_floating());

        // Drag titlebar to (120, 140) on display A -> placement (and thus focus ring/border)
        // must land on the exact dragged frame.
        let dragged = Rectangle::new((120.0, 140.0).into(), (400.0, 600.0).into());
        assert!(h.wm.sync_floating_frame(1, dragged, Some(&out_a)));
        h.wm.layout.refresh(true);
        let p =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 1)
                .unwrap();
        assert_eq!(p.output_name, "A");
        assert!(
            (p.rect.loc.x - 120.0).abs() <= 0.5,
            "got x={}",
            p.rect.loc.x
        );
        assert!(
            (p.rect.loc.y - 140.0).abs() <= 0.5,
            "got y={}",
            p.rect.loc.y
        );
        assert!((p.rect.size.w - 400.0).abs() <= 0.5);
        assert!((p.rect.size.h - 600.0).abs() <= 0.5);

        // Resize from top-left edge: both origin and size change together.
        let resized = Rectangle::new((90.0, 110.0).into(), (430.0, 630.0).into());
        assert!(h.wm.sync_floating_frame(1, resized, Some(&out_a)));
        h.wm.layout.refresh(true);
        let p =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 1)
                .unwrap();
        assert!((p.rect.loc.x - 90.0).abs() <= 0.5, "got x={}", p.rect.loc.x);
        assert!(
            (p.rect.loc.y - 110.0).abs() <= 0.5,
            "got y={}",
            p.rect.loc.y
        );
        assert!((p.rect.size.w - 430.0).abs() <= 0.5);
        assert!((p.rect.size.h - 630.0).abs() <= 0.5);

        // Drag floating window onto monitor B at global (1250, 180).
        let on_b = Rectangle::new((1250.0, 180.0).into(), (430.0, 630.0).into());
        assert!(h.wm.sync_floating_frame(1, on_b, Some(&out_b)));
        h.wm.layout.refresh(true);
        let p =
            h.wm.layout
                .window_placements()
                .into_iter()
                .find(|p| p.id == 1)
                .unwrap();
        assert_eq!(p.output_name, "B");
        assert!(
            (p.rect.loc.x - 1250.0).abs() <= 0.5,
            "got x={}",
            p.rect.loc.x
        );
        assert!(
            (p.rect.loc.y - 180.0).abs() <= 0.5,
            "got y={}",
            p.rect.loc.y
        );
    }

    #[test]
    fn focus_actions_leave_native_fullscreen_and_others_dont() {
        for action in [
            Action::FocusColumnLeft,
            Action::FocusColumnRight,
            Action::FocusWindowOrWorkspaceDown,
            Action::FocusWindowOrWorkspaceUp,
            Action::FocusWorkspace(WorkspaceReference::Index(3)),
            Action::FocusWindow(7),
            Action::MruConfirm,
        ] {
            assert!(leaves_native_fullscreen(&action), "{action:?}");
        }
        for action in [
            Action::ConsumeOrExpelWindowLeft,
            Action::FullscreenWindow,
            Action::CloseWindow,
            Action::MruAdvance {
                direction: MruDirection::Forward,
                scope: None,
                filter: None,
            },
            Action::ShowHotkeyOverlay,
        ] {
            assert!(!leaves_native_fullscreen(&action), "{action:?}");
        }
    }
}
