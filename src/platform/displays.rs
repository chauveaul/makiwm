//! Display enumeration. All rectangles are in CoreGraphics global coordinates: origin at the
//! top-left of the primary display, y growing downwards (the same space AX uses).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::MainThreadMarker;
use objc2_app_kit::{NSScreen, NSStatusBar};
use objc2_foundation::{NSNumber, NSString};

use super::ffi::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsBuiltin,
    CGDisplayModeGetPixelWidth, CGDisplayModeGetWidth, CGDisplayModeRelease,
    CGDisplayRegisterReconfigurationCallback, CGGetActiveDisplayList, CGMainDisplayID, CGRect,
    K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG,
};

#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub id: CGDirectDisplayID,
    pub name: String,
    /// Full display bounds.
    pub frame: CGRect,
    /// Bounds minus menu bar and Dock (NSScreen.visibleFrame).
    pub visible_frame: CGRect,
    /// Backing scale factor (2.0 on Retina).
    pub scale: f64,
    pub is_main: bool,
}

/// What `NSScreen` last said about a display: its name, and how far its menu bar and Dock
/// reach in from each edge (top, right, bottom, left).
#[derive(Debug, Clone)]
struct ScreenInfo {
    name: String,
    insets: [f64; 4],
}

thread_local! {
    /// Per display, from the last time `NSScreen` and CoreGraphics agreed on it. makiwm runs a
    /// bare `CFRunLoop` rather than `[NSApp run]`, so AppKit may not have caught up with a
    /// display change yet when makiwm sees it: a display's name then stays what it was (an
    /// output is never renamed while connected) and its insets are reused.
    static SCREEN_INFO: RefCell<HashMap<CGDirectDisplayID, ScreenInfo>> =
        RefCell::new(HashMap::new());
}

/// The active displays' ids and bounds, straight from CoreGraphics (the WindowServer, always
/// up to date and cheap to ask). The daemon compares it between ticks to notice display
/// changes even when no notification arrives.
pub fn signature() -> Vec<(CGDirectDisplayID, CGRect)> {
    active_display_ids()
        .into_iter()
        .map(|id| (id, unsafe { CGDisplayBounds(id) }))
        .collect()
}

fn active_display_ids() -> Vec<CGDirectDisplayID> {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut count = 0u32;
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return Vec::new();
    }
    ids[..count as usize].to_vec()
}

/// Backing scale from the display's current mode (pixels per point).
fn mode_scale(id: CGDirectDisplayID) -> Option<f64> {
    unsafe {
        let mode = CGDisplayCopyDisplayMode(id);
        if mode.is_null() {
            return None;
        }
        let (px, pt) = (
            CGDisplayModeGetPixelWidth(mode),
            CGDisplayModeGetWidth(mode),
        );
        CGDisplayModeRelease(mode);
        (px > 0 && pt > 0).then(|| px as f64 / pt as f64)
    }
}

struct NsScreen {
    id: CGDirectDisplayID,
    name: String,
    frame: CGRect,
    visible_frame: CGRect,
    scale: f64,
}

fn ns_screens(mtm: MainThreadMarker) -> Vec<NsScreen> {
    let screens = NSScreen::screens(mtm);
    // Cocoa coordinates are relative to the bottom-left of the primary (index 0) screen.
    let primary_height = screens
        .iter()
        .next()
        .map(|s| s.frame().size.height)
        .unwrap_or(0.0);
    let to_cg = |r: objc2_foundation::NSRect| -> CGRect {
        CGRect::new(
            r.origin.x,
            primary_height - (r.origin.y + r.size.height),
            r.size.width,
            r.size.height,
        )
    };
    let key = NSString::from_str("NSScreenNumber");
    screens
        .iter()
        .enumerate()
        .map(|(idx, screen)| NsScreen {
            id: screen
                .deviceDescription()
                .objectForKey(&key)
                .and_then(|obj| obj.downcast::<NSNumber>().ok())
                .map(|n| n.unsignedIntValue())
                .unwrap_or(idx as u32),
            name: screen.localizedName().to_string(),
            frame: to_cg(screen.frame()),
            visible_frame: to_cg(screen.visibleFrame()),
            scale: screen.backingScaleFactor(),
        })
        .collect()
}

