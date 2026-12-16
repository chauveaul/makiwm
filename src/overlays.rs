//! Coordinates all macOS visual overlays (focus ring / borders / insert hint, tab indicators,
//! Overview, recent-windows switcher, hotkey overlay, menu bar strip, and status banners).

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use makiwm_layout::geometry::Size;
use makiwm_layout::{LayoutElement, WindowPlacement};
use niri_config::{Config, MruScope};
use niri_ipc::Workspace as IpcWorkspace;
use objc2::MainThreadMarker;

use crate::mac_window::MacWindow;
use crate::mru::{AwayReason, Switcher};
use crate::platform::banner::{self, Banner, BannerKind};
use crate::platform::displays::Display;
use crate::platform::ffi::{CGPoint, CGRect};
use crate::platform::focus_ring::{DecoratedWindow, DecorationsOverlay, DecorationsStyle};
use crate::platform::hotkey_overlay::HotkeyOverlay;
use crate::platform::menubar::{MenuAction, MenuBarIndicator};
use crate::platform::mover::CaptureOpacity;
use crate::platform::overview::{OverviewCardInfo, OverviewOverlay};
use crate::platform::switcher::{SwitcherCard, SwitcherOverlay, SwitcherStyle};
use crate::platform::tab_indicator::{TabIndicatorOverlay, TabIndicatorStyle};
use crate::platform::workspace_hud::{WorkspaceHud, WorkspaceHudInfo};
use crate::wm::Wm;

/// Shared booleans read by `CGEventTap` to route mouse/key input while modal overlays are open.
#[derive(Clone)]
pub struct OverlayFlags {
    pub overview_open: Rc<Cell<bool>>,
    pub switcher_open: Rc<Cell<bool>>,
    pub hotkey_overlay_open: Rc<Cell<bool>>,
    pub picker_active: Rc<Cell<bool>>,
}

impl OverlayFlags {
    pub fn new() -> Self {
        Self {
            overview_open: Rc::new(Cell::new(false)),
            switcher_open: Rc::new(Cell::new(false)),
            hotkey_overlay_open: Rc::new(Cell::new(false)),
            picker_active: Rc::new(Cell::new(false)),
        }
    }
}

/// Result of syncing the per-frame visual overlays (Overview / decorations / tab indicators).
pub struct FrameSync {
    pub overview_open: bool,
    pub just_closed_overview: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct SwitcherDrawn {
    ids: Vec<u64>,
    selected: Option<u64>,
    label: String,
}

pub struct Overlays {
    flags: OverlayFlags,
    decorations: DecorationsOverlay,
    tab_indicator: TabIndicatorOverlay,
    overview: OverviewOverlay,
    menubar: MenuBarIndicator,
    switcher: SwitcherOverlay,
    switcher_drawn: Option<SwitcherDrawn>,
    hotkey: HotkeyOverlay,
    banner: Banner,
    workspace_hud: WorkspaceHud,
    config_error_shown: bool,
}

impl Overlays {
    pub fn new(
        mtm: MainThreadMarker,
        config: &Config,
        flags: OverlayFlags,
        opacity: CaptureOpacity,
    ) -> Self {
        let corner_radius = resolve_corner_radius(config);
        let ring_color = config
            .layout
            .focus_ring
            .active_gradient
            .map(|g| g.from)
            .unwrap_or(config.layout.focus_ring.active_color);
        Self {
            flags,
            decorations: DecorationsOverlay::new(
                mtm,
                DecorationsStyle {
                    focus_ring: config.layout.focus_ring,
                    border: config.layout.border,
                    insert_hint: config.layout.insert_hint,
                    corner_radius,
                },
            ),
            tab_indicator: TabIndicatorOverlay::new(mtm),
            overview: OverviewOverlay::new(
                mtm,
                config.overview.backdrop_color,
                ring_color,
                config.layout.focus_ring.width,
                corner_radius,
                opacity.clone(),
            ),
            menubar: MenuBarIndicator::new(mtm, config.macos.menubar),
            switcher: SwitcherOverlay::new(mtm, opacity),
            switcher_drawn: None,
            hotkey: HotkeyOverlay::new(mtm),
            banner: {
                let mut banner = Banner::new(mtm);
                banner.set_position(config.macos.banner_position);
                banner
            },
            workspace_hud: WorkspaceHud::new(mtm),
            config_error_shown: false,
        }
    }

