//! Layout-aware macOS keycode -> X11 keysym translation and niri bind matching.
//!
//! niri keybinds are specified using XKB keysym names (`Mod+H`, `Mod+Shift+Left`, `Mod+Comma`,
//! `Mod+1`, `Mod+WheelScrollDown`, ...). On macOS, `CGEventTap` delivers hardware virtual keycodes
//! (`CGKeyCode`) plus `CGEventFlags`. We translate virtual keycodes through Carbon's
//! `TISCopyCurrentKeyboardLayoutInputSource` + `UCKeyTranslate` so non-US keyboard layouts
//! (AZERTY, QWERTZ, Dvorak, Colemak, etc.) match the actual configured keysym.

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Instant;

use core_foundation_sys::base::CFRelease;
use core_foundation_sys::data::CFDataRef;
use niri_config::binds::{Bind, Binds, Key, Modifiers, Trigger};
use niri_config::compat::Keysym;
use niri_config::input::ModKey;

use super::ffi::*;

/// Result of matching an incoming input event against configured binds.
#[derive(Debug, Clone)]
pub struct MatchedBind {
    pub action: niri_config::Action,
    pub pass_through: bool,
    #[allow(dead_code)]
    pub allow_inhibiting: bool,
}

/// Compiled bind lookup table for the active `Config`.
#[derive(Debug)]
pub struct BindMatcher {
    /// Configured `Mod` key (typically `Alt`/Option on macOS, or `Super`/Command).
    #[allow(dead_code)]
    compositor_mod: ModKey,
    /// All normalized binds (with `Modifiers::COMPOSITOR` resolved to `compositor_mod`).
    binds: Vec<CompiledBind>,
    /// Last trigger timestamps per bind index for `cooldown-ms`.
    last_triggered: HashMap<usize, Instant>,
}

#[derive(Debug, Clone)]
struct CompiledBind {
    key: Key,
    bind: Bind,
}

impl BindMatcher {
    pub fn from_config(binds: &Binds, compositor_mod: ModKey) -> Self {
        let compiled = binds
            .0
            .iter()
            .cloned()
            .map(|bind| {
                let mut key = bind.key;
                key.modifiers = resolve_modifiers(key.modifiers, compositor_mod);
                if key.trigger == Trigger::CompositorMod {
                    key.trigger = Trigger::Modifier(compositor_mod);
                }
                CompiledBind { key, bind }
            })
            .collect();
        Self {
            compositor_mod,
            binds: compiled,
            last_triggered: HashMap::new(),
        }
    }

    #[allow(dead_code)]
    pub fn compositor_mod(&self) -> ModKey {
        self.compositor_mod
    }

