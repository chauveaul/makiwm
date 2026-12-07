//! Main `makiwm` daemon: bridges `makiwm-layout` (niri's headless scrolling layout engine),
//! `makiwm-config` (niri KDL config), `niri-ipc`, and the macOS platform layer.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use makiwm_layout::geometry::{Logical, Point, Rectangle, Size, Transform};
use makiwm_layout::{
    ActivateWindow, AddWindowTarget, AnimationSnapshot, Clock, LayoutElement, Output, ResizeEdge,
    ResolvedWindowRules, SizingMode, Transaction, WindowPlacement, WorkspaceId,
};
use niri_config::binds::Action;
use niri_config::input::ModKey;
use niri_config::macos::HideCorner;
use niri_config::output::OutputName;
use niri_config::window_rule::Match;
use niri_config::Config;
use niri_ipc::{
    Event as IpcEvent, LogicalOutput, Output as IpcOutput, Overview as IpcOverview, Reply, Request,
    Response, Window as IpcWindow, Workspace as IpcWorkspace,
};
use objc2::MainThreadMarker;

use crate::config_loader::{resolve_config_path, ConfigWatcher};
use crate::ipc::{self, IpcServer, MAKIWM_SOCKET_ENV};
use crate::platform::ax::{self, AxElement, WindowKind};
use crate::platform::banner::{self, Banner, BannerKind};
use crate::platform::displays::{self, Display};
use crate::platform::event_tap::{EventTap, TapEvent};
use crate::platform::ffi::{pid_t, CGPoint, CGRect, CGWindowID};
use crate::platform::focus;
use crate::platform::focus_ring::{DecoratedWindow, DecorationsOverlay, DecorationsStyle};
use crate::platform::gestures::{GestureEvent, TrackpadGestures};
use crate::platform::hotkey_overlay::HotkeyOverlay;
use crate::platform::keymap::BindMatcher;
use crate::platform::menubar::MenuBarIndicator;
use crate::platform::mover::WindowMover;
use crate::platform::overview::OverviewOverlay;
use crate::platform::sa::ScriptingAddition;
use crate::platform::switcher::{SwitcherCard, SwitcherOverlay, SwitcherStyle};
use crate::platform::tab_indicator::{TabIndicatorOverlay, TabIndicatorStyle};
use crate::platform::windows::{self, DiscoveredWindow, WindowEvent, WindowWatcher};
use crate::platform::{RunLoopSource, RunLoopTimer};
use crate::session::{self, LayoutSnapshot};
use crate::wm::{WindowInfo, Wm};

/// A macOS window managed by `makiwm-layout`.
#[derive(Debug)]
pub struct MacWindow {
    pub id: u64,
    pub wid: CGWindowID,
    pub pid: pid_t,
    pub element: AxElement,
    pub app_id: String,
    #[allow(dead_code)]
    pub app_name: String,
    pub title: String,
    pub kind: WindowKind,

    initial_size: Size<i32, Logical>,
    size: Cell<Size<i32, Logical>>,
    requested_size: Cell<Option<Size<i32, Logical>>>,
    sizing_mode: Cell<SizingMode>,
    pending_sizing_mode: Cell<SizingMode>,
    is_windowed_fullscreen: Cell<bool>,
    pending_windowed_fullscreen: Cell<bool>,
    animate_next_configure: Cell<bool>,
    pending_commit: Cell<bool>,
    animation_snapshot: RefCell<Option<AnimationSnapshot>>,

    is_activated: Cell<bool>,
    is_active_in_column: Cell<bool>,
    is_floating: Cell<bool>,
    is_urgent: Cell<bool>,
    ignoring_opacity_rule: Cell<bool>,
    rules_dirty: Cell<bool>,
    rules: ResolvedWindowRules,
}

impl MacWindow {
    pub fn from_discovered(w: DiscoveredWindow, config: &Config, is_at_startup: bool) -> Self {
        let sz = Size::from((
            w.frame.size.width.round().max(1.0) as i32,
            w.frame.size.height.round().max(1.0) as i32,
        ));
        let is_floating = w.kind == WindowKind::Dialog;
        let mut win = Self {
            id: w.wid as u64,
            wid: w.wid,
            pid: w.pid,
            element: w.element,
            app_id: w.app_id,
            app_name: w.app_name,
            title: w.title,
            kind: w.kind,
            initial_size: sz,
            size: Cell::new(sz),
            requested_size: Cell::new(None),
            sizing_mode: Cell::new(SizingMode::Normal),
            pending_sizing_mode: Cell::new(SizingMode::Normal),
            is_windowed_fullscreen: Cell::new(false),
            pending_windowed_fullscreen: Cell::new(false),
            animate_next_configure: Cell::new(false),
            pending_commit: Cell::new(false),
            animation_snapshot: RefCell::new(None),
            is_activated: Cell::new(false),
            is_active_in_column: Cell::new(false),
            is_floating: Cell::new(is_floating),
            is_urgent: Cell::new(false),
            ignoring_opacity_rule: Cell::new(false),
            rules_dirty: Cell::new(false),
            rules: ResolvedWindowRules::default(),
        };
        win.recompute_rules(config, is_at_startup);
        win
    }

    pub fn effective_opacity(&self) -> f32 {
        if self.ignoring_opacity_rule.get() {
            1.0
        } else {
            self.rules.opacity.unwrap_or(1.0).clamp(0.0, 1.0)
        }
    }

    pub fn toggle_opacity_rule(&self) {
        self.ignoring_opacity_rule
            .set(!self.ignoring_opacity_rule.get());
    }

    pub fn take_rules_dirty(&self) -> bool {
        self.rules_dirty.replace(false)
    }

    pub fn recompute_rules(&mut self, config: &Config, is_at_startup: bool) {
        let app_id = self.app_id.as_str();
        let title = self.title.as_str();
        let is_active = self.is_activated.get();
        let is_active_in_col = self.is_active_in_column.get();
        let is_floating = self.is_floating.get();
        let is_urgent = self.is_urgent.get();

        self.rules =
            ResolvedWindowRules::compute(&config.window_rules, is_at_startup, |m: &Match| {
                if let Some(ref re) = m.app_id {
                    if !re.0.is_match(app_id) {
                        return false;
                    }
                }
                if let Some(ref re) = m.title {
                    if !re.0.is_match(title) {
                        return false;
                    }
                }
                if let Some(v) = m.is_active {
                    if v != is_active {
                        return false;
                    }
                }
                if let Some(v) = m.is_focused {
                    if v != is_active {
                        return false;
                    }
                }
                if let Some(v) = m.is_active_in_column {
                    if v != is_active_in_col {
                        return false;
                    }
                }
                if let Some(v) = m.is_floating {
                    if v != is_floating {
                        return false;
                    }
                }
                if let Some(v) = m.is_urgent {
                    if v != is_urgent {
                        return false;
                    }
                }
                true
            });
    }

    /// Commits pending layout-requested size/mode into the element state (headless equivalent of
    /// a Wayland surface commit), capturing an `AnimationSnapshot` for smooth resize animations.
    pub fn commit_pending(&self) -> bool {
        if !self.pending_commit.replace(false) {
            return false;
        }
        let mut changed = false;

        if let Some(req) = self.requested_size.get() {
            let mut new_size = self.initial_size;
            if req.w > 0 {
                new_size.w = req.w;
            }
            if req.h > 0 {
                new_size.h = req.h;
            }
            let old_size = self.size.get();
            if old_size != new_size {
                if self.animate_next_configure.get() {
                    self.animation_snapshot.replace(Some(AnimationSnapshot {
                        size: old_size.to_f64(),
                    }));
                }
                self.size.set(new_size);
                changed = true;
            }
        }
        self.animate_next_configure.set(false);

        if self.sizing_mode.get() != self.pending_sizing_mode.get() {
            self.sizing_mode.set(self.pending_sizing_mode.get());
            changed = true;
        }
        if self.is_windowed_fullscreen.get() != self.pending_windowed_fullscreen.get() {
            self.is_windowed_fullscreen
                .set(self.pending_windowed_fullscreen.get());
            changed = true;
        }
        changed
    }
}

impl LayoutElement for MacWindow {
    type Id = u64;

    fn id(&self) -> &Self::Id {
        &self.id
    }

    fn size(&self) -> Size<i32, Logical> {
        self.size.get()
    }

    fn request_size(
        &mut self,
        size: Size<i32, Logical>,
        mode: SizingMode,
        animate: bool,
        _transaction: Option<Transaction>,
    ) {
        if self.requested_size.get() != Some(size) {
            self.requested_size.set(Some(size));
            self.animate_next_configure.set(animate);
            self.pending_commit.set(true);
        }
        if self.pending_sizing_mode.get() != mode {
            self.pending_sizing_mode.set(mode);
            self.pending_commit.set(true);
        }
        if mode.is_fullscreen() && self.pending_windowed_fullscreen.get() {
            self.pending_windowed_fullscreen.set(false);
            self.pending_commit.set(true);
        }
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
        self.pending_sizing_mode.get()
    }

    fn requested_size(&self) -> Option<Size<i32, Logical>> {
        self.requested_size.get()
    }

    fn is_windowed_fullscreen(&self) -> bool {
        self.is_windowed_fullscreen.get()
    }

    fn is_pending_windowed_fullscreen(&self) -> bool {
        self.pending_windowed_fullscreen.get()
    }

    fn request_windowed_fullscreen(&mut self, value: bool) {
        if self.pending_windowed_fullscreen.get() != value {
            self.pending_windowed_fullscreen.set(value);
            self.pending_commit.set(true);
        }
    }

    fn rules(&self) -> &ResolvedWindowRules {
        &self.rules
    }

    fn take_animation_snapshot(&mut self) -> Option<AnimationSnapshot> {
        self.animation_snapshot.borrow_mut().take()
    }

    fn set_activated(&mut self, active: bool) {
        if self.is_activated.replace(active) != active {
            self.rules_dirty.set(true);
        }
    }

    fn set_active_in_column(&mut self, active: bool) {
        if self.is_active_in_column.replace(active) != active {
            self.rules_dirty.set(true);
        }
    }

    fn set_floating(&mut self, floating: bool) {
        if self.is_floating.replace(floating) != floating {
            self.rules_dirty.set(true);
        }
    }

    fn is_urgent(&self) -> bool {
        self.is_urgent.get()
    }

    fn is_ignoring_opacity_window_rule(&self) -> bool {
        self.ignoring_opacity_rule.get()
    }

    fn set_preferred_scale_transform(&self, _scale: makiwm_layout::Scale, _transform: Transform) {}
}