    pub fn apply_config(&mut self, cfg: &Config) {
        self.banner.set_position(cfg.macos.banner_position);
        self.hotkey.hide();
        self.switcher_drawn = None;
        let corner_radius = resolve_corner_radius(cfg);
        self.decorations.update_config(DecorationsStyle {
            focus_ring: cfg.layout.focus_ring,
            border: cfg.layout.border,
            insert_hint: cfg.layout.insert_hint,
            corner_radius,
        });
        let ring_color = cfg
            .layout
            .focus_ring
            .active_gradient
            .map(|g| g.from)
            .unwrap_or(cfg.layout.focus_ring.active_color);
        self.overview.update_style(
            cfg.overview.backdrop_color,
            ring_color,
            cfg.layout.focus_ring.width,
            corner_radius,
        );
        self.menubar.set_enabled(cfg.macos.menubar);
    }

    /// Shows, redraws, or hides the switcher and hotkey overlays and keeps `flags` current.
    pub fn sync_interactive(
        &mut self,
        wm: &Wm<MacWindow>,
        displays: &HashMap<String, Display>,
        config: &Config,
        event_tap_active: bool,
    ) {
        self.flags.hotkey_overlay_open.set(wm.hotkey_overlay_open);

        let active_display = wm
            .layout
            .active_output()
            .and_then(|o| displays.get(&o.name()))
            .cloned();

        // Without the event tap no key press could close the hotkey overlay, so it waits until
        // the tap is attached (Input Monitoring granted).
        let open = wm.hotkey_overlay_open && event_tap_active;
        match (&active_display, open, self.hotkey.is_visible()) {
            (Some(display), true, false) => {
                let output = &display.name;
                tracing::debug!("showing hotkey overlay on {output}");
                self.hotkey.show(display, &crate::hotkeys::rows(config));
            }
            (_, false, true) => {
                tracing::debug!("hiding hotkey overlay");
                self.hotkey.hide();
            }
            _ => {}
        }

        let wanted = wm
            .switcher
            .as_ref()
            .filter(|sw| Instant::now() >= sw.show_at)
            .map(|sw| SwitcherDrawn {
                ids: sw.visible().map(|e| e.id).collect(),
                selected: sw.current(),
                label: switcher_label(sw),
            });
        if wanted == self.switcher_drawn {
            self.flags.switcher_open.set(self.switcher_drawn.is_some());
            return;
        }
        match (&wanted, wm.switcher.as_ref()) {
            (Some(drawn), Some(sw)) => {
                let display = displays.get(&sw.output).cloned().or(active_display);
                let Some(display) = display else { return };
                let cards: Vec<SwitcherCard> = sw
                    .visible()
                    .map(|e| {
                        let (pid, size) = wm
                            .layout
                            .find_window_and_output(&e.id)
                            .map(|(w, _)| (w.pid, w.size()))
                            .or_else(|| wm.away.get(&e.id).map(|a| (a.pid, a.size)))
                            .unwrap_or_else(|| (0, Size::from((800, 600))));
                        SwitcherCard {
                            id: e.id,
                            pid,
                            title: card_title(&e.title, e.away),
                            app_id: e.app_id.clone(),
                            width: size.w as f64,
                            height: size.h as f64,
                        }
                    })
                    .collect();
                let rw = &config.recent_windows;
                let style = SwitcherStyle {
                    highlight_color: rw.highlight.active_color,
                    highlight_padding: rw.highlight.padding,
                    highlight_radius: rw.highlight.corner_radius,
                    max_height: rw.previews.max_height,
                    max_scale: rw.previews.max_scale,
                };
                self.switcher
                    .show(&display, &cards, drawn.selected, &drawn.label, style);
            }
            _ => self.switcher.hide(),
        }
        self.flags.switcher_open.set(wanted.is_some());
        self.switcher_drawn = wanted;
    }

