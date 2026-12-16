//! Raw bindings to the macOS C APIs makiwm needs.
//!
//! Public frameworks (ApplicationServices, CoreGraphics, Carbon) are linked normally. Private
//! SkyLight / HIServices symbols are resolved lazily with `dlsym` so that a missing symbol on a
//! future macOS release degrades a feature instead of preventing makiwm from starting.

#![allow(
    non_upper_case_globals,
    non_snake_case,
    non_camel_case_types,
    dead_code
)]

use std::ffi::{c_void, CStr};
use std::sync::OnceLock;

use core_foundation_sys::array::CFArrayRef;
use core_foundation_sys::base::{CFTypeRef, OSStatus};
use core_foundation_sys::data::CFDataRef;
use core_foundation_sys::dictionary::CFDictionaryRef;
use core_foundation_sys::mach_port::CFMachPortRef;
use core_foundation_sys::runloop::CFRunLoopSourceRef;
use core_foundation_sys::string::CFStringRef;

pub type pid_t = libc::pid_t;
pub type AXError = i32;
pub type AXUIElementRef = *const c_void;
pub type AXObserverRef = *const c_void;
pub type AXValueRef = *const c_void;
pub type CGEventRef = *const c_void;
pub type CGEventTapProxy = *const c_void;
pub type CGDirectDisplayID = u32;

/// `CGDisplayReconfigurationCallBack`: called on the run loop of the thread that registered it,
/// once with `kCGDisplayBeginConfigurationFlag` before a change and once per display after.
pub type CGDisplayReconfigurationCallBack =
    unsafe extern "C" fn(display: CGDirectDisplayID, flags: u32, user_info: *mut c_void);
pub const K_CG_DISPLAY_BEGIN_CONFIGURATION_FLAG: u32 = 1 << 0;
pub type CGWindowID = u32;
pub type TISInputSourceRef = *const c_void;

pub const kAXErrorSuccess: AXError = 0;
pub const kAXErrorCannotComplete: AXError = -25204;
pub const kAXErrorInvalidUIElement: AXError = -25202;
pub const kAXErrorNotificationAlreadyRegistered: AXError = -25209;

pub const kAXValueCGPointType: u32 = 1;
pub const kAXValueCGSizeType: u32 = 2;
pub const kAXValueCGRectType: u32 = 3;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

