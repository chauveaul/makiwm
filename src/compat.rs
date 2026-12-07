//! Which niri actions makiwm can't run on macOS, and the config warnings built from that.
//!
//! niri configs move over unchanged, so a bind can name an action that does nothing here. The
//! daemon's dispatch ignores those; this module says which they are and why, so `makiwm validate`
//! and config (re)loads can tell the user instead of the bind silently doing nothing.

use niri_config::binds::{Action, Bind, BoundAction, Key, Modifiers, Trigger};
use niri_config::recent_windows::RecentWindows;
use niri_config::Config;

/// Why makiwm doesn't run an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// The action has no macOS equivalent makiwm can provide. The text suggests an alternative.
    Unavailable(&'static str),
    /// macOS could support it; makiwm doesn't implement it yet.
    NotYet,
}

impl Unsupported {
    pub fn describe(self) -> String {
        match self {
            Unsupported::Unavailable(why) => format!("not available on macOS: {why}"),
            Unsupported::NotYet => "not implemented in makiwm yet".to_string(),
        }
    }
}

/// `None` when makiwm runs `action`; otherwise why it doesn't.
///
/// Keep this in step with `DaemonState::dispatch_action`: every action listed here falls through
/// to its catch-all arm, and every action that falls through to it should be listed here.
pub fn action_support(action: &Action) -> Option<Unsupported> {
    use Unsupported::*;
    let reason = match action {
        Action::Screenshot(..)
        | Action::ScreenshotScreen(..)
        | Action::ScreenshotWindow(..)
        | Action::ScreenshotWindowById { .. }
        | Action::ScreenshotTogglePointer
        | Action::ConfirmScreenshot { .. }
        | Action::CancelScreenshot => Unavailable(
            "use macOS's Cmd+Shift+3/4/5, or bind `spawn \"screencapture\" \"-i\" \"-c\"`",
        ),
        Action::ChangeVt(_) => Unavailable("virtual terminals are Linux-only"),
        Action::Suspend | Action::PowerKeySuspend => {
            Unavailable("bind `spawn \"pmset\" \"sleepnow\"` instead")
        }
        Action::PowerOffMonitors | Action::PowerOnMonitors => {
            Unavailable("bind `spawn \"pmset\" \"displaysleepnow\"` to turn displays off")
        }
        Action::SetDynamicCastWindow
        | Action::SetDynamicCastWindowById(_)
        | Action::SetDynamicCastMonitor(_)
        | Action::ClearDynamicCastTarget
        | Action::StopCast(_) => Unavailable("screencasting is part of niri's Wayland compositor"),
        Action::ToggleKeyboardShortcutsInhibit => {
            Unavailable("shortcut inhibiting is a Wayland protocol")
        }
        Action::ToggleTouchpad => Unavailable("macOS doesn't let apps turn the trackpad off"),
        Action::DoScreenTransition(_)
        | Action::DebugToggleDamage
        | Action::DebugToggleOpaqueRegions
        | Action::ToggleDebugTint
        | Action::ForceSendFrameCallbacks
        | Action::GlobalShortcutActivateAction(_)
        | Action::GlobalShortcutDeactivateAction(_)
        | Action::TestAction => Unavailable("makiwm doesn't composite the screen itself"),

        Action::ShowHotkeyOverlay
        | Action::SwitchLayout(_)
        | Action::SetWindowUrgent(_)
        | Action::UnsetWindowUrgent(_)
        | Action::ToggleWindowUrgent(_)
        | Action::ToggleWindowRuleOpacity
        | Action::ToggleWindowRuleOpacityById(_)
        | Action::MruAdvance { .. }
        | Action::MruConfirm
        | Action::MruCancel
        | Action::MruCloseCurrentWindow
        | Action::MruFirst
        | Action::MruLast
        | Action::MruSetScope(_)
        | Action::MruCycleScope => NotYet,

        _ => return None,
    };
    Some(reason)
}

/// One warning line per bind or config section makiwm will ignore, in config order.
pub fn config_warnings(config: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    for bind in &config.binds.0 {
        bind_warnings(bind, "binds", &mut warnings);
    }
    // niri fills in its own Alt+Tab-style recent-windows binds when the config doesn't set any,
    // so only a section the user wrote is worth mentioning.
    if config.recent_windows != RecentWindows::default() {
        warnings.push(format!(
            "recent-windows: {}",
            Unsupported::NotYet.describe()
        ));
    }

    let switches = &config.switch_events;
    let switch_names = [
        ("lid-open", switches.lid_open.is_some()),
        ("lid-close", switches.lid_close.is_some()),
        ("tablet-mode-on", switches.tablet_mode_on.is_some()),
        ("tablet-mode-off", switches.tablet_mode_off.is_some()),
    ];
    for (name, set) in switch_names {
        if set {
            warnings.push(format!(
                "switch-events {name}: {}",
                Unsupported::NotYet.describe()
            ));
        }
    }
    warnings
}

