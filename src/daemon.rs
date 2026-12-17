//! Main `makiwm` daemon: bridges `Wm` (the platform-free niri layout core), `Overlays`,
//! `IpcServer`, and macOS Accessibility / window movers / input taps.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use makiwm_layout::geometry::{Logical, Point, Rectangle, Size};
use makiwm_layout::{Clock, Output, WindowPlacement, WorkspaceId};
use niri_config::binds::Action;
use niri_config::input::ModKey;
use niri_config::output::OutputName;
use niri_config::Config;
use niri_ipc::{Event as IpcEvent, PickedColor, Reply, Request, Response};
use objc2::MainThreadMarker;

use crate::config_loader::{resolve_config_path, ConfigWatcher};
use crate::exclusive_zone::{Zone, Zones};
use crate::ipc::{self, IpcEventTracker, IpcMessage, IpcServer, MAKIWM_SOCKET_ENV};
use crate::mac_window::MacWindow;
use crate::mru::AwayReason;
use crate::overlays::{OverlayFlags, Overlays};
use crate::platform::ax::{self, AxElement, WindowKind};
use crate::platform::banner::BannerKind;
use crate::platform::displays::{self, Display};
use crate::platform::dock_plugin::{DirectMoves, DockPlugin};
use crate::platform::event_tap::{EventTap, TapEvent, TapQueue};
use crate::platform::ffi::{kAXErrorSuccess, pid_t, CGPoint, CGRect, CGWindowID};
use crate::platform::focus;
use crate::platform::gestures::TrackpadGestures;
use crate::platform::keymap::BindMatcher;
use crate::platform::lid::{LidEvent, LidWatcher};
use crate::platform::mover::{
    placement_target_rect, MoveOptions, MovePriority, PlacementContext, WindowMover,
};
use crate::platform::windows::{
    self, DiscoveredWindow, OtherSpacesTracker, WindowEvent, WindowWatcher,
};
use crate::platform::workspace_hud::WorkspaceHudInfo;
use crate::platform::{RunLoopSource, RunLoopTimer};
use crate::plugin_cmd::DockReloader;
use crate::session::{self, LayoutSnapshot};
use crate::wm::{
    hit_placement, AwayWindow, ExternalFocusAction, FocusSyncTracker, FocusTarget, Wm,
};

enum PendingPick {
    Window(std::sync::mpsc::Sender<Reply>),
    Color(std::sync::mpsc::Sender<Reply>),
}

/// Subtle vertical follow-through animation applied to a window/column carried across workspaces
/// (`Mod+Shift+J`/`K`), since niri's layout cancels the viewport slide `(+H)` with the column's
/// own `(-H)` offset.
#[derive(Debug, Clone, Copy)]
struct CarriedWindowSlide {
    window_id: u64,
    start_offset_y: f64,
    started_at: Instant,
    duration: Duration,
}

impl CarriedWindowSlide {
    const OFFSET_PX: f64 = 160.0;
    const DURATION: Duration = Duration::from_millis(220);

    fn new(window_id: u64, direction: i8) -> Self {
        Self {
            window_id,
            start_offset_y: f64::from(direction) * Self::OFFSET_PX,
            started_at: Instant::now(),
            duration: Self::DURATION,
        }
    }

    /// Remaining Y offset using cubic ease-out (`(1 - t)^3`), or `None` once settled.
    fn current_offset(&self, now: Instant) -> Option<f64> {
        let t = now.saturating_duration_since(self.started_at).as_secs_f64()
            / self.duration.as_secs_f64();
        if t >= 1.0 {
            None
        } else {
            let rem = 1.0 - t;
            Some(self.start_offset_y * rem * rem * rem)
        }
    }
}

struct DaemonState {
    config: Config,
    config_watcher: ConfigWatcher,
    clock: Clock,
    wm: Wm<MacWindow>,
    displays: HashMap<String, Display>,
    bind_matcher: Rc<RefCell<BindMatcher>>,
    mover: WindowMover,
    /// makiwm's own Dock plug-in (MAKI-65): direct window moves when it's loaded.
    dock_plugin: Arc<DockPlugin>,
    /// Reloads the plug-in in the background when the Dock restarts (MAKI-68).
    dock_reloader: DockReloader,
    /// Whether the last placement pass ran with direct moves; a change re-places every window.
    direct_moves_active: bool,
    socket_path: PathBuf,
    dry_run: bool,
    last_focused_wid: Option<u64>,
    native_fullscreen_focused: bool,
    /// Elements of the windows the switcher lists while they're out of the layout (minimized,
    /// hidden, native full screen), to bring them back when picked (MAKI-57). Where they sat is
    /// kept in `wm.away`, so they return to their spot (MAKI-71).
    away_elements: HashMap<u64, AxElement>,
    /// A window brought back from the switcher, to focus once it's in the layout again.
    focus_on_return: Option<(u64, Instant)>,
    /// A focus action pressed in a native full-screen app takes the app out of full screen
    /// first; the actions wait here until its window is back in the layout (MAKI-71).
    fullscreen_exit: Option<FullscreenExit>,
    focus_tracker: FocusSyncTracker,
    last_config_poll: Instant,
    last_vanished_check: Instant,
    missing_windows: HashSet<u64>,
    other_spaces: OtherSpacesTracker,
    /// Windows taken out of the layout because macOS has them on another desktop (window id →
    /// pid). They come back as new columns once they're on the shown desktop again.
    set_aside: HashMap<u64, pid_t>,
    /// Windows that left the layout for native macOS fullscreen, mapped to their owning PID so we
    /// keep polling for their return even if `AXPosition` stays temporarily locked past
    /// `SPACE_RESCAN_DELAY` (their previous spot is held in `wm.away`).
    native_fullscreen_windows: HashMap<u64, pid_t>,
    last_fs_poll: Instant,
    layout_path: Option<PathBuf>,
    saved_layout: Option<LayoutSnapshot>,
    last_layout_save: Instant,
    layout_ready: bool,
    /// After the connected displays changed: when to restore the new topology's saved layout.
    /// Saving waits until then, so the layout macOS collapsed onto the remaining displays
    /// doesn't overwrite it.
    topology_restore_at: Option<Instant>,
    /// The displays' ids and bounds as CoreGraphics last reported them, and when they were
    /// last compared: a change makiwm wasn't told about is still picked up within a second.
    display_signature: Vec<(u32, CGRect)>,
    last_display_poll: Instant,
    /// Tiled windows whose real size didn't match the layout's at the last size audit.
    size_audit: HashMap<u64, SizeAudit>,
    last_size_audit: Instant,
    ax_ready: bool,
    ipc_server: Option<IpcServer>,
    ipc_events: IpcEventTracker,
    /// Space bars reserve along output edges (`SetExclusiveZone`), per IPC client.
    exclusive_zones: Zones,
    gestures: Option<TrackpadGestures>,
    watcher: Option<WindowWatcher>,
    event_tap: Option<InstalledTap>,
    /// Tap events the tap callback queued; handled on the next run-loop turn (MAKI-55).
    tap_queue: Rc<RefCell<TapQueue>>,
    overlay_flags: OverlayFlags,
    overlays: Option<Overlays>,
    pending_pick: Option<PendingPick>,
    last_placements: Vec<WindowPlacement<u64>>,
    last_active_workspaces: HashMap<String, WorkspaceId>,
    last_active_workspace_idx: HashMap<String, usize>,
    carried_slide: Option<CarriedWindowSlide>,
    pending_hud_move: Option<i8>,
    native_mouse_dragging: bool,
    /// When to look for new windows after the active Space changed; pushed back by each
    /// further change so a swipe across desktops scans once.
    space_rescan_at: Option<Instant>,
    /// New windows that weren't ready to manage yet, to look at again (MAKI-58).
    reinspections: Vec<Reinspection>,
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
        let mut wm = Wm::new(clock.clone(), &config);
        wm.apply_config(&config, false);
        let plugin_enabled = config.macos.dock_plugin && !dry_run;
        let dock_plugin = Arc::new(DockPlugin::new(plugin_enabled));
        let dock_reloader = DockReloader::new(plugin_enabled);
        let mover =
            WindowMover::with_direct_moves(Arc::clone(&dock_plugin) as Arc<dyn DirectMoves>);
        let bind_matcher = Rc::new(RefCell::new(BindMatcher::for_config(&config)));
        let overlay_flags = OverlayFlags::new();
        let overlays = (!dry_run)
            .then(|| Overlays::new(mtm, &config, overlay_flags.clone(), mover.capture_opacity()));

        let mut state = Self {
            config,
            config_watcher,
            clock,
            wm,
            displays: HashMap::new(),
            bind_matcher,
            mover,
            dock_plugin,
            dock_reloader,
            direct_moves_active: false,
            socket_path,
            dry_run,
            last_focused_wid: None,
            native_fullscreen_focused: false,
            away_elements: HashMap::new(),
            focus_on_return: None,
            fullscreen_exit: None,
            focus_tracker: FocusSyncTracker::default(),
            last_config_poll: Instant::now(),
            last_vanished_check: Instant::now(),
            missing_windows: HashSet::new(),
            other_spaces: OtherSpacesTracker::default(),
            set_aside: HashMap::new(),
            native_fullscreen_windows: HashMap::new(),
            last_fs_poll: Instant::now(),
            layout_path: session::default_path(),
            saved_layout: None,
            last_layout_save: Instant::now(),
            layout_ready: false,
            topology_restore_at: None,
            display_signature: Vec::new(),
            last_display_poll: Instant::now(),
            size_audit: HashMap::new(),
            last_size_audit: Instant::now(),
            ax_ready: ax::is_trusted(false),
            ipc_server: None,
            ipc_events: IpcEventTracker::default(),
            exclusive_zones: Zones::default(),
            gestures: None,
            watcher: None,
            event_tap: None,
            tap_queue: Rc::new(RefCell::new(TapQueue::default())),
            overlay_flags,
            overlays,
            pending_pick: None,
            last_placements: Vec::new(),
            last_active_workspaces: HashMap::new(),
            last_active_workspace_idx: HashMap::new(),
            carried_slide: None,
            pending_hud_move: None,
            native_mouse_dragging: false,
            space_rescan_at: None,
            reinspections: Vec::new(),
        };

