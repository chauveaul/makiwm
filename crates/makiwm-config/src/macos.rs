//! makiwm: macOS-specific `macos { }` config section (not present in upstream niri).
//!
//! ```kdl
//! macos {
//!     hide-corner "bottom-right"    // or "bottom-left"
//!     off-screen-peek 1             // px of a parked window left on screen
//!     animation-fps 120
//!     restore-layout true           // put windows back where they were after a restart
//!     restart-on-crash true         // relaunch makiwm.app after a crash
//!     workspace-switch "auto"       // or "animated" / "instant"
//!     banner-position "top-center"  // or "top-right" / "bottom-center"
//!     switcher-keep-scope false     // reopen Option+Tab with the scope it closed with
//! }
//! ```

use crate::utils::{Flag, MergeWith};

/// How keyboard workspace switches look.
#[derive(knuffel::DecodeScalar, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceSwitchMode {
    /// Instant while every window move goes through Accessibility, animated once makiwm can
    /// move windows directly.
    #[default]
    Auto,
    /// niri's vertical slide. Every window is moved through Accessibility each frame, which
    /// slower apps can't keep up with.
    Animated,
    /// Windows jump straight to their new place.
    Instant,
}

impl WorkspaceSwitchMode {
    /// Whether switches should be animated. Even with direct Dock moves, macOS AppKit/Electron
    /// snaps windows moving above the menu bar back down to `y = vis_top`, so `Auto` defaults to
    /// instant (`false`) for reliable, flicker-free workspace switches.
    pub fn animated(self, direct_moves: bool) -> bool {
        match self {
            Self::Auto => direct_moves,
            Self::Animated => true,
            Self::Instant => false,
        }
    }
}

/// Where config and crash banners appear.
#[derive(knuffel::DecodeScalar, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BannerPosition {
    /// Under the menu bar, centered (where notch utilities also sit).
    #[default]
    TopCenter,
    /// Under the menu bar, at the right edge.
    TopRight,
    /// Above the Dock, centered.
    BottomCenter,
}

/// Where windows on inactive workspaces are parked.
#[derive(knuffel::DecodeScalar, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum HideCorner {
    /// Tuck under the bottom edge at each window's own horizontal column position so workspace
    /// switches and tab changes move purely vertically.
    #[default]
    Below,
    BottomRight,
    BottomLeft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Macos {
    /// Removed: makiwm no longer uses yabai's Dock scripting addition. Still parsed so older
    /// configs load; setting it only produces a warning.
    pub scripting_addition: bool,
    /// Use makiwm's own Dock plug-in for window moves when it's loaded. `false` never contacts
    /// it (kill switch); makiwm then always uses Accessibility.
    pub dock_plugin: bool,
    pub hide_corner: HideCorner,
    /// Pixels of a parked window that remain visible on screen.
    pub off_screen_peek: u32,
    pub animation_fps: u32,
    /// Save the layout and restore it when makiwm restarts.
    pub restore_layout: bool,
    /// Relaunch the app after a crash (app installs only).
    pub restart_on_crash: bool,
    pub workspace_switch: WorkspaceSwitchMode,
    /// Show the native macOS menu bar workspace indicator and dropdown menu.
    pub menubar: bool,
    pub banner_position: BannerPosition,
    /// Reopen the recent-windows switcher with the scope it last closed with (niri's
    /// behaviour). Off by default: one press of W or O then made every later Option+Tab show
    /// only part of the windows, which read as windows going missing (MAKI-62).
    pub switcher_keep_scope: bool,
}

impl Default for Macos {
    fn default() -> Self {
        Self {
            scripting_addition: false,
            dock_plugin: true,
            hide_corner: HideCorner::Below,
            off_screen_peek: 1,
            animation_fps: 120,
            restore_layout: true,
            restart_on_crash: true,
            workspace_switch: WorkspaceSwitchMode::Auto,
            menubar: true,
            banner_position: BannerPosition::TopCenter,
            switcher_keep_scope: false,
        }
    }
}

