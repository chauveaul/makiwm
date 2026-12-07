// Ported from niri src/window/mod.rs
// makiwm: only `ResolvedWindowRules` is kept. Matching a rule against a window is delegated to
// the caller (the daemon knows app ids / titles), see `ResolvedWindowRules::compute()`.
use std::cmp::{max, min};

use niri_config::utils::MergeWith as _;
use niri_config::window_rule::{Match, OnXdgActivate, VrrRule, WindowRule};
use niri_config::{
    BlockOutFrom, BorderRule, CornerRadius, FloatingPosition, PresetSize, ShadowRule,
    TabIndicatorRule,
};
use niri_ipc::ColumnDisplay;

use crate::geometry::{Logical, Size};

/// Rules fully resolved for a window.
#[derive(Debug, Default, PartialEq, Clone)]
pub struct ResolvedWindowRules {
    /// Default width for this window.
    ///
    /// - `None`: unset (global default should be used).
    /// - `Some(None)`: set to empty (window picks its own width).
    /// - `Some(Some(width))`: set to a particular width.
    pub default_width: Option<Option<PresetSize>>,

    /// Default height for this window.
    ///
    /// - `None`: unset (global default should be used).
    /// - `Some(None)`: set to empty (window picks its own height).
    /// - `Some(Some(height))`: set to a particular height.
    pub default_height: Option<Option<PresetSize>>,

    /// Default column display for this window.
    pub default_column_display: Option<ColumnDisplay>,

    /// Default floating position for this window.
    pub default_floating_position: Option<FloatingPosition>,

    /// Output to open this window on.
    pub open_on_output: Vec<String>,

    /// Workspace to open this window on.
    pub open_on_workspace: Option<String>,

    /// Whether the window should open full-width.
    pub open_maximized: Option<bool>,

    /// Whether the window should open maximized to edges (true maximized).
    pub open_maximized_to_edges: Option<bool>,

    /// Whether the window should open fullscreen.
    pub open_fullscreen: Option<bool>,

    /// Whether the window should open floating.
    pub open_floating: Option<bool>,

    /// Whether the window should open focused.
    pub open_focused: Option<bool>,

    /// What to do on xdg-activation requests.
    pub on_xdg_activate: Option<OnXdgActivate>,

    /// Whether to lock the mouse inside this window while it is focused.
    pub grab_mouse_when_focused: Option<bool>,

    /// Extra bound on the minimum window width.
    pub min_width: Option<u16>,
    /// Extra bound on the minimum window height.
    pub min_height: Option<u16>,
    /// Extra bound on the maximum window width.
    pub max_width: Option<u16>,
    /// Extra bound on the maximum window height.
    pub max_height: Option<u16>,

    /// Focus ring overrides.
    pub focus_ring: BorderRule,
    /// Window border overrides.
    pub border: BorderRule,
    /// Shadow overrides.
    pub shadow: ShadowRule,
    /// Tab indicator overrides.
    pub tab_indicator: TabIndicatorRule,

    /// Whether or not to draw the border with a solid background.
    ///
    /// `None` means using the SSD heuristic.
    pub draw_border_with_background: Option<bool>,

    /// Extra opacity to draw this window with.
    pub opacity: Option<f32>,

    /// Corner radius to assume this window has.
    pub geometry_corner_radius: Option<CornerRadius>,

    /// Whether to clip this window to its geometry, including the corner radius.
    pub clip_to_geometry: Option<bool>,

    /// Whether to bob this window up and down.
    pub baba_is_float: Option<bool>,

    /// Whether to block out this window from certain render targets.
    pub block_out_from: Option<BlockOutFrom>,

    /// Whether to enable VRR on this window's primary output if it is on-demand.
    pub variable_refresh_rate: Option<VrrRule>,

    /// Multiplier for all scroll events sent to this window.
    pub scroll_factor: Option<f64>,

    /// Pinch gesture sensitivity for this window.
    pub pinch_sensitivity: Option<f64>,

    /// Override whether to set the Tiled xdg-toplevel state on the window.
    pub tiled_state: Option<bool>,

    /// Keep sending frame callbacks at this FPS even when this window is invisible.
    pub offscreen_fps: f64,

    // makiwm: background_effect and popups rules removed (render/Wayland only).
}