pub fn displays(mtm: MainThreadMarker) -> Vec<Display> {
    let ns = ns_screens(mtm);
    let main_id = unsafe { CGMainDisplayID() };
    let menu_bar = NSStatusBar::systemStatusBar().thickness();
    // Every display has a menu bar with "Displays have separate Spaces" on, else only the main.
    let separate_spaces = NSScreen::screensHaveSeparateSpaces(mtm);
    let mut out = Vec::new();
    for id in active_display_ids() {
        let frame = unsafe { CGDisplayBounds(id) };
        let screen = ns.iter().find(|s| s.id == id);
        // NSScreen is trusted only while its size matches CoreGraphics'.
        let fresh = screen.filter(|s| {
            (s.frame.size.width - frame.size.width).abs() < 0.5
                && (s.frame.size.height - frame.size.height).abs() < 0.5
        });
        if screen.is_some() && fresh.is_none() {
            tracing::debug!("NSScreen hasn't caught up with display {id} yet; using CoreGraphics");
        }
        let info = SCREEN_INFO.with_borrow_mut(|cache| {
            if let Some(s) = fresh {
                let insets = [
                    s.visible_frame.origin.y - s.frame.origin.y,
                    (s.frame.origin.x + s.frame.size.width)
                        - (s.visible_frame.origin.x + s.visible_frame.size.width),
                    (s.frame.origin.y + s.frame.size.height)
                        - (s.visible_frame.origin.y + s.visible_frame.size.height),
                    s.visible_frame.origin.x - s.frame.origin.x,
                ];
                let name = cache
                    .get(&id)
                    .map_or_else(|| s.name.clone(), |c| c.name.clone());
                cache.insert(id, ScreenInfo { name, insets });
            }
            cache.get(&id).cloned().unwrap_or_else(|| ScreenInfo {
                name: screen
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| fallback_name(id)),
                insets: [
                    if separate_spaces || id == main_id {
                        menu_bar
                    } else {
                        0.0
                    },
                    0.0,
                    0.0,
                    0.0,
                ],
            })
        });
        let [top, right, bottom, left] = info.insets.map(|v| v.max(0.0));
        let visible_frame = CGRect::new(
            frame.origin.x + left,
            frame.origin.y + top,
            (frame.size.width - left - right).max(1.0),
            (frame.size.height - top - bottom).max(1.0),
        );
        out.push(Display {
            id,
            name: info.name,
            frame,
            visible_frame,
            scale: mode_scale(id).or(screen.map(|s| s.scale)).unwrap_or(1.0),
            is_main: id == main_id,
        });
    }
    if out.is_empty() {
        // CoreGraphics gave nothing (shouldn't happen): fall back to AppKit's view.
        out = ns
            .into_iter()
            .map(|s| Display {
                id: s.id,
                name: s.name,
                frame: s.frame,
                visible_frame: s.visible_frame,
                scale: s.scale,
                is_main: s.id == main_id,
            })
            .collect();
    }
    disambiguate_names(&mut out);
    out
}

static RECONFIGURED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn on_reconfiguration(
    _display: CGDirectDisplayID,
    flags: u32,
    _user_info: *mut c_void,
) {
    if flags & K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG == 0 {
        RECONFIGURED.store(true, Ordering::Relaxed);
    }
}

/// Asks CoreGraphics to report display changes (a display plugged in or out, a resolution or
/// arrangement change). Unlike `NSApplicationDidChangeScreenParametersNotification`, which
/// AppKit only posts from `[NSApp run]`'s event loop, this works on makiwm's bare `CFRunLoop`.
/// Call once, on the main thread; [`take_reconfigured`] then says whether a change came in.
pub fn watch_reconfiguration() {
    let err = unsafe {
        CGDisplayRegisterReconfigurationCallback(on_reconfiguration, std::ptr::null_mut())
    };
    if err != 0 {
        tracing::warn!("couldn't watch display changes (CoreGraphics error {err}); polling only");
    }
}

/// True once after CoreGraphics reported a display change.
pub fn take_reconfigured() -> bool {
    RECONFIGURED.swap(false, Ordering::Relaxed)
}

/// A name for a display AppKit doesn't list yet, matching what `NSScreen.localizedName` says
/// for the built-in panel on Apple silicon laptops.
fn fallback_name(id: CGDirectDisplayID) -> String {
    if unsafe { CGDisplayIsBuiltin(id) } != 0 {
        "Built-in Retina Display".to_string()
    } else {
        format!("Display {id}")
    }
}

/// Two identical monitors report the same localized name; niri needs unique output names.
fn disambiguate_names(displays: &mut [Display]) {
    let names: Vec<String> = displays.iter().map(|d| d.name.clone()).collect();
    for (i, d) in displays.iter_mut().enumerate() {
        let dupes = names.iter().filter(|n| **n == names[i]).count();
        if dupes > 1 {
            let nth = names[..i].iter().filter(|n| **n == names[i]).count() + 1;
            d.name = format!("{} ({nth})", d.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_names_get_suffixes() {
        let d = |name: &str| Display {
            id: 0,
            name: name.into(),
            frame: CGRect::default(),
            visible_frame: CGRect::default(),
            scale: 1.0,
            is_main: false,
        };
        let mut v = vec![d("DELL"), d("Built-in"), d("DELL")];
        disambiguate_names(&mut v);
        assert_eq!(v[0].name, "DELL (1)");
        assert_eq!(v[1].name, "Built-in");
        assert_eq!(v[2].name, "DELL (2)");
    }
}