#[derive(knuffel::Decode, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MacosPart {
    #[knuffel(child)]
    pub scripting_addition: Option<Flag>,
    #[knuffel(child, unwrap(argument))]
    pub dock_plugin: Option<bool>,
    #[knuffel(child, unwrap(argument))]
    pub hide_corner: Option<HideCorner>,
    #[knuffel(child, unwrap(argument))]
    pub off_screen_peek: Option<u32>,
    #[knuffel(child, unwrap(argument))]
    pub animation_fps: Option<u32>,
    #[knuffel(child, unwrap(argument))]
    pub restore_layout: Option<bool>,
    #[knuffel(child, unwrap(argument))]
    pub restart_on_crash: Option<bool>,
    #[knuffel(child, unwrap(argument))]
    pub workspace_switch: Option<WorkspaceSwitchMode>,
    #[knuffel(child, unwrap(argument))]
    pub menubar: Option<bool>,
    #[knuffel(child, unwrap(argument))]
    pub banner_position: Option<BannerPosition>,
    #[knuffel(child, unwrap(argument))]
    pub switcher_keep_scope: Option<bool>,
}

impl MergeWith<MacosPart> for Macos {
    fn merge_with(&mut self, part: &MacosPart) {
        merge!((self, part), scripting_addition);
        merge_clone!(
            (self, part),
            dock_plugin,
            hide_corner,
            off_screen_peek,
            animation_fps,
            restore_layout,
            restart_on_crash,
            workspace_switch,
            menubar,
            banner_position,
            switcher_keep_scope
        );
        // An fps of 0 makes no sense; clamp to at least 1.
        self.animation_fps = self.animation_fps.max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn defaults() {
        let config = Config::parse_mem("").unwrap();
        assert_eq!(config.macos, Macos::default());
        assert!(!config.macos.scripting_addition);
        assert!(config.macos.dock_plugin);
        assert_eq!(config.macos.hide_corner, HideCorner::Below);
        assert_eq!(config.macos.off_screen_peek, 1);
        assert_eq!(config.macos.animation_fps, 120);
        assert!(config.macos.restore_layout);
        assert!(config.macos.restart_on_crash);
        assert_eq!(config.macos.workspace_switch, WorkspaceSwitchMode::Auto);
        assert!(config.macos.menubar);
        assert!(!config.macos.switcher_keep_scope);
    }

    #[test]
    fn workspace_switch_mode() {
        assert!(!WorkspaceSwitchMode::Auto.animated(false));
        assert!(WorkspaceSwitchMode::Auto.animated(true));
        assert!(WorkspaceSwitchMode::Animated.animated(false));
        assert!(!WorkspaceSwitchMode::Instant.animated(true));
    }

    #[test]
    fn parse_all() {
        let config = Config::parse_mem(
            r#"
            macos {
                scripting-addition
                dock-plugin false
                hide-corner "bottom-left"
                off-screen-peek 3
                animation-fps 60
                restore-layout false
                restart-on-crash false
                workspace-switch "instant"
                menubar false
                banner-position "bottom-center"
                switcher-keep-scope true
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            config.macos,
            Macos {
                scripting_addition: true,
                dock_plugin: false,
                hide_corner: HideCorner::BottomLeft,
                off_screen_peek: 3,
                animation_fps: 60,
                restore_layout: false,
                restart_on_crash: false,
                workspace_switch: WorkspaceSwitchMode::Instant,
                menubar: false,
                banner_position: BannerPosition::BottomCenter,
                switcher_keep_scope: true,
            }
        );
    }

    #[test]
    fn merge_multiple_sections() {
        // Within a single file, duplicate `macos` sections are rejected like other single-part sections.
        assert!(Config::parse_mem(
            r#"
            macos { scripting-addition; }
            macos { animation-fps 60; }
            "#,
        )
        .is_err());

        // Across included files, `macos` sections merge field-by-field.
        let dir =
            std::env::temp_dir().join(format!("makiwm-config-macos-merge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let main_path = dir.join("config.kdl");
        let inc_path = dir.join("override.kdl");
        std::fs::write(
            &inc_path,
            r#"macos { scripting-addition false; hide-corner "bottom-left"; }"#,
        )
        .unwrap();
        let res = Config::parse(
            &main_path,
            r#"
            macos { scripting-addition; animation-fps 60; }
            include "override.kdl"
            "#,
        );
        let _ = std::fs::remove_dir_all(&dir);

        let config = res.config.unwrap();
        assert!(!config.macos.scripting_addition);
        assert_eq!(config.macos.hide_corner, HideCorner::BottomLeft);
        assert_eq!(config.macos.animation_fps, 60);
        assert_eq!(config.macos.off_screen_peek, 1);
    }

    #[test]
    fn clamps_zero_animation_fps() {
        let config = Config::parse_mem("macos { animation-fps 0; }").unwrap();
        assert_eq!(config.macos.animation_fps, 1);
    }

    #[test]
    fn invalid_corner() {
        assert!(Config::parse_mem(r#"macos { hide-corner "top-left"; }"#).is_err());
    }
}