impl CGRect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self {
            origin: CGPoint { x, y },
            size: CGSize {
                width: w,
                height: h,
            },
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessSerialNumber {
    pub high: u32,
    pub low: u32,
}

pub type AXObserverCallback = unsafe extern "C" fn(
    observer: AXObserverRef,
    element: AXUIElementRef,
    notification: CFStringRef,
    refcon: *mut c_void,
);

pub type CGEventTapCallBack = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    etype: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

// CGEventType values.
pub const kCGEventLeftMouseDown: u32 = 1;
pub const kCGEventLeftMouseUp: u32 = 2;
pub const kCGEventRightMouseDown: u32 = 3;
pub const kCGEventRightMouseUp: u32 = 4;
pub const kCGEventMouseMoved: u32 = 5;
pub const kCGEventLeftMouseDragged: u32 = 6;
pub const kCGEventRightMouseDragged: u32 = 7;
pub const kCGEventKeyDown: u32 = 10;
pub const kCGEventKeyUp: u32 = 11;
pub const kCGEventFlagsChanged: u32 = 12;
pub const kCGEventScrollWheel: u32 = 22;
pub const kCGEventOtherMouseDown: u32 = 25;
pub const kCGEventOtherMouseUp: u32 = 26;
pub const kCGEventTapDisabledByTimeout: u32 = 0xFFFFFFFE;
pub const kCGEventTapDisabledByUserInput: u32 = 0xFFFFFFFF;

// CGEventField values.
pub const kCGMouseEventButtonNumber: u32 = 3;
pub const kCGKeyboardEventAutorepeat: u32 = 8;
pub const kCGKeyboardEventKeycode: u32 = 9;
pub const kCGScrollWheelEventDeltaAxis1: u32 = 11;
pub const kCGScrollWheelEventDeltaAxis2: u32 = 12;
pub const kCGScrollWheelEventIsContinuous: u32 = 88;
pub const kCGScrollWheelEventPointDeltaAxis1: u32 = 96;
pub const kCGScrollWheelEventPointDeltaAxis2: u32 = 97;
pub const kCGEventSourceUserData: u32 = 42;

// CGEventFlags.
pub const kCGEventFlagMaskAlphaShift: u64 = 0x0001_0000;
pub const kCGEventFlagMaskShift: u64 = 0x0002_0000;
pub const kCGEventFlagMaskControl: u64 = 0x0004_0000;
pub const kCGEventFlagMaskAlternate: u64 = 0x0008_0000;
pub const kCGEventFlagMaskCommand: u64 = 0x0010_0000;
pub const kCGEventFlagMaskSecondaryFn: u64 = 0x0080_0000;

pub const kCGSessionEventTap: u32 = 1;
pub const kCGHeadInsertEventTap: u32 = 0;
pub const kCGEventTapOptionDefault: u32 = 0;
pub const kCGEventTapOptionListenOnly: u32 = 1;

pub const kCGWindowListOptionAll: u32 = 0;
pub const kCGWindowListOptionOnScreenOnly: u32 = 1 << 0;
pub const kCGWindowListOptionIncludingWindow: u32 = 1 << 3;
pub const kCGWindowListExcludeDesktopElements: u32 = 1 << 4;
pub const kCGNullWindowID: u32 = 0;

pub const kCPSUserGenerated: u32 = 0x200;
pub const kCPSNoWindows: u32 = 0x400;

pub const kUCKeyActionDisplay: u16 = 3;
pub const kUCKeyTranslateNoDeadKeysMask: u32 = 1;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    pub fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    pub static kAXTrustedCheckOptionPrompt: CFStringRef;