    /// Syncs Overview (or normal decorations + tab indicators when Overview is closed).
    pub fn sync_frame(
        &mut self,
        wm: &Wm<MacWindow>,
        displays: &HashMap<String, Display>,
        placements: &[WindowPlacement<u64>],
        other_space_windows: &HashSet<u64>,
        native_fullscreen: bool,
        config: &Config,
    ) -> FrameSync {
        let overview_open = wm.layout.is_overview_open();
        self.flags.overview_open.set(overview_open);

        if overview_open {
            self.decorations.hide();
            self.tab_indicator.hide();
            self.workspace_hud.hide();
            let display_list: Vec<Display> = displays.values().cloned().collect();
            let mut all_ids = Vec::new();
            let mut card_info = HashMap::new();
            wm.layout.with_windows(|w, _, _, _| {
                all_ids.push(w.id);
                card_info.insert(
                    w.id,
                    OverviewCardInfo {
                        pid: w.pid,
                        title: w.title.clone(),
                        app_id: (!w.app_id.is_empty()).then(|| w.app_id.clone()),
                    },
                );
            });
            if !self.overview.is_open() {
                let ordered = overview_capture_order(placements, &all_ids);
                self.overview.open(&display_list, &ordered);
            }
            let workspaces = crate::ipc::ipc_workspaces(wm);
            self.overview
                .sync(&display_list, placements, &workspaces, &card_info);
            return FrameSync {
                overview_open: true,
                just_closed_overview: false,
            };
        }

        let just_closed_overview = self.overview.is_open();
        if just_closed_overview {
            self.overview.close();
        }

        self.update_decorations_and_tabs(
            wm,
            displays,
            placements,
            other_space_windows,
            native_fullscreen,
            config,
        );

        FrameSync {
            overview_open: false,
            just_closed_overview,
        }
    }

    pub fn update_decorations_and_tabs(
        &mut self,
        wm: &Wm<MacWindow>,
        displays: &HashMap<String, Display>,
        placements: &[WindowPlacement<u64>],
        other_space_windows: &HashSet<u64>,
        native_fullscreen: bool,
        config: &Config,
    ) {
        if native_fullscreen {
            self.decorations.hide();
            self.tab_indicator.hide();
            return;
        }
        let windows: Vec<DecoratedWindow> = placements
            .iter()
            .filter(|p| p.visible && !other_space_windows.contains(&p.id))
            .map(|p| {
                let (focus_ring_rule, border_rule, corner_radius) = wm
                    .layout
                    .find_window_and_output(&p.id)
                    .map(|(w, _)| {
                        let rules = w.rules();
                        (
                            rules.focus_ring,
                            rules.border,
                            rules.geometry_corner_radius.map(|cr| cr.top_left as f64),
                        )
                    })
                    .unwrap_or_default();
                DecoratedWindow {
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
                    is_urgent: wm.is_urgent(p.id),
                    focus_ring_rule,
                    border_rule,
                    corner_radius,
                }
            })
            .collect();
        let insert_hint = wm.layout.insert_hint_placement();
        self.decorations
            .update(displays, &windows, insert_hint.as_ref());

        let tabs = wm.layout.tab_indicator_placements();
        let style = TabIndicatorStyle::from_layout(&config.layout);
        self.tab_indicator.update(displays, &tabs, style);
    }

