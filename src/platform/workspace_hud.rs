//! Transient workspace-switch HUD pill (click-through, bottom-center).
//!
//! Briefly shows the vertical stack of workspace dots and the active workspace label (plus a
//! subtle direction arrow when moving up/down) whenever the user switches workspaces or carries
//! a window across workspaces, then hides automatically.

use std::time::{Duration, Instant};

use objc2::MainThreadMarker;

use super::displays::Display;
use super::ffi::CGRect;
use super::panel::{
    layer_size, local_rect, place, rect_layer, rgba, text_layer, without_animation, Align,
    OverlayWindow,
};

const LABEL_SIZE: f64 = 13.0;
const PADDING_X: f64 = 16.0;
const PADDING_Y: f64 = 10.0;
const DOT_W: f64 = 5.0;
const DOT_H_INACTIVE: f64 = 5.0;
const DOT_H_ACTIVE: f64 = 14.0;
const DOT_GAP: f64 = 4.0;
const DOTS_TEXT_GAP: f64 = 12.0;
const BOTTOM_MARGIN: f64 = 36.0;
/// NSPopUpMenuWindowLevel: stays above normal windows and the focus ring; click-through.
const LEVEL: isize = 101;
const HUD_DURATION: Duration = Duration::from_millis(650);

/// Snapshot of workspace state to display in the transient HUD pill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceHudInfo {
    /// 0-based index of the active workspace on this display.
    pub active_idx: usize,
    /// Total number of workspaces on this display.
    pub total: usize,
    /// Optional workspace name (if named in config or via IPC).
    pub name: Option<String>,
    /// `+1` when moving down, `-1` when moving up, `0` when unknown.
    pub direction: i8,
    /// True when the user carried a window/column along with the switch.
    pub moved_window: bool,
}

impl WorkspaceHudInfo {
    pub fn label(&self) -> String {
        let idx = self.active_idx + 1;
        let base = match self.name.as_deref().filter(|s| !s.is_empty()) {
            Some(name) => format!("{idx} · {name}"),
            None => format!("Workspace {idx}"),
        };
        let arrow = if self.direction > 0 {
            " ↓"
        } else if self.direction < 0 {
            " ↑"
        } else {
            ""
        };
        if self.moved_window {
            format!("Moved → {base}{arrow}")
        } else {
            format!("{base}{arrow}")
        }
    }
}

pub struct WorkspaceHud {
    mtm: MainThreadMarker,
    window: Option<OverlayWindow>,
    hide_at: Option<Instant>,
}

impl WorkspaceHud {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            window: None,
            hide_at: None,
        }
    }

    pub fn show(&mut self, display: &Display, info: &WorkspaceHudInfo) {
        let window = self
            .window
            .get_or_insert_with(|| OverlayWindow::new(self.mtm, display.frame, LEVEL));
        if window.frame() != display.frame {
            window.set_frame(display.frame);
        }
        let scale = display.scale;
        let label_text = info.label();
        let total = info.total.clamp(1, 12);
        let active_idx = info.active_idx.min(total - 1);

        without_animation(|| {
            window.clear();

            let white = rgba(1.0, 1.0, 1.0, 0.96);
            let dim = rgba(1.0, 1.0, 1.0, 0.30);
            let label = text_layer(
                &label_text,
                "HelveticaNeue-Medium",
                LABEL_SIZE,
                &white,
                scale,
                Align::Left,
                None,
            );
            let (label_w, label_h) = layer_size(&label);

            let dots_h = dots_stack_height(total);
            let content_h = label_h.max(dots_h);
            let panel_w = (PADDING_X * 2.0 + DOT_W + DOTS_TEXT_GAP + label_w).round();
            let panel_h = (PADDING_Y * 2.0 + content_h).round();
            let (panel_x, panel_y) = hud_origin(display, panel_w, panel_h);

            let bg = rgba(0.08, 0.08, 0.10, 0.88);
            let radius = (panel_h * 0.5).min(14.0);
            let panel = rect_layer(local_rect(panel_x, panel_y, panel_w, panel_h), &bg, radius);
            panel.setBorderWidth(1.0);
            panel.setBorderColor(Some(&rgba(1.0, 1.0, 1.0, 0.16)));
            window.root.addSublayer(&panel);

            let dots_x = panel_x + PADDING_X;
            let mut dot_y = panel_y + (panel_h - dots_h) * 0.5;
            for i in 0..total {
                let is_active = i == active_idx;
                let h = if is_active {
                    DOT_H_ACTIVE
                } else {
                    DOT_H_INACTIVE
                };
                let color = if is_active { &white } else { &dim };
                let dot = rect_layer(local_rect(dots_x, dot_y, DOT_W, h), color, DOT_W * 0.5);
                window.root.addSublayer(&dot);
                dot_y += h + DOT_GAP;
            }

            let label_x = dots_x + DOT_W + DOTS_TEXT_GAP;
            let label_y = panel_y + (panel_h - label_h) * 0.5;
            place(&label, label_x, label_y);
            window.root.addSublayer(&label);
        });
        window.show();
        self.hide_at = Some(Instant::now() + HUD_DURATION);
    }

    pub fn tick(&mut self) {
        if self.hide_at.is_some_and(|at| Instant::now() >= at) {
            self.hide();
        }
    }

    pub fn hide(&mut self) {
        self.hide_at = None;
        if let Some(window) = &self.window {
            window.hide();
            without_animation(|| window.clear());
        }
    }
}

fn dots_stack_height(total: usize) -> f64 {
    let total = total.max(1);
    let inactive = (total - 1) as f64;
    DOT_H_ACTIVE + inactive * DOT_H_INACTIVE + inactive * DOT_GAP
}

fn hud_origin(display: &Display, w: f64, h: f64) -> (f64, f64) {
    let CGRect { origin, size } = display.visible_frame;
    let left = origin.x - display.frame.origin.x;
    let top = origin.y - display.frame.origin.y;
    let bottom = top + size.height;
    let x = (left + (size.width - w) * 0.5).round();
    let y = (bottom - h - BOTTOM_MARGIN).round().max(top + 8.0);
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_workspace_hud_labels_with_direction_and_names() {
        let down = WorkspaceHudInfo {
            active_idx: 1,
            total: 3,
            name: None,
            direction: 1,
            moved_window: false,
        };
        assert_eq!(down.label(), "Workspace 2 ↓");

        let moved_up = WorkspaceHudInfo {
            active_idx: 0,
            total: 3,
            name: Some("code".to_string()),
            direction: -1,
            moved_window: true,
        };
        assert_eq!(moved_up.label(), "Moved → 1 · code ↑");
    }

    #[test]
    fn hud_origin_centers_near_bottom_of_visible_frame() {
        let disp = Display {
            id: 1,
            name: "Main".to_string(),
            frame: CGRect::new(0.0, 0.0, 1800.0, 1169.0),
            visible_frame: CGRect::new(0.0, 38.0, 1800.0, 1131.0),
            scale: 2.0,
            is_main: true,
        };
        let (x, y) = hud_origin(&disp, 160.0, 44.0);
        assert_eq!(x, 820.0);
        assert_eq!(y, 1169.0 - 44.0 - BOTTOM_MARGIN);
    }
}
