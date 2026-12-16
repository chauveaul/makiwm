//! niri's tab indicator for tabbed columns: one bar per tab beside the column, the active tab
//! highlighted. Drawn as a click-through overlay per display from
//! `Layout::tab_indicator_placements`, so position, size and gaps follow
//! `layout { tab-indicator { … } }`.

use std::collections::HashMap;

use makiwm_layout::TabIndicatorPlacement;
use niri_config::Layout;
use objc2::MainThreadMarker;

use super::displays::Display;
use super::ffi::CGRect;
use super::panel::{paint_fill_layer, without_animation, OverlayWindow, Paint};

/// Just above normal windows, like the focus ring.
const LEVEL: isize = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TabIndicatorStyle {
    pub active: Paint,
    pub inactive: Paint,
    pub urgent: Paint,
    pub corner_radius: f64,
}

impl TabIndicatorStyle {
    /// Resolves tab indicator colors/gradients and corner radius from `layout`, falling back to
    /// the focus ring or border like niri when `tab-indicator` doesn't set its own.
    pub fn from_layout(layout: &Layout) -> Self {
        let ti = &layout.tab_indicator;
        let (fallback_active, fallback_inactive, fallback_urgent) = if layout.focus_ring.off {
            let b = &layout.border;
            (
                Paint::from_opt(b.active_gradient, b.active_color),
                Paint::from_opt(b.inactive_gradient, b.inactive_color),
                Paint::from_opt(b.urgent_gradient, b.urgent_color),
            )
        } else {
            let f = &layout.focus_ring;
            (
                Paint::from_opt(f.active_gradient, f.active_color),
                Paint::from_opt(f.inactive_gradient, f.inactive_color),
                Paint::from_opt(f.urgent_gradient, f.urgent_color),
            )
        };
        let active = ti
            .active_gradient
            .map(Paint::Gradient)
            .or_else(|| ti.active_color.map(Paint::Solid))
            .unwrap_or(fallback_active);
        let inactive = ti
            .inactive_gradient
            .map(Paint::Gradient)
            .or_else(|| ti.inactive_color.map(Paint::Solid))
            .unwrap_or(fallback_inactive);
        let urgent = ti
            .urgent_gradient
            .map(Paint::Gradient)
            .or_else(|| ti.urgent_color.map(Paint::Solid))
            .unwrap_or(fallback_urgent);
        Self {
            active,
            inactive,
            urgent,
            corner_radius: ti.corner_radius.max(0.0),
        }
    }
}

pub struct TabIndicatorOverlay {
    mtm: MainThreadMarker,
    windows: HashMap<String, OverlayWindow>,
    drawn: Option<(Vec<TabIndicatorPlacement>, TabIndicatorStyle)>,
}

impl TabIndicatorOverlay {
    /// Puts the tab indicator overlays back on their displays if macOS moved them.
    pub fn repin(&self) {
        for window in self.windows.values() {
            window.repin();
        }
    }

    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            windows: HashMap::new(),
            drawn: None,
        }
    }

    /// Draws `tabs`, unless they're what's already drawn.
    pub fn update(
        &mut self,
        displays: &HashMap<String, Display>,
        tabs: &[TabIndicatorPlacement],
        style: TabIndicatorStyle,
    ) {
        let frame_changed = tabs.iter().any(|tab| {
            self.windows
                .get(&tab.output_name)
                .zip(displays.get(&tab.output_name))
                .is_some_and(|(w, d)| w.frame() != d.frame)
        });
        if !frame_changed
            && self
                .drawn
                .as_ref()
                .is_some_and(|(t, s)| t.as_slice() == tabs && *s == style)
        {
            return;
        }
        let mut by_output: HashMap<&str, Vec<&TabIndicatorPlacement>> = HashMap::new();
        for tab in tabs {
            by_output.entry(&tab.output_name).or_default().push(tab);
        }

        self.windows.retain(|name, _| displays.contains_key(name));
        for (name, window) in &mut self.windows {
            if !by_output.contains_key(name.as_str()) {
                window.hide();
                without_animation(|| window.clear());
            }
        }
        for (name, tabs) in by_output {
            let Some(display) = displays.get(name) else {
                continue;
            };
            let window = self
                .windows
                .entry(name.to_owned())
                .or_insert_with(|| OverlayWindow::new(self.mtm, display.frame, LEVEL));
            if window.frame() != display.frame {
                window.set_frame(display.frame);
            }
            let origin = display.frame.origin;
            let view_size = (display.frame.size.width, display.frame.size.height);
            without_animation(|| {
                window.clear();
                for tab in tabs {
                    let rect = CGRect::new(
                        tab.rect.loc.x - origin.x,
                        tab.rect.loc.y - origin.y,
                        tab.rect.size.w,
                        tab.rect.size.h,
                    );
                    let paint = if tab.is_urgent {
                        style.urgent
                    } else if tab.is_active_tab {
                        style.active
                    } else {
                        style.inactive
                    };
                    // The radius can't exceed half the bar's thickness.
                    let radius = style
                        .corner_radius
                        .min(tab.rect.size.w.min(tab.rect.size.h) / 2.0);
                    window
                        .root
                        .addSublayer(&paint_fill_layer(rect, paint, view_size, radius));
                }
            });
            window.show();
        }
        self.drawn = Some((tabs.to_vec(), style));
    }

    pub fn hide(&mut self) {
        if self.drawn.take().is_none() {
            return;
        }
        for window in self.windows.values() {
            window.hide();
            without_animation(|| window.clear());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_config::Config;

    fn parse_layout(kdl: &str) -> Layout {
        Config::parse_mem(kdl).expect("test config parses").layout
    }

    #[test]
    fn style_falls_back_to_focus_ring_or_border() {
        let default = parse_layout("");
        let style = TabIndicatorStyle::from_layout(&default);
        assert_eq!(style.active, Paint::Solid(default.focus_ring.active_color));
        assert_eq!(
            style.inactive,
            Paint::Solid(default.focus_ring.inactive_color)
        );
        assert_eq!(style.corner_radius, 0.0);

        let border_only = parse_layout(
            r##"
            layout {
                focus-ring { off; }
                border {
                    on
                    active-color "#ff0000"
                    inactive-color "#00ff00"
                }
            }
            "##,
        );
        let style = TabIndicatorStyle::from_layout(&border_only);
        assert_eq!(style.active, Paint::Solid(border_only.border.active_color));
        assert_eq!(
            style.inactive,
            Paint::Solid(border_only.border.inactive_color)
        );
    }

    #[test]
    fn style_prefers_explicit_tab_indicator_colors_and_gradients() {
        let cfg = parse_layout(
            r##"
            layout {
                focus-ring {
                    active-color "#112233"
                    inactive-color "#445566"
                }
                tab-indicator {
                    active-gradient from="#ff00aa" to="#00aaff"
                    corner-radius 3
                }
            }
            "##,
        );
        let style = TabIndicatorStyle::from_layout(&cfg);
        assert_eq!(
            style.active,
            Paint::Gradient(cfg.tab_indicator.active_gradient.unwrap())
        );
        assert_eq!(style.inactive, Paint::Solid(cfg.focus_ring.inactive_color));
        assert_eq!(style.corner_radius, 3.0);
    }
}