        state.sync_displays(mtm);
        state.wm.ensure_named_workspaces(&state.config);
        state.focus_output_at_startup();
        if state.ax_ready {
            state.discover_initial_windows();
        }
        state
    }

    /// The connected displays, for keying saved layouts.
    fn topology(&self) -> String {
        session::topology_of(self.displays.keys().map(String::as_str))
    }

    /// Hands `output "…" { own-workspace }` to the layout core, per connected display.
    fn apply_own_workspace_rows(&mut self) {
        let rows = self
            .displays
            .values()
            .filter_map(|d| {
                let name = output_name(d);
                let (order, out) = self
                    .config
                    .outputs
                    .0
                    .iter()
                    .enumerate()
                    .find(|(_, o)| name.matches(&o.name))?;
                Some((d.name.clone(), (out.own_workspace?, order)))
            })
            .collect();
        self.wm.set_own_workspace_rows(rows);
    }

    /// Hands `output "…" { backdrop-color }` to the Overview, per connected display.
    fn apply_output_backdrops(&mut self) {
        let colors = self
            .displays
            .values()
            .filter_map(|d| {
                let color = self.config.outputs.find(&output_name(d))?.backdrop_color?;
                Some((d.name.clone(), color))
            })
            .collect();
        if let Some(ref mut overlays) = self.overlays {
            overlays.set_output_backdrops(colors);
        }
    }

    /// `output "…" { focus-at-startup; }`: start on that display instead of the main one.
    fn focus_output_at_startup(&mut self) {
        let target = self.displays.values().find(|d| {
            self.config
                .outputs
                .find(&output_name(d))
                .is_some_and(|o| o.focus_at_startup)
        });
        if let Some(out) = target.and_then(|d| self.wm.outputs.get(&d.name)) {
            tracing::info!("focusing {:?} at startup (focus-at-startup)", out.name());
            self.wm.layout.focus_output(&out.clone());
        }
    }

    /// Compares the real size of each tiled window on screen with the layout's, once a second
    /// while nothing moves. Accessibility reports a resize as done even when the app ignores
    /// it or settles on another size, and the mover then never sends it again. So a window
    /// that doesn't match gets its resize sent again (twice, a second apart); if it then still
    /// stays clearly wider than asked, the app won't go narrower: that becomes the window's
    /// minimum width, and the layout widens its column to fit instead of letting it overlap
    /// the next one, as niri does with a Wayland client's minimum size.
    fn audit_window_sizes(&mut self) {
        if self.last_size_audit.elapsed() < SIZE_AUDIT_INTERVAL {
            return;
        }
        self.last_size_audit = Instant::now();
        if !self.ax_ready
            || self.topology_restore_at.is_some()
            || self.wm.active_drag.is_some()
            || self.native_mouse_dragging
            || self.wm.layout.is_overview_open()
            || self.has_active_animations()
        {
            return;
        }
        let now = Instant::now();
        let mut seen = HashSet::new();
        let mut resend = Vec::new();
        let mut learned = Vec::new();
        for p in &self.last_placements {
            if !p.visible
                || p.is_floating
                || p.is_fullscreen
                || self.other_spaces.managed.contains(&p.id)
            {
                continue;
            }
            let Some(disp) = self.displays.get(&p.output_name) else {
                continue;
            };
            let rect = CGRect::new(p.rect.loc.x, p.rect.loc.y, p.rect.size.w, p.rect.size.h);
            if spills_onto_other_display(rect, disp.frame, &self.displays) {
                continue;
            }
            let Some(actual) = windows::window_bounds(p.id as CGWindowID) else {
                continue;
            };
            let want = (p.rect.size.w.round() as i32, p.rect.size.h.round() as i32);
            let got = (
                actual.size.width.round() as i32,
                actual.size.height.round() as i32,
            );
            if (got.0 - want.0).abs() <= SIZE_TOLERANCE && (got.1 - want.1).abs() <= SIZE_TOLERANCE
            {
                continue;
            }
            seen.insert(p.id);
            match self.size_audit.get_mut(&p.id) {
                Some(a) if a.want == want => {
                    if a.done || now.duration_since(a.resent_at) < SIZE_AUDIT_INTERVAL {
                        continue;
                    }
                    if a.resends < SIZE_RESENDS {
                        a.resends += 1;
                        a.resent_at = now;
                        resend.push((p.id, want, got));
                        continue;
                    }
                    a.done = true;
                    // Only widths: a column too narrow for its window makes it overlap the next
                    // one. Heights are left to the resends: apps snapping to a text grid or
                    // stopping at a display edge end up taller than asked without that being
                    // a minimum, and a tile taller than its screen would spill off it.
                    if got.0 > want.0 + MIN_WIDTH_MARGIN {
                        learned.push((p.id, Some(got.0), None));
                    }
                }
                _ => {
                    self.size_audit.insert(
                        p.id,
                        SizeAudit {
                            want,
                            resends: 1,
                            resent_at: now,
                            done: false,
                        },
                    );
                    resend.push((p.id, want, got));
                }
            }
        }
        self.size_audit.retain(|id, _| seen.contains(id));

        for (id, want, got) in &resend {
            tracing::info!(
                "window {id} is {}x{} instead of {}x{}; resizing it again",
                got.0,
                got.1,
                want.0,
                want.1
            );
            self.mover.resize_again(*id as CGWindowID);
        }
        let mut relayout = false;
        for (id, w, h) in learned {
            let Some((win, _)) = self.wm.layout.find_window_and_output(&id) else {
                continue;
            };
            if win.learn_min_size(w, h) {
                let min = makiwm_layout::LayoutElement::min_size(win);
                tracing::info!(
                    "window {id} ({} {:?}) won't go below {}x{}: sizing its column to fit",
                    win.app_id,
                    win.title,
                    min.w,
                    min.h
                );
                self.wm.layout.update_window(&id, None);
                relayout = true;
            }
        }
        if relayout {
            self.commit_and_sync(false);
        } else if !resend.is_empty() {
            let placements = self.last_placements.clone();
            self.apply_placements(&placements);
        }
    }

    /// Syncs the outputs when CoreGraphics reported a display change, or when its view of the
    /// displays differs from the last one (checked every second, as a safety net).
    fn poll_displays(&mut self) {
        let reconfigured = displays::take_reconfigured();
        if !reconfigured && self.last_display_poll.elapsed() < DISPLAY_POLL_INTERVAL {
            return;
        }
        self.last_display_poll = Instant::now();
        if let Some(ref overlays) = self.overlays {
            overlays.repin_windows();
        }
        if !reconfigured && displays::signature() == self.display_signature {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        self.sync_displays(mtm);
        self.commit_and_sync(false);
    }

    fn sync_displays(&mut self, mtm: MainThreadMarker) {
        self.display_signature = displays::signature();
        let current = displays::displays(mtm);
        let current_names: HashSet<String> = current.iter().map(|d| d.name.clone()).collect();
        let topology_before = self.topology();
        if self.layout_ready
            && self.topology_restore_at.is_none()
            && session::topology_of(current_names.iter().map(String::as_str)) != topology_before
        {
            // Keep the outgoing topology's layout before its outputs (and their windows) go.
            self.save_layout_now();
        }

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

        for disp in current {
            let geo = cg_rect_to_logical(disp.frame);
            let work = cg_rect_to_logical(self.exclusive_zones.work_area(
                &disp.name,
                disp.frame,
                disp.visible_frame,
            ));
            if let (Some(old_disp), Some(out)) = (
                self.displays.get_mut(&disp.name),
                self.wm.outputs.get(&disp.name),
            ) {
                let changed = old_disp.frame != disp.frame
                    || old_disp.visible_frame != disp.visible_frame
                    || (old_disp.scale - disp.scale).abs() > 1e-6;
                if changed {
                    tracing::info!(
                        "display {:?} changed to {}x{} at {},{} @ {:.1}x (work {}x{} at {},{})",
                        disp.name,
                        geo.size.w,
                        geo.size.h,
                        geo.loc.x,
                        geo.loc.y,
                        disp.scale,
                        work.size.w,
                        work.size.h,
                        work.loc.x,
                        work.loc.y
                    );
                    out.set_geometry(geo);
                    out.set_working_area(work);
                    out.set_scale(disp.scale);
                    self.wm.layout.update_output_size(out);
                    *old_disp = disp;
                }
            } else {
                tracing::info!(
                    "adding display {:?} ({}x{} @ {:.1}x, work {}x{} at {},{})",
                    disp.name,
                    geo.size.w,
                    geo.size.h,
                    disp.scale,
                    work.size.w,
                    work.size.h,
                    work.loc.x,
                    work.loc.y
                );
                let out = Output::new(disp.name.clone(), geo, disp.scale);
                out.set_working_area(work);
                let layout_override = self
                    .config
                    .outputs
                    .find(&output_name(&disp))
                    .and_then(|o| o.layout.clone());
                self.wm.add_output(out, layout_override);
                self.displays.insert(disp.name.clone(), disp);
            }
        }

        self.apply_output_backdrops();
        self.apply_own_workspace_rows();
        if self.layout_ready && self.topology() != topology_before {
            tracing::info!(
                "displays changed from {topology_before:?} to {:?}",
                self.topology()
            );
            // Let macOS finish moving windows between displays before restoring.
            self.topology_restore_at = Some(Instant::now() + TOPOLOGY_SETTLE);
            self.saved_layout = None;
        }
    }

    /// Asks every app for its windows, skipping apps known not to answer (each would cost the
    /// main thread a full timeout). Apps that don't answer now are retried later and their
    /// windows adopted once they do.
    fn scan_windows(&mut self) -> Vec<DiscoveredWindow> {
        let watcher = self.watcher.as_ref();
        let scan =
            windows::enumerate_windows(|pid| watcher.is_some_and(|w| w.is_unresponsive(pid)));
        if let Some(watcher) = self.watcher.as_mut() {
            for pid in scan.unanswered {
                watcher.mark_unresponsive(pid);
            }
        }
        scan.windows
    }

    fn discover_initial_windows(&mut self) {
        self.dock_plugin.reprobe_if_due();
        let direct = self.dock_plugin.is_active();
        if direct != self.direct_moves_active {
            self.direct_moves_active = direct;
            self.wm
                .apply_config(&self.config, self.dock_plugin.can_slide());
        }
        // When the Dock plug-in can move windows between Spaces (MAKI-69), gather windows from
        // other regular desktops onto the shown desktop *before* the initial scan so they join
        // the layout and restore to their saved workspaces immediately.
        if self.dock_plugin.can_move_to_space() && windows::shown_spaces_are_desktops() {
            if let Some(target_space) = windows::active_desktop_space_id() {
                self.pull_other_desktop_windows_only(target_space);
            }
        }

        let discovered = self.scan_windows();
        let sys_focused = windows::system_focused_window().map(|(_, wid)| wid as u64);

        for w in discovered {
            self.take_in(w, true);
        }

        if self.config.macos.restore_layout {
            let topology = self.topology();
            if let Some(snapshot) = self
                .layout_path
                .as_deref()
                .and_then(|p| session::load(p, &topology, session::MAX_AGE))
            {
                let placed = self.wm.restore(&snapshot, &self.config, Instant::now());
                tracing::info!("restored the saved layout ({placed} window(s) put back)");
                self.saved_layout = Some(snapshot);
            }
        }
        self.layout_ready = true;
        self.check_other_spaces(true);
        let desktops = windows::max_desktops_per_display();
        if desktops > 1 && !self.dock_plugin.can_move_to_space() {
            tracing::warn!(
                "{desktops} desktops on one display: makiwm only tiles the shown one; remove the \
                 others in Mission Control so every window lands on it"
            );
            windows::notify_multiple_desktops_once(desktops);
        }
        self.native_fullscreen_focused = windows::system_focused_window_is_native_fullscreen();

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
        // A makiwm workspace lives on the shown desktop only: pull a window from another desktop
        // onto this one when the Dock plug-in supports MoveWindowToSpace (MAKI-69), otherwise set
        // it aside until the user brings it here.
        if windows::shown_spaces_are_desktops() && windows::is_window_on_other_space(w.wid) {
            let pulled = self
                .dock_plugin
                .can_move_to_space()
                .then(windows::active_desktop_space_id)
                .flatten()
                .is_some_and(|space| self.dock_plugin.move_window_to_space(w.wid, space));
            if !pulled {
                self.set_aside.insert(id, w.pid);
                return;
            }
        }
        // Windows can arrive through app activation for processes we never saw launch (agents
        // don't post NSWorkspace launch notifications). `watch_app` is a no-op if already watched.
        if let Some(ref mut watcher) = self.watcher {
            watcher.watch_app(w.pid);
        }
        let is_dialog = w.kind == WindowKind::Dialog;
        let mac_win = MacWindow::from_discovered(w, &self.config, is_at_startup);
        let wid = mac_win.wid;
        tracing::debug!(
            "adding window id={} pid={} app={:?} title={:?} dialog={}",
            id,
            mac_win.pid,
            mac_win.app_id,
            mac_win.title,
            is_dialog
        );
        self.wm.adopt_window(mac_win, is_dialog, is_at_startup);
        self.native_fullscreen_windows.remove(&id);
        self.away_elements.remove(&id);
        if let Some(away) = self.wm.take_away(id) {
            if let Some(spot) = away.spot {
                tracing::debug!(
                    "window {id} is back ({}): returning it to {spot:?}",
                    away.reason.label()
                );
                self.wm
                    .return_to_spot(id, &spot, &self.config, Instant::now());
                self.mover.invalidate_window(wid);
            }
        }
    }

    /// Adds a discovered window to the layout, or, if it's minimized or in native full screen,
    /// lists it in the switcher as away (MAKI-57). Returns whether the layout changed.
    fn take_in(&mut self, w: DiscoveredWindow, is_at_startup: bool) -> bool {
        if !w.is_minimized && !w.is_native_fullscreen {
            let id = w.wid as u64;
            if self.wm.layout.has_window(&id) {
                return false;
            }
            self.add_discovered_window(w, is_at_startup);
            return self.wm.layout.has_window(&id);
        }
        let id = w.wid as u64;
        if self.wm.layout.has_window(&id) {
            return false;
        }
        let reason = if w.is_native_fullscreen {
            // Watched until it leaves full screen, then adopted.
            self.native_fullscreen_windows.entry(id).or_insert(w.pid);
            AwayReason::Fullscreen
        } else {
            AwayReason::Minimized
        };
        self.wm.add_away(
            id,
            AwayWindow {
                reason,
                pid: w.pid,
                app_id: (!w.app_id.is_empty()).then(|| w.app_id.clone()),
                title: w.title.clone(),
                size: Size::from((
                    w.frame.size.width.round().max(1.0) as i32,
                    w.frame.size.height.round().max(1.0) as i32,
                )),
                spot: None,
            },
        );
        self.away_elements.insert(id, w.element);
        false
    }

    /// Takes a window out of the layout for a reason it comes back from, keeping it in the
    /// switcher with its place in the recent order and in the layout (MAKI-57).
    fn send_away(&mut self, id: u64, reason: AwayReason, why: &str) {
        let Some((win, _)) = self.wm.layout.find_window_and_output(&id) else {
            return;
        };
        tracing::info!(
            "window {id} ({} {:?}) left the layout: {why} (still in the switcher)",
            win.app_id,
            win.title
        );
        let element = win.element.clone();
        self.mover.forget_window(id as CGWindowID);
        if self.wm.set_away(id, reason) {
            self.away_elements.insert(id, element);
        }
        if self.last_focused_wid == Some(id) {
            self.last_focused_wid = None;
        }
    }

    /// Forgets a window listed as away: it closed, or its app quit.
    fn forget_away(&mut self, id: u64, why: &str) {
        if let Some(away) = self.wm.away.get(&id) {
            tracing::info!(
                "window {id} ({:?} {:?}), {}, is gone: {why}",
                away.app_id,
                away.title,
                away.reason.label()
            );
        }
        self.wm.remove_window(id);
        self.away_elements.remove(&id);
        self.native_fullscreen_windows.remove(&id);
    }

    /// Brings back an away window picked in the switcher (MAKI-57): unminimizes it, unhides
    /// its app, or shows its full-screen Space. A window that comes back to the layout returns
    /// to its spot and gets focus there.
    fn bring_back(&mut self, id: u64) {
        let (Some(away), Some(element)) = (
            self.wm.away.get(&id).cloned(),
            self.away_elements.get(&id).cloned(),
        ) else {
            return;
        };
        tracing::info!(
            "bringing back window {id} ({:?}), {}",
            away.title,
            away.reason.label()
        );
        match away.reason {
            AwayReason::Minimized => {
                if windows::app_is_hidden(away.pid) {
                    windows::unhide_app(away.pid);
                }
                let err = element.set_bool("AXMinimized", false);
                if err != kAXErrorSuccess {
                    tracing::warn!("couldn't unminimize window {id} (AX error {err})");
                }
                self.focus_on_return = Some((id, Instant::now()));
            }
            AwayReason::Hidden => {
                if !windows::unhide_app(away.pid) {
                    tracing::warn!("couldn't unhide the app of window {id} (pid {})", away.pid);
                }
                self.focus_on_return = Some((id, Instant::now()));
            }
            AwayReason::Fullscreen => {
                // macOS shows the window's own Space; focus stays outside the layout, on it.
                self.wm.set_focus_outside_layout(true);
                self.wm.set_outside_window(Some(id));
                self.dispatch_focus(away.pid, id as CGWindowID, element, true);
            }
        }
    }

    /// Focuses a window brought back from the switcher once it's in the layout again; other
    /// windows of its app coming back with it would otherwise take focus.
    fn apply_focus_on_return(&mut self) {
        let Some((id, at)) = self.focus_on_return else {
            return;
        };
        if at.elapsed() > FOCUS_ON_RETURN_TIMEOUT {
            self.focus_on_return = None;
        } else if self.wm.layout.has_window(&id) {
            self.focus_on_return = None;
            self.wm.layout.activate_window(&id);
            self.wm.set_focus_outside_layout(false);
        }
    }

    fn has_active_animations(&self) -> bool {
        self.wm.layout.are_animations_ongoing(None) || self.carried_slide.is_some()
    }

    /// Commits pending configures, advances animations, refreshes layout, and pushes placements
    /// to macOS mover threads (unless `dry_run` is true).
    fn commit_and_sync(&mut self, sync_os_focus: bool) {
        self.clock.clear();
        let returning = self.focus_on_return.is_some();
        self.apply_focus_on_return();
        let sync_os_focus = sync_os_focus || (returning && self.focus_on_return.is_none());
        self.commit_pending_windows();

        self.wm.layout.advance_animations();
        self.wm.layout.refresh(true);
        self.wm.track_focus(&self.config, Instant::now());

        let cfg_ref = &self.config;
        self.wm.layout.with_windows_mut(|w, _| {
            if w.take_rules_dirty() {
                w.recompute_rules(cfg_ref, false);
            }
        });

        self.commit_pending_windows();

        let mut placements = self.wm.layout.window_placements();
        if let Some(slide) = self.carried_slide {
            if let Some(offset_y) = slide.current_offset(Instant::now()) {
                for p in &mut placements {
                    if p.id == slide.window_id && p.visible {
                        p.rect.loc.y += offset_y;
                    }
                }
            } else {
                self.carried_slide = None;
            }
        }
        self.last_placements = placements.clone();

        if self.dry_run {
            return;
        }
        self.sync_overlays();

        let frame_sync = if let Some(ref mut overlays) = self.overlays {
            overlays.sync_frame(
                &self.wm,
                &self.displays,
                &placements,
                &self.other_spaces.managed,
                self.native_fullscreen_focused,
                &self.config,
            )
        } else {
            return;
        };

        if frame_sync.overview_open {
            self.sync_menubar_and_events();
            return;
        }

        let workspace_switched = self.apply_placements(&placements);

        if sync_os_focus || frame_sync.just_closed_overview || workspace_switched {
            self.sync_focus_to_macos(workspace_switched);
        }
        self.sync_menubar_and_events();
    }

    fn commit_pending_windows(&mut self) {
        let mut updated_ids = Vec::new();
        self.wm.layout.with_windows(|win, _, _, _| {
            if win.commit_pending() {
                updated_ids.push(win.id);
            }
        });
        for id in updated_ids {
            self.wm.layout.update_window(&id, None);
        }
    }

    fn sync_menubar_and_events(&mut self) {
        let overview_open = self.wm.layout.is_overview_open();
        let workspaces = ipc::ipc_workspaces(&self.wm);
        let perms_ok = self.ax_ready && self.event_tap.is_some();

        if let Some(ref mut overlays) = self.overlays {
            overlays.update_menubar(&workspaces, perms_ok, overview_open);
        }

        if let Some(ref srv) = self.ipc_server {
            for ev in self.ipc_events.diff(&self.wm, workspaces) {
                srv.broadcast_event(&ev);
            }
        }
    }

    fn apply_placements(&mut self, placements: &[WindowPlacement<u64>]) -> bool {
        let peek = self.config.macos.off_screen_peek.max(1) as f64;
        let hide_corner = self.config.macos.hide_corner;
        let is_animating = self.has_active_animations();

        let mut active_ws_ids = HashSet::new();
        let mut active_ws_by_output = HashMap::new();
        let mut active_ws_idx_by_output = HashMap::new();
        let mut switched_outputs = Vec::new();
        let mut hud_updates: Vec<(String, WorkspaceHudInfo)> = Vec::new();
        let moved_hint = self.pending_hud_move.take();
        for mon in self.wm.layout.monitors() {
            let name = mon.output().name();
            let ws_ref = mon.active_workspace_ref();
            let ws_id = ws_ref.id();
            let ws_idx = mon.active_workspace_idx();
            let ws_total = mon.workspaces_render_geo().count();
            let ws_name = ws_ref.name().cloned();
            active_ws_ids.insert(ws_id);
            if self
                .last_active_workspaces
                .get(&name)
                .is_some_and(|prev| *prev != ws_id)
            {
                let prev_idx = self.last_active_workspace_idx.get(&name).copied();
                let direction = match moved_hint {
                    Some(d) if d != 0 => d,
                    _ => prev_idx
                        .map(|old| (ws_idx as i32 - old as i32).signum() as i8)
                        .unwrap_or(0),
                };
                switched_outputs.push(name.clone());
                hud_updates.push((
                    name.clone(),
                    WorkspaceHudInfo {
                        active_idx: ws_idx,
                        total: ws_total,
                        name: ws_name,
                        direction,
                        moved_window: moved_hint.is_some(),
                    },
                ));
            }
            active_ws_by_output.insert(name.clone(), ws_id);
            active_ws_idx_by_output.insert(name, ws_idx);
        }
        self.last_active_workspaces = active_ws_by_output;
        self.last_active_workspace_idx = active_ws_idx_by_output;

        if let Some(ref mut overlays) = self.overlays {
            for (out_name, info) in &hud_updates {
                if let Some(disp) = self.displays.get(out_name) {
                    overlays.show_workspace_hud(disp, info);
                }
            }
        }

        let workspace_switched = !switched_outputs.is_empty();
        if workspace_switched {
            self.wake_incoming_workspaces(&switched_outputs);
        }

        let mut targets: Vec<(pid_t, CGWindowID, AxElement, CGRect, MoveOptions)> = Vec::new();
        for p in placements {
            if self.other_spaces.managed.contains(&p.id) {
                continue;
            }
            let Some((win, _)) = self.wm.layout.find_window_and_output(&p.id) else {
                continue;
            };
            let (output_rect, visible_rect, neighbors) = self
                .displays
                .get(&p.output_name)
                .map(|d| {
                    (
                        d.frame,
                        d.visible_frame,
                        DisplayNeighbors::of(d, &self.displays),
                    )
                })
                .unwrap_or_else(|| {
                    let fallback = CGRect::new(0.0, 0.0, 1440.0, 900.0);
                    (fallback, fallback, DisplayNeighbors::default())
                });
            let rect = CGRect::new(
                p.rect.loc.x,
                p.rect.loc.y,
                p.rect.size.w.max(1.0),
                p.rect.size.h.max(1.0),
            );
            let on_active_ws = active_ws_ids.contains(&p.workspace_id);
            // niri lets a column half out of view peek at the edge, and slides columns across
            // it while scrolling. With another display on that side, the rest of the column
            // would show there, over that display's windows, or fly across it: such a column is
            // hidden like any scrolled-away one, mid-animation too. The focused window stays
            // shown at rest (it's only out of bounds when wider than the screen), and floating
            // windows go where they're put.
            let visible = p.visible
                && (p.is_floating
                    || (p.is_active && !is_animating)
                    || !spills_onto_other_display(rect, output_rect, &self.displays));
            let (target_rect, off_screen) = placement_target_rect(
                rect,
                visible,
                PlacementContext {
                    output_rect,
                    visible_rect,
                    on_active_ws,
                    has_display_below: neighbors.below,
                    has_display_right: neighbors.right,
                    has_display_left: neighbors.left,
                    peek,
                    hide_corner,
                    at_rest: !is_animating,
                    direct_moves: self.direct_moves_active,
                    can_slide: self.dock_plugin.can_slide(),
                },
            );
            let priority = if on_active_ws && !off_screen && p.is_active {
                MovePriority::FocusedVisible
            } else if on_active_ws && !off_screen {
                MovePriority::Visible
            } else {
                MovePriority::Hidden
            };
            targets.push((
                win.pid,
                win.wid,
                win.element.clone(),
                target_rect,
                MoveOptions {
                    priority,
                    is_animating,
                    off_screen,
                    opacity: win.effective_opacity(),
                    shadow: win.effective_shadow(),
                    visible_rect: Some(visible_rect),
                },
            ));
        }

        // Submit incoming focused windows first, then other visible active-workspace windows,
        // then outgoing/hidden windows last so incoming apps start moving and painting first.
        targets.sort_by_key(|(_, _, _, _, opts)| opts.priority);

        for (pid, wid, element, rect, opts) in targets {
            self.mover.set_frame(pid, wid, element, rect, opts);
        }
        workspace_switched
    }

    /// Wakes and raises on-view windows of newly active workspaces at `t = 0` of a switch.
    ///
    /// Raising unfocused incoming columns via async `AXRaise` wakes sleeping Electron/WebKit apps
    /// immediately and puts all incoming windows above the outgoing workspace (so unfocused
    /// columns slide over a menu-bar-clamped outgoing workspace instead of hiding behind it until
    /// the animation ends). The focused window itself is raised last by `sync_focus_to_macos`.
    fn wake_incoming_workspaces(&mut self, switched_outputs: &[String]) {
        let focused_id = self.wm.layout.focus_window_id().copied();
        let focused_is_floating = focused_id
            .and_then(|id| self.wm.layout.find_window_and_output(&id))
            .is_some_and(|(w, _)| w.is_floating.get());

        let mut incoming_wids = HashSet::new();
        let mut to_raise: Vec<(pid_t, CGWindowID, AxElement)> = Vec::new();

        for mon in self.wm.layout.monitors() {
            if !switched_outputs
                .iter()
                .any(|name| name == &mon.output().name())
            {
                continue;
            }
            let ws = mon.active_workspace_ref();
            let view_w = mon.view_size().w;

            for (tile, tile_pos, tab_visible) in ws.scrolling_space().tiles_with_render_positions()
            {
                if !tab_visible {
                    continue;
                }
                let w_size = tile.animated_window_size();
                if tile_pos.x + w_size.w <= 0.5 || tile_pos.x >= view_w - 0.5 {
                    continue;
                }
                let win = tile.window();
                if self.other_spaces.managed.contains(&win.id) {
                    continue;
                }
                incoming_wids.insert(win.wid);
                if Some(win.id) != focused_id && !focused_is_floating {
                    to_raise.push((win.pid, win.wid, win.element.clone()));
                }
            }

            if ws.is_floating_visible() {
                for (tile, _) in ws.floating_space().tiles_with_render_positions() {
                    let win = tile.window();
                    if self.other_spaces.managed.contains(&win.id) {
                        continue;
                    }
                    incoming_wids.insert(win.wid);
                    if Some(win.id) != focused_id {
                        to_raise.push((win.pid, win.wid, win.element.clone()));
                    }
                }
            }
        }

        if !incoming_wids.is_empty() {
            self.mover.begin_workspace_switch(incoming_wids);
        }
        // Only raise unfocused sibling windows in Accessibility-only mode (to lift them above a
        // menu-bar-clamped outgoing workspace). With direct moves, outgoing workspaces hide/slide
        // cleanly via SkyLight, and calling `AXRaise` on an unfocused sibling can cause macOS to
        // emit `FocusedWindowChanged` for that sibling and steal focus from a window just moved
        // onto the workspace (`Mod+Shift+J` / `Mod+Shift+K`).
        if !self.direct_moves_active {
            for (pid, wid, el) in to_raise {
                self.mover.raise_window_ax(pid, wid, el);
            }
        }
    }

    fn dispatch_focus(&mut self, pid: pid_t, wid: CGWindowID, el: AxElement, raise: bool) {
        match focus::focus_window_fast(pid, wid, raise) {
            focus::FocusAxWork::RunAx { raise: needs_raise } => {
                self.mover.focus_window_ax(pid, wid, el, needs_raise);
            }
            focus::FocusAxWork::Fallback => {
                focus::focus_window(pid, wid, &el, raise);
            }
        }
    }

    fn focus_target_for_window(&self, id: u64, fallback_pid: pid_t) -> FocusTarget {
        let mut found_pid = fallback_pid;
        let mut ws_id = None;
        let mut output_name = None;
        self.wm.layout.with_windows(|w, out, ws, _| {
            if w.id == id {
                found_pid = w.pid;
                ws_id = ws.map(|id| id.get());
                output_name = out.map(|o| o.name());
            }
        });
        FocusTarget {
            window_id: id,
            pid: found_pid,
            workspace_id: ws_id,
            output_name,
        }
    }

    fn sync_focus_to_macos(&mut self, force_refocus: bool) {
        let focused_id = self.wm.layout.focus_window_id().copied();
        // A window picked while focus was outside the layout (or carried onto a new workspace by
        // `move-column-to-workspace-down/up`) may already be the layout's focus; it still has to
        // be focused/raised in macOS.
        let refocus = self.wm.take_refocus_request() || force_refocus;
        if focused_id == self.last_focused_wid && !refocus {
            return;
        }
        let prev_id = self.last_focused_wid;
        self.last_focused_wid = focused_id;

        let Some(id) = focused_id else {
            self.focus_tracker
                .record_empty_focus(Instant::now(), prev_id);
            return;
        };
        let Some((win, _)) = self.wm.layout.find_window_and_output(&id) else {
            return;
        };

        let pid = win.pid;
        let wid = win.wid;
        let el = win.element.clone();
        let target = self.focus_target_for_window(id, pid);
        self.focus_tracker
            .record_request(Instant::now(), target, prev_id);
        self.dispatch_focus(pid, wid, el, true);
        self.wm.set_focus_outside_layout(false);
        // Returning from a native fullscreen app via a makiwm bind focuses a managed desktop
        // window directly; clear any stale `native_fullscreen_focused` flag so borders reappear
        // immediately even if the target app doesn't emit a fresh AX focus event.
        if self.set_native_fullscreen_focused(false) {
            if let Some(ref overlays) = self.overlays {
                overlays.reassert_decorations_order();
            }
        }

        if let Some(warp) = self.config.input.warp_mouse_to_focus {
            let rect = self
                .last_placements
                .iter()
                .find(|p| p.id == id && p.visible)
                .map(|p| p.rect);
            let pointer = focus::mouse_location().map(|pt| (pt.x, pt.y));
            if let (Some(rect), Some(pointer)) = (rect, pointer) {
                if let Some((x, y)) = crate::wm::warp_target(warp.mode, rect, pointer) {
                    focus::warp_mouse(x, y);
                }
            }
        }
    }

    fn reassert_window_focus(&mut self, id: u64) {
        if let Some((win, _)) = self.wm.layout.find_window_and_output(&id) {
            let pid = win.pid;
            let wid = win.wid;
            let el = win.element.clone();
            tracing::debug!("re-asserting makiwm focus on window {id} (pid={pid})");
            self.dispatch_focus(pid, wid, el, true);
        }
    }

    fn remove_windows_for_pid(&mut self, pid: pid_t, reason: &str) {
        let mut to_remove = Vec::new();
        self.wm.layout.with_windows(|w, _, _, _| {
            if w.pid == pid {
                to_remove.push(w.id);
            }
        });
        for id in to_remove {
            self.drop_window(id, reason);
        }
    }

    /// Takes a window out of the layout (and so out of the switcher) and logs why, so a
    /// window gone missing can be explained from the log.
    fn drop_window(&mut self, id: u64, reason: &str) {
        let Some((win, _)) = self.wm.layout.find_window_and_output(&id) else {
            return;
        };
        tracing::info!(
            "window {id} ({} {:?}) left the layout: {reason}",
            win.app_id,
            win.title
        );
        self.mover.forget_window(id as CGWindowID);
        self.wm.remove_window(id);
        if self.last_focused_wid == Some(id) {
            self.last_focused_wid = None;
        }
    }

    /// macOS focused a window makiwm doesn't manage (native fullscreen, another desktop, a
    /// dialog it ignores) or an app with no window. The layout keeps its focused window as the
    /// one to go back to, but the switcher and history must not treat it as the current one.
    fn note_focus_outside_layout(
        &mut self,
        source: &'static str,
        pid: pid_t,
        wid: Option<CGWindowID>,
    ) {
        if pid == std::process::id() as pid_t {
            return;
        }
        if !self.wm.is_focus_outside_layout() {
            tracing::debug!("focus left the layout ({source}): pid={pid} wid={wid:?}");
        }
        self.wm.set_focus_outside_layout(true);
        // A full-screen window the switcher lists then counts as the current one.
        self.wm.set_outside_window(wid.map(u64::from));
        self.wm.track_focus(&self.config, Instant::now());
    }

    fn focus_external_window(&mut self, source: &'static str, pid: pid_t, element: AxElement) {
        let Some(wid) = element.window_id() else {
            return;
        };
        let id = wid as u64;
        if !self.wm.layout.has_window(&id) {
            let (app_id, app_name) = windows::app_info_for_pid(pid);
            match windows::try_inspect_window(pid, &app_id, &app_name, element.clone()) {
                Ok(w) => {
                    self.take_in(w, false);
                }
                Err(windows::Rejection::NotReady) => {
                    self.schedule_reinspection(pid, element, 0, &app_name);
                }
                _ => {}
            }
        }
        if !self.wm.layout.has_window(&id) {
            self.note_focus_outside_layout(source, pid, Some(wid));
            return;
        }
        self.wm.set_focus_outside_layout(false);
        let incoming = self.focus_target_for_window(id, pid);
        let decision = self
            .focus_tracker
            .on_external_focus(Instant::now(), &incoming);
        tracing::debug!(
            "external focus ({source}): wid={id} pid={pid} ws={:?} out={:?} -> {decision:?}",
            incoming.workspace_id,
            incoming.output_name
        );
        match decision {
            ExternalFocusAction::Confirmed | ExternalFocusAction::Ignore => {}
            ExternalFocusAction::Reassert(target_id) => self.reassert_window_focus(target_id),
            ExternalFocusAction::Follow => {
                if self.wm.layout.focus_window_id() != Some(&id) {
                    self.wm.layout.activate_window(&id);
                    self.last_focused_wid = Some(id);
                    self.commit_and_sync(false);
                }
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
                self.native_fullscreen_windows
                    .retain(|_, owner| *owner != pid);
                self.reinspections.retain(|r| r.pid != pid);
                let away: Vec<u64> = self
                    .wm
                    .away
                    .iter()
                    .filter(|(_, a)| a.pid == pid)
                    .map(|(&id, _)| id)
                    .collect();
                for id in away {
                    self.forget_away(id, "its app quit");
                }
                self.remove_windows_for_pid(pid, "its app quit");
                self.mover.remove_app(pid);
                self.commit_and_sync(true);
            }
            WindowEvent::AppActivated(pid) => {
                // If makiwm itself just focused `pid`, skip the synchronous `AXFocusedWindow`
                // round trip on the main thread: busy browsers/Electron apps (e.g. Zen/Firefox)
                // can take 150–500 ms to answer AX right during our 120 fps scroll animation,
                // freezing the entire animation until it has already elapsed.
                if self.focus_tracker.pending_pid(Instant::now()) == Some(pid) {
                    self.set_native_fullscreen_focused(false);
                    if let Some(ref overlays) = self.overlays {
                        overlays.reassert_decorations_order();
                    }
                    return;
                }
                // For genuinely external activations (user click / Cmd+Tab), cap the AX timeout
                // to 50 ms so an unresponsive app can never stall animations or trip the event tap.
                let app_el = AxElement::application(pid);
                app_el.set_timeout(0.05);
                match app_el.focused_window() {
                    Some(win_el) => {
                        let is_fs = win_el.is_native_fullscreen();
                        self.set_native_fullscreen_focused(is_fs);
                        self.focus_external_window("AppActivated", pid, win_el);
                    }
                    None => {
                        self.set_native_fullscreen_focused(false);
                        self.note_focus_outside_layout("AppActivated", pid, None);
                    }
                }
                if let Some(ref overlays) = self.overlays {
                    overlays.reassert_decorations_order();
                }
            }
            WindowEvent::AppHidden(pid) => {
                let mut hidden = Vec::new();
                self.wm.layout.with_windows(|w, _, _, _| {
                    if w.pid == pid {
                        hidden.push(w.id);
                    }
                });
                for id in hidden {
                    self.send_away(id, AwayReason::Hidden, "its app was hidden");
                }
                self.commit_and_sync(false);
            }
            WindowEvent::AppUnhidden(pid) => self.adopt_app_windows(pid),
            WindowEvent::WindowCreated { pid, element } => {
                self.inspect_new_window(pid, element, 0);
            }
            WindowEvent::WindowDestroyed { pid, wid, element } => {
                let id = wid
                    .map(|w| w as u64)
                    .or_else(|| {
                        let mut found = None;
                        self.wm.layout.with_windows(|w, _, _, _| {
                            if w.pid == pid && w.element == element {
                                found = Some(w.id);
                            }
                        });
                        found
                    })
                    .or_else(|| {
                        self.away_elements
                            .iter()
                            .find(|(_, el)| **el == element)
                            .map(|(&id, _)| id)
                    });
                self.reinspections.retain(|r| r.element != element);
                if let Some(away_el) = id.and_then(|id| self.away_elements.get(&id)) {
                    // Same check as below for a child element of a window that's away.
                    if wid.is_some() && element != *away_el && away_el.role().is_some() {
                        return;
                    }
                    if let Some(id) = id {
                        self.forget_away(id, "closed");
                        self.sync_overlays();
                    }
                    return;
                }
                if let Some(id) = id {
                    // `AXUIElementDestroyed` is observed on the app, so it also arrives for child
                    // elements inside a window (popovers, tabs, tooltips) whose `window_id()`
                    // resolves to the parent window. If the window element itself still answers,
                    // ignore the spurious notification instead of dropping the live window (which
                    // made its border vanish).
                    if let (Some(_), Some((win, _))) =
                        (wid, self.wm.layout.find_window_and_output(&id))
                    {
                        if element != win.element && win.element.role().is_some() {
                            tracing::debug!(
                                "ignoring child-element AXUIElementDestroyed for live window {id}"
                            );
                            return;
                        }
                    }
                    let reason = if wid.is_some() {
                        "closed"
                    } else {
                        "closed (matched by its element)"
                    };
                    self.native_fullscreen_windows.remove(&id);
                    self.drop_window(id, reason);
                    self.commit_and_sync(true);
                }
            }
            WindowEvent::FocusedWindowChanged { pid, element } => {
                if self.focus_tracker.pending_pid(Instant::now()) == Some(pid)
                    && self.wm.layout.are_animations_ongoing(None)
                {
                    self.set_native_fullscreen_focused(false);
                    if let Some(ref overlays) = self.overlays {
                        overlays.reassert_decorations_order();
                    }
                    return;
                }
                element.set_timeout(0.05);
                let is_fs = element.is_native_fullscreen();
                self.set_native_fullscreen_focused(is_fs);
                self.focus_external_window("FocusedWindowChanged", pid, element);
                if let Some(ref overlays) = self.overlays {
                    overlays.reassert_decorations_order();
                }
            }
            WindowEvent::TitleChanged { element, .. } => {
                // Never block an active 120 fps animation waiting on an app's title query; cap
                // idle title lookups to 30 ms so busy apps can't stall the main thread.
                if self.wm.layout.are_animations_ongoing(None) {
                    return;
                }
                element.set_timeout(0.03);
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
                self.handle_moved_or_resized(element);
            }
            WindowEvent::Minimized {
                pid,
                element,
                minimized,
            } => {
                if minimized {
                    if let Some(wid) = element.window_id() {
                        self.send_away(wid as u64, AwayReason::Minimized, "minimized");
                        self.commit_and_sync(true);
                    }
                } else {
                    // Mid-animation out of the Dock, it may not be ready to manage yet.
                    self.inspect_new_window(pid, element, 0);
                }
            }
            WindowEvent::DisplaysChanged => {
                self.sync_displays(mtm);
                self.commit_and_sync(false);
            }
            WindowEvent::SpaceChanged => {
                self.focus_tracker.note_space_change(Instant::now());
                let fullscreen_changed = self.refresh_native_fullscreen_focus();
                // Cheap (no app is asked), and stops makiwm from moving windows macOS now has
                // on another desktop (or pulls them in when MoveWindowToSpace is active).
                let moved = self.check_other_spaces(false);
                if fullscreen_changed || moved {
                    self.commit_and_sync(false);
                }
                if let Some(ref overlays) = self.overlays {
                    overlays.reassert_decorations_order();
                }
                // Asking every app for the new desktop's windows waits until the Space
                // changes settle (see tick).
                self.space_rescan_at = Some(Instant::now() + SPACE_RESCAN_DELAY);
            }
        }
    }

    /// Looks at a window macOS just created (or one looked at before, `attempt` > 0). One that
    /// isn't ready yet (browsers set the subrole, size and settable position in stages) is
    /// looked at again after each of [`REINSPECT_DELAYS`] instead of being dropped until some
    /// later focus or Space change finds it (MAKI-58).
    fn inspect_new_window(&mut self, pid: pid_t, element: AxElement, attempt: usize) {
        let (app_id, app_name) = windows::app_info_for_pid(pid);
        match windows::try_inspect_window(pid, &app_id, &app_name, element.clone()) {
            Ok(w) => {
                if attempt > 0 {
                    tracing::info!(
                        "{app_name}: window {} {:?} is ready after {attempt} more look(s)",
                        w.wid,
                        w.title
                    );
                }
                if self.take_in(w, false) {
                    self.commit_and_sync(true);
                }
            }
            Err(windows::Rejection::NotReady) => {
                self.schedule_reinspection(pid, element, attempt, &app_name);
            }
            Err(windows::Rejection::Final) => {}
        }
    }

    /// Queues a window that wasn't ready for another look, unless it had its last one.
    fn schedule_reinspection(
        &mut self,
        pid: pid_t,
        element: AxElement,
        attempt: usize,
        app_name: &str,
    ) {
        if self.reinspections.iter().any(|r| r.element == element) {
            return;
        }
        match REINSPECT_DELAYS.get(attempt) {
            Some(&delay) if self.reinspections.len() < MAX_REINSPECTIONS => {
                self.reinspections.push(Reinspection {
                    pid,
                    element,
                    attempt: attempt + 1,
                    due: Instant::now() + delay,
                });
            }
            Some(_) => tracing::debug!("too many windows waiting to be looked at again"),
            None => tracing::debug!("{app_name}: giving up on a window that never got ready"),
        }
    }

    /// Looks again at the new windows that are due (see [`Self::inspect_new_window`]).
    fn run_reinspections(&mut self) {
        let now = Instant::now();
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.reinspections)
            .into_iter()
            .partition(|r| r.due <= now);
        self.reinspections = later;
        for r in due {
            let adopted = r
                .element
                .window_id()
                .is_some_and(|wid| self.wm.layout.has_window(&(wid as u64)));
            if adopted {
                continue;
            }
            if self
                .watcher
                .as_ref()
                .is_some_and(|w| w.is_unresponsive(r.pid))
            {
                // Its windows are adopted once it answers again.
                continue;
            }
            self.inspect_new_window(r.pid, r.element, r.attempt);
        }
    }

    fn handle_moved_or_resized(&mut self, element: AxElement) {
        let Some(wid) = element.window_id() else {
            return;
        };
        let id = wid as u64;
        if self.fullscreen_exit.as_ref().is_some_and(|e| e.id == id) {
            self.poll_fullscreen_exit();
            return;
        }
        let managed = self
            .wm
            .layout
            .find_window_and_output(&id)
            .map(|(w, _)| (w.pid, w.is_floating.get()));

        // Skip echo notifications on tiled windows *before* querying `AXFullScreen`: every
        // 120 fps animation frame produces `AXMoved` echoes, and calling `is_native_fullscreen()`
        // synchronously on a busy browser/Electron app stalled the main thread for up to 477 ms.
        if let Some((_, false)) = managed {
            if self.mover.is_recent_self_move(wid) {
                return;
            }
        }

        element.set_timeout(0.05);
        if element.is_native_fullscreen() {
            if let Some((pid, _)) = managed {
                self.native_fullscreen_windows.insert(id, pid);
                self.send_away(id, AwayReason::Fullscreen, "entered native fullscreen");
            } else if let Some(pid) = element.pid() {
                self.native_fullscreen_windows.entry(id).or_insert(pid);
            }
            self.refresh_native_fullscreen_focus();
            if self.native_fullscreen_focused {
                // Focus stays on the window that just left the layout, and macOS sends no new
                // focus notification for it.
                if let Some(pid) = element.pid() {
                    self.note_focus_outside_layout("native fullscreen", pid, Some(wid));
                }
            }
            self.commit_and_sync(false);
            return;
        }
        if self.wm.active_drag.is_some() {
            return;
        }
        let Some((_, is_floating)) = managed else {
            // Re-adopt a window returning from native fullscreen as soon as it settles and
            // unlocks `AXPosition` (Firefox/Zen keep `AXPosition` non-settable during their
            // exit animation, so `rescan_after_space_change` at 150 ms can miss it).
            if let Some(&pid) = self.native_fullscreen_windows.get(&id) {
                let (app_id, app_name) = windows::app_info_for_pid(pid);
                if let Some(w) = windows::inspect_window(pid, &app_id, &app_name, element) {
                    if !w.is_minimized && !w.is_native_fullscreen {
                        self.add_discovered_window(w, false);
                        self.set_native_fullscreen_focused(false);
                        self.commit_and_sync(true);
                    }
                }
            }
            return;
        };

        if is_floating {
            let Some(frame) = element.frame() else {
                return;
            };
            if self.mover.is_self_move_echo(wid, frame) {
                return;
            }
            self.sync_external_floating_frame(id, wid, frame);
            return;
        }

        // Snap manually dragged/zoomed tiled windows back into their column.
        self.mover.invalidate_window(wid);
        let placements = self.last_placements.clone();
        self.apply_placements(&placements);
    }

    /// Updates `makiwm-layout` and visual overlays (focus ring / borders) to follow a floating
    /// window moved or resized natively via macOS without echoing an AX move back to fight the
    /// user's cursor.
    fn sync_external_floating_frame(&mut self, id: u64, wid: CGWindowID, frame: CGRect) {
        let center = CGPoint {
            x: frame.origin.x + frame.size.width * 0.5,
            y: frame.origin.y + frame.size.height * 0.5,
        };
        let target_output = self.output_at_point(center).map(|(out, _)| out);
        let logical_rect = Rectangle::new(
            Point::from((frame.origin.x, frame.origin.y)),
            Size::from((frame.size.width.max(1.0), frame.size.height.max(1.0))),
        );
        if !self
            .wm
            .sync_floating_frame(id, logical_rect, target_output.as_ref())
        {
            return;
        }
        self.commit_pending_windows();
        self.wm.layout.refresh(true);
        let placements = self.wm.layout.window_placements();
        if let Some(p) = placements.iter().find(|p| p.id == id) {
            let placed = CGRect::new(
                p.rect.loc.x,
                p.rect.loc.y,
                p.rect.size.w.max(1.0),
                p.rect.size.h.max(1.0),
            );
            self.mover.sync_external_frame(wid, placed);
        }
        self.commit_and_sync(false);
    }

    /// Reads live WindowServer bounds for visible floating windows during a native left-mouse
    /// drag so the focus ring / border tracks smoothly at up to `animation-fps` even for apps
    /// that coalesce or defer `AXMoved` notifications until mouse-up.
    fn poll_floating_drag_bounds(&mut self) {
        if self.wm.active_drag.is_some()
            || self.wm.layout.is_overview_open()
            || self.wm.layout.are_animations_ongoing(None)
        {
            return;
        }
        let floating: Vec<(u64, CGWindowID, Rectangle<f64, Logical>)> = self
            .last_placements
            .iter()
            .filter(|p| p.visible && p.is_floating && !self.other_spaces.managed.contains(&p.id))
            .map(|p| (p.id, p.id as CGWindowID, p.rect))
            .collect();
        for (id, wid, prev_rect) in floating {
            let Some(bounds) = windows::window_bounds(wid) else {
                continue;
            };
            let moved = (bounds.origin.x - prev_rect.loc.x).abs() > 0.5
                || (bounds.origin.y - prev_rect.loc.y).abs() > 0.5
                || (bounds.size.width - prev_rect.size.w).abs() > 0.5
                || (bounds.size.height - prev_rect.size.h).abs() > 0.5;
            if moved && !self.mover.is_self_move_echo(wid, bounds) {
                self.sync_external_floating_frame(id, wid, bounds);
            }
        }
    }

    fn set_native_fullscreen_focused(&mut self, now: bool) -> bool {
        if now == self.native_fullscreen_focused {
            return false;
        }
        self.native_fullscreen_focused = now;
        if !self.wm.layout.is_overview_open() {
            if let Some(ref mut overlays) = self.overlays {
                overlays.update_decorations_and_tabs(
                    &self.wm,
                    &self.displays,
                    &self.last_placements,
                    &self.other_spaces.managed,
                    self.native_fullscreen_focused,
                    &self.config,
                );
            }
        }
        true
    }

    fn refresh_native_fullscreen_focus(&mut self) -> bool {
        let now = windows::system_focused_window_is_native_fullscreen();
        self.set_native_fullscreen_focused(now)
    }

    fn handle_tap_event(&mut self, ev: TapEvent) {
        match ev {
            TapEvent::BindTriggered(action) => self.dispatch_action(action),
            TapEvent::OverviewHover(pt) => {
                if self
                    .overlays
                    .as_mut()
                    .is_some_and(|o| o.set_overview_hover(pt))
                {
                    self.commit_and_sync(false);
                }
            }
            TapEvent::OverviewClick(pt) => {
                let hit = self.overlays.as_ref().and_then(|o| o.hit_test_overview(pt));
                if let Some(id) = hit {
                    if self.wm.layout.has_window(&id) {
                        self.wm.layout.activate_window(&id);
                    }
                }
                self.wm.layout.close_overview();
                self.commit_and_sync(true);
            }
            TapEvent::OverviewMiddleClick(pt) => {
                if let Some(id) = self.overlays.as_ref().and_then(|o| o.hit_test_overview(pt)) {
                    self.dispatch_action(Action::CloseWindowById(id));
                }
            }
            TapEvent::OverviewDragBegin(pt) => {
                if let Some(win_id) = self.overlays.as_ref().and_then(|o| o.hit_test_overview(pt)) {
                    if let Some((out, local_pt)) = self.output_at_point(pt) {
                        if self.wm.begin_move(win_id, &out, local_pt, pt.x, pt.y) {
                            self.commit_and_sync(false);
                        }
                    }
                }
            }
            TapEvent::OverviewDragUpdate(pt) => {
                if let Some((out, local_pt)) = self.output_at_point(pt) {
                    if self.wm.update_move(out, local_pt, pt.x, pt.y) {
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::OverviewDragEnd => {
                if self.wm.end_move() {
                    self.commit_and_sync(false);
                }
            }
            TapEvent::OverviewClose => {
                self.wm.layout.close_overview();
                self.commit_and_sync(true);
            }
            TapEvent::SwitcherHover(pt) => {
                if let Some(id) = self.overlays.as_ref().and_then(|o| o.hit_test_switcher(pt)) {
                    if self.wm.switcher.as_mut().is_some_and(|sw| sw.select(id)) {
                        self.sync_overlays();
                    }
                }
            }
            TapEvent::SwitcherClick(pt) => {
                if let Some(id) = self.overlays.as_ref().and_then(|o| o.hit_test_switcher(pt)) {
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
            TapEvent::PickerClick(pt) => self.finish_pick(Some(pt)),
            TapEvent::PickerCancel => self.finish_pick(None),
            TapEvent::InteractiveMoveBegin(pt) => {
                if let Some((win_id, out, local_pt)) = self.hit_window_and_output(pt) {
                    if self.wm.begin_move(win_id, &out, local_pt, pt.x, pt.y) {
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::InteractiveMoveUpdate(pt) => {
                if let Some((out, local_pt)) = self.output_at_point(pt) {
                    if self.wm.update_move(out, local_pt, pt.x, pt.y) {
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::InteractiveMoveEnd => {
                if self.wm.end_move() {
                    self.commit_and_sync(true);
                }
            }
            TapEvent::InteractiveResizeBegin(pt) => {
                if let Some(p) = hit_placement(&self.last_placements, pt.x, pt.y) {
                    if self.wm.begin_resize(p.id, p.rect, pt.x, pt.y) {
                        self.commit_and_sync(false);
                    }
                }
            }
            TapEvent::InteractiveResizeUpdate(pt) => {
                if self.wm.update_resize(pt.x, pt.y) {
                    self.commit_and_sync(false);
                }
            }
            TapEvent::InteractiveResizeEnd => {
                if self.wm.end_resize() {
                    self.commit_and_sync(true);
                }
            }
            TapEvent::NativeMouseDrag => {
                self.native_mouse_dragging = true;
                self.poll_floating_drag_bounds();
            }
            TapEvent::NativeMouseDragEnd => {
                self.native_mouse_dragging = false;
                self.poll_floating_drag_bounds();
            }
            TapEvent::UserInput => self.focus_tracker.note_user_input(Instant::now()),
            TapEvent::MouseMoved(pt) => {
                let Some(ffm) = self.config.input.focus_follows_mouse else {
                    return;
                };
                if let Some(p) = hit_placement(&self.last_placements, pt.x, pt.y) {
                    let id = p.id;
                    if self.wm.layout.focus_window_id().copied() != Some(id)
                        && self.wm.layout.should_trigger_focus_follows_mouse_on(&id)
                        && crate::wm::focus_follows_mouse_allows(
                            &ffm,
                            self.wm.layout.scroll_amount_to_activate(&id),
                        )
                    {
                        self.wm.layout.activate_window_without_raising(&id);
                        self.commit_and_sync(true);
                    }
                }
            }
        }
    }

    fn handle_menu_action(&mut self, action: crate::platform::menubar::MenuAction) {
        use crate::platform::menubar::MenuAction;
        match action {
            MenuAction::FocusWorkspace(id) => {
                self.dispatch_action(Action::FocusWorkspace(
                    niri_ipc::WorkspaceReferenceArg::Id(id).into(),
                ));
            }
            MenuAction::ToggleOverview => self.dispatch_action(Action::ToggleOverview),
            MenuAction::ShowHotkeys => self.dispatch_action(Action::ShowHotkeyOverlay),
            MenuAction::ReloadConfig => self.dispatch_action(Action::LoadConfigFile(None)),
            MenuAction::RescueWindows => {
                if let Ok(exe) = std::env::current_exe() {
                    let _ = Command::new(exe).arg("rescue").spawn();
                }
            }
            MenuAction::Quit => self.dispatch_action(Action::Quit(true)),
        }
    }

    fn dispatch_action(&mut self, action: Action) {
        // Picking a window that's away (another full-screen window, a minimized one) doesn't
        // need the full-screen app left first: macOS switches Spaces itself.
        let picks_away = matches!(action, Action::MruConfirm)
            && self
                .wm
                .switcher
                .as_ref()
                .and_then(|s| s.current())
                .is_some_and(|id| self.wm.away.contains_key(&id));
        if crate::wm::leaves_native_fullscreen(&action)
            && !picks_away
            && self.exit_native_fullscreen_for(&action)
        {
            return;
        }
        self.run_action(action);
    }

    /// Focus actions pressed in a native full-screen app (MAKI-71): takes the app out of full
    /// screen and keeps `action` for when its window is back in the layout, at its old place,
    /// so the action starts from there. Returns `false` when there's nothing to leave.
    fn exit_native_fullscreen_for(&mut self, action: &Action) -> bool {
        if let Some(exit) = &mut self.fullscreen_exit {
            exit.actions.push(action.clone());
            return true;
        }
        if !self.native_fullscreen_focused {
            return false;
        }
        let Some(app) = AxElement::system_wide().element("AXFocusedApplication") else {
            return false;
        };
        let (Some(pid), Some(win)) = (app.pid(), app.focused_window()) else {
            return false;
        };
        let Some(wid) = win.window_id() else {
            return false;
        };
        if !win.is_native_fullscreen() {
            return false;
        }
        let err = win.set_bool("AXFullScreen", false);
        if err != kAXErrorSuccess {
            tracing::debug!("couldn't take window {wid} out of native fullscreen (AX error {err})");
            return false;
        }
        tracing::debug!("taking window {wid} out of native fullscreen before {action:?}");
        self.fullscreen_exit = Some(FullscreenExit {
            id: wid as u64,
            pid,
            element: win,
            actions: vec![action.clone()],
            started: Instant::now(),
            last_poll: Instant::now(),
        });
        true
    }

    /// Once the window taken out of native full screen is back in the layout (or after
    /// [`FULLSCREEN_EXIT_TIMEOUT`]), focuses it and runs the actions that were waiting.
    fn poll_fullscreen_exit(&mut self) {
        let Some(exit) = &mut self.fullscreen_exit else {
            return;
        };
        exit.last_poll = Instant::now();
        let (id, pid, element) = (exit.id, exit.pid, exit.element.clone());
        let timed_out = exit.started.elapsed() >= FULLSCREEN_EXIT_TIMEOUT;
        if !self.wm.layout.has_window(&id) && !element.is_native_fullscreen() {
            // While the app animates out of full screen its window can't be moved yet, and
            // `inspect_window` turns it down; the next poll tries again.
            let (app_id, app_name) = windows::app_info_for_pid(pid);
            if let Some(w) = windows::inspect_window(pid, &app_id, &app_name, element) {
                if !w.is_minimized && !w.is_native_fullscreen {
                    self.add_discovered_window(w, false);
                }
            }
        }
        let back = self.wm.layout.has_window(&id);
        if !back && !timed_out {
            return;
        }
        let Some(exit) = self.fullscreen_exit.take() else {
            return;
        };
        if back {
            tracing::debug!(
                "window {id} left native fullscreen after {} ms",
                exit.started.elapsed().as_millis()
            );
            self.wm.layout.activate_window(&id);
            self.wm.set_focus_outside_layout(false);
            self.set_native_fullscreen_focused(false);
        } else {
            tracing::debug!("window {id} didn't come back from native fullscreen in time");
        }
        for action in exit.actions {
            self.run_action(action);
        }
    }

    fn run_action(&mut self, action: Action) {
        tracing::debug!("action: {action:?}");
        // Refresh the layout clock *before* dispatching so animations created by this action
        // (such as workspace switches) stamp `start_time = now` instead of a stale cached time.
        self.clock.clear();

        let move_ws_dir: Option<i8> = match &action {
            Action::MoveColumnToWorkspaceDown(_)
            | Action::MoveWindowToWorkspaceDown(_)
            | Action::MoveWindowDownOrToWorkspaceDown
            | Action::MoveWorkspaceDown => Some(1),
            Action::MoveColumnToWorkspaceUp(_)
            | Action::MoveWindowToWorkspaceUp(_)
            | Action::MoveWindowUpOrToWorkspaceUp
            | Action::MoveWorkspaceUp => Some(-1),
            Action::MoveColumnToWorkspace(_, _) | Action::MoveWindowToWorkspace(_, _) => Some(0),
            _ => None,
        };
        let pre_focus = self.wm.layout.focus_window_id().copied();
        let pre_ws = self
            .wm
            .layout
            .active_monitor_ref()
            .map(|m| (m.active_workspace_ref().id(), m.active_workspace_idx()));

        let Some(action) = self.wm.dispatch(action, &self.config, Instant::now()) else {
            if let Some(id) = self.wm.take_restore_request() {
                self.bring_back(id);
            }
            if let Some(hint_dir) = move_ws_dir {
                let post_ws = self
                    .wm
                    .layout
                    .active_monitor_ref()
                    .map(|m| (m.active_workspace_ref().id(), m.active_workspace_idx()));
                if let (Some((old_id, old_idx)), Some((new_id, new_idx))) = (pre_ws, post_ws) {
                    if old_id != new_id {
                        let dir = if hint_dir != 0 {
                            hint_dir
                        } else {
                            (new_idx as i32 - old_idx as i32).signum() as i8
                        };
                        self.pending_hud_move = Some(dir);
                        if self.dock_plugin.can_slide() && dir != 0 {
                            if let Some(id) = pre_focus {
                                if self.wm.layout.focus_window_id().copied() == Some(id) {
                                    self.carried_slide = Some(CarriedWindowSlide::new(id, dir));
                                }
                            }
                        }
                    }
                }
            }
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
                    self.spawn_command(prog, args);
                }
                return;
            }
            Action::SpawnSh(cmd) => {
                self.spawn_command("/bin/sh", &["-c".to_string(), cmd]);
                return;
            }
            Action::CloseWindowById(id) => {
                if let Some((win, _)) = self.wm.layout.find_window_and_output(&id) {
                    win.element.close(win.pid);
                } else if let (Some(el), Some(away)) =
                    (self.away_elements.get(&id), self.wm.away.get(&id))
                {
                    el.close(away.pid);
                }
            }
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

    fn handle_lid_event(&self, ev: LidEvent) {
        let action = match ev {
            LidEvent::Opened => self.config.switch_events.lid_open.as_ref(),
            LidEvent::Closed => self.config.switch_events.lid_close.as_ref(),
        };
        tracing::info!("lid event: {ev:?}");
        if let Some(switch) = action {
            if let Some((prog, args)) = switch.spawn.split_first() {
                self.spawn_command(prog, args);
            }
        }
    }

    fn spawn_command(&self, prog: &str, args: &[String]) {
        let mut c = Command::new(prog);
        c.args(args)
            .env(MAKIWM_SOCKET_ENV, &self.socket_path)
            .env(niri_ipc::socket::SOCKET_PATH_ENV, &self.socket_path);
        if let Err(err) = c.spawn() {
            tracing::warn!("failed to spawn {prog:?}: {err}");
        }
    }

    fn plugin_features(&self) -> crate::compat::PluginFeatures {
        crate::compat::PluginFeatures {
            opacity: self.dock_plugin.can_set_opacity(),
            shadow: self.dock_plugin.can_set_shadow(),
        }
    }

    fn toggle_window_rule_opacity(&mut self, id: u64) {
        if let Some((win, _)) = self.wm.layout.find_window_and_output(&id) {
            win.toggle_opacity_rule();
            if !self.dock_plugin.can_set_opacity() {
                tracing::debug!(
                    "toggle-window-rule-opacity toggled for window {id}, \
                     but window opacity needs makiwm's Dock plug-in (`sudo makiwm plugin load`)"
                );
            }
        }
    }

    fn show_banner(&mut self, kind: BannerKind, title: &str, detail: Option<&str>, secs: u64) {
        if let Some(ref mut overlays) = self.overlays {
            overlays.show_banner(&self.wm, &self.displays, kind, title, detail, secs);
        }
    }

    fn config_load_failed(&mut self, err: &anyhow::Error) {
        tracing::error!("config reload failed (keeping previous config): {err:?}");
        if let Some(ref mut overlays) = self.overlays {
            overlays.show_config_error(&self.wm, &self.displays, &self.config, err);
        }
    }

    fn apply_reloaded_config(&mut self, cfg: Config) {
        tracing::info!("reloading configuration");
        *self.bind_matcher.borrow_mut() = BindMatcher::for_config(&cfg);
        let plugin_enabled = cfg.macos.dock_plugin && !self.dry_run;
        if !plugin_enabled {
            self.mover.restore_all_visuals();
        }
        self.dock_plugin.set_enabled(plugin_enabled);
        self.dock_reloader.set_enabled(plugin_enabled);
        let features = self.plugin_features();
        log_config_warnings(&cfg, features);
        if let Some(ref mut overlays) = self.overlays {
            overlays.apply_config(&cfg);
            overlays.show_config_reloaded(&self.wm, &self.displays, &self.config, &cfg, features);
        }
        self.wm.apply_config(&cfg, self.dock_plugin.can_slide());
        if let Some(ref g) = self.gestures {
            g.set_natural_scroll(cfg.input.touchpad.natural_scroll);
        }
        self.config = cfg;
        self.wm.ensure_named_workspaces(&self.config);
        self.apply_output_backdrops();
        self.apply_own_workspace_rows();
        let cfg_ref = &self.config;
        self.wm.layout.with_windows_mut(|w, _| {
            w.recompute_rules(cfg_ref, false);
        });
        self.commit_and_sync(false);
    }

    fn handle_ipc_request(&mut self, req: Request) -> Reply {
        if let Some(reply) = ipc::handle_query_request(&self.wm, &self.displays, &req) {
            return reply;
        }
        match req {
            Request::Action(ipc_action) => {
                self.dispatch_action(Action::from(ipc_action));
                Ok(Response::Handled)
            }
            other => Err(format!("request not supported on macOS yet: {other:?}")),
        }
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
            .and_then(|d| {
                self.wm.outputs.get(&d.name).map(|out| {
                    (
                        out.clone(),
                        Point::from((pt.x - d.frame.origin.x, pt.y - d.frame.origin.y)),
                    )
                })
            })
    }

    fn hit_window_and_output(&self, pt: CGPoint) -> Option<(u64, Output, Point<f64, Logical>)> {
        let p = hit_placement(&self.last_placements, pt.x, pt.y)?;
        let (out, local) = self.output_at_point(pt)?;
        Some((p.id, out, local))
    }

    fn drain_gestures(&mut self) {
        let pending: Vec<_> = match self.gestures {
            Some(ref g) => std::iter::from_fn(|| g.try_recv()).collect(),
            None => return,
        };
        if pending.is_empty() {
            return;
        }
        let mut needs_focus_sync = false;
        for ev in pending {
            needs_focus_sync |= self.wm.apply_gesture(ev);
        }
        self.commit_and_sync(needs_focus_sync);
    }

    fn start_pick(&mut self, pick: PendingPick) {
        if self.event_tap.is_none() {
            let reply = Err(
                "interactive picking requires Input Monitoring permission (run `makiwm setup`)"
                    .to_string(),
            );
            match pick {
                PendingPick::Window(tx) | PendingPick::Color(tx) => {
                    let _ = tx.send(reply);
                }
            }
            return;
        }
        // Cancel any previous in-flight pick cleanly.
        self.finish_pick(None);
        let hint = match &pick {
            PendingPick::Window(_) => "Click a window to pick (Esc or right-click to cancel)",
            PendingPick::Color(_) => {
                "Click anywhere to pick a color (Esc or right-click to cancel)"
            }
        };
        self.pending_pick = Some(pick);
        self.overlay_flags.picker_active.set(true);
        self.show_banner(BannerKind::Info, hint, None, 60);
    }

    fn finish_pick(&mut self, pt: Option<CGPoint>) {
        self.overlay_flags.picker_active.set(false);
        let Some(pick) = self.pending_pick.take() else {
            return;
        };
        if let Some(ref mut overlays) = self.overlays {
            overlays.hide_banner();
        }
        match (pick, pt) {
            (PendingPick::Window(tx), Some(pt)) => {
                let win = hit_placement(&self.last_placements, pt.x, pt.y)
                    .and_then(|p| ipc::ipc_window_by_id(&self.wm, p.id));
                let _ = tx.send(Ok(Response::PickedWindow(win)));
            }
            (PendingPick::Window(tx), None) => {
                let _ = tx.send(Ok(Response::PickedWindow(None)));
            }
            (PendingPick::Color(tx), Some(pt)) => {
                let color = crate::platform::thumbnails::sample_pixel_rgb(pt)
                    .map(|rgb| PickedColor { rgb });
                let _ = tx.send(Ok(Response::PickedColor(color)));
            }
            (PendingPick::Color(tx), None) => {
                let _ = tx.send(Ok(Response::PickedColor(None)));
            }
        }
    }

    fn drain_ipc(&mut self) {
        let pending: Vec<_> = match self.ipc_server {
            Some(ref srv) => std::iter::from_fn(|| srv.try_recv()).collect(),
            None => return,
        };
        for msg in pending {
            let req = match msg {
                IpcMessage::Request(req) => req,
                IpcMessage::Closed(client) => {
                    if self.exclusive_zones.drop_client(client) {
                        tracing::info!("IPC client {client} closed; releasing its exclusive zones");
                        self.apply_exclusive_zones();
                    }
                    continue;
                }
            };
            if let Some(sub_tx) = req.event_stream_tx {
                let _ = req.reply_tx.send(Ok(Response::Handled));
                let initial = ipc::initial_stream_events(&self.wm);
                if let Some(ref srv) = self.ipc_server {
                    srv.add_event_subscriber(sub_tx, initial);
                }
            } else {
                match req.request {
                    Request::PickWindow => self.start_pick(PendingPick::Window(req.reply_tx)),
                    Request::PickColor => self.start_pick(PendingPick::Color(req.reply_tx)),
                    Request::SetExclusiveZone {
                        output,
                        top,
                        right,
                        bottom,
                        left,
                    } => {
                        let reply = if self.displays.contains_key(&output) {
                            let zone = Zone::new(top, right, bottom, left);
                            if self.exclusive_zones.set(req.client, &output, zone) {
                                tracing::info!(
                                    "IPC client {} reserves {zone:?} on {output:?}",
                                    req.client
                                );
                                self.apply_exclusive_zones();
                            }
                            Ok(Response::Handled)
                        } else {
                            Err(format!("no output named {output:?}"))
                        };
                        let _ = req.reply_tx.send(reply);
                    }
                    other => {
                        let reply = self.handle_ipc_request(other);
                        let _ = req.reply_tx.send(reply);
                    }
                }
            }
        }
    }

    /// Recomputes every output's working area after a reservation changed, and re-tiles.
    fn apply_exclusive_zones(&mut self) {
        let mut changed = false;
        for disp in self.displays.values() {
            let Some(out) = self.wm.outputs.get(&disp.name) else {
                continue;
            };
            let work = cg_rect_to_logical(self.exclusive_zones.work_area(
                &disp.name,
                disp.frame,
                disp.visible_frame,
            ));
            if out.working_area() != work {
                out.set_working_area(work);
                self.wm.layout.update_output_size(out);
                changed = true;
            }
        }
        if changed {
            self.commit_and_sync(false);
        }
    }

    fn tick(&mut self, self_rc: &Rc<RefCell<DaemonState>>) {
        self.drain_tap_events();
        self.drain_ipc();
        self.drain_gestures();
        self.poll_displays();

        // Poll lightweight overlay timers and finished background thumbnails even mid-animation
        // so Overview/Switcher previews pop in during the zoom animation instead of waiting for
        // animations to settle.
        let overview_open = self.wm.layout.is_overview_open();
        if self
            .overlays
            .as_mut()
            .is_some_and(|o| o.tick(overview_open))
        {
            self.sync_overlays();
        }

        // Advance active animations first on every 120 fps tick, and defer periodic AX/Space
        // housekeeping until animations settle so nothing can hitch mid-scroll.
        let is_animating = self.has_active_animations();
        if is_animating {
            self.commit_and_sync(false);
            return;
        }

        if self.last_config_poll.elapsed() >= Duration::from_secs(1) {
            self.last_config_poll = Instant::now();
            self.poll_permissions_and_config(self_rc);
        }

        self.dock_plugin.reprobe_if_due();
        let direct = self.dock_plugin.is_active();
        if direct {
            self.dock_reloader.on_connected();
        } else {
            self.dock_reloader.maybe_reload(&self.dock_plugin);
        }
        if direct != self.direct_moves_active {
            self.direct_moves_active = direct;
            self.wm
                .apply_config(&self.config, self.dock_plugin.can_slide());
            self.mover.invalidate_all();
            if direct {
                self.check_other_spaces(false);
            }
            self.commit_and_sync(false);
        }

        if self
            .fullscreen_exit
            .as_ref()
            .is_some_and(|e| e.last_poll.elapsed() >= FULLSCREEN_EXIT_POLL)
        {
            self.poll_fullscreen_exit();
        }

        if self.space_rescan_at.is_some_and(|at| Instant::now() >= at) {
            self.space_rescan_at = None;
            self.rescan_after_space_change();
        }

        if self.ax_ready && self.reinspections.iter().any(|r| Instant::now() >= r.due) {
            self.run_reinspections();
        }

        if self.ax_ready
            && !self.native_fullscreen_windows.is_empty()
            && self.last_fs_poll.elapsed() >= Duration::from_millis(250)
        {
            self.last_fs_poll = Instant::now();
            self.poll_returning_fullscreen_windows();
        }

        if self
            .topology_restore_at
            .is_some_and(|at| Instant::now() >= at)
        {
            self.topology_restore_at = None;
            self.restore_topology_layout();
        }
        if self.layout_ready && self.last_layout_save.elapsed() >= Duration::from_secs(2) {
            self.last_layout_save = Instant::now();
            self.save_layout();
        }

        if self.ax_ready && self.last_vanished_check.elapsed() >= Duration::from_secs(2) {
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
        self.audit_window_sizes();

        let menu_actions = self
            .overlays
            .as_ref()
            .map(|o| o.drain_menu_actions())
            .unwrap_or_default();
        for action in menu_actions {
            self.handle_menu_action(action);
        }

        self.wm.track_focus(&self.config, Instant::now());
        if self.wm.switcher.is_some() {
            self.sync_overlays();
        }

        if self.native_mouse_dragging {
            self.poll_floating_drag_bounds();
        }
    }

    /// Retries adopting windows that previously left the layout for native macOS fullscreen once
    /// they return to the active desktop Space. Firefox/Zen keep `AXPosition` non-settable during
    /// their ~600 ms fullscreen exit animation, so polling every 250 ms ensures they are never
    /// left unmanaged behind other apps after the initial 150 ms `SpaceChanged` rescan misses.
    fn poll_returning_fullscreen_windows(&mut self) {
        if !windows::shown_spaces_are_desktops() {
            return;
        }
        let existing = windows::existing_window_ids();
        let mut ready_pids: Vec<pid_t> = Vec::new();
        let mut gone: Vec<u64> = Vec::new();
        for (&id, &pid) in &self.native_fullscreen_windows {
            let wid = id as CGWindowID;
            if self.wm.layout.has_window(&id) {
                gone.push(id);
                continue;
            }
            if existing.as_ref().is_some_and(|ids| !ids.contains(&wid)) {
                gone.push(id);
                continue;
            }
            if !windows::is_window_on_other_space(wid) {
                ready_pids.push(pid);
            }
        }
        for id in gone {
            self.native_fullscreen_windows.remove(&id);
        }
        if ready_pids.is_empty() {
            return;
        }
        ready_pids.sort_unstable();
        ready_pids.dedup();
        let mut adopted = false;
        for pid in ready_pids {
            let (app_id, app_name) = windows::app_info_for_pid(pid);
            let Some(found) = windows::enumerate_app_windows(pid, &app_id, &app_name) else {
                continue;
            };
            for w in found {
                let id = w.wid as u64;
                if self.native_fullscreen_windows.contains_key(&id)
                    && !w.is_minimized
                    && !w.is_native_fullscreen
                {
                    self.add_discovered_window(w, false);
                    adopted = true;
                }
            }
        }
        if adopted {
            self.set_native_fullscreen_focused(false);
            self.commit_and_sync(true);
        }
    }

    fn poll_permissions_and_config(&mut self, self_rc: &Rc<RefCell<DaemonState>>) {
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

        if self.event_tap.is_none() && self.ax_ready {
            if let Some(tap) = self.install_event_tap(self_rc) {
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

    /// Installs the event tap. Its callback only matches binds and decides what to swallow; the
    /// events themselves are queued and handled by a run-loop source on the next turn, so slow
    /// handling (an action waiting on a busy app) never holds the tap (MAKI-55).
    fn install_event_tap(&self, self_rc: &Rc<RefCell<DaemonState>>) -> Option<InstalledTap> {
        let state_drain = Rc::clone(self_rc);
        let drain = RunLoopSource::install(move || {
            // If the state is busy (a nested run loop), the frame tick drains the queue instead.
            if let Ok(mut st) = state_drain.try_borrow_mut() {
                st.drain_tap_events();
            }
        });
        let waker = drain.waker();
        let queue = Rc::clone(&self.tap_queue);
        let tap = EventTap::install(
            Rc::clone(&self.bind_matcher),
            self.overlay_flags.clone(),
            self.config.input.focus_follows_mouse.is_some(),
            false,
            move |ev| {
                queue.borrow_mut().push(ev);
                waker.wake();
            },
        )?;
        Some(InstalledTap {
            _tap: tap,
            _drain: drain,
        })
    }

    /// Handles the tap events queued since the last turn, oldest first.
    fn drain_tap_events(&mut self) {
        let queue = Rc::clone(&self.tap_queue);
        loop {
            // Don't hold the queue while handling: a nested run loop could run the tap.
            let Some(ev) = queue.borrow_mut().pop() else {
                break;
            };
            let started = Instant::now();
            let what = ev.clone();
            self.handle_tap_event(ev);
            warn_if_slow(started, || format!("{what:?}"));
        }
    }

    /// Pulls every non-fullscreen window on another regular user desktop onto `target_space`
    /// using the Dock plug-in (MAKI-69). Returns the deduped PIDs whose windows were moved.
    fn pull_other_desktop_windows_only(&self, target_space: u64) -> Vec<pid_t> {
        let candidates: Vec<_> = windows::windows_on_other_spaces()
            .into_iter()
            .filter(|w| w.on_user_desktop)
            .collect();
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut pulled_names: Vec<String> = Vec::new();
        let mut pulled_pids: Vec<pid_t> = Vec::new();
        for w in candidates {
            if self.dock_plugin.move_window_to_space(w.wid, target_space) {
                pulled_names.push(w.app_name);
                pulled_pids.push(w.pid);
            }
        }
        if !pulled_names.is_empty() {
            let count = pulled_names.len();
            pulled_names.sort();
            pulled_names.dedup();
            tracing::info!(
                "pulled {count} window(s) from other desktops onto desktop space {target_space}: {}",
                pulled_names.join(", ")
            );
        }
        pulled_pids.sort_unstable();
        pulled_pids.dedup();
        pulled_pids
    }

    /// Takes windows macOS moved to another desktop out of the layout (or pulls them onto the
    /// shown desktop when the Dock plug-in supports `MoveWindowToSpace`, MAKI-69), and puts back
    /// the ones that are on the shown desktop again.
    fn check_other_spaces(&mut self, at_startup: bool) -> bool {
        let mut changed = false;

        // With MoveWindowToSpace active on a regular desktop, pull windows from other user
        // desktops onto the current desktop instead of dropping them from the layout.
        if self.dock_plugin.can_move_to_space() && windows::shown_spaces_are_desktops() {
            if let Some(target_space) = windows::active_desktop_space_id() {
                let pulled_pids = self.pull_other_desktop_windows_only(target_space);
                for pid in pulled_pids {
                    if self
                        .watcher
                        .as_ref()
                        .is_some_and(|w| w.is_unresponsive(pid))
                    {
                        continue;
                    }
                    let (app_id, app_name) = windows::app_info_for_pid(pid);
                    let Some(found) = windows::enumerate_app_windows(pid, &app_id, &app_name)
                    else {
                        if let Some(watcher) = self.watcher.as_mut() {
                            watcher.mark_unresponsive(pid);
                        }
                        continue;
                    };
                    for w in found {
                        changed |= self.take_in(w, false);
                    }
                }
            }
        }

        let layout = &self.wm.layout;
        changed |= self
            .other_spaces
            .refresh(|id| layout.has_window(&id), at_startup);

        // In a full-screen app (or Mission Control) the tiled desktop isn't the shown Space, but
        // its windows haven't gone anywhere: leave the layout alone until a desktop is shown.
        if !windows::shown_spaces_are_desktops() {
            return changed;
        }
        let away: Vec<u64> = self.other_spaces.managed.iter().copied().collect();
        for id in away {
            let Some(pid) = self
                .wm
                .layout
                .find_window_and_output(&id)
                .map(|(w, _)| w.pid)
            else {
                continue;
            };
            tracing::info!("window {id} is on another desktop: taking it out of the layout");
            self.mover.forget_window(id as CGWindowID);
            self.wm.remove_window(id);
            if self.last_focused_wid == Some(id) {
                self.last_focused_wid = None;
            }
            self.set_aside.insert(id, pid);
            changed = true;
        }
        self.other_spaces.managed.clear();

        let mut back_pids: Vec<pid_t> = Vec::new();
        self.set_aside.retain(|id, pid| {
            if windows::is_window_on_other_space(*id as CGWindowID) {
                return true;
            }
            back_pids.push(*pid);
            false
        });
        back_pids.sort_unstable();
        back_pids.dedup();
        for pid in back_pids {
            let (app_id, app_name) = windows::app_info_for_pid(pid);
            let Some(found) = windows::enumerate_app_windows(pid, &app_id, &app_name) else {
                if let Some(watcher) = self.watcher.as_mut() {
                    watcher.mark_unresponsive(pid);
                }
                continue;
            };
            for w in found {
                changed |= self.take_in(w, false);
            }
        }
        changed
    }

    fn adopt_app_windows(&mut self, pid: pid_t) {
        let (app_id, app_name) = windows::app_info_for_pid(pid);
        let Some(found) = windows::enumerate_app_windows(pid, &app_id, &app_name) else {
            if let Some(watcher) = self.watcher.as_mut() {
                watcher.mark_unresponsive(pid);
            }
            return;
        };
        let mut returned = false;
        for w in found {
            let id = w.wid as u64;
            let had_spot = self.wm.away.get(&id).is_some_and(|a| a.spot.is_some());
            returned |= self.take_in(w, false) && had_spot;
        }
        if returned && self.focus_on_return.is_none() {
            // Each window put back in its spot took focus there; follow the one macOS focused
            // instead (an app unhidden from the Dock or with Cmd+Tab).
            self.follow_app_focus(pid);
        }
        self.commit_and_sync(false);
    }

    /// Makes the window `pid` has focused the layout's focused window, if it's in the layout.
    fn follow_app_focus(&mut self, pid: pid_t) {
        let app = AxElement::application(pid);
        app.set_timeout(0.1);
        let Some(id) = app
            .focused_window()
            .and_then(|w| w.window_id())
            .map(u64::from)
        else {
            return;
        };
        if self.wm.layout.has_window(&id) {
            self.wm.layout.activate_window(&id);
            self.wm.set_focus_outside_layout(false);
            self.last_focused_wid = Some(id);
        }
    }

    /// Adopts the windows of the desktop macOS now shows, once Space changes have settled.
    fn rescan_after_space_change(&mut self) {
        let mut added = false;
        for w in self.scan_windows() {
            added |= self.take_in(w, false);
        }
        let moved = self.check_other_spaces(false);
        if added || moved {
            self.commit_and_sync(false);
        }
    }

    /// Puts windows back where they were the last time these displays were connected.
    fn restore_topology_layout(&mut self) {
        if !self.config.macos.restore_layout {
            return;
        }
        let topology = self.topology();
        let Some(snapshot) = self
            .layout_path
            .as_deref()
            .and_then(|p| session::load(p, &topology, session::TOPOLOGY_MAX_AGE))
        else {
            return;
        };
        let placed = self.wm.restore(&snapshot, &self.config, Instant::now());
        tracing::info!("restored the layout for {topology:?} ({placed} window(s) put back)");
        self.saved_layout = Some(snapshot);
        self.commit_and_sync(true);
    }

    fn save_layout(&mut self) {
        if self.topology_restore_at.is_some() || self.wm.layout.are_animations_ongoing(None) {
            return;
        }
        self.save_layout_now();
    }

    /// Saves the layout now, even mid-animation.
    fn save_layout_now(&mut self) {
        if !self.config.macos.restore_layout {
            return;
        }
        let Some(path) = self.layout_path.clone() else {
            return;
        };
        let snapshot = self.wm.snapshot();
        if snapshot.is_empty()
            || self.saved_layout.as_ref().is_some_and(|saved| {
                saved.same_layout(&snapshot) && saved.recent == snapshot.recent
            })
        {
            return;
        }
        match session::save(&path, &snapshot) {
            Ok(()) => self.saved_layout = Some(snapshot),
            Err(err) => {
                tracing::warn!("couldn't save the layout to {}: {err}", path.display());
                self.saved_layout = Some(snapshot);
            }
        }
    }

    fn remove_vanished_windows(&mut self) {
        let Some(existing) = windows::existing_window_ids() else {
            return;
        };
        let previously_missing = std::mem::take(&mut self.missing_windows);
        let mut gone_away = Vec::new();
        for &id in self.wm.away.keys() {
            if existing.contains(&(id as CGWindowID)) {
                continue;
            }
            if previously_missing.contains(&id) {
                gone_away.push(id);
            } else {
                self.missing_windows.insert(id);
            }
        }
        for id in gone_away {
            self.forget_away(id, "the window server no longer lists it");
        }
        let mut gone = Vec::new();
        self.wm.layout.with_windows(|w, _, _, _| {
            if existing.contains(&w.wid) {
                return;
            }
            if previously_missing.contains(&w.id) {
                gone.push((w.id, w.pid));
            } else {
                self.missing_windows.insert(w.id);
            }
        });
        if gone.is_empty() {
            return;
        }
        for (id, pid) in gone {
            self.drop_window(id, "the window server no longer lists it");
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

    fn sync_overlays(&mut self) {
        self.bind_matcher
            .borrow_mut()
            .set_switcher_open(self.wm.switcher.is_some());
        if let Some(ref mut overlays) = self.overlays {
            overlays.sync_interactive(
                &self.wm,
                &self.displays,
                &self.config,
                self.event_tap.is_some(),
            );
        }
    }

    fn spawn_startup_commands(&self) {
        for cmd in &self.config.spawn_at_startup {
            if let Some((prog, args)) = cmd.command.split_first() {
                self.spawn_command(prog, args);
            }
        }
        for sh in &self.config.spawn_sh_at_startup {
            self.spawn_command("/bin/sh", &["-c".to_string(), sh.command.clone()]);
        }
    }
}

/// Which edges of a display another display touches.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct DisplayNeighbors {
    below: bool,
    right: bool,
    left: bool,
}

impl DisplayNeighbors {
    fn of(output: &Display, displays: &HashMap<String, Display>) -> Self {
        let f = output.frame;
        let (left, right) = (f.origin.x, f.origin.x + f.size.width);
        let (top, bottom) = (f.origin.y, f.origin.y + f.size.height);
        let mut n = Self::default();
        for other in displays.values().filter(|o| o.id != output.id) {
            let o = other.frame;
            let (o_left, o_right) = (o.origin.x, o.origin.x + o.size.width);
            let (o_top, o_bottom) = (o.origin.y, o.origin.y + o.size.height);
            let overlaps_x = o_left < right && o_right > left;
            let overlaps_y = o_top < bottom && o_bottom > top;
            n.below |= overlaps_x && o_top >= bottom - 1.0;
            n.right |= overlaps_y && o_left >= right - 1.0;
            n.left |= overlaps_y && o_right <= left + 1.0;
        }
        n
    }
}

/// True when part of `rect` outside `output_rect` lands on another display (more than a
/// couple of points of it, so a 1 pt rounding overlap doesn't count).
fn spills_onto_other_display(
    rect: CGRect,
    output_rect: CGRect,
    displays: &HashMap<String, Display>,
) -> bool {
    let inside = |r: CGRect, o: CGRect| {
        r.origin.x >= o.origin.x - 0.5
            && r.origin.y >= o.origin.y - 0.5
            && r.origin.x + r.size.width <= o.origin.x + o.size.width + 0.5
            && r.origin.y + r.size.height <= o.origin.y + o.size.height + 0.5
    };
    if inside(rect, output_rect) {
        return false;
    }
    displays.values().any(|d| {
        let o = d.frame;
        if o == output_rect {
            return false;
        }
        let w = (rect.origin.x + rect.size.width).min(o.origin.x + o.size.width)
            - rect.origin.x.max(o.origin.x);
        let h = (rect.origin.y + rect.size.height).min(o.origin.y + o.size.height)
            - rect.origin.y.max(o.origin.y);
        w > 2.0 && h > 2.0
    })
}

fn cg_rect_to_logical(r: CGRect) -> Rectangle<i32, Logical> {
    Rectangle::new(
        Point::from((r.origin.x.round() as i32, r.origin.y.round() as i32)),
        Size::from((r.size.width.round() as i32, r.size.height.round() as i32)),
    )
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
    println!(
        "  Mod key:                 {:?}",
        config.input.mod_key.unwrap_or(ModKey::Alt)
    );
    println!("  Configured binds:        {}", config.binds.0.len());
    println!(
        "  Parking:                 hide-corner={:?}, peek={}px, fps={}",
        config.macos.hide_corner, config.macos.off_screen_peek, config.macos.animation_fps
    );

    let state = DaemonState::new(config, watcher, ipc::default_socket_path(), true, mtm);
    let dry_caps = DockPlugin::probe_capabilities(state.config.macos.dock_plugin);
    log_config_warnings(
        &state.config,
        crate::compat::PluginFeatures::from_capabilities(dry_caps),
    );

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
    AxElement::set_global_timeout(GLOBAL_AX_TIMEOUT);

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
    let fps = config.macos.animation_fps.max(1) as f64;
    let socket_path = socket_override.unwrap_or_else(ipc::default_socket_path);

    let state = Rc::new(RefCell::new(DaemonState::new(
        config,
        config_watcher,
        socket_path.clone(),
        false,
        mtm,
    )));
    {
        let st = state.borrow();
        log_config_warnings(&st.config, st.plugin_features());
    }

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
    crate::rescue::spawn_watchdog(state.borrow().config.macos.restart_on_crash);
    crate::rescue::install_exit_signal_handlers();
    let natural_scroll = state.borrow().config.input.touchpad.natural_scroll;
    let gestures = TrackpadGestures::start(natural_scroll, waker);
    {
        let mut st = state.borrow_mut();
        st.ipc_server = Some(server);
        st.gestures = gestures;
    }

    // 2. Install display, window + NSWorkspace + MacBook lid observers.
    displays::watch_reconfiguration();
    let state_win = Rc::clone(&state);
    let watcher = WindowWatcher::start(move |ev| {
        if let Ok(mut st) = state_win.try_borrow_mut() {
            let started = Instant::now();
            let what = ev.clone();
            st.handle_window_event(ev, mtm);
            warn_if_slow(started, || format!("{what:?}"));
        }
    });
    state.borrow_mut().watcher = Some(watcher);

    let state_lid = Rc::clone(&state);
    let _lid_watcher = LidWatcher::start(move |ev| {
        if let Ok(st) = state_lid.try_borrow() {
            st.handle_lid_event(ev);
        }
    });

    // 3. Install global CGEventTap for niri keybinds & mouse/wheel binds (or retry in tick()).
    let tap = state.borrow().install_event_tap(&state);
    state.borrow_mut().event_tap = tap;
    state.borrow_mut().sync_menubar_and_events();
    state.borrow_mut().sync_overlays();

    // 4. Start repeating frame timer for animations, permission hot-attach & config hot-reload.
    let state_tick = Rc::clone(&state);
    let _timer = RunLoopTimer::repeating(1.0 / fps, move || {
        if let Ok(mut st) = state_tick.try_borrow_mut() {
            let started = Instant::now();
            st.tick(&state_tick);
            warn_if_slow(started, || "the frame tick".to_string());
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

    state.borrow().mover.restore_all_visuals();
    crate::rescue::mark_clean_exit();
    Ok(())
}

/// Logs each bind or config section makiwm will ignore, so a config brought over from niri
/// doesn't fail silently.
fn log_config_warnings(config: &Config, plugin: crate::compat::PluginFeatures) {
    for warning in crate::compat::config_warnings_with_plugin(config, plugin) {
        tracing::warn!("config: {warning}");
    }
}

/// How long after the displays change to restore the new topology's layout.
const TOPOLOGY_SETTLE: Duration = Duration::from_millis(1500);
/// How often tiled windows' real sizes are compared with the layout's (see
/// `audit_window_sizes`), and how long a re-sent resize gets before a window still bigger than
/// asked counts as being at its minimum size.
const SIZE_AUDIT_INTERVAL: Duration = Duration::from_secs(1);
/// Points of difference between a window's real and layout size that are ignored (rounding).
const SIZE_TOLERANCE: i32 = 2;
/// How many times a window's resize is sent again, a `SIZE_AUDIT_INTERVAL` apart, before its
/// size is taken as final. Some apps (kitty, Electron apps) resize asynchronously.
const SIZE_RESENDS: u8 = 2;
/// How much wider than asked a window must stay to count as being at its minimum width, so a
/// terminal rounding up to its character grid doesn't.
const MIN_WIDTH_MARGIN: i32 = 24;

/// A tiled window whose real size didn't match the layout's (see `audit_window_sizes`).
struct SizeAudit {
    /// The layout size it was checked against; a new one starts over.
    want: (i32, i32),
    /// How many times its resize was sent again, and when last.
    resends: u8,
    resent_at: Instant,
    /// Checked after the resend: nothing more to do for this size.
    done: bool,
}

/// How often the displays are compared with CoreGraphics' view when no change was reported.
const DISPLAY_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// The longest any Accessibility call waits for an app, unless an element sets its own
/// timeout. Matches the cap `inspect_window` already puts on window elements.
const GLOBAL_AX_TIMEOUT: f32 = 0.5;

/// Main-thread handlers slower than this are logged: the event tap runs on the same thread,
/// and macOS disables it when it isn't serviced for about a second.
const SLOW_HANDLER: Duration = Duration::from_millis(100);

/// Logs a main-thread handler that took longer than [`SLOW_HANDLER`], naming what it handled.
fn warn_if_slow(started: Instant, what: impl FnOnce() -> String) {
    let took = started.elapsed();
    if took >= SLOW_HANDLER {
        tracing::warn!(
            "main thread busy for {} ms handling {}",
            took.as_millis(),
            what()
        );
    }
}

/// The event tap and the run-loop source that handles what it queues. The tap goes first when
/// dropped, so nothing is queued for a source that's gone.
struct InstalledTap {
    _tap: EventTap,
    _drain: RunLoopSource,
}

/// How long a window brought back from the switcher may take to return to the layout and
/// still get focus (unminimizing animates for about half a second).
const FOCUS_ON_RETURN_TIMEOUT: Duration = Duration::from_secs(3);

/// A new window that wasn't ready to manage yet, waiting to be looked at again (MAKI-58).
struct Reinspection {
    pid: pid_t,
    element: AxElement,
    /// How many times it has been looked at already.
    attempt: usize,
    due: Instant,
}

/// After `AXWindowCreated`, when to look again at a window that wasn't ready (from the
/// previous look): about 100 ms, 600 ms and 2.6 s after it was created.
const REINSPECT_DELAYS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(500),
    Duration::from_millis(2000),
];

/// At most this many windows wait to be looked at again, so an app spawning windows that never
/// get ready can't grow the list without bound.
const MAX_REINSPECTIONS: usize = 64;

/// A window taken out of native full screen by a focus action (MAKI-71): its actions wait for it.
struct FullscreenExit {
    id: u64,
    pid: pid_t,
    element: AxElement,
    actions: Vec<Action>,
    started: Instant,
    last_poll: Instant,
}

/// How often to check whether a window taken out of native full screen is back, between the
/// move notifications it sends.
const FULLSCREEN_EXIT_POLL: Duration = Duration::from_millis(50);

/// How long to wait for a window to come back from native full screen (macOS animates it for
/// about a second) before running the waiting actions anyway.
const FULLSCREEN_EXIT_TIMEOUT: Duration = Duration::from_secs(3);

/// After a Space change, how long to wait for more before looking for new windows: swiping
/// across desktops sends one notification per desktop, and each scan asks every app.
const SPACE_RESCAN_DELAY: Duration = Duration::from_millis(150);

/// How a display is matched against `output "…" { }` sections.
fn output_name(disp: &Display) -> OutputName {
    OutputName {
        connector: disp.name.clone(),
        make: Some("Apple".to_string()),
        model: Some(disp.name.clone()),
        serial: Some(disp.id.to_string()),
    }
}
