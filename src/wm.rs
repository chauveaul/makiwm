//! The window manager's platform-free core: the niri layout, outputs, focus history, the
//! recent-windows switcher and the hotkey overlay's open state, and every action that works on
//! them alone.
//!
//! `DaemonState` wraps a `Wm<MacWindow>` and adds macOS: Accessibility, moving windows, overlays,
//! IPC. Keeping this part free of macOS lets tests drive real actions through the real layout
//! engine with stand-in windows and outputs.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use makiwm_layout::{
    ActivateWindow, Clock, Layout, LayoutElement, Output, ScrollDirection, WorkspaceId,
};
use niri_config::binds::Action;
use niri_config::{Config, MruDirection, MruFilter, MruScope, WorkspaceReference};

use crate::mru::{sort_by_recency, FocusHistory, Switcher, SwitcherEntry};

/// What the core needs to know about a window beyond its layout.
pub trait WindowInfo {
    fn app_id(&self) -> Option<&str>;
    fn title(&self) -> &str;
    fn set_urgent(&mut self, _urgent: bool) {}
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
    /// Scope the switcher had when it last closed; it reopens with it.
    last_switcher_scope: MruScope,
    pub hotkey_overlay_open: bool,
}

impl<W: LayoutElement<Id = u64> + WindowInfo> Wm<W> {
    /// Applies the config to the layout. Without the scripting addition, makiwm moves every
    /// window through Accessibility on each animation frame, which slower apps (Electron) can't
    /// keep up with, and windows can't slide above the menu bar. So unless
    /// `macos { workspace-switch }` asks for the slide, workspace switches are made instant by
    /// turning their animation off.
    pub fn apply_config(&mut self, config: &Config, scripting_addition_active: bool) {
        let animated = config
            .macos
            .workspace_switch
            .animated(scripting_addition_active);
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
            hotkey_overlay_open: !config.hotkey_overlay.skip_at_startup,
        }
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

    /// Removes a window from the layout and from the recently-used history.
    pub fn remove_window(&mut self, id: u64) {
        self.layout
            .remove_window(&id, makiwm_layout::Transaction::new());
        self.focus_history.forget(id);
        self.urgent.remove(&id);
        if let Some(switcher) = &mut self.switcher {
            switcher.remove(id);
        }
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

    /// Records the current focus in the recently-used history and applies a debounced stamp
    /// that is due. Also clears urgency when focus moves onto an urgent window.
    pub fn track_focus(&mut self, config: &Config, now: Instant) {
        let debounce = Duration::from_millis(u64::from(config.recent_windows.debounce_ms));
        let focused = self.layout.focus_window_id().copied();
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
                    if self.layout.has_window(&id) {
                        self.layout.activate_window(&id);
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
        let current = self.layout.focus_window_id().copied();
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
            self.layout.activate_window(&id);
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
        switcher.set_scope(scope.unwrap_or(self.last_switcher_scope));
        if let Some(filter) = filter {
            switcher.set_filter(filter);
        }
        // The first entry is the focused window, so step to the next one. With nothing focused,
        // the first entry is already the window to go back to.
        let keep_first =
            direction == MruDirection::Forward && self.layout.focus_window_id().is_none();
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
                });
            }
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
        fn set_urgent(&mut self, urgent: bool) {
            self.is_urgent.set(urgent);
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
            MruScope::Workspace,
            "reopens with the last scope"
        );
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
    fn workspace_switches_are_instant_without_the_scripting_addition() {
        // (mode, scripting addition active, switch animated)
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
                "workspace-switch {mode:?}, scripting addition {sa}: render idx {render_idx}"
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
        let column_x = h
            .wm
            .layout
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
        let column_y = h
            .wm
            .layout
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
        h.wm
            .layout
            .interactive_move_update(&2, (200.0, 400.0).into(), out, (200.0, 400.0).into());
        h.settle();
        let hint = h
            .wm
            .layout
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
}