impl WindowInfo for MacWindow {
    fn app_id(&self) -> Option<&str> {
        (!self.app_id.is_empty()).then_some(self.app_id.as_str())
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn set_urgent(&mut self, urgent: bool) {
        if self.is_urgent.replace(urgent) != urgent {
            self.rules_dirty.set(true);
        }
    }
}

/// The switcher state an overlay drawing reflects.
#[derive(Debug, Clone, PartialEq)]
struct SwitcherDrawn {
    ids: Vec<u64>,
    selected: Option<u64>,
    label: String,
}

/// The line above the switcher naming its scope and the keys that change it.
fn switcher_label(switcher: &crate::mru::Switcher) -> String {
    use niri_config::MruScope;
    let scope = match switcher.scope() {
        MruScope::All => "All windows",
        MruScope::Workspace => "Current workspace",
        MruScope::Output => "Current display",
    };
    let app = switcher
        .app_id_filter()
        .map(|app| format!(" of {app}"))
        .unwrap_or_default();
    format!("{scope}{app}    A all · W workspace · O display · Esc cancel")
}

#[derive(Debug, Clone, Copy)]
enum ActiveDrag {
    Move { window_id: u64, start_pt: CGPoint },
    Resize { window_id: u64, start_pt: CGPoint },
}

/// Core daemon state held on the main thread.
struct DaemonState {
    config: Config,
    config_watcher: ConfigWatcher,
    clock: Clock,
    /// Layout, outputs, focus history and switcher state; everything not tied to macOS.
    wm: Wm<MacWindow>,
    /// Connected displays by name; their layout outputs are in `wm.outputs`.
    displays: HashMap<String, Display>,
    bind_matcher: Rc<RefCell<BindMatcher>>,
    sa: Arc<ScriptingAddition>,
    /// Scripting addition state the layout's config was last built for (see `Wm::apply_config`).
    layout_sa_active: bool,
    mover: WindowMover,
    socket_path: PathBuf,
    dry_run: bool,

    /// Last focused window we instructed macOS to focus, to avoid feedback loops.
    last_focused_wid: Option<u64>,
    /// Whether the window macOS has focused is in native fullscreen. Our overlay windows show
    /// on every Space, so the focus ring is hidden while this holds; otherwise it would draw
    /// over a fullscreen video around a window on the desktop behind it.
    native_fullscreen_focused: bool,
    /// Suppress external focus-changed notifications briefly after our own focus switch.
    ignore_focus_until: Instant,
    /// A focus change arrived during `ignore_focus_until`; follow macOS's focus once it ends.
    focus_recheck_pending: bool,
    /// Last config mtime poll timestamp.
    last_config_poll: Instant,
    /// Last SA reprobe timestamp (when SA is enabled in config but not yet loaded).
    last_sa_poll: Instant,
    /// Last check for managed windows that vanished without a destroyed notification.
    last_vanished_check: Instant,
    /// Managed windows missing from the window server at the last check.
    missing_windows: HashSet<u64>,
    /// Managed windows that macOS has on another Space (desktop); they aren't moved.
    other_space_windows: HashSet<u64>,
    /// Unmanaged windows on other Spaces at the last check, to log only changes.
    other_space_unmanaged: Vec<CGWindowID>,
    /// Where the layout is saved for the next start (`macos { restore-layout }`).
    layout_path: Option<PathBuf>,
    /// The layout as last saved, to only write when it changed.
    saved_layout: Option<LayoutSnapshot>,
    last_layout_save: Instant,
    /// Set once startup discovery (and the restore) ran; saving before that would overwrite
    /// the saved layout with the default one.
    layout_ready: bool,
    /// Whether Accessibility permission was granted and initial window discovery ran.
    ax_ready: bool,
    /// Active Mod+Drag interactive move or resize.
    active_drag: Option<ActiveDrag>,
    /// Pending IPC server (None in dry-run).
    ipc_server: Option<IpcServer>,
    /// Multitouch trackpad gesture recognizer (None in dry-run).
    gestures: Option<TrackpadGestures>,
    /// Window watcher (for watching newly launched apps).
    watcher: Option<WindowWatcher>,
    /// Global CGEventTap (stored on state so it can hot-attach as soon as permissions are granted).
    event_tap: Option<EventTap>,
    /// Visual focus ring, window borders, and drag insert hint overlay (None in dry-run).
    focus_ring: Option<DecorationsOverlay>,
    /// Tab indicators for tabbed columns (None in dry-run).
    tab_indicator: Option<TabIndicatorOverlay>,
    /// Interactive live Overview overlay (None in dry-run).
    overview: Option<OverviewOverlay>,
    /// Native macOS menu bar workspace indicator (None in dry-run).
    menubar: Option<MenuBarIndicator>,
    /// Shared flag read by `CGEventTap` so clicks & Esc/Return are intercepted during Overview.
    overview_open_flag: Rc<Cell<bool>>,
    /// Shared flag read by `CGEventTap` so hover & clicks control the recent-windows switcher.
    switcher_open_flag: Rc<Cell<bool>>,
    /// Recent-windows switcher overlay (None in dry-run).
    switcher_overlay: Option<SwitcherOverlay>,
    /// What the switcher overlay last drew, to redraw only on change.
    switcher_drawn: Option<SwitcherDrawn>,
    /// "Important Hotkeys" overlay (None in dry-run).
    hotkey_overlay: Option<HotkeyOverlay>,
    /// Config errors and other short notices at the top of the screen.
    banner: Option<Banner>,
    /// A config error banner is up; the next successful reload says so.
    config_error_shown: bool,
    /// Shared flag read by `CGEventTap`, which reports the next input so the overlay can close.
    hotkey_overlay_flag: Rc<Cell<bool>>,
    /// Cached placements for hit-testing (focus-follows-mouse & drag start).
    last_placements: Vec<WindowPlacement<u64>>,
    /// Last broadcast IPC snapshots so we only emit EventStream updates when state actually changes.
    last_ipc_workspaces: Vec<IpcWorkspace>,
    last_ipc_windows_json: String,
    last_ipc_focused: Option<u64>,
    last_ipc_urgent: HashSet<u64>,
    last_ipc_overview: bool,
}

fn describe_windows(windows: &[windows::OtherSpaceWindow]) -> String {
    let mut names: Vec<&str> = windows.iter().map(|w| w.app_name.as_str()).collect();
    names.dedup();
    names.join(", ")
}

/// Tells the user, once per Mac account, that makiwm only tiles the desktop they're on.
fn notify_other_spaces_once(count: usize) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let marker = PathBuf::from(home).join("Library/Application Support/makiwm/other-spaces-notice");
    if marker.exists() {
        return;
    }
    if let Some(dir) = marker.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&marker, b"");
    let script = format!(
        "display notification \"{count} window(s) are on other desktops. makiwm tiles the desktop \
         you're on: switch to a desktop to tile its windows, or move them here in Mission \
         Control.\" with title \"makiwm\""
    );
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .spawn();
}

impl DaemonState {
    fn new(
        config: Config,
        config_watcher: ConfigWatcher,
        socket_path: PathBuf,
        dry_run: bool,
        mtm: MainThreadMarker,
    ) -> Self {
        let clock = Clock::default();
        let sa = Arc::new(ScriptingAddition::new(config.macos.scripting_addition));
        let layout_sa_active = sa.is_active();
        let mut wm = Wm::new(clock.clone(), &config);
        wm.apply_config(&config, layout_sa_active);
        let mover = WindowMover::new(Arc::clone(&sa));
        let bind_matcher = Rc::new(RefCell::new(BindMatcher::for_config(&config)));

        let corner_radius = resolve_corner_radius(&config);
        let (switcher_overlay, hotkey_overlay, banner) = if dry_run {
            (None, None, None)
        } else {
            (
                Some(SwitcherOverlay::new(mtm)),
                Some(HotkeyOverlay::new(mtm)),
                Some(Banner::new(mtm)),
            )
        };
        let (focus_ring, tab_indicator, overview, menubar) = if dry_run {
            (None, None, None, None)
        } else {
            let ring_color = config
                .layout
                .focus_ring
                .active_gradient
                .map(|g| g.from)
                .unwrap_or(config.layout.focus_ring.active_color);
            (
                Some(DecorationsOverlay::new(
                    mtm,
                    DecorationsStyle {
                        focus_ring: config.layout.focus_ring,
                        border: config.layout.border,
                        insert_hint: config.layout.insert_hint,
                        corner_radius,
                    },
                )),
                Some(TabIndicatorOverlay::new(mtm)),
                Some(OverviewOverlay::new(
                    mtm,
                    config.overview.backdrop_color,
                    ring_color,
                    config.layout.focus_ring.width,
                    corner_radius,
                )),
                Some(MenuBarIndicator::new(mtm)),
            )
        };

        let mut state = Self {
            config,
            config_watcher,
            clock,
            wm,
            displays: HashMap::new(),
            bind_matcher,
            sa,
            layout_sa_active,
            mover,
            socket_path,
            dry_run,
            last_focused_wid: None,
            native_fullscreen_focused: false,
            ignore_focus_until: Instant::now(),
            focus_recheck_pending: false,
            last_config_poll: Instant::now(),
            last_sa_poll: Instant::now(),
            last_vanished_check: Instant::now(),
            missing_windows: HashSet::new(),
            other_space_windows: HashSet::new(),
            other_space_unmanaged: Vec::new(),
            layout_path: session::default_path(),
            saved_layout: None,
            last_layout_save: Instant::now(),
            layout_ready: false,
            ax_ready: ax::is_trusted(false),
            active_drag: None,
            ipc_server: None,
            gestures: None,
            watcher: None,
            event_tap: None,
            focus_ring,
            tab_indicator,
            overview,
            menubar,
            overview_open_flag: Rc::new(Cell::new(false)),
            switcher_open_flag: Rc::new(Cell::new(false)),
            switcher_overlay,
            switcher_drawn: None,
            hotkey_overlay,
            banner,
            config_error_shown: false,
            hotkey_overlay_flag: Rc::new(Cell::new(false)),
            last_placements: Vec::new(),
            last_ipc_workspaces: Vec::new(),
            last_ipc_windows_json: String::new(),
            last_ipc_focused: None,
            last_ipc_urgent: HashSet::new(),
            last_ipc_overview: false,
        };

        state.sync_displays(mtm);
        state.ensure_named_workspaces();
        if state.ax_ready {
            state.discover_initial_windows();
        }
        state
    }

    fn sync_displays(&mut self, mtm: MainThreadMarker) {
        let current = displays::displays(mtm);
        let current_names: HashSet<String> = current.iter().map(|d| d.name.clone()).collect();

        // Remove disconnected displays.
        let stale: Vec<String> = self
            .displays
            .keys()
            .filter(|k| !current_names.contains(*k))
            .cloned()
            .collect();
        for name in stale {
            tracing::info!("removing disconnected display {name:?}");
            self.displays.remove(&name);
            self.wm.remove_output(&name);
        }

        // Add or update connected displays.
        for disp in current {
            let geo = cg_rect_to_logical(disp.frame);
            let work = cg_rect_to_logical(disp.visible_frame);
            if let (Some(old_disp), Some(out)) = (
                self.displays.get_mut(&disp.name),
                self.wm.outputs.get(&disp.name),
            ) {
                if *old_disp != disp {
                    out.set_geometry(geo);
                    out.set_working_area(work);
                    out.set_scale(disp.scale);
                    *old_disp = disp;
                    self.wm.layout.update_output_size(out);
                }
            } else {
                let out = Output::new(&disp.name, geo, disp.scale);
                out.set_working_area(work);
                let out_name = OutputName::from_ipc_output(&display_to_ipc(&disp));
                let out_layout_override = self
                    .config
                    .outputs
                    .find(&out_name)
                    .and_then(|o| o.layout.clone());
                tracing::info!(
                    "adding display {:?}: {}x{} at ({}, {}) working={}x{} scale={:.1}",
                    disp.name,
                    geo.size.w,
                    geo.size.h,
                    geo.loc.x,
                    geo.loc.y,
                    work.size.w,
                    work.size.h,
                    disp.scale
                );
                self.wm.add_output(out, out_layout_override);
                self.displays.insert(disp.name.clone(), disp);
            }
        }
    }

