//! Minimal native macOS menu bar workspace indicator (`NSStatusBar`).
//!
//! Displays the active monitor's workspace strip (e.g. `▪ 1 · 2` or `[1] 2 · 3w`), or a clear
//! permission warning (`makiwm ⚠`) when Accessibility / Input Monitoring isn't granted yet so
//! `brew services` users never wonder why hotkeys aren't responding.

use niri_ipc::Workspace;
use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSStatusBar, NSStatusItem, NSVariableStatusItemLength};
use objc2_foundation::NSString;

pub struct MenuBarIndicator {
    item: Retained<NSStatusItem>,
    last_title: String,
}

impl MenuBarIndicator {
    pub fn new(_mtm: MainThreadMarker) -> Self {
        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        let mut me = Self {
            item,
            last_title: String::new(),
        };
        me.set_title("makiwm");
        me
    }

    pub fn update(&mut self, workspaces: &[Workspace], permissions_ok: bool, overview_open: bool) {
        let title = format_status_title(workspaces, permissions_ok, overview_open);
        if title != self.last_title {
            self.set_title(&title);
        }
    }

    fn set_title(&mut self, text: &str) {
        self.last_title.clear();
        self.last_title.push_str(text);
        if let Some(btn) = self
            .item
            .button(MainThreadMarker::new().expect("main thread"))
        {
            let ns = NSString::from_str(text);
            btn.setTitle(&ns);
        }
    }
}

impl Drop for MenuBarIndicator {
    fn drop(&mut self) {
        let bar = NSStatusBar::systemStatusBar();
        bar.removeStatusItem(&self.item);
    }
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
        if w.is_focused || w.is_active {
            parts.push(format!("[{label}]"));
        } else {
            parts.push(label);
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
                name: Some("code".into()),
                output: Some("Main".into()),
                is_urgent: false,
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
        assert_eq!(format_status_title(&ws, true, false), "[1] code");
        assert_eq!(format_status_title(&ws, false, false), "makiwm !");
        assert_eq!(format_status_title(&ws, true, true), "[overview]");
    }
}
