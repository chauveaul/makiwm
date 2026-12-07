//! MacBook lid (clamshell) open/close observer via IOKit (`IOPMrootDomain` `AppleClamshellState`).
//!
//! Drives niri's `switch-events { lid-open { spawn ... }; lid-close { spawn ... }; }` without
//! polling by attaching an `IONotificationPort` interest notification directly to the main
//! `CFRunLoop`. On desktop Macs without a lid, [`read_clamshell_closed`] returns `None` and
//! [`LidWatcher::start`] is a no-op.

use std::ffi::{c_char, c_void};

use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
use core_foundation::boolean::{CFBoolean, CFBooleanGetTypeID};
use core_foundation::string::CFString;
use core_foundation_sys::base::CFGetTypeID;
use core_foundation_sys::runloop::{
    kCFRunLoopCommonModes, CFRunLoopAddSource, CFRunLoopGetMain, CFRunLoopSourceRef,
};

use super::guard::guard;

type MachPort = u32;
type IoObject = u32;
type IoService = IoObject;
type KernReturn = i32;
type IONotificationPortRef = *mut c_void;

const K_IO_MAIN_PORT_DEFAULT: MachPort = 0;
const KERN_SUCCESS: KernReturn = 0;
const K_IO_GENERAL_INTEREST: &[u8] = b"IOGeneralInterest\0";

type IOServiceInterestCallback = unsafe extern "C" fn(
    refcon: *mut c_void,
    service: IoService,
    message_type: u32,
    message_argument: *mut c_void,
);

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    fn IOServiceGetMatchingService(main_port: MachPort, matching: CFTypeRef) -> IoService;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CFTypeRef,
        allocator: CFTypeRef,
        options: u32,
    ) -> CFTypeRef;
    fn IONotificationPortCreate(main_port: MachPort) -> IONotificationPortRef;
    fn IONotificationPortDestroy(notify: IONotificationPortRef);
    fn IONotificationPortGetRunLoopSource(notify: IONotificationPortRef) -> CFRunLoopSourceRef;
    fn IOServiceAddInterestNotification(
        notify_port: IONotificationPortRef,
        service: IoService,
        interest_type: *const c_char,
        callback: IOServiceInterestCallback,
        ref_con: *mut c_void,
        notification: *mut IoObject,
    ) -> KernReturn;
    fn IOObjectRelease(object: IoObject) -> KernReturn;
}

/// Edge-triggered lid transition reported by [`LidWatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidEvent {
    Opened,
    Closed,
}

/// Deduplicates raw `AppleClamshellState` readings into edge-triggered [`LidEvent`]s.
#[derive(Debug, Clone)]
pub struct LidTracker {
    closed: Option<bool>,
}

impl LidTracker {
    pub fn new(initial_closed: Option<bool>) -> Self {
        Self {
            closed: initial_closed,
        }
    }

    /// Feeds the latest clamshell reading (`true` = closed, `false` = open) and returns an event
    /// only when the state actually changed.
    pub fn update(&mut self, is_closed: bool) -> Option<LidEvent> {
        match self.closed.replace(is_closed) {
            Some(prev) if prev != is_closed => {
                if is_closed {
                    Some(LidEvent::Closed)
                } else {
                    Some(LidEvent::Opened)
                }
            }
            _ => None,
        }
    }
}

/// Reads `AppleClamshellState` from `IOPMrootDomain` (`Some(true)` = closed, `Some(false)` = open,
/// `None` on Macs without a clamshell sensor).
#[cfg(test)]
pub fn read_clamshell_closed() -> Option<bool> {
    unsafe {
        let matching = IOServiceMatching(c"IOPMrootDomain".as_ptr());
        if matching.is_null() {
            return None;
        }
        let service = IOServiceGetMatchingService(K_IO_MAIN_PORT_DEFAULT, matching);
        if service == 0 {
            return None;
        }
        let val = read_clamshell_from_service(service);
        IOObjectRelease(service);
        val
    }
}

unsafe fn read_clamshell_from_service(service: IoService) -> Option<bool> {
    let key = CFString::from_static_string("AppleClamshellState");
    let prop = IORegistryEntryCreateCFProperty(
        service,
        key.as_concrete_TypeRef() as CFTypeRef,
        std::ptr::null(),
        0,
    );
    if prop.is_null() {
        return None;
    }
    let result = if CFGetTypeID(prop) == CFBooleanGetTypeID() {
        let b = CFBoolean::wrap_under_get_rule(prop as _);
        Some(bool::from(b))
    } else {
        None
    };
    CFRelease(prop);
    result
}

