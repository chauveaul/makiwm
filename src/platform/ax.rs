//! Safe-ish wrappers around AXUIElement.

use std::ffi::c_void;
use std::ptr;

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::string::CFString;
use core_foundation_sys::base::{CFGetTypeID, CFRelease, CFRetain, CFTypeRef};
use core_foundation_sys::string::CFStringGetTypeID;

use super::ffi::*;

/// Owned, retained AXUIElementRef. Safe to send between threads: the AX API is thread-safe
/// for distinct calls, and makiwm only mutates a given window from one mover thread at a time.
pub struct AxElement(AXUIElementRef);

unsafe impl Send for AxElement {}
unsafe impl Sync for AxElement {}

impl Clone for AxElement {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0) };
        Self(self.0)
    }
}

impl Drop for AxElement {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

impl PartialEq for AxElement {
    fn eq(&self, other: &Self) -> bool {
        unsafe { core_foundation_sys::base::CFEqual(self.0, other.0) != 0 }
    }
}

impl std::fmt::Debug for AxElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AxElement({:p})", self.0)
    }
}

pub fn attr(name: &'static str) -> CFString {
    CFString::from_static_string(name)
}

impl AxElement {
    /// Takes ownership of a +1 reference.
    #[allow(dead_code)]
    pub unsafe fn from_create(ptr: AXUIElementRef) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    /// Retains a +0 reference.
    pub unsafe fn from_get(ptr: AXUIElementRef) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        unsafe { CFRetain(ptr) };
        Some(Self(ptr))
    }

    pub fn application(pid: pid_t) -> Self {
        let el = unsafe { Self(AXUIElementCreateApplication(pid)) };
        el.set_timeout(0.5);
        el
    }

    pub fn system_wide() -> Self {
        unsafe { Self(AXUIElementCreateSystemWide()) }
    }

    /// Sets how long any Accessibility call in this process waits for an app's answer, unless
    /// an element sets its own timeout. Elements returned by queries (an app's focused window,
    /// its windows) don't inherit their parent's timeout, so without this they wait macOS's
    /// default (1.5 s per call, measured on macOS 27) when an app is busy or napping, which
    /// stalls the main thread long enough for macOS to disable the event tap.
    pub fn set_global_timeout(seconds: f32) {
        Self::system_wide().set_timeout(seconds);
    }

    pub fn as_ptr(&self) -> AXUIElementRef {
        self.0
    }

    pub fn set_timeout(&self, seconds: f32) {
        unsafe { AXUIElementSetMessagingTimeout(self.0, seconds) };
    }

    pub fn pid(&self) -> Option<pid_t> {
        let mut pid = 0;
        let err = unsafe { AXUIElementGetPid(self.0, &mut pid) };
        (err == kAXErrorSuccess).then_some(pid)
    }

    pub fn window_id(&self) -> Option<CGWindowID> {
        let mut wid = 0;
        let err = unsafe { _AXUIElementGetWindow(self.0, &mut wid) };
        (err == kAXErrorSuccess && wid != 0).then_some(wid)
    }

    pub fn copy_attr(&self, name: &'static str) -> Result<CFType, AXError> {
        let mut value: CFTypeRef = ptr::null();
        let key = attr(name);
        let err =
            unsafe { AXUIElementCopyAttributeValue(self.0, key.as_concrete_TypeRef(), &mut value) };
        if err != kAXErrorSuccess || value.is_null() {
            return Err(if err == kAXErrorSuccess {
                kAXErrorCannotComplete
            } else {
                err
            });
        }
        Ok(unsafe { CFType::wrap_under_create_rule(value) })
    }

    pub fn string(&self, name: &'static str) -> Option<String> {
        let v = self.copy_attr(name).ok()?;
        unsafe {
            if CFGetTypeID(v.as_CFTypeRef()) != CFStringGetTypeID() {
                return None;
            }
        }
        v.downcast::<CFString>().map(|s| s.to_string())
    }

    pub fn bool(&self, name: &'static str) -> Option<bool> {
        let v = self.copy_attr(name).ok()?;
        v.downcast::<CFBoolean>().map(bool::from)
    }

    pub fn element(&self, name: &'static str) -> Option<AxElement> {
        let v = self.copy_attr(name).ok()?;
        unsafe { AxElement::from_get(v.as_CFTypeRef()) }
    }

    /// The elements of an array attribute. An error means the request failed (e.g. the app
    /// didn't answer), which callers may want to tell apart from an empty list.
    pub fn try_elements(&self, name: &'static str) -> Result<Vec<AxElement>, AXError> {
        let v = self.copy_attr(name)?;
        let Some(arr) = v.downcast::<CFArray>() else {
            return Ok(Vec::new());
        };
        Ok(arr
            .iter()
            .filter_map(|item| unsafe { AxElement::from_get(*item as AXUIElementRef) })
            .collect())
    }

    fn ax_value<T: Default>(&self, name: &'static str, ty: u32) -> Option<T> {
        let v = self.copy_attr(name).ok()?;
        let mut out = T::default();
        let ok =
            unsafe { AXValueGetValue(v.as_CFTypeRef(), ty, &mut out as *mut T as *mut c_void) };
        ok.then_some(out)
    }

    pub fn position(&self) -> Option<CGPoint> {
        self.ax_value("AXPosition", kAXValueCGPointType)
    }

    pub fn size(&self) -> Option<CGSize> {
        self.ax_value("AXSize", kAXValueCGSizeType)
    }

    pub fn frame(&self) -> Option<CGRect> {
        Some(CGRect {
            origin: self.position()?,
            size: self.size()?,
        })
    }

    pub fn set_position(&self, p: CGPoint) -> AXError {
        unsafe {
            let v = AXValueCreate(kAXValueCGPointType, &p as *const _ as *const c_void);
            let key = attr("AXPosition");
            let err = AXUIElementSetAttributeValue(self.0, key.as_concrete_TypeRef(), v);
            CFRelease(v);
            err
        }
    }

    pub fn set_size(&self, s: CGSize) -> AXError {
        unsafe {
            let v = AXValueCreate(kAXValueCGSizeType, &s as *const _ as *const c_void);
            let key = attr("AXSize");
            let err = AXUIElementSetAttributeValue(self.0, key.as_concrete_TypeRef(), v);
            CFRelease(v);
            err
        }
    }

    pub fn set_bool(&self, name: &'static str, value: bool) -> AXError {
        let key = attr(name);
        let v = CFBoolean::from(value);
        unsafe { AXUIElementSetAttributeValue(self.0, key.as_concrete_TypeRef(), v.as_CFTypeRef()) }
    }

    pub fn is_settable(&self, name: &'static str) -> bool {
        let key = attr(name);
        let mut out = 0u8;
        let err =
            unsafe { AXUIElementIsAttributeSettable(self.0, key.as_concrete_TypeRef(), &mut out) };
        err == kAXErrorSuccess && out != 0
    }

    pub fn perform(&self, action: &'static str) -> AXError {
        let key = attr(action);
        unsafe { AXUIElementPerformAction(self.0, key.as_concrete_TypeRef()) }
    }

    pub fn role(&self) -> Option<String> {
        self.string("AXRole")
    }

    pub fn subrole(&self) -> Option<String> {
        self.string("AXSubrole")
    }

    pub fn title(&self) -> Option<String> {
        self.string("AXTitle")
    }

    pub fn focused_window(&self) -> Option<AxElement> {
        self.element("AXFocusedWindow")
    }

    pub fn is_minimized(&self) -> bool {
        self.bool("AXMinimized").unwrap_or(false)
    }

    pub fn is_native_fullscreen(&self) -> bool {
        self.bool("AXFullScreen").unwrap_or(false)
    }

    /// Closes the window like clicking its red traffic light, falling back to posting `Cmd+W`
    /// to the owning PID for borderless/titlebar-less windows (e.g. kitty with hidden titlebar).
    pub fn close(&self, pid: pid_t) -> bool {
        if let Some(btn) = self.element("AXCloseButton") {
            if btn.perform("AXPress") == kAXErrorSuccess {
                return true;
            }
        }
        // Fallback: synthesize Cmd+W (kVK_ANSI_W = 0x0D) directly to the app's PID.
        unsafe {
            let down = CGEventCreateKeyboardEvent(ptr::null(), 0x0D, true);
            let up = CGEventCreateKeyboardEvent(ptr::null(), 0x0D, false);
            if !down.is_null() && !up.is_null() {
                CGEventSetFlags(down, kCGEventFlagMaskCommand);
                CGEventSetFlags(up, kCGEventFlagMaskCommand);
                CGEventPostToPid(pid, down);
                CGEventPostToPid(pid, up);
                CFRelease(down);
                CFRelease(up);
                return true;
            }
            if !down.is_null() {
                CFRelease(down);
            }
            if !up.is_null() {
                CFRelease(up);
            }
        }
        false
    }
}

