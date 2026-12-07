//! Native macOS menu bar workspace indicator and interactive dropdown (`NSStatusBar`).
//!
//! Displays the active monitor's workspace strip (e.g. `[1] 2` or `makiwm !` when permissions
//! are missing) and attaches an `NSMenu` with clickable workspaces, quick actions (Overview,
//! Hotkeys, Reload Config, Rescue Windows, Quit), and live status. Can be hidden via
//! `macos { menubar false }` for users running SketchyBar or simple-bar.

use std::cell::RefCell;

use niri_ipc::Workspace;
use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength};
use objc2_foundation::NSString;

/// Actions triggered from the native menu bar dropdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    FocusWorkspace(u64),
    ToggleOverview,
    ShowHotkeys,
    ReloadConfig,
    RescueWindows,
    Quit,
}

impl MenuAction {
    const TAG_OVERVIEW: isize = -1;
    const TAG_HOTKEYS: isize = -2;
    const TAG_RELOAD: isize = -3;
    const TAG_RESCUE: isize = -4;
    const TAG_QUIT: isize = -5;

    pub fn to_tag(self) -> isize {
        match self {
            Self::FocusWorkspace(id) => isize::try_from(id).unwrap_or(0).max(0),
            Self::ToggleOverview => Self::TAG_OVERVIEW,
            Self::ShowHotkeys => Self::TAG_HOTKEYS,
            Self::ReloadConfig => Self::TAG_RELOAD,
            Self::RescueWindows => Self::TAG_RESCUE,
            Self::Quit => Self::TAG_QUIT,
        }
    }

    pub fn from_tag(tag: isize) -> Option<Self> {
        match tag {
            t if t >= 0 => Some(Self::FocusWorkspace(t as u64)),
            Self::TAG_OVERVIEW => Some(Self::ToggleOverview),
            Self::TAG_HOTKEYS => Some(Self::ShowHotkeys),
            Self::TAG_RELOAD => Some(Self::ReloadConfig),
            Self::TAG_RESCUE => Some(Self::RescueWindows),
            Self::TAG_QUIT => Some(Self::Quit),
            _ => None,
        }
    }
}

struct MenuTargetIvars {
    pending: RefCell<Vec<MenuAction>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MakiwmMenuTarget"]
    #[ivars = MenuTargetIvars]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(menuItemClicked:))]
        fn menu_item_clicked(&self, sender: &NSMenuItem) {
            if let Some(action) = MenuAction::from_tag(sender.tag()) {
                self.ivars().pending.borrow_mut().push(action);
            }
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(MenuTargetIvars {
            pending: RefCell::new(Vec::new()),
        });
        unsafe { msg_send![super(this), init] }
    }