    /// Puts makiwm's persistent overlay windows (rings, borders, tab indicators, the open
    /// Overview) back on their displays if macOS moved them, as it does to windows left off
    /// every screen when displays are rearranged.
    pub fn repin_windows(&self) {
        self.decorations.repin();
        self.tab_indicator.repin();
        self.overview.repin();
    }

    pub fn reassert_decorations_order(&self) {
        if !self.overview.is_open() {
            self.decorations.reassert_order();
        }
    }

    pub fn update_menubar(
        &mut self,
        workspaces: &[IpcWorkspace],
        perms_ok: bool,
        overview_open: bool,
    ) {
        self.menubar.update(workspaces, perms_ok, overview_open);
    }

    pub fn drain_menu_actions(&self) -> Vec<MenuAction> {
        self.menubar.drain_actions()
    }

    pub fn show_banner(
        &mut self,
        wm: &Wm<MacWindow>,
        displays: &HashMap<String, Display>,
        kind: BannerKind,
        title: &str,
        detail: Option<&str>,
        secs: u64,
    ) {
        let display = wm
            .layout
            .active_output()
            .and_then(|o| displays.get(&o.name()))
            .or_else(|| displays.values().next());
        if let Some(display) = display {
            self.banner
                .show(display, kind, title, detail, Duration::from_secs(secs));
        }
    }

    pub fn hide_banner(&mut self) {
        self.banner.hide();
    }

    pub fn show_config_error(
        &mut self,
        wm: &Wm<MacWindow>,
        displays: &HashMap<String, Display>,
        config: &Config,
        err: &anyhow::Error,
    ) {
        if config.config_notification.disable_failed {
            return;
        }
        let detail = banner::config_error_summary(&format!("{err:?}"));
        self.show_banner(
            wm,
            displays,
            BannerKind::Error,
            "Failed to load the config file; keeping the previous one",
            Some(&detail),
            10,
        );
        self.config_error_shown = true;
    }

    pub fn show_config_reloaded(
        &mut self,
        wm: &Wm<MacWindow>,
        displays: &HashMap<String, Display>,
        old_cfg: &Config,
        new_cfg: &Config,
        plugin: crate::compat::PluginFeatures,
    ) {
        let ignored = crate::compat::config_warnings_with_plugin(new_cfg, plugin).len();
        let ignored_before = crate::compat::config_warnings_with_plugin(old_cfg, plugin).len();
        if ignored > ignored_before {
            let title = format!(
                "Config reloaded; {ignored} setting(s) don't work on macOS and are ignored"
            );
            let detail = crate::logging::log_file().map(|p| format!("Details in {}", p.display()));
            self.show_banner(wm, displays, BannerKind::Info, &title, detail.as_deref(), 5);
        } else if self.config_error_shown {
            self.show_banner(wm, displays, BannerKind::Info, "Config reloaded", None, 2);
        }
        self.config_error_shown = false;
    }

    pub fn show_workspace_hud(&mut self, display: &Display, info: &WorkspaceHudInfo) {
        if !self.overview.is_open() {
            self.workspace_hud.show(display, info);
        }
    }

    /// Advances banner and workspace HUD timeouts and drains background thumbnail captures.
    /// Returns `true` if newly arrived switcher thumbnails require a switcher redraw.
    pub fn tick(&mut self, overview_open: bool) -> bool {
        self.banner.tick();
        self.workspace_hud.tick();
        if overview_open && self.overview.is_open() {
            self.overview.poll_thumbnails();
        }
        if self.switcher_drawn.is_some() && self.switcher.poll_thumbnails() {
            self.switcher_drawn = None;
            return true;
        }
        false
    }

    /// `output "…" { backdrop-color }` per display name, for the Overview.
    pub fn set_output_backdrops(
        &mut self,
        colors: HashMap<String, niri_config::appearance::Color>,
    ) {
        self.overview.set_output_backdrops(colors);
    }

    pub fn hit_test_overview(&self, pt: CGPoint) -> Option<u64> {
        self.overview.hit_test(pt)
    }