struct LidCallbackState {
    tracker: LidTracker,
    on_event: Box<dyn FnMut(LidEvent)>,
}

/// Keeps the IOKit `IOPMrootDomain` interest notification alive on the main `CFRunLoop`.
pub struct LidWatcher {
    port: IONotificationPortRef,
    service: IoService,
    notification: IoObject,
    state: *mut LidCallbackState,
}

impl LidWatcher {
    /// Attaches an IOKit clamshell observer on the main `CFRunLoop`. Returns `None` on Macs
    /// without a lid sensor (e.g. Mac Studio / Mac mini) or if IOKit registration fails.
    pub fn start<F>(on_event: F) -> Option<Self>
    where
        F: FnMut(LidEvent) + 'static,
    {
        unsafe {
            let matching = IOServiceMatching(c"IOPMrootDomain".as_ptr());
            if matching.is_null() {
                return None;
            }
            let service = IOServiceGetMatchingService(K_IO_MAIN_PORT_DEFAULT, matching);
            if service == 0 {
                return None;
            }
            let Some(initial_closed) = read_clamshell_from_service(service) else {
                IOObjectRelease(service);
                return None;
            };
            let port = IONotificationPortCreate(K_IO_MAIN_PORT_DEFAULT);
            if port.is_null() {
                IOObjectRelease(service);
                return None;
            }
            let source = IONotificationPortGetRunLoopSource(port);
            if source.is_null() {
                IONotificationPortDestroy(port);
                IOObjectRelease(service);
                return None;
            }
            CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);

            let state = Box::into_raw(Box::new(LidCallbackState {
                tracker: LidTracker::new(Some(initial_closed)),
                on_event: Box::new(on_event),
            }));
            let mut notification: IoObject = 0;
            let kr = IOServiceAddInterestNotification(
                port,
                service,
                K_IO_GENERAL_INTEREST.as_ptr() as *const c_char,
                lid_interest_callback,
                state as *mut c_void,
                &mut notification,
            );
            if kr != KERN_SUCCESS {
                tracing::warn!("IOServiceAddInterestNotification for lid events failed: {kr}");
                drop(Box::from_raw(state));
                IONotificationPortDestroy(port);
                IOObjectRelease(service);
                return None;
            }

            tracing::debug!(
                "IOKit lid watcher attached (initial state: {})",
                if initial_closed { "closed" } else { "open" }
            );
            Some(Self {
                port,
                service,
                notification,
                state,
            })
        }
    }
}

impl Drop for LidWatcher {
    fn drop(&mut self) {
        unsafe {
            if self.notification != 0 {
                IOObjectRelease(self.notification);
            }
            if !self.port.is_null() {
                IONotificationPortDestroy(self.port);
            }
            if self.service != 0 {
                IOObjectRelease(self.service);
            }
            if !self.state.is_null() {
                drop(Box::from_raw(self.state));
            }
        }
    }
}

unsafe extern "C" fn lid_interest_callback(
    refcon: *mut c_void,
    service: IoService,
    _message_type: u32,
    _message_argument: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }
    guard("IOKit lid observer", (), || {
        let state = &mut *(refcon as *mut LidCallbackState);
        if let Some(is_closed) = read_clamshell_from_service(service) {
            if let Some(ev) = state.tracker.update(is_closed) {
                (state.on_event)(ev);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_emits_only_on_state_transitions() {
        let mut t = LidTracker::new(Some(false));
        assert_eq!(t.update(false), None);
        assert_eq!(t.update(true), Some(LidEvent::Closed));
        assert_eq!(t.update(true), None);
        assert_eq!(t.update(false), Some(LidEvent::Opened));
        assert_eq!(t.update(false), None);
    }

    #[test]
    fn tracker_without_initial_state_seeds_on_first_sample() {
        let mut t = LidTracker::new(None);
        assert_eq!(t.update(true), None);
        assert_eq!(t.update(false), Some(LidEvent::Opened));
    }

    #[test]
    #[ignore = "queries live macOS IOKit IOPMrootDomain"]
    fn reads_macos_clamshell_state() {
        // On a MacBook this returns Some(false) when open; on desktop Macs it returns None.
        let state = read_clamshell_closed();
        println!("AppleClamshellState = {state:?}");
    }
}
