//! makiwm: drop-in replacements for the smithay types niri-config used.
//!
//! Upstream niri-config depends on smithay for keysyms, xkb name lookup, `Color32F`,
//! `XkbConfig` and libinput enums. None of that exists on macOS, so this module provides
//! pure-Rust equivalents with the same names and shapes.

use std::collections::HashMap;
use std::sync::OnceLock;

/// makiwm: smithay's `Keysym` is a re-export of `xkeysym::Keysym`.
pub use xkeysym::Keysym;

mod keysym_names;
use keysym_names::KEYSYM_NAMES;

/// makiwm: replacement for `smithay::input::keyboard::keysyms` (raw `KEY_*` constants).
#[allow(non_upper_case_globals)]
pub mod keysyms {
    use xkeysym::key;

    pub const KEY_NoSymbol: u32 = key::NoSymbol;
    pub const KEY_Control_L: u32 = key::Control_L;
    pub const KEY_Control_R: u32 = key::Control_R;
    pub const KEY_Shift_L: u32 = key::Shift_L;
    pub const KEY_Shift_R: u32 = key::Shift_R;
    pub const KEY_Alt_L: u32 = key::Alt_L;
    pub const KEY_Alt_R: u32 = key::Alt_R;
    pub const KEY_Super_L: u32 = key::Super_L;
    pub const KEY_Super_R: u32 = key::Super_R;
    pub const KEY_Meta_L: u32 = key::Meta_L;
    pub const KEY_Meta_R: u32 = key::Meta_R;
    pub const KEY_ISO_Level3_Shift: u32 = key::ISO_Level3_Shift;
    pub const KEY_ISO_Level5_Shift: u32 = key::ISO_Level5_Shift;
}

/// makiwm: replacement for `smithay::input::keyboard::xkb` name lookup.
pub mod xkb {
    pub use super::keysym_from_name;

    pub type KeysymFlags = u32;
    pub const KEYSYM_NO_FLAGS: KeysymFlags = 0;
    pub const KEYSYM_CASE_INSENSITIVE: KeysymFlags = 1;
}

struct NameIndex {
    exact: HashMap<&'static str, u32>,
    /// Lowercased name -> best candidate (libxkbcommon prefers the most lowercase name).
    insensitive: HashMap<String, (&'static str, u32)>,
}

fn lowercase_count(s: &str) -> usize {
    s.chars().filter(|c| c.is_ascii_lowercase()).count()
}

fn index() -> &'static NameIndex {
    static INDEX: OnceLock<NameIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut exact = HashMap::with_capacity(KEYSYM_NAMES.len());
        let mut insensitive: HashMap<String, (&'static str, u32)> =
            HashMap::with_capacity(KEYSYM_NAMES.len());
        for &(name, value) in KEYSYM_NAMES {
            exact.entry(name).or_insert(value);
            insensitive
                .entry(name.to_ascii_lowercase())
                .and_modify(|cur| {
                    if lowercase_count(name) > lowercase_count(cur.0) {
                        *cur = (name, value);
                    }
                })
                .or_insert((name, value));
        }
        NameIndex { exact, insensitive }
    })
}

/// makiwm: pure-Rust `xkb_keysym_from_name`.
///
/// Supports every keysym name known to xkeysym (keysymdef + XF86 + vendor), plus the
/// `U<hex>` Unicode form and `0x<hex>` raw form. Returns `NoSymbol` when unknown.
pub fn keysym_from_name(name: &str, flags: xkb::KeysymFlags) -> Keysym {
    let idx = index();
    if flags & xkb::KEYSYM_CASE_INSENSITIVE != 0 {
        // Like libxkbcommon, a case-insensitive lookup prefers the lowercase variant even
        // when an exact match exists (`A` -> `a`).
        if let Some(&(_, v)) = idx.insensitive.get(&name.to_ascii_lowercase()) {
            return Keysym::new(v);
        }
    } else if let Some(&v) = idx.exact.get(name) {
        return Keysym::new(v);
    }

    // `U+XXXX` style Unicode keysyms.
    if let Some(hex) = name.strip_prefix('U').or_else(|| {
        (flags & xkb::KEYSYM_CASE_INSENSITIVE != 0)
            .then(|| name.strip_prefix('u'))
            .flatten()
    }) {
        if let Ok(cp) = u32::from_str_radix(hex, 16) {
            if !hex.is_empty() && (0x20..=0x10ffff).contains(&cp) {
                if let Some(ch) = char::from_u32(cp) {
                    return Keysym::from_char(ch);
                }
            }
        }
    }

    // Raw `0xXXXX` keysyms.
    if let Some(hex) = name.strip_prefix("0x") {
        if let Ok(v) = u32::from_str_radix(hex, 16) {
            return Keysym::new(v);
        }
    }

    Keysym::NoSymbol
}

