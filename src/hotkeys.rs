//! Content of the "Important Hotkeys" overlay (`show-hotkey-overlay`).
//!
//! A port of the selection logic in niri's `ui/hotkey_overlay.rs`: which actions to list, which
//! bind to show for each, and how to name keys, with macOS modifier names. Drawing it is
//! `platform::hotkey_overlay`'s job.

use niri_config::binds::{Action, Bind, Key, Modifiers, Trigger};
use niri_config::input::ModKey;
use niri_config::Config;

pub const TITLE: &str = "Important Hotkeys";

/// One overlay row: the key (`None` when the action isn't bound) and what it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeyRow {
    pub key: Option<String>,
    pub description: String,
}

/// The overlay's rows for `config`, in niri's order.
pub fn rows(config: &Config) -> Vec<HotkeyRow> {
    let mod_key = config.input.mod_key.unwrap_or(ModKey::Alt);
    let binds = &config.binds.0;
    collect_actions(config)
        .into_iter()
        .filter_map(|action| format_bind(binds, &action))
        .map(|(key, description)| HotkeyRow {
            key: key.map(|k| key_name(mod_key, &k)),
            description,
        })
        .collect()
}

fn bind_actions(bind: &Bind) -> impl Iterator<Item = &Action> {
    bind.press_action().into_iter().chain(bind.release_action())
}

fn bind_triggers(bind: &Bind, action: &Action) -> bool {
    bind.press_action() == Some(action) || bind.release_action() == Some(action)
}

/// The first of `candidates` that some bind triggers.
fn find_bound(binds: &[Bind], candidates: &[Action]) -> Option<Action> {
    candidates
        .iter()
        .find(|action| binds.iter().any(|bind| bind_triggers(bind, action)))
        .cloned()
}

fn collect_actions(config: &Config) -> Vec<Action> {
    let binds = &config.binds.0;
    let mut actions = vec![Action::ShowHotkeyOverlay];

    actions.push(
        find_bound(binds, &[Action::Quit(false), Action::Quit(true)])
            .unwrap_or(Action::Quit(false)),
    );

    let move_left = find_bound(
        binds,
        &[Action::MoveColumnLeft(true), Action::MoveColumnLeft(false)],
    )
    .unwrap_or(Action::MoveColumnLeft(true));
    let move_right = find_bound(
        binds,
        &[
            Action::MoveColumnRight(true),
            Action::MoveColumnRight(false),
        ],
    )
    .unwrap_or(Action::MoveColumnRight(true));

    actions.extend([
        Action::CloseWindow,
        Action::FocusColumnLeft,
        Action::FocusColumnRight,
        move_left,
        move_right,
        Action::FocusWorkspaceDown,
        Action::FocusWorkspaceUp,
    ]);

    // Prefer moving the column, fall back to moving the window.
    actions.push(
        find_bound(
            binds,
            &[
                Action::MoveColumnToWorkspaceDown(true),
                Action::MoveColumnToWorkspaceDown(false),
                Action::MoveWindowToWorkspaceDown(true),
                Action::MoveWindowToWorkspaceDown(false),
            ],
        )
        .unwrap_or(Action::MoveColumnToWorkspaceDown(true)),
    );
    actions.push(
        find_bound(
            binds,
            &[
                Action::MoveColumnToWorkspaceUp(true),
                Action::MoveColumnToWorkspaceUp(false),
                Action::MoveWindowToWorkspaceUp(true),
                Action::MoveWindowToWorkspaceUp(false),
            ],
        )
        .unwrap_or(Action::MoveColumnToWorkspaceUp(true)),
    );

    actions.extend([
        Action::SwitchPresetColumnWidth,
        Action::MaximizeColumn,
        Action::ConsumeOrExpelWindowLeft,
        Action::ConsumeOrExpelWindowRight,
        Action::ToggleWindowFloating,
        Action::SwitchFocusBetweenFloatingAndTiling,
        Action::ToggleOverview,
    ]);

    // Binds the user titled themselves.
    for bind in binds {
        if matches!(bind.hotkey_overlay_title, Some(Some(_))) {
            if let Some(action) = bind_actions(bind).next() {
                if !actions.contains(action) {
                    actions.push(action.clone());
                }
            }
        }
    }

    // Spawn binds on Mod or Super keyboard keys; this skips media keys and scroll binds.
    for bind in binds {
        if !bind.key.trigger.is_keyboard()
            || !bind
                .key
                .modifiers
                .intersects(Modifiers::COMPOSITOR | Modifiers::SUPER)
        {
            continue;
        }
        if let Some(action) =
            bind_actions(bind).find(|a| matches!(a, Action::Spawn(_) | Action::SpawnSh(_)))
        {
            if !actions.contains(action) {
                actions.push(action.clone());
            }
        }
    }

    if config.hotkey_overlay.hide_not_bound {
        actions.retain(|action| binds.iter().any(|bind| bind_triggers(bind, action)));
    }
    actions
}

