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
    ActivateWindow, AddWindowTarget, AnimationSnapshot, Clock, Layout, LayoutElement, Output,
    ResizeEdge, ResolvedWindowRules, ScrollDirection, SizingMode, Transaction, WindowPlacement,
    WorkspaceId,
};
use niri_config::binds::Action;
use niri_config::input::ModKey;
use niri_config::macos::HideCorner;
use niri_config::output::OutputName;
use niri_config::window_rule::Match;
use niri_config::{Config, WorkspaceReference};
use niri_ipc::{
    Event as IpcEvent, LogicalOutput, Output as IpcOutput, Overview as IpcOverview, Reply, Request,
    Response, Window as IpcWindow, Workspace as IpcWorkspace,
};
use objc2::MainThreadMarker;

use crate::config_loader::{resolve_config_path, ConfigWatcher};
use crate::ipc::{self, IpcServer, MAKIWM_SOCKET_ENV};
use crate::platform::ax::{self, AxElement, WindowKind};
use crate::platform::displays::{self, Display};
use crate::platform::event_tap::{EventTap, TapEvent};
use crate::platform::ffi::{pid_t, CGPoint, CGRect, CGWindowID};
use crate::platform::focus;
use crate::platform::focus_ring::FocusRingOverlay;
use crate::platform::gestures::{GestureEvent, TrackpadGestures};
use crate::platform::keymap::BindMatcher;
use crate::platform::menubar::MenuBarIndicator;
use crate::platform::mover::WindowMover;
use crate::platform::overview::OverviewOverlay;
use crate::platform::sa::ScriptingAddition;
use crate::platform::windows::{self, DiscoveredWindow, WindowEvent, WindowWatcher};
use crate::platform::{RunLoopSource, RunLoopTimer};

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
            rules: ResolvedWindowRules::default(),
        };
        win.recompute_rules(config, is_at_startup);
        win
    }

    pub fn recompute_rules(&mut self, config: &Config, is_at_startup: bool) {
        let app_id = self.app_id.as_str();
        let title = self.title.as_str();
        let is_active = self.is_activated.get();
        let is_active_in_col = self.is_active_in_column.get();
        let is_floating = self.is_floating.get();
        let is_urgent = self.is_urgent.get();

        self.rules = ResolvedWindowRules::compute(&config.window_rules, is_at_startup, |m: &Match| {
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
        self.is_activated.set(active);
    }

    fn set_active_in_column(&mut self, active: bool) {
        self.is_active_in_column.set(active);
    }

    fn set_floating(&mut self, floating: bool) {
        self.is_floating.set(floating);
    }

    fn is_urgent(&self) -> bool {
        self.is_urgent.get()
    }

    fn is_ignoring_opacity_window_rule(&self) -> bool {
        self.ignoring_opacity_rule.get()
    }

    fn set_preferred_scale_transform(&self, _scale: makiwm_layout::Scale, _transform: Transform) {}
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
    layout: Layout<MacWindow>,
    outputs: HashMap<String, (Display, Output)>,
    bind_matcher: Rc<RefCell<BindMatcher>>,
    sa: Arc<ScriptingAddition>,
    mover: WindowMover,
    socket_path: PathBuf,
    dry_run: bool,

    /// Last focused window we instructed macOS to focus, to avoid feedback loops.
    last_focused_wid: Option<u64>,
    /// Previous focused window id (for `focus-window-previous`).
    prev_focused_wid: Option<u64>,
    /// Suppress external focus-changed notifications briefly after our own focus switch.
    ignore_focus_until: Instant,
    /// Last config mtime poll timestamp.
    last_config_poll: Instant,
    /// Last SA reprobe timestamp (when SA is enabled in config but not yet loaded).
    last_sa_poll: Instant,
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
    /// Visual focus ring overlay (None in dry-run).
    focus_ring: Option<FocusRingOverlay>,
    /// Interactive live Overview overlay (None in dry-run).
    overview: Option<OverviewOverlay>,
    /// Native macOS menu bar workspace indicator (None in dry-run).
    menubar: Option<MenuBarIndicator>,
    /// Shared flag read by `CGEventTap` so clicks & Esc/Return are intercepted during Overview.
    overview_open_flag: Rc<Cell<bool>>,
    /// Cached placements for hit-testing (focus-follows-mouse & drag start).
    last_placements: Vec<WindowPlacement<u64>>,
    /// Last broadcast IPC snapshots so we only emit EventStream updates when state actually changes.
    last_ipc_workspaces: Vec<IpcWorkspace>,
    last_ipc_windows_json: String,
    last_ipc_focused: Option<u64>,
    last_ipc_overview: bool,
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
        let layout = Layout::new(clock.clone(), &config);
        let sa = Arc::new(ScriptingAddition::new(config.macos.scripting_addition));
        let mover = WindowMover::new(Arc::clone(&sa));
        let compositor_mod = config.input.mod_key.unwrap_or(ModKey::Alt);
        let bind_matcher = Rc::new(RefCell::new(BindMatcher::from_config(
            &config.binds,
            compositor_mod,
        )));

        let corner_radius = resolve_corner_radius(&config);
        let (focus_ring, overview, menubar) = if dry_run {
            (None, None, None)
        } else {
            let ring_color = config
                .layout
                .focus_ring
                .active_gradient
                .map(|g| g.from)
                .unwrap_or(config.layout.focus_ring.active_color);
            (
                Some(FocusRingOverlay::new(
                    mtm,
                    &config.layout.focus_ring,
                    corner_radius,
                )),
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
            layout,
            outputs: HashMap::new(),
            bind_matcher,
            sa,
            mover,
            socket_path,
            dry_run,
            last_focused_wid: None,
            prev_focused_wid: None,
            ignore_focus_until: Instant::now(),
            last_config_poll: Instant::now(),
            last_sa_poll: Instant::now(),
            ax_ready: ax::is_trusted(false),
            active_drag: None,
            ipc_server: None,
            gestures: None,
            watcher: None,
            event_tap: None,
            focus_ring,
            overview,
            menubar,
            overview_open_flag: Rc::new(Cell::new(false)),
            last_placements: Vec::new(),
            last_ipc_workspaces: Vec::new(),
            last_ipc_windows_json: String::new(),
            last_ipc_focused: None,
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
            .outputs
            .keys()
            .filter(|k| !current_names.contains(*k))
            .cloned()
            .collect();
        for name in stale {
            if let Some((_, out)) = self.outputs.remove(&name) {
                tracing::info!("removing disconnected display {name:?}");
                self.layout.remove_output(&out);
            }
        }

        // Add or update connected displays.
        for disp in current {
            let geo = cg_rect_to_logical(disp.frame);
            let work = cg_rect_to_logical(disp.visible_frame);
            if let Some((old_disp, out)) = self.outputs.get_mut(&disp.name) {
                if *old_disp != disp {
                    out.set_geometry(geo);
                    out.set_working_area(work);
                    out.set_scale(disp.scale);
                    *old_disp = disp;
                    self.layout.update_output_size(out);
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
                self.layout.add_output(out.clone(), out_layout_override);
                self.outputs.insert(disp.name.clone(), (disp, out));
            }
        }
    }

    fn ensure_named_workspaces(&mut self) {
        for ws_cfg in &self.config.workspaces {
            self.layout.ensure_named_workspace(ws_cfg);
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

        if let Some(foc_id) = sys_focused {
            if self.layout.has_window(&foc_id) {
                self.layout.activate_window(&foc_id);
                self.last_focused_wid = Some(foc_id);
            }
        }

        self.commit_and_sync(false);
    }

    fn add_discovered_window(&mut self, w: DiscoveredWindow, is_at_startup: bool) {
        let id = w.wid as u64;
        if self.layout.has_window(&id) {
            return;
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
            .and_then(|name| self.layout.find_workspace_by_name(name))
            .map(|(_, ws)| ws.id());
        let target_out = rules
            .open_on_output
            .iter()
            .find_map(|name| self.outputs.get(name).map(|(_, o)| o.clone()));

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

        self.layout.add_window(
            mac_win,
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
    }

    /// Commits pending configures, advances animations, refreshes layout, and pushes placements
    /// to macOS mover threads (unless `dry_run` is true).
    fn commit_and_sync(&mut self, sync_os_focus: bool) {
        self.clock.clear();

        // Commit any pending size/mode requests produced by layout actions.
        let mut updated_ids = Vec::new();
        self.layout.with_windows(|win, _, _, _| {
            if win.commit_pending() {
                updated_ids.push(win.id);
            }
        });
        for id in updated_ids {
            self.layout.update_window(&id, None);
        }

        self.layout.advance_animations();
        self.layout.refresh(true);

        // One more commit pass in case refresh() requested configures.
        let mut updated_ids2 = Vec::new();
        self.layout.with_windows(|win, _, _, _| {
            if win.commit_pending() {
                updated_ids2.push(win.id);
            }
        });
        for id in updated_ids2 {
            self.layout.update_window(&id, None);
        }

        let placements = self.layout.window_placements();
        self.last_placements = placements.clone();

        if self.dry_run {
            return;
        }

        let overview_open = self.layout.is_overview_open();
        self.overview_open_flag.set(overview_open);

        if overview_open {
            if let Some(ref mut fr) = self.focus_ring {
                fr.hide();
            }
            let displays: Vec<Display> = self.outputs.values().map(|(d, _)| d.clone()).collect();
            let was_open = self.overview.as_ref().is_some_and(|o| o.is_open());
            if !was_open {
                let mut ids = Vec::new();
                self.layout.with_windows(|w, _, _, _| ids.push(w.id));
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

        if sync_os_focus || just_closed_overview {
            self.sync_focus_to_macos();
        }
        self.sync_menubar_and_events();
    }

    fn sync_menubar_and_events(&mut self) {
        let overview_open = self.layout.is_overview_open();
        let workspaces = self.ipc_workspaces();
        let windows = self.ipc_windows();
        let focused = self.layout.focus_window_id().copied();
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
        let active_rect = placements
            .iter()
            .find(|p| p.is_active && p.visible && !p.is_fullscreen)
            .map(|p| {
                CGRect::new(
                    p.rect.loc.x,
                    p.rect.loc.y,
                    p.rect.size.w.max(1.0),
                    p.rect.size.h.max(1.0),
                )
            });
        fr.update(active_rect);
    }

    fn apply_placements(&mut self, placements: &[WindowPlacement<u64>]) {
        let sa_active = self.sa.is_active();
        let peek = self.config.macos.off_screen_peek.max(1) as f64;
        let hide_corner = self.config.macos.hide_corner;
        let active_ws_ids: HashSet<WorkspaceId> = self
            .layout
            .monitors()
            .map(|m| m.active_workspace_ref().id())
            .collect();

        // Gather (pid, wid, element) for each placement.
        let mut targets: Vec<(pid_t, CGWindowID, AxElement, CGRect, bool)> = Vec::new();

        for p in placements {
            let Some((win, _)) = self.layout.find_window_and_output(&p.id) else {
                continue;
            };
            let output_rect = self
                .outputs
                .get(&p.output_name)
                .map(|(d, _)| d.frame)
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

            targets.push((win.pid, win.wid, win.element.clone(), target_rect, off_screen));
        }

        for (pid, wid, element, rect, off_screen) in targets {
            self.mover.set_frame(pid, wid, element, rect, off_screen);
        }
    }

    fn sync_focus_to_macos(&mut self) {
        let focused_id = self.layout.focus_window_id().copied();
        if focused_id == self.last_focused_wid {
            return;
        }
        if let Some(old) = self.last_focused_wid {
            self.prev_focused_wid = Some(old);
        }
        self.last_focused_wid = focused_id;

        let Some(id) = focused_id else { return };
        let Some((win, _)) = self.layout.find_window_and_output(&id) else {
            return;
        };

        let pid = win.pid;
        let wid = win.wid;
        let el = win.element.clone();
        self.ignore_focus_until = Instant::now() + Duration::from_millis(200);
        focus::focus_window(pid, wid, &el, true, Some(&self.sa));

        if self.config.input.warp_mouse_to_focus.is_some() {
            if let Some(p) = self.last_placements.iter().find(|p| p.id == id && p.visible) {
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
                let (app_id, app_name) = windows::app_info_for_pid(pid);
                for w in windows::enumerate_app_windows(pid, &app_id, &app_name) {
                    if !w.is_minimized && !w.is_native_fullscreen {
                        self.add_discovered_window(w, false);
                    }
                }
                self.commit_and_sync(false);
            }
            WindowEvent::AppTerminated(pid) => {
                if let Some(ref mut watcher) = self.watcher {
                    watcher.unwatch_app(pid);
                }
                self.mover.remove_app(pid);
                let mut to_remove = Vec::new();
                self.layout.with_windows(|w, _, _, _| {
                    if w.pid == pid {
                        to_remove.push(w.id);
                    }
                });
                for id in to_remove {
                    self.mover.forget_window(id as CGWindowID);
                    self.layout.remove_window(&id, Transaction::new());
                }
                self.commit_and_sync(true);
            }
            WindowEvent::AppActivated(pid) => {
                if Instant::now() < self.ignore_focus_until {
                    return;
                }
                // Check if the activated app has a focused window we manage.
                let app_el = AxElement::application(pid);
                if let Some(win_el) = app_el.focused_window() {
                    if let Some(wid) = win_el.window_id() {
                        let id = wid as u64;
                        if !self.layout.has_window(&id) {
                            let (app_id, app_name) = windows::app_info_for_pid(pid);
                            if let Some(w) = windows::inspect_window(pid, &app_id, &app_name, win_el)
                            {
                                if !w.is_minimized && !w.is_native_fullscreen {
                                    self.add_discovered_window(w, false);
                                }
                            }
                        }
                        if self.layout.has_window(&id) {
                            self.layout.activate_window(&id);
                            self.last_focused_wid = Some(id);
                            self.commit_and_sync(false);
                        }
                    }
                }
            }
            WindowEvent::AppHidden(pid) => {
                let mut to_remove = Vec::new();
                self.layout.with_windows(|w, _, _, _| {
                    if w.pid == pid {
                        to_remove.push(w.id);
                    }
                });
                for id in to_remove {
                    self.mover.forget_window(id as CGWindowID);
                    self.layout.remove_window(&id, Transaction::new());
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
                    self.layout.with_windows(|w, _, _, _| {
                        if w.pid == pid && w.element == element {
                            found = Some(w.id);
                        }
                    });
                    found
                });
                if let Some(id) = id {
                    self.mover.forget_window(id as CGWindowID);
                    self.layout.remove_window(&id, Transaction::new());
                    if self.last_focused_wid == Some(id) {
                        self.last_focused_wid = None;
                    }
                    self.commit_and_sync(true);
                }
            }
            WindowEvent::FocusedWindowChanged { pid, element } => {
                if Instant::now() < self.ignore_focus_until {
                    return;
                }
                if let Some(wid) = element.window_id() {
                    let id = wid as u64;
                    if !self.layout.has_window(&id) {
                        let (app_id, app_name) = windows::app_info_for_pid(pid);
                        if let Some(w) = windows::inspect_window(pid, &app_id, &app_name, element) {
                            if !w.is_minimized && !w.is_native_fullscreen {
                                self.add_discovered_window(w, false);
                            }
                        }
                    }
                    if self.layout.has_window(&id) {
                        self.layout.activate_window(&id);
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
                    self.layout.with_windows_mut(|w, _| {
                        if w.id == id && w.title != new_title {
                            w.title = new_title.clone();
                            w.recompute_rules(cfg, false);
                        }
                    });
                }
            }
            WindowEvent::MovedOrResized { element, .. } => {
                let Some(wid) = element.window_id() else { return };
                let id = wid as u64;
                if element.is_native_fullscreen() {
                    if self.layout.has_window(&id) {
                        self.mover.forget_window(wid);
                        self.layout.remove_window(&id, Transaction::new());
                        self.commit_and_sync(false);
                    }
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
                    self.layout.with_windows_mut(|w, _| {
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
                        self.layout.update_window(&id, None);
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
                        self.layout.remove_window(&id, Transaction::new());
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
                // Discover any windows visible on the newly active macOS Space.
                let discovered = windows::enumerate_all_windows();
                let mut added = false;
                for w in discovered {
                    if w.is_minimized || w.is_native_fullscreen {
                        continue;
                    }
                    if !self.layout.has_window(&(w.wid as u64)) {
                        self.add_discovered_window(w, false);
                        added = true;
                    }
                }
                if added {
                    self.commit_and_sync(false);
                }
            }
        }
    }

    fn handle_tap_event(&mut self, ev: TapEvent) {
        match ev {
            TapEvent::BindTriggered(action) => {
                self.dispatch_action(action);
            }
            TapEvent::OverviewClick(pt) => {
                let hit = self.overview.as_ref().and_then(|ov| ov.hit_test(pt));
                if let Some(id) = hit {
                    if self.layout.has_window(&id) {
                        self.layout.activate_window(&id);
                    }
                }
                self.layout.close_overview();
                self.commit_and_sync(true);
            }
            TapEvent::OverviewClose => {
                self.layout.close_overview();
                self.commit_and_sync(true);
            }
            TapEvent::InteractiveMoveBegin(pt) => {
                if let Some((win_id, out, local_pt)) = self.hit_window_and_output(pt) {
                    if self.layout.interactive_move_begin(win_id, &out, local_pt) {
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
                        self.layout
                            .interactive_move_update(&window_id, delta, out, local_pt);
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::InteractiveMoveEnd => {
                if let Some(ActiveDrag::Move { window_id, .. }) = self.active_drag.take() {
                    self.layout.interactive_move_end(&window_id);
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
                    if self.layout.interactive_resize_begin(win_id, edges) {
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
                    self.layout.interactive_resize_update(&window_id, delta);
                    self.commit_and_sync(false);
                }
            }
            TapEvent::InteractiveResizeEnd => {
                if let Some(ActiveDrag::Resize { window_id, .. }) = self.active_drag.take() {
                    self.layout.interactive_resize_end(&window_id);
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
                    if self.layout.focus_window_id().copied() != Some(id)
                        && self.layout.should_trigger_focus_follows_mouse_on(&id)
                    {
                        self.layout.activate_window_without_raising(&id);
                        self.commit_and_sync(true);
                    }
                }
            }
        }
    }

    fn dispatch_action(&mut self, action: Action) {
        tracing::debug!("action: {action:?}");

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
            Action::CloseWindow => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.close_window_by_id(id);
                }
            }
            Action::CloseWindowById(id) => {
                self.close_window_by_id(id);
            }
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
            Action::ToggleWindowedFullscreenById(id) => {
                self.layout.toggle_windowed_fullscreen(&id)
            }
            Action::SetWindowedFullscreen => {
                if let Some(id) = self.layout.focus_window_id().copied() {
                    self.layout.set_windowed_fullscreen(&id, true);
                }
            }
            Action::SetWindowedFullscreenById(id) => {
                self.layout.set_windowed_fullscreen(&id, true)
            }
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
            Action::FocusWindowPrevious(..) => {
                if let Some(id) = self.prev_focused_wid {
                    if self.layout.has_window(&id) {
                        self.layout.activate_window(&id);
                    }
                }
            }
            Action::FocusColumnLeft | Action::FocusColumnLeftUnderMouse => {
                self.layout.focus_left()
            }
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
            Action::MoveColumnToIndex(idx, focus) => {
                self.layout.move_column_to_index(idx.saturating_sub(1), focus)
            }
            Action::MoveWindowDown(focus) => self.layout.move_down(focus),
            Action::MoveWindowUp(focus) => self.layout.move_up(focus),
            Action::MoveWindowDownOrToWorkspaceDown => {
                self.layout.move_down_or_to_workspace_down()
            }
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
            Action::MoveWindowToTilingById(id) => {
                self.layout.set_window_floating(Some(&id), false)
            }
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
            Action::MoveWindowToWorkspaceDown(focus) => {
                self.layout.move_to_workspace_down(focus)
            }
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
                if let Some((_, out)) = self.outputs.get(&name).cloned() {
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
                if let Some((_, out)) = self.outputs.get(&name).cloned() {
                    self.layout
                        .move_to_output(None, &out, None, ActivateWindow::Yes);
                }
            }
            Action::MoveWindowToMonitorById { id, output } => {
                if let Some((_, out)) = self.outputs.get(&output).cloned() {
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
                if let Some((_, out)) = self.outputs.get(&name).cloned() {
                    self.layout.move_column_to_output(&out, None, true);
                }
            }
            Action::MoveWorkspaceToMonitor(name) => {
                if let Some((_, out)) = self.outputs.get(&name).cloned() {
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
                let target = self.outputs.get(&output_name).map(|(_, o)| o.clone());
                if let (Some((old_output, old_idx)), Some(new_output)) =
                    (self.resolve_workspace_ref(&reference), target)
                {
                    self.layout
                        .move_workspace_to_output_by_id(old_idx, old_output, &new_output);
                }
            }

            // Overview
            Action::ToggleOverview => self.layout.toggle_overview(),
            Action::OpenOverview => {
                self.layout.open_overview();
            }
            Action::CloseOverview => {
                self.layout.close_overview();
            }

            // Config reload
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
                    Err(err) => tracing::error!("failed to reload config: {err}"),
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
        if let Some((win, _)) = self.layout.find_window_and_output(&id) {
            win.element.close(win.pid);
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

    fn neighbor_output(&self, dx: i32, dy: i32) -> Option<Output> {
        let active = self.layout.active_output()?;
        let cur = active.geometry();
        let cur_cx = cur.loc.x + cur.size.w / 2;
        let cur_cy = cur.loc.y + cur.size.h / 2;

        self.outputs
            .values()
            .filter(|(_, o)| o != active)
            .filter_map(|(_, o)| {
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
        let mut outs: Vec<Output> = self.outputs.values().map(|(_, o)| o.clone()).collect();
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

    fn apply_reloaded_config(&mut self, cfg: Config) {
        tracing::info!("reloading configuration");
        log_config_warnings(&cfg);
        self.sa.set_enabled(cfg.macos.scripting_addition);
        let compositor_mod = cfg.input.mod_key.unwrap_or(ModKey::Alt);
        *self.bind_matcher.borrow_mut() = BindMatcher::from_config(&cfg.binds, compositor_mod);
        self.layout.update_config(&cfg);
        let corner_radius = resolve_corner_radius(&cfg);
        if let Some(ref mut fr) = self.focus_ring {
            fr.update_config(&cfg.layout.focus_ring, corner_radius);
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
        self.layout.with_windows_mut(|w, _| {
            w.recompute_rules(cfg_ref, false);
        });
        self.commit_and_sync(false);
    }

    fn handle_ipc_request(&mut self, req: Request) -> Reply {
        match req {
            Request::Version => Ok(Response::Version(env!("CARGO_PKG_VERSION").to_string())),
            Request::Outputs => {
                let mut map = HashMap::new();
                for (name, (disp, _)) in &self.outputs {
                    map.insert(name.clone(), display_to_ipc(disp));
                }
                Ok(Response::Outputs(map))
            }
            Request::FocusedOutput => {
                let out = self
                    .layout
                    .active_output()
                    .and_then(|o| self.outputs.get(&o.name()))
                    .map(|(d, _)| display_to_ipc(d));
                Ok(Response::FocusedOutput(out))
            }
            Request::Workspaces => Ok(Response::Workspaces(self.ipc_workspaces())),
            Request::Windows => Ok(Response::Windows(self.ipc_windows())),
            Request::FocusedWindow => {
                let focused_id = self.layout.focus_window_id().copied();
                let win = focused_id.and_then(|id| {
                    self.ipc_windows().into_iter().find(|w| w.id == id)
                });
                Ok(Response::FocusedWindow(win))
            }
            Request::OverviewState => Ok(Response::OverviewState(IpcOverview {
                is_open: self.layout.is_overview_open(),
            })),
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
        let active_out = self.layout.active_output();
        let mut out = Vec::new();
        for (mon, idx, ws) in self.layout.workspaces() {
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
        let focused_id = self.layout.focus_window_id().copied();
        let mut out = Vec::new();
        self.layout.with_windows(|w, _output, ws_id, layout| {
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
        self.outputs
            .values()
            .find(|(d, _)| {
                pt.x >= d.frame.origin.x
                    && pt.x <= d.frame.origin.x + d.frame.size.width
                    && pt.y >= d.frame.origin.y
                    && pt.y <= d.frame.origin.y + d.frame.size.height
            })
            .or_else(|| self.outputs.values().next())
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
                    if let Some(out) = self.layout.active_output().cloned() {
                        self.layout.view_offset_gesture_begin(&out, None, true);
                    }
                }
                GestureEvent::ViewOffsetUpdate { delta_x, timestamp } => {
                    self.layout
                        .view_offset_gesture_update(delta_x, timestamp, true);
                }
                GestureEvent::ViewOffsetEnd => {
                    self.layout.view_offset_gesture_end(Some(true));
                    needs_focus_sync = true;
                }
                GestureEvent::WorkspaceBegin => {
                    if let Some(out) = self.layout.active_output().cloned() {
                        self.layout.workspace_switch_gesture_begin(&out, true);
                    }
                }
                GestureEvent::WorkspaceUpdate { delta_y, timestamp } => {
                    self.layout
                        .workspace_switch_gesture_update(delta_y, timestamp, true);
                }
                GestureEvent::WorkspaceEnd => {
                    self.layout.workspace_switch_gesture_end(Some(true));
                    needs_focus_sync = true;
                }
                GestureEvent::ToggleOverview => {
                    self.layout.toggle_overview();
                    needs_focus_sync = true;
                }
                GestureEvent::CloseOverview => {
                    if self.layout.is_overview_open() {
                        self.layout.close_overview();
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
                        id: self.layout.focus_window_id().copied(),
                    },
                    IpcEvent::OverviewOpenedOrClosed {
                        is_open: self.layout.is_overview_open(),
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
                let ffm = self.config.input.focus_follows_mouse.is_some();
                let state_tap = Rc::clone(self_rc);
                if let Some(tap) =
                    EventTap::install(matcher, overview_flag, ffm, false, move |ev| {
                        if let Ok(mut st) = state_tap.try_borrow_mut() {
                            st.handle_tap_event(ev);
                        }
                    })
                {
                    tracing::info!("CGEventTap attached — global keybinds are now active");
                    self.event_tap = Some(tap);
                    self.sync_menubar_and_events();
                }
            }

            if let Some(res) = self.config_watcher.poll_reload() {
                match res {
                    Ok(cfg) => self.apply_reloaded_config(cfg),
                    Err(err) => tracing::error!("config hot-reload error: {err}"),
                }
            }
        }

        // Periodically check if the Dock scripting addition socket appeared (e.g. after the user
        // ran `sudo yabai --load-sa` in a terminal while makiwm was already running).
        if self.last_sa_poll.elapsed() >= Duration::from_secs(5) {
            self.last_sa_poll = Instant::now();
            if self.sa.reprobe_if_needed() {
                self.commit_and_sync(false);
            }
        }

        if self.layout.are_animations_ongoing(None) {
            self.commit_and_sync(false);
        }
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

    println!("\nDisplays ({}):", state.outputs.len());
    for (disp, _) in state.outputs.values() {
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

    println!("\nComputed window placements ({}):", state.last_placements.len());
    for p in &state.last_placements {
        let info = state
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
    let server = IpcServer::bind(socket_path, waker.clone())?;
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
    let state_tap = Rc::clone(&state);
    let tap = EventTap::install(matcher, overview_open_flag, ffm, false, move |ev| {
        if let Ok(mut st) = state_tap.try_borrow_mut() {
            st.handle_tap_event(ev);
        }
    });
    state.borrow_mut().event_tap = tap;
    state.borrow_mut().sync_menubar_and_events();

    // 4. Start repeating frame timer for animations, permission hot-attach & config hot-reload.
    let state_tick = Rc::clone(&state);
    let _timer = RunLoopTimer::repeating(1.0 / fps, move || {
        if let Ok(mut st) = state_tick.try_borrow_mut() {
            st.tick(&state_tick);
        }
    });

    // 5. Run startup commands and enter CFRunLoop.
    state.borrow().spawn_startup_commands();
    tracing::info!("makiwm running (animation target: {fps:.0} fps)");
    crate::platform::run_loop();

    Ok(())
}

/// Logs each bind or config section makiwm will ignore, so a config brought over from niri
/// doesn't fail silently.
fn log_config_warnings(config: &Config) {
    for warning in crate::compat::config_warnings(config) {
        tracing::warn!("config: {warning}");
    }
}