    pub fn AXUIElementCreateApplication(pid: pid_t) -> AXUIElementRef;
    pub fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    pub fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFStringRef,
        settable: *mut u8,
    ) -> AXError;
    pub fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    pub fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout: f32) -> AXError;
    pub fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut pid_t) -> AXError;

    pub fn AXValueCreate(the_type: u32, value_ptr: *const c_void) -> AXValueRef;
    pub fn AXValueGetValue(value: AXValueRef, the_type: u32, value_ptr: *mut c_void) -> bool;

    pub fn AXObserverCreate(
        application: pid_t,
        callback: AXObserverCallback,
        out_observer: *mut AXObserverRef,
    ) -> AXError;
    pub fn AXObserverAddNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
        refcon: *mut c_void,
    ) -> AXError;
    pub fn AXObserverRemoveNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
    ) -> AXError;
    pub fn AXObserverGetRunLoopSource(observer: AXObserverRef) -> CFRunLoopSourceRef;

    /// Private but long-stable: maps an AX window element to its CGWindowID.
    pub fn _AXUIElementGetWindow(element: AXUIElementRef, wid: *mut CGWindowID) -> AXError;

    #[allow(deprecated)]
    pub fn GetProcessForPID(pid: pid_t, psn: *mut ProcessSerialNumber) -> OSStatus;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    pub fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    pub fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    pub fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
    pub fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    pub fn CGEventGetDoubleValueField(event: CGEventRef, field: u32) -> f64;
    pub fn CGEventGetFlags(event: CGEventRef) -> u64;
    pub fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    pub fn CGEventCreate(source: *const c_void) -> CGEventRef;
    pub fn CGEventCreateKeyboardEvent(
        source: *const c_void,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    pub fn CGEventSetFlags(event: CGEventRef, flags: u64);
    pub fn CGEventPostToPid(pid: pid_t, event: CGEventRef);

    pub fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
    pub fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;

    pub fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> i32;
    pub fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    pub fn CGMainDisplayID() -> CGDirectDisplayID;
    pub fn CGDisplayCreateUUIDFromDisplayID(display: CGDirectDisplayID) -> *const c_void;
    pub fn CGDisplayIsBuiltin(display: CGDirectDisplayID) -> u32;
    pub fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> *const c_void;
    pub fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
    pub fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    pub fn CGDisplayModeRelease(mode: *const c_void);
    pub fn CGDisplayRegisterReconfigurationCallback(
        callback: CGDisplayReconfigurationCallBack,
        user_info: *mut c_void,
    ) -> i32;
    pub fn CGDisplayRemoveReconfigurationCallback(
        callback: CGDisplayReconfigurationCallBack,
        user_info: *mut c_void,
    ) -> i32;

    pub fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: CGWindowID) -> CFArrayRef;

    pub fn CGPreflightListenEventAccess() -> bool;
    pub fn CGRequestListenEventAccess() -> bool;
    pub fn CGPreflightScreenCaptureAccess() -> bool;
    pub fn CGRequestScreenCaptureAccess() -> bool;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    pub fn TISCreateInputSourceList(
        properties: CFDictionaryRef,
        include_all_installed: bool,
    ) -> CFArrayRef;
    pub fn TISCopyCurrentKeyboardInputSource() -> TISInputSourceRef;
    pub fn TISCopyCurrentKeyboardLayoutInputSource() -> TISInputSourceRef;
    pub fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> TISInputSourceRef;
    pub fn TISGetInputSourceProperty(source: TISInputSourceRef, key: CFStringRef) -> CFTypeRef;
    pub fn TISSelectInputSource(source: TISInputSourceRef) -> OSStatus;
    pub static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    pub static kTISNotifySelectedKeyboardInputSourceChanged: CFStringRef;
    pub static kTISPropertyInputSourceCategory: CFStringRef;
    pub static kTISCategoryKeyboardInputSource: CFStringRef;
    pub static kTISPropertyInputSourceIsSelectCapable: CFStringRef;
    pub static kTISPropertyInputSourceIsEnabled: CFStringRef;
    pub static kTISPropertyInputSourceType: CFStringRef;
    pub static kTISTypeKeyboardLayout: CFStringRef;
    pub static kTISTypeKeyboardInputMode: CFStringRef;
    pub static kTISPropertyInputSourceID: CFStringRef;
    pub static kTISPropertyLocalizedName: CFStringRef;
    pub fn LMGetKbdType() -> u8;
    pub fn UCKeyTranslate(
        key_layout_ptr: *const c_void,
        virtual_key_code: u16,
        key_action: u16,
        modifier_key_state: u32,
        keyboard_type: u32,
        key_translate_options: u32,
        dead_key_state: *mut u32,
        max_string_length: usize,
        actual_string_length: *mut usize,
        unicode_string: *mut u16,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub fn CFDataGetBytePtr(data: CFDataRef) -> *const u8;
}