fn bind_warnings(bind: &Bind, section: &str, out: &mut Vec<String>) {
    let key = format_key(&bind.key);
    if matches!(
        bind.key.trigger,
        Trigger::TabletStylusButton1 | Trigger::TabletStylusButton2 | Trigger::TabletStylusButton3
    ) {
        out.push(format!(
            "{section} {key}: tablet stylus buttons are not available on macOS"
        ));
        return;
    }

    let actions: &[&Action] = match &bind.action {
        BoundAction::Press(a) | BoundAction::Release(a) => &[a],
        BoundAction::Both { press, release } => &[press, release],
    };
    for action in actions {
        if let Some(reason) = action_support(action) {
            out.push(format!(
                "{section} {key} {{ {}; }}: {}",
                action_name(action),
                reason.describe()
            ));
        }
    }
}

/// An action's name as written in KDL: `MoveColumnToMonitorNext` → `move-column-to-monitor-next`.
pub fn action_name(action: &Action) -> String {
    let debug = format!("{action:?}");
    let variant = debug
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    camel_to_kebab(variant)
}

fn camel_to_kebab(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for (i, c) in s.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// A bind's key as written in KDL, e.g. `Mod+Shift+S` or `Mod+WheelScrollDown`.
fn format_key(key: &Key) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (flag, name) in [
        (Modifiers::COMPOSITOR, "Mod"),
        (Modifiers::SUPER, "Super"),
        (Modifiers::CTRL, "Ctrl"),
        (Modifiers::ALT, "Alt"),
        (Modifiers::SHIFT, "Shift"),
        (Modifiers::ISO_LEVEL3_SHIFT, "ISO_Level3_Shift"),
        (Modifiers::ISO_LEVEL5_SHIFT, "ISO_Level5_Shift"),
    ] {
        if key.modifiers.contains(flag) {
            parts.push(name.to_string());
        }
    }
    let trigger = match key.trigger {
        // xkb names are lowercase for letters and punctuation (`p`, `slash`); configs write
        // them capitalized, so match that.
        Trigger::Keysym(sym) => sym
            .name()
            .map(|n| capitalize(n.trim_start_matches("XK_")))
            .unwrap_or_else(|| format!("{:#x}", sym.raw())),
        Trigger::CompositorMod => "Mod".to_string(),
        Trigger::Modifier(m) => format!("{m:?}"),
        other => format!("{other:?}"),
    };
    parts.push(trigger);
    parts.join("+")
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(kdl: &str) -> Config {
        Config::parse_mem(kdl).expect("test config parses")
    }

    #[test]
    fn action_names_are_kebab_case() {
        assert_eq!(
            action_name(&Action::MoveColumnToMonitorNext),
            "move-column-to-monitor-next"
        );
        assert_eq!(action_name(&Action::Screenshot(true, None)), "screenshot");
        assert_eq!(action_name(&Action::ChangeVt(2)), "change-vt");
    }

    #[test]
    fn supported_actions_have_no_reason() {
        assert_eq!(action_support(&Action::FocusColumnLeft), None);
        assert_eq!(action_support(&Action::MoveWorkspaceToMonitorNext), None);
        assert_eq!(action_support(&Action::MoveColumnToMonitorPrevious), None);
    }

    #[test]
    fn warns_about_unsupported_binds_only() {
        let cfg = parse(
            r#"
            binds {
                Mod+H { focus-column-left; }
                Print { screenshot; }
                Mod+Shift+Slash { show-hotkey-overlay; }
                Ctrl+Alt+F2 { change-vt 2; }
            }
            "#,
        );
        let warnings = config_warnings(&cfg);
        assert_eq!(warnings.len(), 3, "{warnings:#?}");
        assert!(warnings[0].starts_with("binds Print { screenshot; }: not available on macOS"));
        assert_eq!(
            warnings[1],
            "binds Mod+Shift+Slash { show-hotkey-overlay; }: not implemented in makiwm yet"
        );
        assert!(warnings[2].starts_with("binds Ctrl+Alt+F2 { change-vt; }"));
    }

    #[test]
    fn warns_about_user_recent_windows_and_switch_events() {
        let cfg = parse(
            r#"
            recent-windows {
                binds {
                    Alt+Tab { next-window; }
                }
            }
            switch-events {
                lid-close { spawn "true"; }
            }
            "#,
        );
        assert_eq!(
            config_warnings(&cfg),
            vec![
                "recent-windows: not implemented in makiwm yet".to_string(),
                "switch-events lid-close: not implemented in makiwm yet".to_string(),
            ]
        );
    }

    #[test]
    fn default_config_has_no_warnings() {
        let cfg = Config::load_default();
        assert_eq!(config_warnings(&cfg), Vec::<String>::new());
    }
}