    fn ensure_named_workspaces(&mut self) {
        for ws_cfg in &self.config.workspaces {
            self.wm.layout.ensure_named_workspace(ws_cfg);
        }
    }

    fn discover_initial_windows(&mut self) {
        let discovered = windows::enumerate_all_windows();
        let sys_focused = windows::system_focused_window().map(|(_, wid)| wid as u64);

        for w in discovered {
            if w.is_minimized || w.is_native_fullscreen {
                continue;
            }
            self.add_discovered_window(w, true);
        }

        if self.config.macos.restore_layout {
            if let Some(snapshot) = self.layout_path.as_deref().and_then(session::load) {
                let placed = self.wm.restore(&snapshot, &self.config, Instant::now());
                tracing::info!("restored the saved layout ({placed} window(s) put back)");
                self.saved_layout = Some(snapshot);
            }
        }
        self.layout_ready = true;
        self.check_other_spaces(true);

        if let Some(foc_id) = sys_focused {
            if self.wm.layout.has_window(&foc_id) {
                self.wm.layout.activate_window(&foc_id);
                self.last_focused_wid = Some(foc_id);
            }
        }

        self.commit_and_sync(false);
    }

    fn add_discovered_window(&mut self, w: DiscoveredWindow, is_at_startup: bool) {
        let id = w.wid as u64;
        if self.wm.layout.has_window(&id) {
            return;
        }
        // Windows can arrive through app activation for processes we never saw launch (agents
        // don't post NSWorkspace launch notifications). Without an observer we'd never hear that
        // such a window closed. `watch_app` does nothing if the app is already watched.
        if let Some(ref mut watcher) = self.watcher {
            watcher.watch_app(w.pid);
        }
        let mac_win = MacWindow::from_discovered(w, &self.config, is_at_startup);
        let rules = mac_win.rules().clone();

        let is_floating = rules
            .open_floating
            .unwrap_or(mac_win.kind == WindowKind::Dialog);
        let full_width = rules.open_maximized.unwrap_or(false);
        let open_fullscreen = rules.open_fullscreen.unwrap_or(false);
        let open_maximized_to_edges = rules.open_maximized_to_edges.unwrap_or(false);

        let target_ws_id = rules
            .open_on_workspace
            .as_deref()
            .and_then(|name| self.wm.layout.find_workspace_by_name(name))
            .map(|(_, ws)| ws.id());
        let target_out = rules
            .open_on_output
            .iter()
            .find_map(|name| self.wm.outputs.get(name).cloned());

        let target_ws = target_ws_id
            .and_then(|ws_id| self.wm.layout.find_workspace_by_id(ws_id).map(|(_, ws)| ws))
            .or_else(|| {
                target_out
                    .as_ref()
                    .and_then(|o| self.wm.layout.monitor_for_output(o))
                    .map(|m| m.active_workspace_ref())
            })
            .or_else(|| self.wm.layout.active_workspace());

        let default_width =
            target_ws.and_then(|ws| ws.resolve_default_width(rules.default_width, is_floating));
        let default_height =
            target_ws.and_then(|ws| ws.resolve_default_height(rules.default_height, is_floating));

        // Pre-size the MacWindow to the workspace's initial configured size before calling
        // `layout.add_window`, matching upstream niri (where a Wayland toplevel commits its
        // initial configure before being added to the layout). Without this, an app that opens
        // with a wide remembered macOS window size (e.g. 1800px kitty) causes `add_column` ->
        // `compute_new_view_offset` to left-align the new column and scroll the previous column
        // completely off-screen before the window shrinks to `default-column-width`.
        let mut mac_win = mac_win;
        if let Some(ws) = target_ws {
            let eff_width = if full_width {
                Some(niri_config::PresetSize::Proportion(1.0))
            } else {
                default_width
            };
            let configured = ws.new_window_size(
                eff_width,
                default_height,
                is_floating,
                &rules,
                (mac_win.min_size(), mac_win.max_size()),
            );
            let mut sz = mac_win.size.get();
            if configured.w > 0 {
                sz.w = configured.w;
            }
            if configured.h > 0 {
                sz.h = configured.h;
            }
            mac_win.initial_size = sz;
            mac_win.size.set(sz);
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

        tracing::debug!(
            "adding window id={} pid={} app={:?} title={:?} floating={}",
            id,
            mac_win.pid,
            mac_win.app_id,
            mac_win.title,
            is_floating
        );

        self.wm.layout.add_window(
            mac_win,
            target,
            default_width,
            default_height,
            full_width,
            is_floating,
            activate,
        );

        if open_fullscreen {
            self.wm.layout.set_fullscreen(&id, true);
        } else if open_maximized_to_edges {
            self.wm.layout.set_maximized(&id, true);
        }
    }

    /// Commits pending configures, advances animations, refreshes layout, and pushes placements
    /// to macOS mover threads (unless `dry_run` is true).
    fn commit_and_sync(&mut self, sync_os_focus: bool) {
        self.clock.clear();

        // Commit any pending size/mode requests produced by layout actions.
        let mut updated_ids = Vec::new();
        self.wm.layout.with_windows(|win, _, _, _| {
            if win.commit_pending() {
                updated_ids.push(win.id);
            }
        });
        for id in updated_ids {
            self.wm.layout.update_window(&id, None);
        }

        self.wm.layout.advance_animations();
        self.wm.layout.refresh(true);

        // Recompute window rules when focus, active-in-column, or floating state changed.
        let cfg_ref = &self.config;
        self.wm.layout.with_windows_mut(|w, _| {
            if w.take_rules_dirty() {
                w.recompute_rules(cfg_ref, false);
            }
        });

        // One more commit pass in case refresh() requested configures.
        let mut updated_ids2 = Vec::new();
        self.wm.layout.with_windows(|win, _, _, _| {
            if win.commit_pending() {
                updated_ids2.push(win.id);
            }
        });
        for id in updated_ids2 {
            self.wm.layout.update_window(&id, None);
        }

        let placements = self.wm.layout.window_placements();
        self.last_placements = placements.clone();
        self.wm.track_focus(&self.config, Instant::now());

        if self.dry_run {
            return;
        }
        self.sync_overlays();

        let overview_open = self.wm.layout.is_overview_open();
        self.overview_open_flag.set(overview_open);

        if overview_open {
            if let Some(ref mut fr) = self.focus_ring {
                fr.hide();
            }
            if let Some(ref mut ti) = self.tab_indicator {
                ti.hide();
            }
            let displays: Vec<Display> = self.displays.values().cloned().collect();
            let was_open = self.overview.as_ref().is_some_and(|o| o.is_open());
            if !was_open {
                let mut ids = Vec::new();
                self.wm.layout.with_windows(|w, _, _, _| ids.push(w.id));
                if let Some(ref mut ov) = self.overview {
                    ov.open(&displays, &ids);
                }
            }
            if let Some(ref mut ov) = self.overview {
                ov.sync(&displays, &placements);
            }
            self.sync_menubar_and_events();
            return;
        }

        let just_closed_overview = self.overview.as_ref().is_some_and(|o| o.is_open());
        if just_closed_overview {
            if let Some(ref mut ov) = self.overview {
                ov.close();
            }
        }

        self.apply_placements(&placements);
        self.update_focus_ring(&placements);
        self.update_tab_indicators();

        if sync_os_focus || just_closed_overview {
            self.sync_focus_to_macos();
        }
        self.sync_menubar_and_events();
    }

    fn sync_menubar_and_events(&mut self) {
        let overview_open = self.wm.layout.is_overview_open();
        let workspaces = self.ipc_workspaces();
        let windows = self.ipc_windows();
        let focused = self.wm.layout.focus_window_id().copied();
        let perms_ok = self.ax_ready && self.event_tap.is_some();

        if let Some(ref mut mb) = self.menubar {
            mb.update(&workspaces, perms_ok, overview_open);
        }

        if let Some(ref srv) = self.ipc_server {
            if workspaces != self.last_ipc_workspaces {
                srv.broadcast_event(&IpcEvent::WorkspacesChanged {
                    workspaces: workspaces.clone(),
                });
                self.last_ipc_workspaces = workspaces;
            }
            let windows_json = serde_json::to_string(&windows).unwrap_or_default();
            if windows_json != self.last_ipc_windows_json {
                srv.broadcast_event(&IpcEvent::WindowsChanged { windows });
                self.last_ipc_windows_json = windows_json;
            }
            if focused != self.last_ipc_focused {
                srv.broadcast_event(&IpcEvent::WindowFocusChanged { id: focused });
                self.last_ipc_focused = focused;
            }
            if self.wm.urgent != self.last_ipc_urgent {
                for &id in self.wm.urgent.difference(&self.last_ipc_urgent) {
                    srv.broadcast_event(&IpcEvent::WindowUrgencyChanged { id, urgent: true });
                }
                for &id in self.last_ipc_urgent.difference(&self.wm.urgent) {
                    srv.broadcast_event(&IpcEvent::WindowUrgencyChanged { id, urgent: false });
                }
                self.last_ipc_urgent = self.wm.urgent.clone();
            }
            if overview_open != self.last_ipc_overview {
                srv.broadcast_event(&IpcEvent::OverviewOpenedOrClosed {
                    is_open: overview_open,
                });
                self.last_ipc_overview = overview_open;
            }
        }
    }

    fn update_focus_ring(&mut self, placements: &[WindowPlacement<u64>]) {
        let Some(ref mut fr) = self.focus_ring else {
            return;
        };
        // A window in macOS native fullscreen (e.g. a video the user made fullscreen in the
        // browser) gets no ring/borders. makiwm's own `fullscreen-window` keeps the ring.
        if self.native_fullscreen_focused {
            fr.hide();
            return;
        }
        let windows: Vec<DecoratedWindow> = placements
            .iter()
            .filter(|p| p.visible && !self.other_space_windows.contains(&p.id))
            .map(|p| DecoratedWindow {
                id: p.id,
                output_name: p.output_name.clone(),
                rect: CGRect::new(
                    p.rect.loc.x,
                    p.rect.loc.y,
                    p.rect.size.w.max(1.0),
                    p.rect.size.h.max(1.0),
                ),
                is_active: p.is_active,
                is_floating: p.is_floating,
                is_fullscreen: p.is_fullscreen,
                is_urgent: self.wm.is_urgent(p.id),
            })
            .collect();
        let insert_hint = self.wm.layout.insert_hint_placement();
        fr.update(&self.displays, &windows, insert_hint.as_ref());
    }

    fn update_tab_indicators(&mut self) {
        let Some(ref mut ti) = self.tab_indicator else {
            return;
        };
        if self.native_fullscreen_focused {
            ti.hide();
            return;
        }
        let tabs = self.wm.layout.tab_indicator_placements();
        let style = TabIndicatorStyle::from_layout(&self.config.layout);
        ti.update(&self.displays, &tabs, style);
    }

    fn apply_placements(&mut self, placements: &[WindowPlacement<u64>]) {
        let sa_active = self.sa.is_active();
        let peek = self.config.macos.off_screen_peek.max(1) as f64;
        let hide_corner = self.config.macos.hide_corner;
        let active_ws_ids: HashSet<WorkspaceId> = self
            .wm
            .layout
            .monitors()
            .map(|m| m.active_workspace_ref().id())
            .collect();

        // Gather (pid, wid, element, rect, opacity) for each placement.
        let mut targets: Vec<(pid_t, CGWindowID, AxElement, CGRect, f32)> = Vec::new();

        for p in placements {
            // macOS has it on another desktop: moving it there would only fight macOS. It's
            // placed again once that desktop is shown.
            if self.other_space_windows.contains(&p.id) {
                continue;
            }
            let Some((win, _)) = self.wm.layout.find_window_and_output(&p.id) else {
                continue;
            };
            let output_rect = self
                .displays
                .get(&p.output_name)
                .map(|d| d.frame)
                .unwrap_or_else(|| CGRect::new(0.0, 0.0, 1440.0, 900.0));

            let (target_rect, off_screen) = if p.visible {
                let mut r = CGRect::new(
                    p.rect.loc.x,
                    p.rect.loc.y,
                    p.rect.size.w.max(1.0),
                    p.rect.size.h.max(1.0),
                );
                let mut is_off = false;
                if !sa_active {
                    // Without the Dock scripting addition, macOS clamps AX positions so windows
                    // stay slightly on-screen; clamp deliberately to `peek` px at the left/right
                    // edge so scrolled columns behave predictably.
                    let min_x = output_rect.origin.x - r.size.width + peek;
                    let max_x = output_rect.origin.x + output_rect.size.width - peek;
                    if r.origin.x < min_x {
                        r.origin.x = min_x;
                        is_off = true;
                    } else if r.origin.x > max_x {
                        r.origin.x = max_x;
                        is_off = true;
                    }
                }
                (r, is_off)
            } else if sa_active {
                // With scripting addition active, park truly off-screen!
                let r = CGRect::new(
                    output_rect.origin.x + output_rect.size.width + 2000.0,
                    output_rect.origin.y,
                    p.rect.size.w.max(1.0),
                    p.rect.size.h.max(1.0),
                );
                (r, true)
            } else {
                let w = p.rect.size.w.max(1.0);
                let h = p.rect.size.h.max(1.0);
                let out_left = output_rect.origin.x;
                let out_right = output_rect.origin.x + output_rect.size.width;
                let on_active_ws = active_ws_ids.contains(&p.workspace_id);

                if on_active_ws && p.rect.loc.x + w <= out_left + 0.5 {
                    // Scrolled off the left edge of the active workspace: keep tucked on the left
                    // edge instead of teleporting across the screen to the bottom-right corner.
                    (CGRect::new(out_left - w + peek, p.rect.loc.y, w, h), true)
                } else if on_active_ws && p.rect.loc.x >= out_right - 0.5 {
                    // Scrolled off the right edge of the active workspace: tuck on the right edge.
                    (CGRect::new(out_right - peek, p.rect.loc.y, w, h), true)
                } else {
                    // Inactive workspace or hidden behind fullscreen/tab: park in the corner.
                    let x = match hide_corner {
                        HideCorner::BottomRight => out_right - peek,
                        HideCorner::BottomLeft => out_left - w + peek,
                    };
                    let y = output_rect.origin.y + output_rect.size.height - peek;
                    (CGRect::new(x, y, w, h), true)
                }
            };

            let opacity = if off_screen {
                0.0
            } else {
                win.effective_opacity()
            };

            targets.push((
                win.pid,
                win.wid,
                win.element.clone(),
                target_rect,
                opacity,
            ));
        }

        for (pid, wid, element, rect, opacity) in targets {
            self.mover.set_frame(pid, wid, element, rect, opacity);
        }
    }

    fn sync_focus_to_macos(&mut self) {
        let focused_id = self.wm.layout.focus_window_id().copied();
        if focused_id == self.last_focused_wid {
            return;
        }
        self.last_focused_wid = focused_id;

        let Some(id) = focused_id else { return };
        let Some((win, _)) = self.wm.layout.find_window_and_output(&id) else {
            return;
        };

        let pid = win.pid;
        let wid = win.wid;
        let el = win.element.clone();
        self.ignore_focus_until = Instant::now() + Duration::from_millis(200);
        focus::focus_window(pid, wid, &el, true, Some(&self.sa));

        if self.config.input.warp_mouse_to_focus.is_some() {
            if let Some(p) = self
                .last_placements
                .iter()
                .find(|p| p.id == id && p.visible)
            {
                focus::warp_mouse(
                    p.rect.loc.x + p.rect.size.w * 0.5,
                    p.rect.loc.y + p.rect.size.h * 0.5,
                );
            }
        }
    }

    fn handle_window_event(&mut self, ev: WindowEvent, mtm: MainThreadMarker) {
        match ev {
            WindowEvent::AppLaunched(pid) => {
                if let Some(ref mut watcher) = self.watcher {
                    watcher.watch_app(pid);
                }
                self.adopt_app_windows(pid);
            }
            WindowEvent::AppTerminated(pid) => {
                if let Some(ref mut watcher) = self.watcher {
                    watcher.unwatch_app(pid);
                }
                self.mover.remove_app(pid);
                let mut to_remove = Vec::new();
                self.wm.layout.with_windows(|w, _, _, _| {
                    if w.pid == pid {
                        to_remove.push(w.id);
                    }
                });
                for id in to_remove {
                    self.mover.forget_window(id as CGWindowID);
                    self.wm.remove_window(id);
                }
                self.commit_and_sync(true);
            }
            WindowEvent::AppActivated(pid) => {
                self.refresh_native_fullscreen_focus();
                if Instant::now() < self.ignore_focus_until {
                    self.focus_recheck_pending = true;
                    return;
                }
                // Check if the activated app has a focused window we manage.
                let app_el = AxElement::application(pid);
                if let Some(win_el) = app_el.focused_window() {
                    if let Some(wid) = win_el.window_id() {
                        let id = wid as u64;
                        if !self.wm.layout.has_window(&id) {
                            let (app_id, app_name) = windows::app_info_for_pid(pid);
                            if let Some(w) =
                                windows::inspect_window(pid, &app_id, &app_name, win_el)
                            {
                                if !w.is_minimized && !w.is_native_fullscreen {
                                    self.add_discovered_window(w, false);
                                }
                            }
                        }
                        if self.wm.layout.has_window(&id) {
                            self.wm.layout.activate_window(&id);
                            self.last_focused_wid = Some(id);
                            self.commit_and_sync(false);
                        }
                    }
                }
            }
            WindowEvent::AppHidden(pid) => {
                let mut to_remove = Vec::new();
                self.wm.layout.with_windows(|w, _, _, _| {
                    if w.pid == pid {
                        to_remove.push(w.id);
                    }
                });
                for id in to_remove {
                    self.mover.forget_window(id as CGWindowID);
                    self.wm.remove_window(id);
                }
                self.commit_and_sync(false);
            }
            WindowEvent::AppUnhidden(pid) => {
                let (app_id, app_name) = windows::app_info_for_pid(pid);
                for w in windows::enumerate_app_windows(pid, &app_id, &app_name) {
                    if !w.is_minimized && !w.is_native_fullscreen {
                        self.add_discovered_window(w, false);
                    }
                }
                self.commit_and_sync(false);
            }
            WindowEvent::WindowCreated { pid, element } => {
                let (app_id, app_name) = windows::app_info_for_pid(pid);
                if let Some(w) = windows::inspect_window(pid, &app_id, &app_name, element) {
                    if !w.is_minimized && !w.is_native_fullscreen {
                        self.add_discovered_window(w, false);
                        self.commit_and_sync(true);
                    }
                }
            }
            WindowEvent::WindowDestroyed { pid, wid, element } => {
                let id = wid.map(|w| w as u64).or_else(|| {
                    // Fallback: match by AXUIElement CFEqual when wid is already gone.
                    let mut found = None;
                    self.wm.layout.with_windows(|w, _, _, _| {
                        if w.pid == pid && w.element == element {
                            found = Some(w.id);
                        }
                    });
                    found
                });
                if let Some(id) = id {
                    self.mover.forget_window(id as CGWindowID);
                    self.wm.remove_window(id);
                    if self.last_focused_wid == Some(id) {
                        self.last_focused_wid = None;
                    }
                    self.commit_and_sync(true);
                }
            }
            WindowEvent::FocusedWindowChanged { pid, element } => {
                self.refresh_native_fullscreen_focus();
                if Instant::now() < self.ignore_focus_until {
                    self.focus_recheck_pending = true;
                    return;
                }
                if let Some(wid) = element.window_id() {
                    let id = wid as u64;
                    if !self.wm.layout.has_window(&id) {
                        let (app_id, app_name) = windows::app_info_for_pid(pid);
                        if let Some(w) = windows::inspect_window(pid, &app_id, &app_name, element) {
                            if !w.is_minimized && !w.is_native_fullscreen {
                                self.add_discovered_window(w, false);
                            }
                        }
                    }
                    if self.wm.layout.has_window(&id) {
                        self.wm.layout.activate_window(&id);
                        self.last_focused_wid = Some(id);
                        self.commit_and_sync(false);
                    }
                }
            }
            WindowEvent::TitleChanged { element, .. } => {
                if let Some(wid) = element.window_id() {
                    let id = wid as u64;
                    let new_title = element.title().unwrap_or_default();
                    let cfg = &self.config;
                    self.wm.layout.with_windows_mut(|w, _| {
                        if w.id == id && w.title != new_title {
                            w.title = new_title.clone();
                            w.recompute_rules(cfg, false);
                        }
                    });
                }
            }
            WindowEvent::MovedOrResized { element, .. } => {
                let Some(wid) = element.window_id() else {
                    return;
                };
                let id = wid as u64;
                if element.is_native_fullscreen() {
                    if self.wm.layout.has_window(&id) {
                        self.mover.forget_window(wid);
                        self.wm.remove_window(id);
                    }
                    self.refresh_native_fullscreen_focus();
                    self.commit_and_sync(false);
                    return;
                }
                if self.mover.is_recent_self_move(wid) {
                    return;
                }
                if self.active_drag.is_some() {
                    return;
                }
                if let Some(frame) = element.frame() {
                    let new_sz = Size::from((
                        frame.size.width.round().max(1.0) as i32,
                        frame.size.height.round().max(1.0) as i32,
                    ));
                    let mut is_floating = false;
                    let mut found = false;
                    let mut floating_resized = false;
                    self.wm.layout.with_windows_mut(|w, _| {
                        if w.id == id {
                            found = true;
                            is_floating = w.is_floating.get();
                            if is_floating && w.size.get() != new_sz {
                                w.size.set(new_sz);
                                floating_resized = true;
                            }
                        }
                    });
                    if floating_resized {
                        self.wm.layout.update_window(&id, None);
                    } else if found && !is_floating {
                        // A tiled window was manually dragged or double-clicked to zoom/maximize
                        // via macOS titlebar controls: snap it right back into its tiled column so
                        // it never drifts away from the layout or focus ring. (Use Mod+LeftDrag to
                        // move/reorder columns or Mod+RightDrag to resize.)
                        self.mover.invalidate_window(wid);
                        let placements = self.last_placements.clone();
                        self.apply_placements(&placements);
                    }
                }
            }
            WindowEvent::Minimized {
                pid,
                element,
                minimized,
            } => {
                if minimized {
                    if let Some(wid) = element.window_id() {
                        let id = wid as u64;
                        self.mover.forget_window(wid);
                        self.wm.remove_window(id);
                        self.commit_and_sync(true);
                    }
                } else {
                    let (app_id, app_name) = windows::app_info_for_pid(pid);
                    if let Some(w) = windows::inspect_window(pid, &app_id, &app_name, element) {
                        self.add_discovered_window(w, false);
                        self.commit_and_sync(true);
                    }
                }
            }
            WindowEvent::DisplaysChanged => {
                self.sync_displays(mtm);
                self.commit_and_sync(false);
            }
            WindowEvent::SpaceChanged => {
                // Entering or leaving a fullscreen app switches Spaces.
                if self.refresh_native_fullscreen_focus() {
                    self.commit_and_sync(false);
                }
                // Discover any windows visible on the newly active macOS Space.
                let discovered = windows::enumerate_all_windows();
                let mut added = false;
                for w in discovered {
                    if w.is_minimized || w.is_native_fullscreen {
                        continue;
                    }
                    if !self.wm.layout.has_window(&(w.wid as u64)) {
                        self.add_discovered_window(w, false);
                        added = true;
                    }
                }
                let moved = self.check_other_spaces(false);
                if added || moved {
                    self.commit_and_sync(false);
                }
            }
        }
    }

    /// Re-reads whether the focused window is in native fullscreen, hiding or restoring the
    /// focus ring and tab indicators. Returns whether that changed.
    fn refresh_native_fullscreen_focus(&mut self) -> bool {
        let now = windows::system_focused_window_is_native_fullscreen();
        if now == self.native_fullscreen_focused {
            return false;
        }
        self.native_fullscreen_focused = now;
        if !self.wm.layout.is_overview_open() {
            let placements = self.last_placements.clone();
            self.update_focus_ring(&placements);
            self.update_tab_indicators();
        }
        true
    }

    fn handle_tap_event(&mut self, ev: TapEvent) {
        match ev {
            TapEvent::BindTriggered(action) => {
                self.dispatch_action(action);
            }
            TapEvent::OverviewClick(pt) => {
                let hit = self.overview.as_ref().and_then(|ov| ov.hit_test(pt));
                if let Some(id) = hit {
                    if self.wm.layout.has_window(&id) {
                        self.wm.layout.activate_window(&id);
                    }
                }
                self.wm.layout.close_overview();
                self.commit_and_sync(true);
            }
            TapEvent::OverviewClose => {
                self.wm.layout.close_overview();
                self.commit_and_sync(true);
            }
            TapEvent::SwitcherHover(pt) => {
                if let Some(id) = self.switcher_overlay.as_ref().and_then(|ov| ov.hit_test(pt)) {
                    if self.wm.switcher.as_mut().is_some_and(|sw| sw.select(id)) {
                        self.sync_overlays();
                    }
                }
            }
            TapEvent::SwitcherClick(pt) => {
                if let Some(id) = self.switcher_overlay.as_ref().and_then(|ov| ov.hit_test(pt)) {
                    if let Some(sw) = self.wm.switcher.as_mut() {
                        sw.select(id);
                    }
                    self.dispatch_action(Action::MruConfirm);
                } else {
                    self.dispatch_action(Action::MruCancel);
                }
            }
            TapEvent::HideHotkeyOverlay => {
                self.wm.hotkey_overlay_open = false;
                self.sync_overlays();
            }
            TapEvent::InteractiveMoveBegin(pt) => {
                if let Some((win_id, out, local_pt)) = self.hit_window_and_output(pt) {
                    if self
                        .wm
                        .layout
                        .interactive_move_begin(win_id, &out, local_pt)
                    {
                        self.active_drag = Some(ActiveDrag::Move {
                            window_id: win_id,
                            start_pt: pt,
                        });
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::InteractiveMoveUpdate(pt) => {
                if let Some(ActiveDrag::Move {
                    window_id,
                    start_pt,
                }) = self.active_drag
                {
                    if let Some((out, local_pt)) = self.output_at_point(pt) {
                        let delta = Point::from((pt.x - start_pt.x, pt.y - start_pt.y));
                        self.wm
                            .layout
                            .interactive_move_update(&window_id, delta, out, local_pt);
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::InteractiveMoveEnd => {
                if let Some(ActiveDrag::Move { window_id, .. }) = self.active_drag.take() {
                    self.wm.layout.interactive_move_end(&window_id);
                    self.commit_and_sync(true);
                }
            }
            TapEvent::InteractiveResizeBegin(pt) => {
                if let Some((win_id, rect)) = self.hit_window_rect(pt) {
                    let cx = rect.origin.x + rect.size.width * 0.5;
                    let cy = rect.origin.y + rect.size.height * 0.5;
                    let mut edges = ResizeEdge::empty();
                    if pt.x < cx {
                        edges |= ResizeEdge::LEFT;
                    } else {
                        edges |= ResizeEdge::RIGHT;
                    }
                    if pt.y < cy {
                        edges |= ResizeEdge::TOP;
                    } else {
                        edges |= ResizeEdge::BOTTOM;
                    }
                    if self.wm.layout.interactive_resize_begin(win_id, edges) {
                        self.active_drag = Some(ActiveDrag::Resize {
                            window_id: win_id,
                            start_pt: pt,
                        });
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::InteractiveResizeUpdate(pt) => {
                if let Some(ActiveDrag::Resize {
                    window_id,
                    start_pt,
                }) = self.active_drag
                {
                    let delta = Point::from((pt.x - start_pt.x, pt.y - start_pt.y));
                    self.wm.layout.interactive_resize_update(&window_id, delta);
                    self.commit_and_sync(false);
                }
            }
            TapEvent::InteractiveResizeEnd => {
                if let Some(ActiveDrag::Resize { window_id, .. }) = self.active_drag.take() {
                    self.wm.layout.interactive_resize_end(&window_id);
                    self.commit_and_sync(true);
                }
            }
            TapEvent::MouseMoved(pt) => {
                if self.config.input.focus_follows_mouse.is_none() {
                    return;
                }
                // Find the topmost visible placement under the cursor.
                let hit = self
                    .last_placements
                    .iter()
                    .rev()
                    .find(|p| {
                        p.visible
                            && pt.x >= p.rect.loc.x
                            && pt.x <= p.rect.loc.x + p.rect.size.w
                            && pt.y >= p.rect.loc.y
                            && pt.y <= p.rect.loc.y + p.rect.size.h
                    })
                    .map(|p| p.id);
                if let Some(id) = hit {
                    if self.wm.layout.focus_window_id().copied() != Some(id)
                        && self.wm.layout.should_trigger_focus_follows_mouse_on(&id)
                    {
                        self.wm.layout.activate_window_without_raising(&id);
                        self.commit_and_sync(true);
                    }
                }
            }
        }
    }

    fn dispatch_action(&mut self, action: Action) {
        tracing::debug!("action: {action:?}");

        let Some(action) = self.wm.dispatch(action, &self.config, Instant::now()) else {
            self.commit_and_sync(true);
            return;
        };
        match action {
            Action::Quit(_) => {
                tracing::info!("quit requested");
                crate::platform::stop_run_loop();
                return;
            }
            Action::Spawn(cmd) => {
                if let Some((prog, args)) = cmd.split_first() {
                    let mut c = Command::new(prog);
                    c.args(args)
                        .env(MAKIWM_SOCKET_ENV, &self.socket_path)
                        .env(niri_ipc::socket::SOCKET_PATH_ENV, &self.socket_path);
                    if let Err(err) = c.spawn() {
                        tracing::warn!("failed to spawn {prog:?}: {err}");
                    }
                }
                return;
            }
            Action::SpawnSh(cmd) => {
                let mut c = Command::new("/bin/sh");
                c.arg("-c")
                    .arg(&cmd)
                    .env(MAKIWM_SOCKET_ENV, &self.socket_path)
                    .env(niri_ipc::socket::SOCKET_PATH_ENV, &self.socket_path);
                if let Err(err) = c.spawn() {
                    tracing::warn!("failed to spawn-sh {cmd:?}: {err}");
                }
                return;
            }
            Action::CloseWindowById(id) => self.close_window_by_id(id),
            Action::ToggleWindowRuleOpacity => {
                if let Some(id) = self.wm.layout.focus_window_id().copied() {
                    self.toggle_window_rule_opacity(id);
                }
            }
            Action::ToggleWindowRuleOpacityById(id) => self.toggle_window_rule_opacity(id),
            Action::SwitchLayout(target) => {
                if let Some((idx, name)) = crate::platform::keymap::switch_keyboard_layout(target) {
                    tracing::debug!("switched keyboard layout to [{idx}] {name:?}");
                    if let Some(ref srv) = self.ipc_server {
                        srv.broadcast_event(&IpcEvent::KeyboardLayoutSwitched { idx });
                    }
                }
                return;
            }
            Action::LoadConfigFile(path) => {
                let res = if let Some(p) = path {
                    Config::load(std::path::Path::new(&p))
                        .config
                        .map_err(|e| anyhow::anyhow!("{e:?}"))
                } else {
                    self.config_watcher.force_reload()
                };
                match res {
                    Ok(cfg) => self.apply_reloaded_config(cfg),
                    Err(err) => self.config_load_failed(&err),
                }
            }
            other => {
                match crate::compat::action_support(&other) {
                    Some(reason) => tracing::debug!(
                        "ignoring {}: {}",
                        crate::compat::action_name(&other),
                        reason.describe()
                    ),
                    None => tracing::warn!("action has no handler (ignored): {other:?}"),
                }
                return;
            }
        }

        self.commit_and_sync(true);
    }

    fn close_window_by_id(&mut self, id: u64) {
        if let Some((win, _)) = self.wm.layout.find_window_and_output(&id) {
            win.element.close(win.pid);
        }
    }

    fn toggle_window_rule_opacity(&mut self, id: u64) {
        if let Some((win, _)) = self.wm.layout.find_window_and_output(&id) {
            win.toggle_opacity_rule();
            if !self.sa.is_active() {
                tracing::debug!(
                    "toggle-window-rule-opacity toggled for window {id}, \
                     but window opacity needs the Dock scripting addition"
                );
            }
        }
    }

    /// Shows a notice on the active display (nothing in dry-run mode or without displays).
    fn show_banner(&mut self, kind: BannerKind, title: &str, detail: Option<&str>, secs: u64) {
        let display = self
            .wm
            .layout
            .active_output()
            .and_then(|o| self.displays.get(&o.name()))
            .or_else(|| self.displays.values().find(|d| d.is_main))
            .cloned();
        if let (Some(banner), Some(display)) = (&mut self.banner, display) {
            banner.show(&display, kind, title, detail, Duration::from_secs(secs));
        }
    }

    /// The edited config didn't load: the old one stays, and the user is told (niri's
    /// config notification, unless `config-notification { disable-failed }`).
    fn config_load_failed(&mut self, err: &anyhow::Error) {
        tracing::error!("failed to load the config, keeping the previous one: {err}");
        if self.config.config_notification.disable_failed {
            return;
        }
        let text = err.to_string();
        let detail = format!(
            "{} (`makiwm validate` shows more)",
            banner::config_error_summary(&text)
        );
        self.show_banner(
            BannerKind::Error,
            "Failed to load the config file; keeping the previous one",
            Some(&detail),
            10,
        );
        self.config_error_shown = true;
    }

    fn apply_reloaded_config(&mut self, cfg: Config) {
        tracing::info!("reloading configuration");
        log_config_warnings(&cfg);
        let ignored = crate::compat::config_warnings(&cfg).len();
        let ignored_before = crate::compat::config_warnings(&self.config).len();
        if ignored > ignored_before {
            let title = format!(
                "Config reloaded; {ignored} setting(s) don't work on macOS and are ignored"
            );
            let detail = crate::logging::log_file().map(|p| format!("Details in {}", p.display()));
            self.show_banner(BannerKind::Info, &title, detail.as_deref(), 5);
        } else if self.config_error_shown {
            self.show_banner(BannerKind::Info, "Config reloaded", None, 2);
        }
        self.config_error_shown = false;
        self.sa.set_enabled(cfg.macos.scripting_addition);
        let sa_now = self.sa.is_active();
        if sa_now != self.layout_sa_active {
            self.mover.invalidate_all();
        }
        *self.bind_matcher.borrow_mut() = BindMatcher::for_config(&cfg);
        // Redraw open overlays with the new binds and style on the next sync.
        if let Some(overlay) = &mut self.hotkey_overlay {
            overlay.hide();
        }
        self.switcher_drawn = None;
        self.layout_sa_active = self.sa.is_active();
        self.wm.apply_config(&cfg, self.layout_sa_active);
        let corner_radius = resolve_corner_radius(&cfg);
        if let Some(ref mut fr) = self.focus_ring {
            fr.update_config(DecorationsStyle {
                focus_ring: cfg.layout.focus_ring,
                border: cfg.layout.border,
                insert_hint: cfg.layout.insert_hint,
                corner_radius,
            });
        }
        if let Some(ref mut ov) = self.overview {
            let ring_color = cfg
                .layout
                .focus_ring
                .active_gradient
                .map(|g| g.from)
                .unwrap_or(cfg.layout.focus_ring.active_color);
            ov.update_style(
                cfg.overview.backdrop_color,
                ring_color,
                cfg.layout.focus_ring.width,
                corner_radius,
            );
        }
        if let Some(ref g) = self.gestures {
            g.set_natural_scroll(cfg.input.touchpad.natural_scroll);
        }
        self.config = cfg;
        self.ensure_named_workspaces();
        let cfg_ref = &self.config;
        self.wm.layout.with_windows_mut(|w, _| {
            w.recompute_rules(cfg_ref, false);
        });
        self.commit_and_sync(false);
    }

    fn handle_ipc_request(&mut self, req: Request) -> Reply {
        match req {
            Request::Version => Ok(Response::Version(env!("CARGO_PKG_VERSION").to_string())),
            Request::Outputs => {
                let mut map = HashMap::new();
                for (name, disp) in &self.displays {
                    map.insert(name.clone(), display_to_ipc(disp));
                }
                Ok(Response::Outputs(map))
            }
            Request::FocusedOutput => {
                let out = self
                    .wm
                    .layout
                    .active_output()
                    .and_then(|o| self.displays.get(&o.name()))
                    .map(display_to_ipc);
                Ok(Response::FocusedOutput(out))
            }
            Request::Workspaces => Ok(Response::Workspaces(self.ipc_workspaces())),
            Request::Windows => Ok(Response::Windows(self.ipc_windows())),
            Request::FocusedWindow => {
                let focused_id = self.wm.layout.focus_window_id().copied();
                let win =
                    focused_id.and_then(|id| self.ipc_windows().into_iter().find(|w| w.id == id));
                Ok(Response::FocusedWindow(win))
            }
            Request::OverviewState => Ok(Response::OverviewState(IpcOverview {
                is_open: self.wm.layout.is_overview_open(),
            })),
            Request::KeyboardLayouts => Ok(Response::KeyboardLayouts(
                crate::platform::keymap::current_keyboard_layouts(),
            )),
            Request::Action(ipc_action) => {
                self.dispatch_action(Action::from(ipc_action));
                Ok(Response::Handled)
            }
            Request::Layers => Ok(Response::Layers(Vec::new())),
            Request::Casts => Ok(Response::Casts(Vec::new())),
            other => Err(format!("request not supported on macOS yet: {other:?}")),
        }
    }

    fn ipc_workspaces(&self) -> Vec<IpcWorkspace> {
        let active_out = self.wm.layout.active_output();
        let mut out = Vec::new();
        for (mon, idx, ws) in self.wm.layout.workspaces() {
            let output_name = mon.map(|m| m.output_name().to_string());
            let is_active = mon.is_some_and(|m| m.active_workspace_idx() == idx);
            let is_focused =
                is_active && mon.is_some_and(|m| active_out.is_some_and(|a| a == m.output()));
            let active_window_id = ws.active_window().map(|w| w.id);
            out.push(IpcWorkspace {
                id: ws.id().get(),
                idx: (idx + 1).min(u8::MAX as usize) as u8,
                name: ws.name().cloned(),
                output: output_name,
                is_urgent: ws.is_urgent(),
                is_active,
                is_focused,
                active_window_id,
            });
        }
        out
    }

    fn ipc_windows(&self) -> Vec<IpcWindow> {
        let focused_id = self.wm.layout.focus_window_id().copied();
        let mut out = Vec::new();
        self.wm.layout.with_windows(|w, _output, ws_id, layout| {
            out.push(IpcWindow {
                id: w.id,
                title: Some(w.title.clone()),
                app_id: Some(w.app_id.clone()),
                pid: Some(w.pid),
                workspace_id: ws_id.map(|id| id.get()),
                is_focused: focused_id == Some(w.id),
                is_floating: w.is_floating.get(),
                is_urgent: w.is_urgent.get(),
                layout,
                focus_timestamp: None,
            });
        });
        out
    }

    fn hit_window_rect(&self, pt: CGPoint) -> Option<(u64, CGRect)> {
        self.last_placements
            .iter()
            .rev()
            .find(|p| {
                p.visible
                    && pt.x >= p.rect.loc.x
                    && pt.x <= p.rect.loc.x + p.rect.size.w
                    && pt.y >= p.rect.loc.y
                    && pt.y <= p.rect.loc.y + p.rect.size.h
            })
            .map(|p| {
                (
                    p.id,
                    CGRect::new(p.rect.loc.x, p.rect.loc.y, p.rect.size.w, p.rect.size.h),
                )
            })
    }

    fn output_at_point(&self, pt: CGPoint) -> Option<(Output, Point<f64, Logical>)> {
        self.displays
            .values()
            .find(|d| {
                pt.x >= d.frame.origin.x
                    && pt.x <= d.frame.origin.x + d.frame.size.width
                    && pt.y >= d.frame.origin.y
                    && pt.y <= d.frame.origin.y + d.frame.size.height
            })
            .or_else(|| self.displays.values().next())
            .and_then(|d| self.wm.outputs.get(&d.name).map(|out| (d, out)))
            .map(|(d, out)| {
                (
                    out.clone(),
                    Point::from((pt.x - d.frame.origin.x, pt.y - d.frame.origin.y)),
                )
            })
    }

    fn hit_window_and_output(&self, pt: CGPoint) -> Option<(u64, Output, Point<f64, Logical>)> {
        let (win_id, _) = self.hit_window_rect(pt)?;
        let (out, local_pt) = self.output_at_point(pt)?;
        Some((win_id, out, local_pt))
    }

    fn drain_gestures(&mut self) {
        let pending: Vec<GestureEvent> = match self.gestures {
            Some(ref g) => std::iter::from_fn(|| g.try_recv()).collect(),
            None => return,
        };
        if pending.is_empty() {
            return;
        }

        let mut needs_focus_sync = false;
        for ev in pending {
            match ev {
                GestureEvent::ViewOffsetBegin => {
                    if let Some(out) = self.wm.layout.active_output().cloned() {
                        self.wm.layout.view_offset_gesture_begin(&out, None, true);
                    }
                }
                GestureEvent::ViewOffsetUpdate { delta_x, timestamp } => {
                    self.wm
                        .layout
                        .view_offset_gesture_update(delta_x, timestamp, true);
                }
                GestureEvent::ViewOffsetEnd => {
                    self.wm.layout.view_offset_gesture_end(Some(true));
                    needs_focus_sync = true;
                }
                GestureEvent::WorkspaceBegin => {
                    if let Some(out) = self.wm.layout.active_output().cloned() {
                        self.wm.layout.workspace_switch_gesture_begin(&out, true);
                    }
                }
                GestureEvent::WorkspaceUpdate { delta_y, timestamp } => {
                    self.wm
                        .layout
                        .workspace_switch_gesture_update(delta_y, timestamp, true);
                }
                GestureEvent::WorkspaceEnd => {
                    self.wm.layout.workspace_switch_gesture_end(Some(true));
                    needs_focus_sync = true;
                }
                GestureEvent::ToggleOverview => {
                    self.wm.layout.toggle_overview();
                    needs_focus_sync = true;
                }
                GestureEvent::CloseOverview => {
                    if self.wm.layout.is_overview_open() {
                        self.wm.layout.close_overview();
                        needs_focus_sync = true;
                    }
                }
            }
        }
        self.commit_and_sync(needs_focus_sync);
    }

    fn drain_ipc(&mut self) {
        let pending: Vec<_> = match self.ipc_server {
            Some(ref srv) => std::iter::from_fn(|| srv.try_recv()).collect(),
            None => return,
        };
        for req in pending {
            if let Some(sub_tx) = req.event_stream_tx {
                let _ = req.reply_tx.send(Ok(Response::Handled));
                let initial = vec![
                    IpcEvent::WorkspacesChanged {
                        workspaces: self.ipc_workspaces(),
                    },
                    IpcEvent::WindowsChanged {
                        windows: self.ipc_windows(),
                    },
                    IpcEvent::WindowFocusChanged {
                        id: self.wm.layout.focus_window_id().copied(),
                    },
                    IpcEvent::OverviewOpenedOrClosed {
                        is_open: self.wm.layout.is_overview_open(),
                    },
                    IpcEvent::KeyboardLayoutsChanged {
                        keyboard_layouts: crate::platform::keymap::current_keyboard_layouts(),
                    },
                ];
                if let Some(ref srv) = self.ipc_server {
                    srv.add_event_subscriber(sub_tx, initial);
                }
            } else {
                let reply = self.handle_ipc_request(req.request);
                let _ = req.reply_tx.send(reply);
            }
        }
    }

    fn tick(&mut self, self_rc: &Rc<RefCell<DaemonState>>) {
        self.drain_ipc();
        self.drain_gestures();

        if let Some(banner) = &mut self.banner {
            banner.tick();
        }

        // Thumbnails captured in the background since the last frame.
        if let Some(ov) = self.overview.as_mut().filter(|ov| ov.is_open()) {
            ov.poll_thumbnails();
        }
        if let Some(overlay) = &mut self.switcher_overlay {
            if overlay.poll_thumbnails() && self.switcher_drawn.is_some() {
                self.switcher_drawn = None;
                self.sync_overlays();
            }
        }

        // The scripting addition can attach or detach while makiwm runs, which changes how
        // workspace switches should look.
        if self.sa.is_active() != self.layout_sa_active {
            self.layout_sa_active = self.sa.is_active();
            self.wm.apply_config(&self.config, self.layout_sa_active);
        }

        // Poll config file changes & missing permissions once per second.
        if self.last_config_poll.elapsed() >= Duration::from_secs(1) {
            self.last_config_poll = Instant::now();

            // Hot-attach Accessibility observers & initial windows as soon as granted.
            if !self.ax_ready && ax::is_trusted(false) {
                tracing::info!(
                    "Accessibility permission granted — attaching window observers and discovering windows"
                );
                self.ax_ready = true;
                if let Some(ref mut watcher) = self.watcher {
                    watcher.watch_all_running_apps();
                }
                self.discover_initial_windows();
            }

            // Hot-attach CGEventTap as soon as Accessibility + Input Monitoring are granted.
            // Note: we call `EventTap::install` directly instead of gating on
            // `CGPreflightListenEventAccess()`, because macOS caches `CGPreflightListenEventAccess`
            // as `false` for the lifetime of the process even after the user enables the toggle.
            if self.event_tap.is_none() && self.ax_ready {
                let matcher = Rc::clone(&self.bind_matcher);
                let overview_flag = Rc::clone(&self.overview_open_flag);
                let switcher_flag = Rc::clone(&self.switcher_open_flag);
                let hotkey_flag = Rc::clone(&self.hotkey_overlay_flag);
                let ffm = self.config.input.focus_follows_mouse.is_some();
                let state_tap = Rc::clone(self_rc);
                if let Some(tap) = EventTap::install(
                    matcher,
                    overview_flag,
                    switcher_flag,
                    hotkey_flag,
                    ffm,
                    false,
                    move |ev| {
                        if let Ok(mut st) = state_tap.try_borrow_mut() {
                            st.handle_tap_event(ev);
                        }
                    },
                ) {
                    tracing::info!("CGEventTap attached — global keybinds are now active");
                    self.event_tap = Some(tap);
                    self.sync_menubar_and_events();
                    self.sync_overlays();
                }
            }

            if let Some(res) = self.config_watcher.poll_reload() {
                match res {
                    Ok(cfg) => self.apply_reloaded_config(cfg),
                    Err(err) => self.config_load_failed(&err),
                }
            }
        }

        // Periodically check if the Dock scripting addition socket appeared (e.g. after the user
        // ran `sudo yabai --load-sa` in a terminal while makiwm was already running).
        if self.last_sa_poll.elapsed() >= Duration::from_secs(5) {
            self.last_sa_poll = Instant::now();
            if self.sa.reprobe_if_needed() {
                self.mover.invalidate_all();
                self.commit_and_sync(false);
            }
        }

        if self.focus_recheck_pending && Instant::now() >= self.ignore_focus_until {
            self.focus_recheck_pending = false;
            self.follow_system_focus();
        }

        if self.layout_ready && self.last_layout_save.elapsed() >= Duration::from_secs(2) {
            self.last_layout_save = Instant::now();
            self.save_layout();
        }

        if self.ax_ready && self.last_vanished_check.elapsed() >= Duration::from_secs(2) {
            // Apps that didn't answer when we first tried to observe them.
            let ready = self
                .watcher
                .as_mut()
                .map(|w| w.retry_unresponsive())
                .unwrap_or_default();
            for pid in ready {
                self.adopt_app_windows(pid);
            }
            if self.check_other_spaces(false) {
                self.commit_and_sync(false);
            }

            self.last_vanished_check = Instant::now();
            self.remove_vanished_windows();
        }

        // Apply debounced focus stamps, and show the switcher once its open delay has passed.
        self.wm.track_focus(&self.config, Instant::now());
        if self.wm.switcher.is_some() {
            self.sync_overlays();
        }

        if self.wm.layout.are_animations_ongoing(None) {
            self.commit_and_sync(false);
        }
    }

    /// Re-reads which windows sit on other macOS Spaces (desktops). Managed ones stop being
    /// moved until their desktop is shown; unmanaged ones are logged when the list changes, and
    /// at startup the user is told once ever. Returns whether the managed set changed (windows
    /// that came back need placing).
    fn check_other_spaces(&mut self, at_startup: bool) -> bool {
        let others = windows::windows_on_other_spaces();
        let (managed, unmanaged): (Vec<_>, Vec<_>) = others
            .into_iter()
            .partition(|w| self.wm.layout.has_window(&(w.wid as u64)));

        let managed_ids: HashSet<u64> = managed.iter().map(|w| w.wid as u64).collect();
        let changed = managed_ids != self.other_space_windows;
        if changed && !managed.is_empty() {
            tracing::info!(
                "not moving {} managed window(s) that macOS has on other desktops: {}",
                managed.len(),
                describe_windows(&managed)
            );
        }
        self.other_space_windows = managed_ids;

        let unmanaged_ids: Vec<CGWindowID> = unmanaged.iter().map(|w| w.wid).collect();
        if unmanaged_ids != self.other_space_unmanaged {
            if !unmanaged.is_empty() {
                tracing::info!(
                    "{} window(s) on other desktops aren't managed until you switch there: {}",
                    unmanaged.len(),
                    describe_windows(&unmanaged)
                );
            }
            self.other_space_unmanaged = unmanaged_ids;
        }
        if at_startup && !unmanaged.is_empty() {
            notify_other_spaces_once(unmanaged.len());
        }
        changed
    }

    fn adopt_app_windows(&mut self, pid: pid_t) {
        let (app_id, app_name) = windows::app_info_for_pid(pid);
        for w in windows::enumerate_app_windows(pid, &app_id, &app_name) {
            if !w.is_minimized && !w.is_native_fullscreen {
                self.add_discovered_window(w, false);
            }
        }
        self.commit_and_sync(false);
    }

    /// Saves the layout for the next start, if it changed since the last save. Skipped while
    /// animating (the layout isn't settled) and when empty (nothing worth replacing a good
    /// snapshot with).
    fn save_layout(&mut self) {
        if !self.config.macos.restore_layout || self.wm.layout.are_animations_ongoing(None) {
            return;
        }
        let Some(path) = self.layout_path.clone() else {
            return;
        };
        let snapshot = self.wm.snapshot();
        if snapshot.is_empty()
            || self
                .saved_layout
                .as_ref()
                .is_some_and(|saved| saved.same_layout(&snapshot))
        {
            return;
        }
        match session::save(&path, &snapshot) {
            Ok(()) => self.saved_layout = Some(snapshot),
            Err(err) => {
                tracing::warn!("couldn't save the layout to {}: {err}", path.display());
                // Don't retry every 2 s; try again when the layout changes next.
                self.saved_layout = Some(snapshot);
            }
        }
    }

    /// Focus changes that arrive while our own focus change settles are skipped, since they're
    /// usually its echo. But a quick Cmd-Tab can land in that window too, and skipping it left
    /// makiwm focused on a different window than macOS (binds then acted on the wrong window).
    /// Once the window ends, follow whatever macOS actually has focused.
    fn follow_system_focus(&mut self) {
        let Some((_, wid)) = windows::system_focused_window() else {
            return;
        };
        let id = wid as u64;
        if self.wm.layout.has_window(&id) && self.wm.layout.focus_window_id() != Some(&id) {
            tracing::debug!("following macOS focus to window {id} after the focus cooldown");
            self.wm.layout.activate_window(&id);
            self.last_focused_wid = Some(id);
            self.commit_and_sync(false);
        }
    }

    /// Removes managed windows the window server no longer has. Closing normally reaches us as
    /// an AX destroyed notification, but some processes close windows or exit without one,
    /// which leaves an empty column that can still take focus. A window has to be missing on two
    /// checks in a row, so one that is still being set up can't be dropped by a race.
    fn remove_vanished_windows(&mut self) {
        let Some(existing) = windows::existing_window_ids() else {
            return;
        };
        let previously_missing = std::mem::take(&mut self.missing_windows);
        let mut gone = Vec::new();
        self.wm.layout.with_windows(|w, _, _, _| {
            if existing.contains(&w.wid) {
                return;
            }
            if previously_missing.contains(&w.id) {
                gone.push((w.id, w.pid, w.app_id.clone(), w.title.clone()));
            } else {
                self.missing_windows.insert(w.id);
            }
        });
        if gone.is_empty() {
            return;
        }
        for (id, pid, app_id, title) in gone {
            tracing::info!("removing window {id} ({app_id} {title:?}): it no longer exists");
            self.mover.forget_window(id as CGWindowID);
            self.wm.remove_window(id);
            if self.last_focused_wid == Some(id) {
                self.last_focused_wid = None;
            }
            // The app may have exited without a termination notification.
            if unsafe { libc::kill(pid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                if let Some(ref mut watcher) = self.watcher {
                    watcher.unwatch_app(pid);
                }
                self.mover.remove_app(pid);
            }
        }
        self.commit_and_sync(true);
    }

    /// Shows, redraws or hides the switcher and hotkey overlays to match `wm`, and tells the
    /// event tap which of them are open.
    fn sync_overlays(&mut self) {
        self.bind_matcher
            .borrow_mut()
            .set_switcher_open(self.wm.switcher.is_some());
        self.hotkey_overlay_flag.set(self.wm.hotkey_overlay_open);

        let active_display = self
            .wm
            .layout
            .active_output()
            .and_then(|o| self.displays.get(&o.name()))
            .cloned();

        // Without the event tap no key press could close the hotkey overlay, so it waits until
        // the tap is attached (Input Monitoring granted).
        let can_show_hotkeys = self.event_tap.is_some();
        if let Some(overlay) = &mut self.hotkey_overlay {
            let open = self.wm.hotkey_overlay_open && can_show_hotkeys;
            match (&active_display, open, overlay.is_visible()) {
                (Some(display), true, false) => {
                    let output = &display.name;
                    tracing::debug!("showing hotkey overlay on {output}");
                    overlay.show(display, &crate::hotkeys::rows(&self.config));
                }
                (_, false, true) => {
                    tracing::debug!("hiding hotkey overlay");
                    overlay.hide();
                }
                _ => {}
            }
        }

        let Some(overlay) = &mut self.switcher_overlay else {
            self.switcher_open_flag.set(false);
            return;
        };
        let wanted = self
            .wm
            .switcher
            .as_ref()
            .filter(|sw| Instant::now() >= sw.show_at)
            .map(|sw| SwitcherDrawn {
                ids: sw.visible().map(|e| e.id).collect(),
                selected: sw.current(),
                label: switcher_label(sw),
            });
        if wanted == self.switcher_drawn {
            self.switcher_open_flag.set(self.switcher_drawn.is_some());
            return;
        }
        match (&wanted, self.wm.switcher.as_ref()) {
            (Some(drawn), Some(sw)) => {
                let display = self.displays.get(&sw.output).cloned().or(active_display);
                let Some(display) = display else { return };
                let cards: Vec<SwitcherCard> = sw
                    .visible()
                    .map(|e| {
                        let (pid, size) = self
                            .wm
                            .layout
                            .find_window_and_output(&e.id)
                            .map(|(w, _)| (w.pid, w.size()))
                            .unwrap_or_else(|| (0, Size::from((800, 600))));
                        SwitcherCard {
                            id: e.id,
                            pid,
                            title: e.title.clone(),
                            app_id: e.app_id.clone(),
                            width: size.w as f64,
                            height: size.h as f64,
                        }
                    })
                    .collect();
                let rw = &self.config.recent_windows;
                let style = SwitcherStyle {
                    highlight_color: rw.highlight.active_color,
                    highlight_padding: rw.highlight.padding,
                    highlight_radius: rw.highlight.corner_radius,
                    max_height: rw.previews.max_height,
                    max_scale: rw.previews.max_scale,
                };
                overlay.show(&display, &cards, drawn.selected, &drawn.label, style);
            }
            _ => overlay.hide(),
        }
        self.switcher_open_flag.set(wanted.is_some());
        self.switcher_drawn = wanted;
    }

    fn spawn_startup_commands(&self) {
        for cmd in &self.config.spawn_at_startup {
            if let Some((prog, args)) = cmd.command.split_first() {
                let mut c = Command::new(prog);
                c.args(args)
                    .env(MAKIWM_SOCKET_ENV, &self.socket_path)
                    .env(niri_ipc::socket::SOCKET_PATH_ENV, &self.socket_path);
                if let Err(err) = c.spawn() {
                    tracing::warn!("spawn-at-startup {prog:?} failed: {err}");
                }
            }
        }
        for sh in &self.config.spawn_sh_at_startup {
            let mut c = Command::new("/bin/sh");
            c.arg("-c")
                .arg(&sh.command)
                .env(MAKIWM_SOCKET_ENV, &self.socket_path)
                .env(niri_ipc::socket::SOCKET_PATH_ENV, &self.socket_path);
            if let Err(err) = c.spawn() {
                tracing::warn!("spawn-sh-at-startup {:?} failed: {err}", sh.command);
            }
        }
    }
}

fn resolve_corner_radius(config: &Config) -> f64 {
    let mut radius = 10.0;
    for rule in &config.window_rules {
        if rule.matches.is_empty() && rule.excludes.is_empty() {
            if let Some(cr) = rule.geometry_corner_radius {
                radius = cr.top_left as f64;
            }
        }
    }
    radius
}

fn cg_rect_to_logical(r: CGRect) -> Rectangle<i32, Logical> {
    Rectangle::new(
        Point::from((r.origin.x.round() as i32, r.origin.y.round() as i32)),
        Size::from((r.size.width.round() as i32, r.size.height.round() as i32)),
    )
}

fn display_to_ipc(d: &Display) -> IpcOutput {
    IpcOutput {
        name: d.name.clone(),
        make: "Apple".to_string(),
        model: d.name.clone(),
        serial: Some(d.id.to_string()),
        physical_size: None,
        modes: Vec::new(),
        current_mode: None,
        is_custom_mode: false,
        vrr_supported: false,
        vrr_enabled: false,
        max_bpc: None,
        logical: Some(LogicalOutput {
            x: d.frame.origin.x.round() as i32,
            y: d.frame.origin.y.round() as i32,
            width: d.frame.size.width.round().max(0.0) as u32,
            height: d.frame.size.height.round().max(0.0) as u32,
            scale: d.scale,
            transform: niri_ipc::Transform::Normal,
        }),
    }
}

/// Runs the read-only dry-run check: enumerates displays and windows, populates `makiwm-layout`,
/// and prints the computed `WindowPlacement`s without mutating any macOS window.
pub fn run_dry_run(config_path: Option<PathBuf>) -> Result<()> {
    let mtm = MainThreadMarker::new().expect("makiwm must run on the main thread");

    let ax_trusted = ax::is_trusted(false);
    let input_trusted = unsafe { crate::platform::ffi::CGPreflightListenEventAccess() };
    println!("makiwm dry-run (read-only: no windows will be moved or focused)");
    println!("  Accessibility trusted:   {ax_trusted}");
    println!("  Input Monitoring access: {input_trusted}");

    let cfg_path = resolve_config_path(config_path);
    let (config, watcher) = ConfigWatcher::load(cfg_path, false)?;
    log_config_warnings(&config);
    println!(
        "  Mod key:                 {:?}",
        config.input.mod_key.unwrap_or(ModKey::Alt)
    );
    println!("  Configured binds:        {}", config.binds.0.len());
    println!(
        "  Scripting addition cfg:  {} (hide-corner={:?}, peek={}px, fps={})",
        config.macos.scripting_addition,
        config.macos.hide_corner,
        config.macos.off_screen_peek,
        config.macos.animation_fps
    );

    let state = DaemonState::new(config, watcher, ipc::default_socket_path(), true, mtm);
    println!("  SA socket active:        {}", state.sa.is_active());

    println!("\nDisplays ({}):", state.displays.len());
    for disp in state.displays.values() {
        println!(
            "  - {:?} (id={}): frame=({:.0},{:.0} {:.0}x{:.0}) visible=({:.0},{:.0} {:.0}x{:.0}) scale={:.1}{}",
            disp.name,
            disp.id,
            disp.frame.origin.x,
            disp.frame.origin.y,
            disp.frame.size.width,
            disp.frame.size.height,
            disp.visible_frame.origin.x,
            disp.visible_frame.origin.y,
            disp.visible_frame.size.width,
            disp.visible_frame.size.height,
            disp.scale,
            if disp.is_main { " [main]" } else { "" }
        );
    }

    println!(
        "\nComputed window placements ({}):",
        state.last_placements.len()
    );
    for p in &state.last_placements {
        let info = state
            .wm
            .layout
            .find_window_and_output(&p.id)
            .map(|(w, _)| format!("app={:?} title={:?}", w.app_id, w.title))
            .unwrap_or_default();
        println!(
            "  - wid={} out={:?} ws={} rect=({:.0},{:.0} {:.0}x{:.0}) vis={} active={} float={} fs={} {}",
            p.id,
            p.output_name,
            p.workspace_id.get(),
            p.rect.loc.x,
            p.rect.loc.y,
            p.rect.size.w,
            p.rect.size.h,
            p.visible,
            p.is_active,
            p.is_floating,
            p.is_fullscreen,
            info
        );
    }

    Ok(())
}

/// Runs the live `makiwm` daemon on the main `CFRunLoop`.
pub fn run_daemon(config_path: Option<PathBuf>, socket_override: Option<PathBuf>) -> Result<()> {
    let mtm = MainThreadMarker::new().expect("makiwm must run on the main thread");
    let started = Instant::now();
    crate::platform::init_app(mtm);

    if !ax::is_trusted(false) {
        let _ = ax::is_trusted(true);
        tracing::warn!(
            "Accessibility permission not yet granted — prompted macOS; makiwm will attach automatically once enabled (or run `makiwm setup`)"
        );
    }
    if !unsafe { crate::platform::ffi::CGPreflightListenEventAccess() } {
        let _ = unsafe { crate::platform::ffi::CGRequestListenEventAccess() };
        tracing::warn!(
            "Input Monitoring permission not yet granted — prompted macOS; makiwm will attach hotkeys automatically once enabled (or run `makiwm setup`)"
        );
    }

    let cfg_path = resolve_config_path(config_path);
    let (config, config_watcher) = ConfigWatcher::load(cfg_path, true)?;
    log_config_warnings(&config);
    let fps = config.macos.animation_fps.max(1) as f64;
    let ffm = config.input.focus_follows_mouse.is_some();
    let socket_path = socket_override.unwrap_or_else(ipc::default_socket_path);

    let state = Rc::new(RefCell::new(DaemonState::new(
        config,
        config_watcher,
        socket_path.clone(),
        false,
        mtm,
    )));

    // 1. Install CFRunLoop wake source for low-latency IPC & multitouch gesture dispatch.
    let state_ipc = Rc::clone(&state);
    let ipc_source = RunLoopSource::install(move || {
        if let Ok(mut st) = state_ipc.try_borrow_mut() {
            st.drain_ipc();
            st.drain_gestures();
        }
    });
    let waker = ipc_source.waker();
    // Fails if another makiwm is already running, so this is the only instance from here on.
    let server = IpcServer::bind(socket_path, waker.clone())?;
    // Brings windows back on screen once this process ends, even if it crashes. Started only
    // now: a second instance that bails out above must not rescue the running one's windows.
    crate::rescue::spawn_watchdog(state.borrow().config.macos.restart_on_crash);
    crate::rescue::install_exit_signal_handlers();
    let natural_scroll = state.borrow().config.input.touchpad.natural_scroll;
    let gestures = TrackpadGestures::start(natural_scroll, waker);
    {
        let mut st = state.borrow_mut();
        st.ipc_server = Some(server);
        st.gestures = gestures;
    }

    // 2. Install window + NSWorkspace observers.
    let state_win = Rc::clone(&state);
    let watcher = WindowWatcher::start(move |ev| {
        if let Ok(mut st) = state_win.try_borrow_mut() {
            st.handle_window_event(ev, mtm);
        }
    });
    state.borrow_mut().watcher = Some(watcher);

    // 3. Install global CGEventTap for niri keybinds & mouse/wheel binds (or retry in tick()).
    let matcher = Rc::clone(&state.borrow().bind_matcher);
    let overview_open_flag = Rc::clone(&state.borrow().overview_open_flag);
    let switcher_open_flag = Rc::clone(&state.borrow().switcher_open_flag);
    let hotkey_overlay_flag = Rc::clone(&state.borrow().hotkey_overlay_flag);
    let state_tap = Rc::clone(&state);
    let tap = EventTap::install(
        matcher,
        overview_open_flag,
        switcher_open_flag,
        hotkey_overlay_flag,
        ffm,
        false,
        move |ev| {
            if let Ok(mut st) = state_tap.try_borrow_mut() {
                st.handle_tap_event(ev);
            }
        },
    );
    state.borrow_mut().event_tap = tap;
    state.borrow_mut().sync_menubar_and_events();
    state.borrow_mut().sync_overlays();

    // 4. Start repeating frame timer for animations, permission hot-attach & config hot-reload.
    let state_tick = Rc::clone(&state);
    let _timer = RunLoopTimer::repeating(1.0 / fps, move || {
        if let Ok(mut st) = state_tick.try_borrow_mut() {
            st.tick(&state_tick);
        }
    });

    // 5. Run startup commands and enter CFRunLoop.
    state.borrow().spawn_startup_commands();
    tracing::info!(
        "makiwm running after {} ms (animation target: {fps:.0} fps)",
        started.elapsed().as_millis()
    );
    if crate::logging::crashed_since_last_start() {
        let detail = crate::logging::log_file().map(|p| format!("Details in {}", p.display()));
        state.borrow_mut().show_banner(
            BannerKind::Error,
            "makiwm crashed and was restarted",
            detail.as_deref(),
            6,
        );
    }
    crate::platform::run_loop();

    // The run loop only returns when makiwm was asked to quit.
    crate::rescue::mark_clean_exit();
    Ok(())
}

/// Logs each bind or config section makiwm will ignore, so a config brought over from niri
/// doesn't fail silently.
fn log_config_warnings(config: &Config) {
    for warning in crate::compat::config_warnings(config) {
        tracing::warn!("config: {warning}");
    }
}