/// The key to show for `action` and its description, or `None` when every bind for it sets
/// `hotkey-overlay-title=null`.
fn format_bind(binds: &[Bind], action: &Action) -> Option<(Option<Key>, String)> {
    let mut plain = None;
    let mut titled = None;
    let mut hidden = false;
    for bind in binds.iter().filter(|b| bind_triggers(b, action)) {
        match &bind.hotkey_overlay_title {
            Some(Some(_)) => {
                titled.get_or_insert(bind);
            }
            Some(None) => hidden = true,
            None => {
                plain.get_or_insert(bind);
            }
        }
    }
    if titled.is_none() && hidden {
        return None;
    }

    let chosen = titled.or(plain);
    let description = match chosen.map(|b| &b.hotkey_overlay_title) {
        Some(Some(Some(title))) => title.clone(),
        _ => action_description(action),
    };
    Some((chosen.map(|b| b.key), description))
}

fn action_description(action: &Action) -> String {
    let text = match action {
        Action::Quit(_) => "Exit makiwm",
        Action::ShowHotkeyOverlay => "Show Important Hotkeys",
        Action::CloseWindow => "Close Focused Window",
        Action::FocusColumnLeft => "Focus Column to the Left",
        Action::FocusColumnRight => "Focus Column to the Right",
        Action::MoveColumnLeft(_) => "Move Column Left",
        Action::MoveColumnRight(_) => "Move Column Right",
        Action::FocusWorkspaceDown => "Switch Workspace Down",
        Action::FocusWorkspaceUp => "Switch Workspace Up",
        Action::MoveColumnToWorkspaceDown(_) => "Move Column to Workspace Down",
        Action::MoveColumnToWorkspaceUp(_) => "Move Column to Workspace Up",
        Action::MoveWindowToWorkspaceDown(_) => "Move Window to Workspace Down",
        Action::MoveWindowToWorkspaceUp(_) => "Move Window to Workspace Up",
        Action::SwitchPresetColumnWidth => "Switch Preset Column Widths",
        Action::MaximizeColumn => "Maximize Column",
        Action::ConsumeOrExpelWindowLeft => "Consume or Expel Window Left",
        Action::ConsumeOrExpelWindowRight => "Consume or Expel Window Right",
        Action::ToggleWindowFloating => "Move Window Between Floating and Tiling",
        Action::SwitchFocusBetweenFloatingAndTiling => "Switch Focus Between Floating and Tiling",
        Action::ToggleOverview => "Open the Overview",
        Action::Spawn(args) => {
            return format!("Spawn {}", args.first().map(String::as_str).unwrap_or(""));
        }
        Action::SpawnSh(command) => {
            // Crude, like niri's: the first word is usually the program.
            return format!(
                "Spawn {}",
                command.split_ascii_whitespace().next().unwrap_or("")
            );
        }
        other => return crate::compat::action_name(other),
    };
    text.to_string()
}

/// A key as the overlay shows it, e.g. `Option + Shift + /`. `Mod` is shown as the key it is
/// configured to.
pub fn key_name(mod_key: ModKey, key: &Key) -> String {
    // Don't repeat a modifier the trigger itself implies (`Mod+Shift_L`).
    let mut implied = key.trigger.implied_modifier();
    let mod_modifiers = Modifiers::COMPOSITOR | mod_key.to_modifiers();
    if implied.intersects(mod_modifiers) {
        implied |= mod_modifiers;
    }
    let modifiers = key.modifiers & !implied;
    let has_comp_mod = modifiers.contains(Modifiers::COMPOSITOR);

    let mut name = String::new();
    if has_comp_mod {
        name.push_str(modifier_name(mod_key));
        name.push_str(" + ");
    }
    for m in [
        ModKey::Super,
        ModKey::Ctrl,
        ModKey::Shift,
        ModKey::Alt,
        ModKey::IsoLevel3Shift,
        ModKey::IsoLevel5Shift,
    ] {
        if modifiers.contains(m.to_modifiers()) && !(has_comp_mod && mod_key == m) {
            name.push_str(modifier_name(m));
            name.push_str(" + ");
        }
    }

    let trigger = match key.trigger {
        Trigger::Keysym(sym) => prettify_keysym(
            sym.name()
                .map(|n| n.trim_start_matches("XK_"))
                .unwrap_or("?"),
        ),
        Trigger::CompositorMod => modifier_name(mod_key).to_string(),
        Trigger::Modifier(m) => modifier_name(m).to_string(),
        Trigger::MouseLeft => "Mouse Left".into(),
        Trigger::MouseRight => "Mouse Right".into(),
        Trigger::MouseMiddle => "Mouse Middle".into(),
        Trigger::MouseBack => "Mouse Back".into(),
        Trigger::MouseForward => "Mouse Forward".into(),
        Trigger::WheelScrollDown => "Wheel Scroll Down".into(),
        Trigger::WheelScrollUp => "Wheel Scroll Up".into(),
        Trigger::WheelScrollLeft => "Wheel Scroll Left".into(),
        Trigger::WheelScrollRight => "Wheel Scroll Right".into(),
        Trigger::TouchpadScrollDown => "Trackpad Scroll Down".into(),
        Trigger::TouchpadScrollUp => "Trackpad Scroll Up".into(),
        Trigger::TouchpadScrollLeft => "Trackpad Scroll Left".into(),
        Trigger::TouchpadScrollRight => "Trackpad Scroll Right".into(),
        Trigger::TabletStylusButton1 => "Stylus Button 1".into(),
        Trigger::TabletStylusButton2 => "Stylus Button 2".into(),
        Trigger::TabletStylusButton3 => "Stylus Button 3".into(),
    };
    name.push_str(&trigger);
    name
}