    /// Matches a keyboard key event (`pressed = true` on keydown, `false` on keyup).
    ///
    /// `base_keysym` is the unshifted keysym for this virtual keycode; `shifted_keysym` is the
    /// keysym with Shift applied (e.g., `KEY_exclam` or `KEY_H`). Checking both lets binds like
    /// `Mod+Shift+H` and `Mod+Shift+Slash` / `Mod+Question` work just like in niri.
    pub fn match_key(
        &mut self,
        base_keysym: Option<Keysym>,
        shifted_keysym: Option<Keysym>,
        mods: Modifiers,
        pressed: bool,
        is_repeat: bool,
    ) -> Option<MatchedBind> {
        let now = Instant::now();

        // Try exact base keysym first (most common: `Mod+Shift+H` is stored as keysym `h` + SHIFT),
        // then shifted keysym (e.g., `Mod+Question` or `Mod+Plus` where Shift produced the symbol).
        let candidates: &[(Option<Keysym>, Modifiers)] = &[
            (base_keysym, mods),
            // If the bind was written as `Mod+Question` without explicit `Shift`, strip SHIFT
            // when matching against `shifted_keysym`.
            (shifted_keysym, mods),
            (shifted_keysym, mods.difference(Modifiers::SHIFT)),
        ];

        for &(sym_opt, cand_mods) in candidates {
            let Some(sym) = sym_opt else { continue };
            let sym_lower = lowercase_ascii_keysym(sym);

            for (idx, entry) in self.binds.iter().enumerate() {
                if entry.key.modifiers != cand_mods {
                    continue;
                }
                let trigger_matches = match entry.key.trigger {
                    Trigger::Keysym(k) => k == sym || lowercase_ascii_keysym(k) == sym_lower,
                    _ => false,
                };
                if !trigger_matches {
                    continue;
                }
                if is_repeat && !entry.bind.repeat {
                    // Swallow the repeat so it doesn't leak to the focused app, unless pass-through.
                    return None;
                }
                let action = if pressed {
                    entry.bind.press_action()
                } else {
                    entry.bind.release_action()
                };
                let Some(action) = action.cloned() else {
                    continue;
                };
                if let Some(cd) = entry.bind.cooldown {
                    if let Some(&last) = self.last_triggered.get(&idx) {
                        if now.duration_since(last) < cd {
                            return None;
                        }
                    }
                    self.last_triggered.insert(idx, now);
                }
                return Some(MatchedBind {
                    action,
                    pass_through: entry.bind.pass_through.unwrap_or(false),
                    allow_inhibiting: entry.bind.allow_inhibiting,
                });
            }
        }
        None
    }

    /// Matches a non-keyboard trigger (mouse buttons, wheel scroll, touchpad scroll).
    pub fn match_trigger(
        &mut self,
        trigger: Trigger,
        mods: Modifiers,
        pressed: bool,
    ) -> Option<MatchedBind> {
        let now = Instant::now();
        for (idx, entry) in self.binds.iter().enumerate() {
            if entry.key.trigger != trigger || entry.key.modifiers != mods {
                continue;
            }
            let action = if pressed {
                entry.bind.press_action()
            } else {
                entry.bind.release_action()
            };
            let Some(action) = action.cloned() else {
                continue;
            };
            if let Some(cd) = entry.bind.cooldown {
                if let Some(&last) = self.last_triggered.get(&idx) {
                    if now.duration_since(last) < cd {
                        return None;
                    }
                }
                self.last_triggered.insert(idx, now);
            }
            return Some(MatchedBind {
                action,
                pass_through: entry.bind.pass_through.unwrap_or(false),
                allow_inhibiting: entry.bind.allow_inhibiting,
            });
        }
        None
    }
}

/// Replaces `Modifiers::COMPOSITOR` with the concrete modifier chosen in `input { mod-key ... }`.
pub fn resolve_modifiers(mut mods: Modifiers, compositor_mod: ModKey) -> Modifiers {
    if mods.contains(Modifiers::COMPOSITOR) {
        mods.remove(Modifiers::COMPOSITOR);
        mods.insert(compositor_mod.to_modifiers());
    }
    mods
}

/// Converts macOS `CGEventFlags` to niri `Modifiers`.
pub fn modifiers_from_cg_flags(flags: u64) -> Modifiers {
    let mut mods = Modifiers::empty();
    if flags & kCGEventFlagMaskControl != 0 {
        mods.insert(Modifiers::CTRL);
    }
    if flags & kCGEventFlagMaskShift != 0 {
        mods.insert(Modifiers::SHIFT);
    }
    if flags & kCGEventFlagMaskAlternate != 0 {
        mods.insert(Modifiers::ALT);
    }
    if flags & kCGEventFlagMaskCommand != 0 {
        mods.insert(Modifiers::SUPER);
    }
    mods
}

fn lowercase_ascii_keysym(sym: Keysym) -> Keysym {
    let raw = sym.raw();
    if (b'A' as u32..=b'Z' as u32).contains(&raw) {
        Keysym::new(raw + 32)
    } else {
        sym
    }
}