    fn drain(&self) -> Vec<MenuAction> {
        std::mem::take(&mut *self.ivars().pending.borrow_mut())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MenuState {
    workspaces: Vec<WorkspaceEntry>,
    permissions_ok: bool,
    overview_open: bool,
    sa_enabled: bool,
    sa_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceEntry {
    id: u64,
    label: String,
    is_active: bool,
    is_urgent: bool,
}

pub struct MenuBarIndicator {
    mtm: MainThreadMarker,
    enabled: bool,
    item: Option<Retained<NSStatusItem>>,
    target: Retained<MenuTarget>,
    last_title: String,
    last_state: Option<MenuState>,
}

impl MenuBarIndicator {
    pub fn new(mtm: MainThreadMarker, enabled: bool) -> Self {
        let target = MenuTarget::new(mtm);
        let mut me = Self {
            mtm,
            enabled: false,
            item: None,
            target,
            last_title: String::new(),
            last_state: None,
        };
        me.set_enabled(enabled);
        me
    }

    /// Shows or hides the status bar item (hot-reloads when `macos { menubar ... }` changes).
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if enabled {
            let bar = NSStatusBar::systemStatusBar();
            let item = bar.statusItemWithLength(NSVariableStatusItemLength);
            self.item = Some(item);
            self.last_title.clear();
            self.last_state = None;
            self.set_title("makiwm");
        } else if let Some(item) = self.item.take() {
            let bar = NSStatusBar::systemStatusBar();
            bar.removeStatusItem(&item);
            self.last_title.clear();
            self.last_state = None;
        }
    }

    /// Drains any actions clicked by the user in the dropdown menu since the last call.
    pub fn drain_actions(&self) -> Vec<MenuAction> {
        self.target.drain()
    }

    pub fn update(
        &mut self,
        workspaces: &[Workspace],
        permissions_ok: bool,
        overview_open: bool,
        sa_enabled: bool,
        sa_active: bool,
    ) {
        if !self.enabled {
            return;
        }
        let title = format_status_title(workspaces, permissions_ok, overview_open);
        if title != self.last_title {
            self.set_title(&title);
        }

        let state = MenuState {
            workspaces: menu_workspace_entries(workspaces),
            permissions_ok,
            overview_open,
            sa_enabled,
            sa_active,
        };
        if self.last_state.as_ref() != Some(&state) {
            self.rebuild_menu(&state);
            self.last_state = Some(state);
        }
    }

    fn set_title(&mut self, text: &str) {
        self.last_title.clear();
        self.last_title.push_str(text);
        if let Some(ref item) = self.item {
            if let Some(btn) = item.button(self.mtm) {
                let ns = NSString::from_str(text);
                btn.setTitle(&ns);
            }
        }
    }

    fn rebuild_menu(&self, state: &MenuState) {
        let Some(ref item) = self.item else {
            return;
        };
        let menu = NSMenu::initWithTitle(self.mtm.alloc::<NSMenu>(), &NSString::from_str("makiwm"));
        menu.setAutoenablesItems(false);

        let status_text = format_status_header(
            env!("CARGO_PKG_VERSION"),
            state.permissions_ok,
            state.sa_enabled,
            state.sa_active,
        );
        menu.addItem(&self.disabled_item(&status_text));
        menu.addItem(&NSMenuItem::separatorItem(self.mtm));

        for ws in &state.workspaces {
            let bullet = if ws.is_active { "● " } else { "   " };
            let urgent = if ws.is_urgent { " [urgent]" } else { "" };
            let label = format!("{bullet}Workspace {}{urgent}", ws.label);
            menu.addItem(&self.action_item(&label, MenuAction::FocusWorkspace(ws.id)));
        }

        menu.addItem(&NSMenuItem::separatorItem(self.mtm));
        let overview_label = if state.overview_open {
            "Close Overview"
        } else {
            "Toggle Overview"
        };
        menu.addItem(&self.action_item(overview_label, MenuAction::ToggleOverview));
        menu.addItem(&self.action_item("Important Hotkeys", MenuAction::ShowHotkeys));
        menu.addItem(&self.action_item("Reload Config", MenuAction::ReloadConfig));
        menu.addItem(&self.action_item("Rescue Windows", MenuAction::RescueWindows));

        menu.addItem(&NSMenuItem::separatorItem(self.mtm));
        menu.addItem(&self.action_item("Quit makiwm", MenuAction::Quit));

        item.setMenu(Some(&menu));
    }

    fn disabled_item(&self, title: &str) -> Retained<NSMenuItem> {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                self.mtm.alloc::<NSMenuItem>(),
                &NSString::from_str(title),
                None,
                &NSString::from_str(""),
            )
        };
        item.setEnabled(false);
        item
    }

    fn action_item(&self, title: &str, action: MenuAction) -> Retained<NSMenuItem> {
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                self.mtm.alloc::<NSMenuItem>(),
                &NSString::from_str(title),
                Some(sel!(menuItemClicked:)),
                &NSString::from_str(""),
            )
        };
        unsafe { item.setTarget(Some(&self.target)) };
        item.setTag(action.to_tag());
        item.setEnabled(true);
        item
    }
}

impl Drop for MenuBarIndicator {
    fn drop(&mut self) {
        if let Some(item) = self.item.take() {
            let bar = NSStatusBar::systemStatusBar();
            bar.removeStatusItem(&item);
        }
    }
}

fn format_status_header(
    version: &str,
    permissions_ok: bool,
    sa_enabled: bool,
    sa_active: bool,
) -> String {
    let perms = if permissions_ok {
        "Permissions OK"
    } else {
        "Permissions missing"
    };
    if sa_enabled {
        let sa = if sa_active { "SA active" } else { "SA off" };
        format!("makiwm v{version} · {perms} · {sa}")
    } else {
        format!("makiwm v{version} · {perms}")
    }
}

