//! Focusing and raising macOS windows.
//!
//! Uses yabai's private SkyLight sequence (`_SLPSSetFrontProcessWithOptions` +
//! `SLPSPostEventRecordTo` make-key-window) so we can focus a specific window cleanly without
//! dragging every other window of the same app to the front. Falls back to `NSRunningApplication`
//! + `AXRaise` if SkyLight symbols are unavailable.

use std::sync::Mutex;
use std::time::Duration;

use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};

use super::ax::AxElement;
use super::ffi::*;
use super::sa::ScriptingAddition;

#[derive(Debug, Default)]
struct LastFocus {
    psn: ProcessSerialNumber,
    wid: CGWindowID,
}

static LAST_FOCUS: Mutex<LastFocus> = Mutex::new(LastFocus {
    psn: ProcessSerialNumber { high: 0, low: 0 },
    wid: 0,
});

fn psn_for_pid(pid: pid_t) -> Option<ProcessSerialNumber> {
    let mut psn = ProcessSerialNumber::default();
    let status = unsafe { GetProcessForPID(pid, &mut psn) };
    (status == 0).then_some(psn)
}

fn make_key_window(psn: &ProcessSerialNumber, wid: CGWindowID) {
    let Some(post) = skylight().post_event_record_to else {
        return;
    };
    let mut bytes = [0u8; 0xf8];
    bytes[0x04] = 0xf8;
    bytes[0x3a] = 0x10;
    bytes[0x3c..0x40].copy_from_slice(&wid.to_ne_bytes());
    let magic = [0x80u8, 0x84, 0x2e, 0xc1];
    bytes[0x14..0x18].copy_from_slice(&magic);
    bytes[0x1c..0x20].copy_from_slice(&magic);
    bytes[0x24..0x28].copy_from_slice(&magic);
    bytes[0x2c..0x30].copy_from_slice(&magic);

    unsafe {
        bytes[0x08] = 0x01;
        post(psn, bytes.as_ptr());
        bytes[0x08] = 0x02;
        post(psn, bytes.as_ptr());
    }
}

/// Result of the non-blocking SkyLight phase of focusing a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusAxWork {
    /// SkyLight brought the app/window to front; the caller should run `AXMain` (and `AXRaise`
    /// when `raise` is true) asynchronously on that PID's mover thread so makiwm's main loop
    /// never stalls on a slow or napping app.
    RunAx { raise: bool },
    /// Private SkyLight symbols were unavailable; caller should fall back to [`focus_window`].
    Fallback,
}

/// Runs the fast, non-blocking SkyLight half of focusing `wid` on the main thread
/// (`_SLPSSetFrontProcessWithOptions` + `SLPSPostEventRecordTo`, plus SA raise when active).
///
/// Returns [`FocusAxWork::RunAx`] so the slow `AXMain`/`AXRaise` round trips can execute on the
/// target app's mover worker thread without blocking animations or other apps.
pub fn focus_window_fast(
    pid: pid_t,
    wid: CGWindowID,
    raise: bool,
    sa: Option<&ScriptingAddition>,
) -> FocusAxWork {
    let sl = skylight();
    let (Some(psn), Some(set_front)) = (psn_for_pid(pid), sl.set_front_process_with_options) else {
        return FocusAxWork::Fallback;
    };

    let prev = {
        let guard = LAST_FOCUS.lock().unwrap();
        (guard.psn, guard.wid)
    };

    // When focusing a different window of the same app without raising, synthesize
    // deactivation/activation records as yabai does so the app updates its key window.
    if !raise && prev.0 == psn && prev.1 != 0 && prev.1 != wid {
        if let Some(post) = sl.post_event_record_to {
            let mut bytes = [0u8; 0xf8];
            bytes[0x04] = 0xf8;
            bytes[0x08] = 0x0d;
            bytes[0x8a] = 0x02;
            bytes[0x3c..0x40].copy_from_slice(&prev.1.to_ne_bytes());
            unsafe { post(&prev.0, bytes.as_ptr()) };

            std::thread::sleep(Duration::from_millis(40));

            bytes[0x8a] = 0x01;
            bytes[0x3c..0x40].copy_from_slice(&wid.to_ne_bytes());
            unsafe { post(&psn, bytes.as_ptr()) };
        }
    }

    unsafe { set_front(&psn, wid, kCPSUserGenerated) };
    make_key_window(&psn, wid);

    let raised_via_sa = raise && sa.is_some_and(|s| s.focus_window(wid));

    let mut guard = LAST_FOCUS.lock().unwrap();
    guard.psn = psn;
    guard.wid = wid;

    FocusAxWork::RunAx {
        raise: raise && !raised_via_sa,
    }
}

/// Focuses `window` (owned by `pid`, with `CGWindowID` `wid`).
///
/// When `raise` is true, also raises the window above siblings (`AXRaise` / SA focus).
pub fn focus_window(
    pid: pid_t,
    wid: CGWindowID,
    window: &AxElement,
    raise: bool,
    sa: Option<&ScriptingAddition>,
) {
    match focus_window_fast(pid, wid, raise, sa) {
        FocusAxWork::RunAx { raise: needs_raise } => {
            let _ = window.set_bool("AXMain", true);
            if needs_raise {
                window.perform("AXRaise");
            }
            return;
        }
        FocusAxWork::Fallback => {}
    }

    // Fallback: public AX + AppKit APIs. Promote the exact AXWindow to main/front *before*
    // activating the app so macOS doesn't raise a previously used window on another workspace.
    let _ = window.set_bool("AXMain", true);
    if raise {
        window.perform("AXRaise");
    }
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        #[allow(deprecated)]
        app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }
}

/// Warps the cursor to the given global CoreGraphics point.
pub fn warp_mouse(x: f64, y: f64) {
    unsafe {
        CGWarpMouseCursorPosition(CGPoint { x, y });
        CGAssociateMouseAndMouseCursorPosition(true);
    }
}

/// Returns the current global cursor position in CoreGraphics coordinates.
pub fn mouse_location() -> Option<CGPoint> {
    unsafe {
        let ev = CGEventCreate(std::ptr::null());
        if ev.is_null() {
            return None;
        }
        let loc = CGEventGetLocation(ev);
        core_foundation_sys::base::CFRelease(ev);
        Some(loc)
    }
}