/// Lazily resolved private SkyLight entry points.
pub struct SkyLight {
    pub main_connection_id: Option<unsafe extern "C" fn() -> i32>,
    pub set_front_process_with_options:
        Option<unsafe extern "C" fn(*const ProcessSerialNumber, u32, u32) -> i32>,
    pub post_event_record_to:
        Option<unsafe extern "C" fn(*const ProcessSerialNumber, *const u8) -> i32>,
    pub get_window_bounds: Option<unsafe extern "C" fn(i32, u32, *mut CGRect) -> i32>,
    /// Moves one of this connection's own windows to a global top-left origin.
    pub move_window: Option<unsafe extern "C" fn(i32, u32, *const CGPoint) -> i32>,
    pub get_window_level: Option<unsafe extern "C" fn(i32, u32, *mut i32) -> i32>,
    pub get_active_space: Option<unsafe extern "C" fn(i32) -> u64>,
    /// The Spaces the given windows (a CFArray of CFNumber ids) are on; selector 0x7 = all.
    /// Returns an owned CFArray of Space ids; windows that are ordered out have none.
    pub copy_spaces_for_windows: Option<unsafe extern "C" fn(i32, i32, CFArrayRef) -> CFArrayRef>,
    /// Per display: its Spaces and the one it currently shows. Returns an owned CFArray of
    /// dictionaries (`"Current Space"` → `"ManagedSpaceID"`).
    pub copy_managed_display_spaces: Option<unsafe extern "C" fn(i32) -> CFArrayRef>,
    pub copy_managed_display_for_window: Option<unsafe extern "C" fn(i32, u32) -> CFStringRef>,
    pub disable_update: Option<unsafe extern "C" fn(i32) -> i32>,
    pub reenable_update: Option<unsafe extern "C" fn(i32) -> i32>,
    /// Captures live `CGImageRef` thumbnails for a list of `CGWindowID`s synchronously.
    /// Flags: `0x200` = nominal resolution, `0x800` = ignore global clip shape.
    pub hw_capture_window_list:
        Option<unsafe extern "C" fn(i32, *const CGWindowID, isize, u32) -> CFArrayRef>,
    /// CoreGraphics' `CGWindowListCreateImage` (removed from the SDK in macOS 15 but still
    /// present at runtime). Unlike `hw_capture_window_list`, it returns the whole window even when
    /// most of it is off-screen or on another Space, as parked windows are. Returns an owned
    /// `CGImageRef` or null.
    pub window_list_create_image:
        Option<unsafe extern "C" fn(CGRect, u32, CGWindowID, u32) -> *const c_void>,
}

unsafe fn sym<T>(handle: *mut c_void, name: &CStr) -> Option<T> {
    let ptr = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if ptr.is_null() {
        tracing::debug!("private symbol {name:?} not found");
        None
    } else {
        // SAFETY: caller picks the matching function-pointer type.
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
    }
}

pub fn skylight() -> &'static SkyLight {
    static SL: OnceLock<SkyLight> = OnceLock::new();
    SL.get_or_init(|| unsafe {
        let handle = libc::dlopen(
            c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight".as_ptr(),
            libc::RTLD_LAZY,
        );
        if handle.is_null() {
            tracing::warn!("could not dlopen SkyLight; private features disabled");
        }
        SkyLight {
            main_connection_id: sym(handle, c"SLSMainConnectionID"),
            set_front_process_with_options: sym(handle, c"_SLPSSetFrontProcessWithOptions"),
            post_event_record_to: sym(handle, c"SLPSPostEventRecordTo"),
            get_window_bounds: sym(handle, c"SLSGetWindowBounds"),
            move_window: sym(handle, c"SLSMoveWindow"),
            get_window_level: sym(handle, c"SLSGetWindowLevel"),
            get_active_space: sym(handle, c"SLSGetActiveSpace"),
            copy_spaces_for_windows: sym(handle, c"SLSCopySpacesForWindows"),
            copy_managed_display_spaces: sym(handle, c"SLSCopyManagedDisplaySpaces"),
            copy_managed_display_for_window: sym(handle, c"SLSCopyManagedDisplayForWindow"),
            disable_update: sym(handle, c"SLSDisableUpdate"),
            reenable_update: sym(handle, c"SLSReenableUpdate"),
            hw_capture_window_list: sym(handle, c"SLSHWCaptureWindowList"),
            window_list_create_image: sym(libc::RTLD_DEFAULT, c"CGWindowListCreateImage"),
        }
    })
}

pub fn event_mask(types: &[u32]) -> u64 {
    types.iter().fold(0u64, |acc, t| acc | (1u64 << t))
}

pub fn ignore_ptr<T>(_: *const T) {}