    pub fn set_overview_hover(&mut self, pt: CGPoint) -> bool {
        self.overview.set_hover(pt)
    }

    pub fn hit_test_switcher(&self, pt: CGPoint) -> Option<u64> {
        self.switcher.hit_test(pt)
    }
}

/// Orders window IDs for Overview thumbnail capture: the active visible card first, then other
/// visible Overview cards, then any remaining off-view layout windows (so scrolling inside
/// Overview already has them queued).
fn overview_capture_order(placements: &[WindowPlacement<u64>], all_ids: &[u64]) -> Vec<u64> {
    let mut seen = HashSet::with_capacity(all_ids.len());
    let mut ordered = Vec::with_capacity(all_ids.len());

    for p in placements.iter().filter(|p| p.visible && p.is_active) {
        if seen.insert(p.id) {
            ordered.push(p.id);
        }
    }
    for p in placements.iter().filter(|p| p.visible && !p.is_active) {
        if seen.insert(p.id) {
            ordered.push(p.id);
        }
    }
    for &id in all_ids {
        if seen.insert(id) {
            ordered.push(id);
        }
    }
    ordered
}

/// A switcher card's title; a window out of the layout says why (MAKI-57).
fn card_title(title: &str, away: Option<AwayReason>) -> String {
    match away {
        None => title.to_owned(),
        Some(reason) if title.is_empty() => format!("({})", reason.label()),
        Some(reason) => format!("{title} ({})", reason.label()),
    }
}

/// The line above the switcher naming its scope and the keys that change it.
fn switcher_label(switcher: &Switcher) -> String {
    let scope = match switcher.scope() {
        MruScope::All => "All windows",
        MruScope::Workspace => "This workspace",
        MruScope::Output => "This display",
    };
    let head = match switcher.app_id_filter() {
        Some(app) => format!("{scope} · {app}"),
        None => scope.to_string(),
    };
    format!("{head}   ·   A all · W workspace · O display · Esc cancel")
}

/// Extracts the default corner radius from global `window-rule { geometry-corner-radius ... }`
/// rules (ones with no `match` clauses) so overlays match the user's configured style.
fn resolve_corner_radius(config: &Config) -> f64 {
    let mut radius = 10.0_f64;
    for rule in &config.window_rules {
        if rule.matches.is_empty() && rule.excludes.is_empty() {
            if let Some(cr) = rule.geometry_corner_radius {
                radius = cr.top_left as f64;
            }
        }
    }
    radius
}

#[cfg(test)]
mod tests {
    use makiwm_layout::geometry::Rectangle;
    use makiwm_layout::WorkspaceId;

    use super::*;

    fn placement(id: u64, visible: bool, is_active: bool) -> WindowPlacement<u64> {
        WindowPlacement {
            id,
            output_name: "A".into(),
            workspace_id: WorkspaceId::specific(1),
            rect: Rectangle::new((0.0, 0.0).into(), (400.0, 300.0).into()),
            scale: 0.5,
            visible,
            is_active,
            is_floating: false,
            is_fullscreen: false,
        }
    }

    #[test]
    fn away_cards_say_why() {
        assert_eq!(card_title("Docs", None), "Docs");
        assert_eq!(
            card_title("Docs", Some(AwayReason::Minimized)),
            "Docs (minimized)"
        );
        assert_eq!(
            card_title("", Some(AwayReason::Fullscreen)),
            "(full screen)"
        );
    }

    #[test]
    fn overview_capture_order_prioritizes_active_then_visible_then_remaining() {
        let placements = vec![
            placement(10, true, false),
            placement(20, false, false),
            placement(30, true, true),
            placement(40, true, false),
        ];
        let all_ids = vec![10, 20, 30, 40, 50];
        assert_eq!(
            overview_capture_order(&placements, &all_ids),
            vec![30, 10, 40, 20, 50]
        );
    }
}