/// macOS names for niri's modifiers.
fn modifier_name(modifier: ModKey) -> &'static str {
    match modifier {
        ModKey::Super => "Cmd",
        ModKey::Alt => "Option",
        ModKey::Shift => "Shift",
        ModKey::Ctrl => "Ctrl",
        ModKey::IsoLevel3Shift => "Mod5",
        ModKey::IsoLevel5Shift => "Mod3",
    }
}

fn prettify_keysym(name: &str) -> String {
    let name = match name {
        "slash" => "/",
        "comma" => ",",
        "period" => ".",
        "minus" => "-",
        "equal" => "=",
        "grave" => "`",
        "bracketleft" => "[",
        "bracketright" => "]",
        "Next" => "Page Down",
        "Prior" => "Page Up",
        "Print" => "PrtSc",
        "Return" => "Return",
        "space" => "Space",
        other => other,
    };
    if name.len() == 1 && name.is_ascii() {
        name.to_ascii_uppercase()
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows_for(kdl: &str) -> Vec<HotkeyRow> {
        rows(&Config::parse_mem(kdl).expect("test config parses"))
    }

    fn row<'a>(rows: &'a [HotkeyRow], description: &str) -> &'a HotkeyRow {
        rows.iter()
            .find(|r| r.description == description)
            .unwrap_or_else(|| panic!("no row {description:?} in {rows:#?}"))
    }

    #[test]
    fn names_keys_with_macos_modifiers() {
        let rows = rows_for(
            r#"
            input { mod-key "Alt"; }
            binds {
                Mod+Shift+Slash { show-hotkey-overlay; }
                Mod+Shift+E { quit; }
                Super+Ctrl+H { focus-column-left; }
            }
            "#,
        );
        assert_eq!(
            row(&rows, "Show Important Hotkeys").key.as_deref(),
            Some("Option + Shift + /")
        );
        assert_eq!(
            row(&rows, "Exit makiwm").key.as_deref(),
            Some("Option + Shift + E")
        );
        assert_eq!(
            row(&rows, "Focus Column to the Left").key.as_deref(),
            Some("Cmd + Ctrl + H")
        );
    }

    #[test]
    fn unbound_actions_show_not_bound_unless_hidden() {
        let shown = rows_for("binds {\n Mod+H { focus-column-left; }\n}");
        assert_eq!(row(&shown, "Open the Overview").key, None);

        let hidden = rows_for(
            r#"
            hotkey-overlay { hide-not-bound; }
            binds {
                Mod+H { focus-column-left; }
            }
            "#,
        );
        assert_eq!(
            hidden
                .iter()
                .map(|r| r.description.as_str())
                .collect::<Vec<_>>(),
            ["Focus Column to the Left"]
        );
    }

    #[test]
    fn custom_titles_and_null_titles() {
        let rows = rows_for(
            r#"
            binds {
                Mod+T hotkey-overlay-title="Open a Terminal" { spawn "kitty"; }
                Mod+O hotkey-overlay-title=null { toggle-overview; }
                Mod+B { spawn "firefox"; }
                XF86AudioMute { spawn "mute"; }
            }
            "#,
        );
        assert_eq!(
            row(&rows, "Open a Terminal").key.as_deref(),
            Some("Option + T")
        );
        assert!(rows.iter().all(|r| r.description != "Open the Overview"));
        assert_eq!(
            row(&rows, "Spawn firefox").key.as_deref(),
            Some("Option + B")
        );
        assert!(
            rows.iter().all(|r| r.description != "Spawn mute"),
            "binds without Mod or Super are left out"
        );
    }

    #[test]
    fn prefers_move_column_over_move_window() {
        let rows = rows_for(
            r#"
            binds {
                Mod+Ctrl+J { move-window-to-workspace-down; }
            }
            "#,
        );
        assert_eq!(
            row(&rows, "Move Window to Workspace Down").key.as_deref(),
            Some("Option + Ctrl + J")
        );
    }

    #[test]
    fn default_config_lists_its_binds() {
        let rows = rows(&Config::load_default());
        assert_eq!(rows[0].description, "Show Important Hotkeys");
        assert!(row(&rows, "Focus Column to the Left").key.is_some());
    }
}