impl ResolvedWindowRules {
    // makiwm: `window_matches` replaces niri's `window_matches(window, role, m)`; `is_at_startup`
    // handling is kept.
    pub fn compute(
        rules: &[WindowRule],
        is_at_startup: bool,
        window_matches: impl Fn(&Match) -> bool,
    ) -> Self {
        let mut resolved = ResolvedWindowRules::default();

        let mut open_on_output = None;
        let mut open_on_workspace = None;

        for rule in rules {
            let matches = |m: &Match| {
                if let Some(at_startup) = m.at_startup {
                    if at_startup != is_at_startup {
                        return false;
                    }
                }

                window_matches(m)
            };

            if !(rule.matches.is_empty() || rule.matches.iter().any(matches)) {
                continue;
            }

            if rule.excludes.iter().any(matches) {
                continue;
            }

            if let Some(x) = rule.default_column_width {
                resolved.default_width = Some(x.0);
            }

            if let Some(x) = rule.default_window_height {
                resolved.default_height = Some(x.0);
            }

            if let Some(x) = rule.default_column_display {
                resolved.default_column_display = Some(x);
            }

            if let Some(x) = rule.default_floating_position {
                resolved.default_floating_position = Some(x);
            }

            if !rule.open_on_output.is_empty() {
                open_on_output = Some(&rule.open_on_output);
            }

            if let Some(x) = rule.open_on_workspace.as_deref() {
                open_on_workspace = Some(x);
            }

            if let Some(x) = rule.open_maximized {
                resolved.open_maximized = Some(x);
            }

            if let Some(x) = rule.open_maximized_to_edges {
                resolved.open_maximized_to_edges = Some(x);
            }

            if let Some(x) = rule.open_fullscreen {
                resolved.open_fullscreen = Some(x);
            }

            if let Some(x) = rule.open_floating {
                resolved.open_floating = Some(x);
            }

            if let Some(x) = rule.open_focused {
                resolved.open_focused = Some(x);
            }

            if let Some(x) = rule.on_xdg_activate {
                resolved.on_xdg_activate = Some(x);
            }

            if let Some(x) = rule.grab_mouse_when_focused {
                resolved.grab_mouse_when_focused = Some(x);
            }

            if let Some(x) = rule.min_width {
                resolved.min_width = Some(x);
            }
            if let Some(x) = rule.min_height {
                resolved.min_height = Some(x);
            }
            if let Some(x) = rule.max_width {
                resolved.max_width = Some(x);
            }
            if let Some(x) = rule.max_height {
                resolved.max_height = Some(x);
            }

            resolved.focus_ring.merge_with(&rule.focus_ring);
            resolved.border.merge_with(&rule.border);
            resolved.shadow.merge_with(&rule.shadow);
            resolved.tab_indicator.merge_with(&rule.tab_indicator);

            if let Some(x) = rule.draw_border_with_background {
                resolved.draw_border_with_background = Some(x);
            }
            if let Some(x) = rule.opacity {
                resolved.opacity = Some(x);
            }
            if let Some(x) = rule.geometry_corner_radius {
                resolved.geometry_corner_radius = Some(x);
            }
            if let Some(x) = rule.clip_to_geometry {
                resolved.clip_to_geometry = Some(x);
            }
            if let Some(x) = rule.baba_is_float {
                resolved.baba_is_float = Some(x);
            }
            if let Some(x) = rule.block_out_from {
                resolved.block_out_from = Some(x);
            }
            if let Some(x) = rule.variable_refresh_rate {
                resolved.variable_refresh_rate = Some(x);
            }
            if let Some(x) = rule.scroll_factor {
                resolved.scroll_factor = Some(x.0);
            }
            if let Some(x) = rule.pinch_sensitivity {
                resolved.pinch_sensitivity = Some(x.0);
            }
            if let Some(x) = rule.tiled_state {
                resolved.tiled_state = Some(x);
            }
            if let Some(x) = rule.offscreen_fps {
                resolved.offscreen_fps = x.0;
            }


        }

        resolved.open_on_output = open_on_output.into_iter().flatten().cloned().collect();
        resolved.open_on_workspace = open_on_workspace.map(|x| x.to_owned());

        resolved
    }

    pub fn apply_min_size(&self, min_size: Size<i32, Logical>) -> Size<i32, Logical> {
        let mut size = min_size;

        if let Some(x) = self.min_width {
            size.w = max(size.w, i32::from(x));
        }
        if let Some(x) = self.min_height {
            size.h = max(size.h, i32::from(x));
        }

        size
    }

    pub fn apply_max_size(&self, max_size: Size<i32, Logical>) -> Size<i32, Logical> {
        let mut size = max_size;

        if let Some(x) = self.max_width {
            if size.w == 0 {
                size.w = i32::from(x);
            } else if x > 0 {
                size.w = min(size.w, i32::from(x));
            }
        }
        if let Some(x) = self.max_height {
            if size.h == 0 {
                size.h = i32::from(x);
            } else if x > 0 {
                size.h = min(size.h, i32::from(x));
            }
        }

        size
    }

    pub fn apply_min_max_size(
        &self,
        min_size: Size<i32, Logical>,
        max_size: Size<i32, Logical>,
    ) -> (Size<i32, Logical>, Size<i32, Logical>) {
        let min_size = self.apply_min_size(min_size);
        let max_size = self.apply_max_size(max_size);
        (min_size, max_size)
    }

}