/// Maps non-character macOS virtual keycodes (HID / Carbon `kVK_*`) directly to X11 keysyms.
pub fn special_keycode_to_keysym(keycode: u16) -> Option<Keysym> {
    let sym = match keycode {
        // Standard control / navigation keys
        0x24 => Keysym::Return,
        0x30 => Keysym::Tab,
        0x31 => Keysym::space,
        0x33 => Keysym::BackSpace,
        0x35 => Keysym::Escape,
        0x4C => Keysym::KP_Enter,
        0x72 => Keysym::Insert, // Help / Insert
        0x73 => Keysym::Home,
        0x74 => Keysym::Page_Up,
        0x75 => Keysym::Delete, // Forward Delete
        0x77 => Keysym::End,
        0x79 => Keysym::Page_Down,
        0x7B => Keysym::Left,
        0x7C => Keysym::Right,
        0x7D => Keysym::Down,
        0x7E => Keysym::Up,

        // Function keys
        0x7A => Keysym::F1,
        0x78 => Keysym::F2,
        0x63 => Keysym::F3,
        0x76 => Keysym::F4,
        0x60 => Keysym::F5,
        0x61 => Keysym::F6,
        0x62 => Keysym::F7,
        0x64 => Keysym::F8,
        0x65 => Keysym::F9,
        0x6D => Keysym::F10,
        0x67 => Keysym::F11,
        0x6F => Keysym::F12,
        0x69 => Keysym::F13,
        0x6B => Keysym::F14,
        0x71 => Keysym::F15,
        0x6A => Keysym::F16,
        0x40 => Keysym::F17,
        0x4F => Keysym::F18,
        0x50 => Keysym::F19,
        0x5A => Keysym::F20,

        // Keypad digits / operators
        0x52 => Keysym::KP_0,
        0x53 => Keysym::KP_1,
        0x54 => Keysym::KP_2,
        0x55 => Keysym::KP_3,
        0x56 => Keysym::KP_4,
        0x57 => Keysym::KP_5,
        0x58 => Keysym::KP_6,
        0x59 => Keysym::KP_7,
        0x5B => Keysym::KP_8,
        0x5C => Keysym::KP_9,
        0x41 => Keysym::KP_Decimal,
        0x43 => Keysym::KP_Multiply,
        0x45 => Keysym::KP_Add,
        0x4B => Keysym::KP_Divide,
        0x4E => Keysym::KP_Subtract,
        0x51 => Keysym::KP_Equal,

        // Modifier keys themselves
        0x37 => Keysym::Super_L,
        0x36 => Keysym::Super_R,
        0x38 => Keysym::Shift_L,
        0x3C => Keysym::Shift_R,
        0x3A => Keysym::Alt_L,
        0x3D => Keysym::Alt_R,
        0x3B => Keysym::Control_L,
        0x3E => Keysym::Control_R,
        0x39 => Keysym::Caps_Lock,

        _ => return None,
    };
    Some(sym)
}

/// Translates a Unicode scalar value to its corresponding X11 keysym.
pub fn char_to_keysym(ch: char) -> Option<Keysym> {
    let cp = ch as u32;
    let sym = match cp {
        0x20..=0x7E | 0xA0..=0xFF => Keysym::new(cp),
        0x08 => Keysym::BackSpace,
        0x09 => Keysym::Tab,
        0x0A | 0x0D => Keysym::Return,
        0x1B => Keysym::Escape,
        0x7F => Keysym::Delete,
        cp if cp >= 0x100 => Keysym::new(0x0100_0000 | cp),
        _ => return None,
    };
    Some(sym)
}

/// Translates a macOS virtual keycode into `(unshifted_keysym, shifted_keysym)` using the active
/// macOS keyboard layout (via Carbon `UCKeyTranslate`).
pub fn translate_keycode(keycode: u16) -> (Option<Keysym>, Option<Keysym>) {
    if let Some(special) = special_keycode_to_keysym(keycode) {
        return (Some(special), Some(special));
    }

    let base = uc_translate(keycode, 0).and_then(char_to_keysym);
    // Carbon shiftKey modifier bit shifted right by 8 is 0x02.
    let shifted = uc_translate(keycode, 0x02).and_then(char_to_keysym);
    (base, shifted)
}

