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

use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex};
use core_foundation_sys::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};
use core_foundation_sys::data::CFDataRef;
use core_foundation_sys::number::kCFBooleanTrue;
use core_foundation_sys::string::CFStringRef;
use niri_config::binds::{Action, Bind, Binds, BoundAction, Key, Modifiers, Trigger};
use niri_config::compat::Keysym;
use niri_config::input::ModKey;
use niri_config::{Config, MruDirection, MruScope};
use niri_ipc::{KeyboardLayouts, LayoutSwitchTarget};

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
    /// Binds active only while the recent-windows switcher is open. They match whatever
    /// modifiers are held, since the switcher's own modifier is still down.
    switcher_binds: Vec<Bind>,
    /// Whether the recent-windows switcher is open; the daemon keeps this current.
    switcher_open: bool,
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
            switcher_binds: Vec::new(),
            switcher_open: false,
        }
    }

    /// The full matcher for `config`: its binds, then the `recent-windows` binds that open the
    /// switcher, plus the keys that work while the switcher is open.
    pub fn for_config(config: &Config) -> Self {
        let compositor_mod = config.input.mod_key.unwrap_or(ModKey::Alt);
        let mut binds = config.binds.0.clone();
        let mut switcher_binds = Vec::new();
        if config.recent_windows.on {
            binds.extend(config.recent_windows.binds.iter().cloned());
            switcher_binds = preset_switcher_binds();
            switcher_binds.extend(dynamic_switcher_binds(&config.binds));
        }
        let mut matcher = Self::from_config(&Binds(binds), compositor_mod);
        matcher.switcher_binds = switcher_binds;
        matcher
    }

    pub fn set_switcher_open(&mut self, open: bool) {
        self.switcher_open = open;
    }

    /// What to do when the held modifiers change to `mods`: releasing every modifier confirms
    /// the open switcher, like letting go of Alt after Alt+Tab.
    pub fn modifiers_changed(&self, mods: Modifiers) -> Option<Action> {
        (self.switcher_open && mods.is_empty()).then_some(Action::MruConfirm)
    }

    fn match_switcher_key(
        &self,
        base_keysym: Option<Keysym>,
        shifted_keysym: Option<Keysym>,
    ) -> Option<MatchedBind> {
        if !self.switcher_open {
            return None;
        }
        for sym in [base_keysym, shifted_keysym].into_iter().flatten() {
            let sym_lower = lowercase_ascii_keysym(sym);
            for bind in &self.switcher_binds {
                let Trigger::Keysym(k) = bind.key.trigger else {
                    continue;
                };
                if k != sym && lowercase_ascii_keysym(k) != sym_lower {
                    continue;
                }
                if let Some(action) = bind.press_action() {
                    return Some(MatchedBind {
                        action: action.clone(),
                        pass_through: false,
                        allow_inhibiting: false,
                    });
                }
            }
        }
        None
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

        // The switcher's keys come first while it is open; they ignore modifiers and only act
        // on press.
        if pressed {
            if let Some(m) = self.match_switcher_key(base_keysym, shifted_keysym) {
                return Some(m);
            }
        }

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

fn switcher_bind(trigger: Keysym, action: Action) -> Bind {
    Bind {
        key: Key {
            trigger: Trigger::Keysym(trigger),
            modifiers: Modifiers::empty(),
        },
        action: BoundAction::Press(action),
        repeat: true,
        pass_through: None,
        cooldown: None,
        allow_when_locked: false,
        allow_inhibiting: false,
        hotkey_overlay_title: None,
    }
}

fn advance(direction: MruDirection) -> Action {
    Action::MruAdvance {
        direction,
        scope: None,
        filter: None,
    }
}

/// The switcher's fixed keys, as in niri.
fn preset_switcher_binds() -> Vec<Bind> {
    vec![
        switcher_bind(Keysym::Escape, Action::MruCancel),
        switcher_bind(Keysym::Return, Action::MruConfirm),
        switcher_bind(Keysym::space, Action::MruConfirm),
        switcher_bind(Keysym::a, Action::MruSetScope(MruScope::All)),
        switcher_bind(Keysym::o, Action::MruSetScope(MruScope::Output)),
        switcher_bind(Keysym::w, Action::MruSetScope(MruScope::Workspace)),
        switcher_bind(Keysym::s, Action::MruCycleScope),
        switcher_bind(Keysym::Home, Action::MruFirst),
        switcher_bind(Keysym::End, Action::MruLast),
        switcher_bind(Keysym::Left, advance(MruDirection::Backward)),
        switcher_bind(Keysym::Right, advance(MruDirection::Forward)),
    ]
}

/// Switcher keys taken from the user's binds, as in niri: the key that focuses the column to the
/// right moves the selection right, the one that closes a window closes the selected window, and
/// so on. For each key, the bind with the fewest modifiers wins.
fn dynamic_switcher_binds(binds: &Binds) -> Vec<Bind> {
    let mut by_trigger: Vec<(Keysym, usize, Action)> = Vec::new();
    for bind in &binds.0 {
        let Trigger::Keysym(sym) = bind.key.trigger else {
            continue;
        };
        let Some(action) = bind.press_action() else {
            continue;
        };
        let action = match action {
            Action::FocusColumnRight
            | Action::FocusColumnRightOrFirst
            | Action::FocusColumnOrMonitorRight
            | Action::FocusWindowDownOrColumnRight => advance(MruDirection::Forward),
            Action::FocusColumnLeft
            | Action::FocusColumnLeftOrLast
            | Action::FocusColumnOrMonitorLeft
            | Action::FocusWindowUpOrColumnLeft => advance(MruDirection::Backward),
            Action::FocusColumnFirst => Action::MruFirst,
            Action::FocusColumnLast => Action::MruLast,
            Action::CloseWindow => Action::MruCloseCurrentWindow,
            _ => continue,
        };
        let mod_count = bind.key.modifiers.iter().count();
        match by_trigger.iter_mut().find(|(s, _, _)| *s == sym) {
            Some(existing) if mod_count < existing.1 => *existing = (sym, mod_count, action),
            Some(_) => {}
            None => by_trigger.push((sym, mod_count, action)),
        }
    }
    by_trigger
        .into_iter()
        .map(|(sym, _, action)| switcher_bind(sym, action))
        .collect()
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

/// Computes the next keyboard layout index for `target` in a list of length `len`.
pub fn resolve_layout_target(
    len: usize,
    current: usize,
    target: LayoutSwitchTarget,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = current.min(len - 1);
    match target {
        LayoutSwitchTarget::Next => Some((current + 1) % len),
        LayoutSwitchTarget::Prev => Some((current + len - 1) % len),
        LayoutSwitchTarget::Index(idx) => {
            let idx = usize::from(idx);
            (idx < len).then_some(idx)
        }
    }
}

struct OwnedInputSource {
    raw: TISInputSourceRef,
    id: String,
    name: String,
}

impl Drop for OwnedInputSource {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { CFRelease(self.raw) };
        }
    }
}