/// Process-wide trust check; `prompt` shows the system dialog.
pub fn is_trusted(prompt: bool) -> bool {
    use core_foundation::dictionary::CFDictionary;
    unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let dict = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::from(prompt))]);
        AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef())
    }
}

/// What kind of top-level window an AX element is, for deciding tiling vs floating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    /// A normal document/app window: tiled by default.
    Standard,
    /// Dialogs, sheets, panels, utility windows: floating by default (like niri's dialogs).
    Dialog,
    /// Not a manageable window at all (popovers, tooltips, menus...).
    Ignore,
}

/// What [`classify`] decided about a window, and why, for logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classification {
    pub kind: WindowKind,
    pub why: &'static str,
    /// The window says it's a standard app window (`AXStandardWindow`). Rejecting one of these
    /// is what makes a window go missing from the layout and the switcher.
    pub standard: bool,
}

impl Classification {
    /// Whether an ignored window may become manageable in a moment: apps (browsers above all)
    /// build new windows in stages, setting the subrole or making the position settable a
    /// little after `AXWindowCreated` (MAKI-58). Panels, popovers and other subroles stay as
    /// they are.
    pub fn may_settle(&self) -> bool {
        self.kind == WindowKind::Ignore
            && matches!(self.why, WHY_NO_ROLE | WHY_NO_SUBROLE | WHY_POSITION_LOCKED)
    }
}