fn uc_translate(keycode: u16, modifier_state: u32) -> Option<char> {
    unsafe {
        let mut source = TISCopyCurrentKeyboardLayoutInputSource();
        if source.is_null() {
            source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
        }
        if source.is_null() {
            return None;
        }
        let mut layout_data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
        let fallback_source;
        if layout_data.is_null() {
            // Non-Roman IMEs (Japanese, Chinese, etc.) lack uchr data; fall back to ASCII layout.
            fallback_source = TISCopyCurrentASCIICapableKeyboardLayoutInputSource();
            if !fallback_source.is_null() {
                layout_data =
                    TISGetInputSourceProperty(fallback_source, kTISPropertyUnicodeKeyLayoutData);
            }
        } else {
            fallback_source = std::ptr::null();
        }

        let result = if !layout_data.is_null() {
            let layout_ptr = CFDataGetBytePtr(layout_data as CFDataRef) as *const c_void;
            let kbd_type = LMGetKbdType() as u32;
            let mut dead_key_state: u32 = 0;
            let mut chars = [0u16; 8];
            let mut actual_len: usize = 0;
            let status = UCKeyTranslate(
                layout_ptr,
                keycode,
                kUCKeyActionDisplay,
                modifier_state,
                kbd_type,
                kUCKeyTranslateNoDeadKeysMask,
                &mut dead_key_state,
                chars.len(),
                &mut actual_len,
                chars.as_mut_ptr(),
            );
            if status == 0 && actual_len > 0 {
                char::decode_utf16(chars[..actual_len].iter().copied())
                    .next()
                    .and_then(Result::ok)
            } else {
                None
            }
        } else {
            None
        };

        if !fallback_source.is_null() {
            CFRelease(fallback_source);
        }
        CFRelease(source);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_config::Config;

    #[test]
    fn matches_mod_h_and_shift_h() {
        let cfg = Config::parse_mem(
            r#"
            input { mod-key "Alt"; }
            binds {
                Mod+H { focus-column-left; }
                Mod+Shift+H { move-column-left; }
                Mod+Return { spawn "open" "-na" "Terminal"; }
                Mod+WheelScrollDown { focus-workspace-down; }
            }
            "#,
        )
        .unwrap();

        let mut matcher = BindMatcher::from_config(&cfg.binds, cfg.input.mod_key.unwrap_or(ModKey::Alt));

        // Option+H -> focus-column-left
        let m = matcher.match_key(
            char_to_keysym('h'),
            char_to_keysym('H'),
            Modifiers::ALT,
            true,
            false,
        );
        assert!(matches!(m.map(|b| b.action), Some(niri_config::Action::FocusColumnLeft)));

        // Option+Shift+H -> move-column-left
        let m = matcher.match_key(
            char_to_keysym('h'),
            char_to_keysym('H'),
            Modifiers::ALT | Modifiers::SHIFT,
            true,
            false,
        );
        assert!(matches!(m.map(|b| b.action), Some(niri_config::Action::MoveColumnLeft(_))));

        // Option+Return -> spawn
        let ret = special_keycode_to_keysym(0x24);
        let m = matcher.match_key(ret, ret, Modifiers::ALT, true, false);
        assert!(matches!(m.map(|b| b.action), Some(niri_config::Action::Spawn(_))));

        // Option+WheelScrollDown -> focus-workspace-down
        let m = matcher.match_trigger(Trigger::WheelScrollDown, Modifiers::ALT, true);
        assert!(matches!(m.map(|b| b.action), Some(niri_config::Action::FocusWorkspaceDown)));
    }
}