unsafe fn tis_string_prop(source: TISInputSourceRef, key: CFStringRef) -> Option<String> {
    let ptr = unsafe { TISGetInputSourceProperty(source, key) };
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { CFString::wrap_under_get_rule(ptr as CFStringRef) }.to_string())
}

/// Lists enabled, selectable keyboard layouts and input modes in macOS System Settings order.
fn selectable_keyboard_sources() -> Vec<OwnedInputSource> {
    let mut out = Vec::new();
    unsafe {
        let list = TISCreateInputSourceList(std::ptr::null(), false);
        if list.is_null() {
            return out;
        }
        let count = CFArrayGetCount(list);
        for i in 0..count {
            let src = CFArrayGetValueAtIndex(list, i) as TISInputSourceRef;
            if src.is_null() {
                continue;
            }
            let cat = TISGetInputSourceProperty(src, kTISPropertyInputSourceCategory);
            if cat.is_null() || CFEqual(cat, kTISCategoryKeyboardInputSource as CFTypeRef) == 0 {
                continue;
            }
            let selectable = TISGetInputSourceProperty(src, kTISPropertyInputSourceIsSelectCapable);
            if selectable.is_null() || CFEqual(selectable, kCFBooleanTrue as CFTypeRef) == 0 {
                continue;
            }
            let enabled = TISGetInputSourceProperty(src, kTISPropertyInputSourceIsEnabled);
            if enabled.is_null() || CFEqual(enabled, kCFBooleanTrue as CFTypeRef) == 0 {
                continue;
            }
            let kind = TISGetInputSourceProperty(src, kTISPropertyInputSourceType);
            let is_layout_or_mode = !kind.is_null()
                && (CFEqual(kind, kTISTypeKeyboardLayout as CFTypeRef) != 0
                    || CFEqual(kind, kTISTypeKeyboardInputMode as CFTypeRef) != 0);
            if !is_layout_or_mode {
                continue;
            }
            let Some(id) = tis_string_prop(src, kTISPropertyInputSourceID) else {
                continue;
            };
            let name =
                tis_string_prop(src, kTISPropertyLocalizedName).unwrap_or_else(|| id.clone());
            CFRetain(src);
            out.push(OwnedInputSource { raw: src, id, name });
        }
        CFRelease(list as CFTypeRef);
    }
    out
}