const WHY_NO_ROLE: &str = "its role can't be read";
const WHY_NO_SUBROLE: &str = "no subrole";
const WHY_POSITION_LOCKED: &str = "its position can't be set";

pub fn classify(window: &AxElement) -> Classification {
    let class = |kind, why, standard| Classification {
        kind,
        why,
        standard,
    };
    let role = window.role();
    if role.is_none() {
        // A busy app that didn't answer in time, or one still setting the window up.
        return class(WindowKind::Ignore, WHY_NO_ROLE, false);
    }
    if role.as_deref() != Some("AXWindow") {
        return class(WindowKind::Ignore, "not a window", false);
    }
    // Check window level via SkyLight when available: non-standard levels (floating HUDs,
    // popovers, menubar extras, overlays like our own focus ring) should not be tiled.
    if let Some(wid) = window.window_id() {
        let sl = skylight();
        if let (Some(conn_fn), Some(level_fn)) = (sl.main_connection_id, sl.get_window_level) {
            let mut level: i32 = 0;
            let err = unsafe { level_fn(conn_fn(), wid, &mut level) };
            if err == 0 && level != 0 {
                return class(
                    WindowKind::Ignore,
                    "above the normal window level (a panel, HUD or overlay)",
                    false,
                );
            }
        }
    }

    match window.subrole().as_deref() {
        Some("AXStandardWindow") => {
            if !window.is_settable("AXPosition") {
                return class(WindowKind::Ignore, WHY_POSITION_LOCKED, true);
            }
            // Gecko/Firefox/Zen Browser and some Electron/SwiftUI apps can report `AXSize`
            // non-settable even for normal resizable windows. Mirror yabai's heuristic: treat
            // any standard window with settable AXSize OR a zoom/fullscreen button as tiled;
            // only fixed-size utility panels without zoom/fullscreen buttons float as dialogs.
            let resizable = window.is_settable("AXSize")
                || window.element("AXFullScreenButton").is_some()
                || window.element("AXZoomButton").is_some();
            if resizable {
                class(WindowKind::Standard, "standard window", true)
            } else {
                class(WindowKind::Dialog, "fixed-size standard window", true)
            }
        }
        Some("AXDialog") | Some("AXFloatingWindow") | Some("AXSystemDialog") => {
            class(WindowKind::Dialog, "dialog or floating window", false)
        }
        Some("AXUnknown") | None => class(WindowKind::Ignore, WHY_NO_SUBROLE, false),
        Some(_) => class(WindowKind::Ignore, "a subrole makiwm doesn't manage", false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_windows_still_being_set_up_may_settle() {
        let class = |kind, why| Classification {
            kind,
            why,
            standard: false,
        };
        assert!(class(WindowKind::Ignore, WHY_NO_ROLE).may_settle());
        assert!(class(WindowKind::Ignore, WHY_NO_SUBROLE).may_settle());
        assert!(class(WindowKind::Ignore, WHY_POSITION_LOCKED).may_settle());
        assert!(!class(WindowKind::Ignore, "not a window").may_settle());
        assert!(!class(
            WindowKind::Ignore,
            "above the normal window level (a panel, HUD or overlay)"
        )
        .may_settle());
        assert!(!class(WindowKind::Standard, "standard window").may_settle());
    }
}