fn menu_workspace_entries(workspaces: &[Workspace]) -> Vec<WorkspaceEntry> {
    let focused_out = workspaces
        .iter()
        .find(|w| w.is_focused)
        .and_then(|w| w.output.as_deref());

    let mut entries = Vec::new();
    for w in workspaces {
        if focused_out.is_some() && w.output.as_deref() != focused_out {
            continue;
        }
        let label = w
            .name
            .as_deref()
            .map(|n| format!("{} ({n})", w.idx))
            .unwrap_or_else(|| w.idx.to_string());
        entries.push(WorkspaceEntry {
            id: w.id,
            label,
            is_active: w.is_focused || w.is_active,
            is_urgent: w.is_urgent,
        });
    }
    entries
}

fn format_status_title(
    workspaces: &[Workspace],
    permissions_ok: bool,
    overview_open: bool,
) -> String {
    if !permissions_ok {
        return "makiwm !".to_string();
    }
    if overview_open {
        return "[overview]".to_string();
    }

    // Show workspaces belonging to the focused output (or all if single-output).
    let focused_out = workspaces
        .iter()
        .find(|w| w.is_focused)
        .and_then(|w| w.output.as_deref());

    let mut parts = Vec::new();
    for w in workspaces {
        if focused_out.is_some() && w.output.as_deref() != focused_out {
            continue;
        }
        // Only show occupied workspaces plus the active one (keeps the strip super compact).
        if !w.is_focused && !w.is_active && w.active_window_id.is_none() {
            continue;
        }
        let label = w
            .name
            .as_deref()
            .map(|n| n.to_string())
            .unwrap_or_else(|| w.idx.to_string());
        let urgent = if w.is_urgent { "!" } else { "" };
        if w.is_focused || w.is_active {
            parts.push(format!("[{label}{urgent}]"));
        } else {
            parts.push(format!("{label}{urgent}"));
        }
    }

    if parts.is_empty() {
        "[1]".to_string()
    } else {
        parts.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_compact_workspace_strip() {
        let ws = vec![
            Workspace {
                id: 1,
                idx: 1,
                name: None,
                output: Some("Main".into()),
                is_urgent: false,
                is_active: true,
                is_focused: true,
                active_window_id: Some(10),
            },
            Workspace {
                id: 2,
                idx: 2,
                name: Some("web".into()),
                output: Some("Main".into()),
                is_urgent: true,
                is_active: false,
                is_focused: false,
                active_window_id: Some(20),
            },
            Workspace {
                id: 3,
                idx: 3,
                name: None,
                output: Some("Main".into()),
                is_urgent: false,
                is_active: false,
                is_focused: false,
                active_window_id: None,
            },
        ];
        assert_eq!(format_status_title(&ws, true, false), "[1] web!");
        assert_eq!(format_status_title(&ws, false, false), "makiwm !");
        assert_eq!(format_status_title(&ws, true, true), "[overview]");
    }

    #[test]
    fn menu_action_tags_round_trip() {
        for action in [
            MenuAction::FocusWorkspace(0),
            MenuAction::FocusWorkspace(42),
            MenuAction::ToggleOverview,
            MenuAction::ShowHotkeys,
            MenuAction::ReloadConfig,
            MenuAction::RescueWindows,
            MenuAction::Quit,
        ] {
            assert_eq!(MenuAction::from_tag(action.to_tag()), Some(action));
        }
        assert_eq!(MenuAction::from_tag(-99), None);
    }

    #[test]
    fn formats_status_header_with_and_without_sa() {
        assert_eq!(
            format_status_header("0.3.0", true, false, false),
            "makiwm v0.3.0 · Permissions OK"
        );
        assert_eq!(
            format_status_header("0.3.0", false, true, false),
            "makiwm v0.3.0 · Permissions missing · SA off"
        );
        assert_eq!(
            format_status_header("0.3.0", true, true, true),
            "makiwm v0.3.0 · Permissions OK · SA active"
        );
    }
}