fn current_source_id() -> Option<String> {
    unsafe {
        let current = TISCopyCurrentKeyboardInputSource();
        if current.is_null() {
            return None;
        }
        let id = tis_string_prop(current, kTISPropertyInputSourceID);
        CFRelease(current);
        id
    }
}

/// Returns enabled keyboard input sources and the currently selected index for IPC.
pub fn current_keyboard_layouts() -> KeyboardLayouts {
    let sources = selectable_keyboard_sources();
    let current_id = current_source_id();
    let current_idx = current_id
        .as_deref()
        .and_then(|cid| sources.iter().position(|s| s.id == cid))
        .unwrap_or(0)
        .min(u8::MAX as usize) as u8;
    KeyboardLayouts {
        names: sources.iter().map(|s| s.name.clone()).collect(),
        current_idx,
    }
}

/// Switches the active macOS keyboard input source according to `target`.
///
/// Keybinds keep working immediately after switching because `translate_keycode` queries
/// `TISCopyCurrentKeyboardLayoutInputSource` dynamically on every key event.
///
/// Returns `(new_idx, localized_name)` on success.
pub fn switch_keyboard_layout(target: LayoutSwitchTarget) -> Option<(u8, String)> {
    let sources = selectable_keyboard_sources();
    let current_id = current_source_id();
    let current_idx = current_id
        .as_deref()
        .and_then(|cid| sources.iter().position(|s| s.id == cid))
        .unwrap_or(0);
    let next_idx = resolve_layout_target(sources.len(), current_idx, target)?;
    let chosen = &sources[next_idx];
    let status = unsafe { TISSelectInputSource(chosen.raw) };
    if status == 0 {
        Some((next_idx.min(u8::MAX as usize) as u8, chosen.name.clone()))
    } else {
        tracing::warn!(
            "TISSelectInputSource({:?}) failed with OSStatus {status}",
            chosen.id
        );
        None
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

        let mut matcher =
            BindMatcher::from_config(&cfg.binds, cfg.input.mod_key.unwrap_or(ModKey::Alt));

        // Option+H -> focus-column-left
        let m = matcher.match_key(
            char_to_keysym('h'),
            char_to_keysym('H'),
            Modifiers::ALT,
            true,
            false,
        );
        assert!(matches!(
            m.map(|b| b.action),
            Some(niri_config::Action::FocusColumnLeft)
        ));

        // Option+Shift+H -> move-column-left
        let m = matcher.match_key(
            char_to_keysym('h'),
            char_to_keysym('H'),
            Modifiers::ALT | Modifiers::SHIFT,
            true,
            false,
        );
        assert!(matches!(
            m.map(|b| b.action),
            Some(niri_config::Action::MoveColumnLeft(_))
        ));

        // Option+Return -> spawn
        let ret = special_keycode_to_keysym(0x24);
        let m = matcher.match_key(ret, ret, Modifiers::ALT, true, false);
        assert!(matches!(
            m.map(|b| b.action),
            Some(niri_config::Action::Spawn(_))
        ));

        // Option+WheelScrollDown -> focus-workspace-down
        let m = matcher.match_trigger(Trigger::WheelScrollDown, Modifiers::ALT, true);
        assert!(matches!(
            m.map(|b| b.action),
            Some(niri_config::Action::FocusWorkspaceDown)
        ));
    }

    fn switcher_matcher(kdl: &str) -> BindMatcher {
        BindMatcher::for_config(&Config::parse_mem(kdl).unwrap())
    }

    fn press(matcher: &mut BindMatcher, sym: Keysym, mods: Modifiers) -> Option<Action> {
        matcher
            .match_key(Some(sym), Some(sym), mods, true, false)
            .map(|b| b.action)
    }

    #[test]
    fn recent_windows_binds_open_the_switcher() {
        let mut matcher = switcher_matcher("");
        assert!(matches!(
            press(&mut matcher, Keysym::Tab, Modifiers::ALT),
            Some(Action::MruAdvance {
                direction: MruDirection::Forward,
                ..
            })
        ));
        assert!(matches!(
            press(&mut matcher, Keysym::Tab, Modifiers::ALT | Modifiers::SHIFT),
            Some(Action::MruAdvance {
                direction: MruDirection::Backward,
                ..
            })
        ));

        let mut off = switcher_matcher("recent-windows { off; }");
        assert_eq!(press(&mut off, Keysym::Tab, Modifiers::ALT), None);
    }

    #[test]
    fn grave_opens_the_app_switcher_only_when_configured() {
        // Option+` types grave accents on macOS, so it isn't bound by default...
        let mut matcher = switcher_matcher("");
        assert_eq!(press(&mut matcher, Keysym::grave, Modifiers::ALT), None);

        // ...but users can bind it themselves.
        let mut matcher = switcher_matcher(
            r#"
            recent-windows {
                binds {
                    Alt+Tab { next-window; }
                    Alt+grave { next-window filter="app-id"; }
                }
            }
            "#,
        );
        assert!(matches!(
            press(&mut matcher, Keysym::grave, Modifiers::ALT),
            Some(Action::MruAdvance {
                filter: Some(niri_config::MruFilter::AppId),
                ..
            })
        ));
        assert!(press(&mut matcher, Keysym::Tab, Modifiers::ALT).is_some());
    }

    #[test]
    fn switcher_keys_work_only_while_open() {
        let mut matcher = switcher_matcher(
            r#"
            binds {
                Mod+H { focus-column-left; }
                Mod+Q { close-window; }
            }
            "#,
        );
        assert_eq!(press(&mut matcher, Keysym::Escape, Modifiers::ALT), None);

        matcher.set_switcher_open(true);
        assert_eq!(
            press(&mut matcher, Keysym::Escape, Modifiers::ALT),
            Some(Action::MruCancel)
        );
        assert_eq!(
            press(&mut matcher, Keysym::w, Modifiers::ALT),
            Some(Action::MruSetScope(MruScope::Workspace))
        );
        assert_eq!(
            press(&mut matcher, Keysym::h, Modifiers::ALT),
            Some(advance(MruDirection::Backward)),
            "the user's focus-column-left key moves the selection left"
        );
        assert_eq!(
            press(&mut matcher, Keysym::q, Modifiers::ALT),
            Some(Action::MruCloseCurrentWindow)
        );
        assert!(
            matches!(
                press(&mut matcher, Keysym::Tab, Modifiers::ALT),
                Some(Action::MruAdvance { .. })
            ),
            "Alt+Tab keeps advancing"
        );
    }

    #[test]
    fn releasing_modifiers_confirms_open_switcher() {
        let mut matcher = switcher_matcher("");
        assert_eq!(matcher.modifiers_changed(Modifiers::empty()), None);
        matcher.set_switcher_open(true);
        assert_eq!(matcher.modifiers_changed(Modifiers::ALT), None);
        assert_eq!(
            matcher.modifiers_changed(Modifiers::empty()),
            Some(Action::MruConfirm)
        );
    }

    #[test]
    fn resolve_layout_target_cycles_and_bounds_checks() {
        assert_eq!(resolve_layout_target(0, 0, LayoutSwitchTarget::Next), None);
        assert_eq!(
            resolve_layout_target(3, 0, LayoutSwitchTarget::Next),
            Some(1)
        );
        assert_eq!(
            resolve_layout_target(3, 2, LayoutSwitchTarget::Next),
            Some(0)
        );
        assert_eq!(
            resolve_layout_target(3, 0, LayoutSwitchTarget::Prev),
            Some(2)
        );
        assert_eq!(
            resolve_layout_target(3, 1, LayoutSwitchTarget::Prev),
            Some(0)
        );
        assert_eq!(
            resolve_layout_target(3, 0, LayoutSwitchTarget::Index(2)),
            Some(2)
        );
        assert_eq!(
            resolve_layout_target(3, 0, LayoutSwitchTarget::Index(3)),
            None
        );
    }

    #[test]
    #[ignore = "queries the live macOS Text Input Sources session"]
    fn reads_current_macos_keyboard_layouts() {
        let layouts = current_keyboard_layouts();
        assert!(
            !layouts.names.is_empty(),
            "macOS should report at least one enabled keyboard input source"
        );
        assert!(usize::from(layouts.current_idx) < layouts.names.len());
    }
}