/// makiwm: replacement for `smithay::backend::renderer::Color32F` (premultiplied RGBA).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Color32F([f32; 4]);

impl Color32F {
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self([r, g, b, a])
    }
    pub fn r(&self) -> f32 {
        self.0[0]
    }
    pub fn g(&self) -> f32 {
        self.0[1]
    }
    pub fn b(&self) -> f32 {
        self.0[2]
    }
    pub fn a(&self) -> f32 {
        self.0[3]
    }
    pub fn components(self) -> [f32; 4] {
        self.0
    }
}

impl From<[f32; 4]> for Color32F {
    fn from(value: [f32; 4]) -> Self {
        Self(value)
    }
}

/// makiwm: replacement for `smithay::input::keyboard::XkbConfig`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XkbConfig<'a> {
    pub rules: &'a str,
    pub model: &'a str,
    pub layout: &'a str,
    pub variant: &'a str,
    pub options: Option<String>,
}

/// makiwm: replacement for `smithay::reexports::input` (libinput enums).
pub mod input {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ClickMethod {
        ButtonAreas,
        Clickfinger,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum AccelProfile {
        Flat,
        Adaptive,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ScrollMethod {
        NoScroll,
        TwoFinger,
        Edge,
        OnButtonDown,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum TapButtonMap {
        LeftRightMiddle,
        LeftMiddleRight,
    }
}

#[cfg(test)]
mod tests {
    use super::xkb::*;
    use super::*;

    fn k(name: &str) -> Keysym {
        keysym_from_name(name, KEYSYM_CASE_INSENSITIVE)
    }

    #[test]
    fn common_names() {
        assert_eq!(k("a"), Keysym::a);
        assert_eq!(k("A"), Keysym::a);
        assert_eq!(keysym_from_name("A", KEYSYM_NO_FLAGS), Keysym::A);
        assert_eq!(k("1"), Keysym::_1);
        for (n, v) in [
            ("comma", Keysym::comma),
            ("period", Keysym::period),
            ("slash", Keysym::slash),
            ("minus", Keysym::minus),
            ("equal", Keysym::equal),
            ("bracketleft", Keysym::bracketleft),
            ("semicolon", Keysym::semicolon),
            ("apostrophe", Keysym::apostrophe),
            ("grave", Keysym::grave),
            ("backslash", Keysym::backslash),
            ("F1", Keysym::F1),
            ("F35", Keysym::F35),
            ("Return", Keysym::Return),
            ("Escape", Keysym::Escape),
            ("Tab", Keysym::Tab),
            ("space", Keysym::space),
            ("BackSpace", Keysym::BackSpace),
            ("Delete", Keysym::Delete),
            ("Home", Keysym::Home),
            ("End", Keysym::End),
            ("Page_Up", Keysym::Page_Up),
            ("Prior", Keysym::Prior),
            ("Page_Down", Keysym::Page_Down),
            ("Next", Keysym::Next),
            ("Left", Keysym::Left),
            ("Print", Keysym::Print),
            ("Insert", Keysym::Insert),
            ("XF86AudioMute", Keysym::XF86_AudioMute),
            ("WheelScrollDown", Keysym::NoSymbol),
            ("U20AC", Keysym::EuroSign),
        ] {
            assert_eq!(k(n), v, "{n}");
        }
        assert_eq!(k("return"), Keysym::Return);
        assert_eq!(k("page_down"), Keysym::Page_Down);
    }
}
