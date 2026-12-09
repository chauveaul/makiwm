//! macOS platform integration layer for makiwm.

pub mod ax;
pub mod banner;
pub mod displays;
pub mod dock_plugin;
pub mod event_tap;
pub mod ffi;
pub mod focus;
pub mod focus_ring;
pub mod gestures;
pub mod guard;
pub mod hotkey_overlay;
pub mod keymap;
pub mod lid;
pub mod menubar;
pub mod mover;
pub mod overview;
pub mod panel;
pub mod switcher;
pub mod tab_indicator;
pub mod thumbnails;
pub mod windows;
pub mod workspace_hud;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

/// Initializes AppKit as a background accessory app (no Dock icon, no menu bar) so transparent
/// overlay windows (focus ring, overview) and SkyLight window capture work cleanly, and disables
/// macOS App Nap so 120 fps animation timers are never throttled while running in the background.
pub fn init_app(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let info = NSProcessInfo::processInfo();
    let reason = NSString::from_str("makiwm window management and 120 fps animations");
    let activity = info.beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
            | NSActivityOptions::LatencyCritical,
        &reason,
    );
    // Retain the activity token for the process lifetime so App Nap stays disabled.
    std::mem::forget(activity);
}

use std::ffi::c_void;
use std::sync::Arc;

use core_foundation_sys::base::{CFRelease, CFRetain};
use core_foundation_sys::runloop::{
    kCFRunLoopCommonModes, CFRunLoopAddSource, CFRunLoopAddTimer, CFRunLoopGetCurrent,
    CFRunLoopRef, CFRunLoopRemoveSource, CFRunLoopRemoveTimer, CFRunLoopRun,
    CFRunLoopSourceContext, CFRunLoopSourceCreate, CFRunLoopSourceInvalidate, CFRunLoopSourceRef,
    CFRunLoopSourceSignal, CFRunLoopStop, CFRunLoopTimerContext, CFRunLoopTimerCreate,
    CFRunLoopTimerInvalidate, CFRunLoopTimerRef, CFRunLoopWakeUp,
};

unsafe extern "C" {
    fn CFAbsoluteTimeGetCurrent() -> f64;
    fn CFRunLoopTimerSetTolerance(timer: CFRunLoopTimerRef, tolerance: f64);
}

/// Repeating timer attached to the current `CFRunLoop` (drives animation ticks and IPC polling).
pub struct RunLoopTimer {
    timer: CFRunLoopTimerRef,
    ctx: *mut Box<dyn FnMut()>,
}

impl RunLoopTimer {
    pub fn repeating(interval_secs: f64, callback: impl FnMut() + 'static) -> Self {
        let boxed: Box<Box<dyn FnMut()>> = Box::new(Box::new(callback));
        let ctx_ptr = Box::into_raw(boxed);

        let mut rl_ctx = CFRunLoopTimerContext {
            version: 0,
            info: ctx_ptr as *mut c_void,
            retain: None,
            release: None,
            copyDescription: None,
        };

        let timer = unsafe {
            CFRunLoopTimerCreate(
                std::ptr::null(),
                CFAbsoluteTimeGetCurrent() + interval_secs,
                interval_secs,
                0,
                0,
                timer_cb,
                &mut rl_ctx,
            )
        };
        unsafe {
            CFRunLoopTimerSetTolerance(timer, 0.0);
            CFRunLoopAddTimer(CFRunLoopGetCurrent(), timer, kCFRunLoopCommonModes);
        }

        Self {
            timer,
            ctx: ctx_ptr,
        }
    }
}

impl Drop for RunLoopTimer {
    fn drop(&mut self) {
        unsafe {
            CFRunLoopTimerInvalidate(self.timer);
            CFRunLoopRemoveTimer(CFRunLoopGetCurrent(), self.timer, kCFRunLoopCommonModes);
            CFRelease(self.timer as *const c_void);
            drop(Box::from_raw(self.ctx));
        }
    }
}

extern "C" fn timer_cb(_timer: CFRunLoopTimerRef, info: *mut c_void) {
    if info.is_null() {
        return;
    }
    let cb = unsafe { &mut *(info as *mut Box<dyn FnMut()>) };
    guard::guard("the run-loop timer", (), cb);
}

/// Runs the current thread's `CFRunLoop` until `stop_run_loop` is called.
pub fn run_loop() {
    unsafe { CFRunLoopRun() };
}

/// The app bundle this binary runs from, if it's inside one
/// (`…/makiwm.app/Contents/MacOS/makiwm`).
pub fn running_app_bundle() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

/// Stops the current thread's `CFRunLoop`.
pub fn stop_run_loop() {
    unsafe { CFRunLoopStop(CFRunLoopGetCurrent()) };
}

/// Thread-safe handle that wakes up the main `CFRunLoop` and triggers a callback on it.
#[derive(Clone)]
pub struct RunLoopWaker {
    inner: Arc<WakerInner>,
}

struct WakerInner {
    runloop: CFRunLoopRef,
    source: CFRunLoopSourceRef,
}

unsafe impl Send for WakerInner {}
unsafe impl Sync for WakerInner {}

impl Drop for WakerInner {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.source as *const c_void);
            CFRelease(self.runloop as *const c_void);
        }
    }
}

impl RunLoopWaker {
    /// Signals the source and wakes the run loop so the registered callback runs promptly.
    pub fn wake(&self) {
        unsafe {
            CFRunLoopSourceSignal(self.inner.source);
            CFRunLoopWakeUp(self.inner.runloop);
        }
    }
}

/// Owns a version-0 `CFRunLoopSource` attached to the current `CFRunLoop`.
pub struct RunLoopSource {
    source: CFRunLoopSourceRef,
    ctx: *mut Box<dyn FnMut()>,
    waker: RunLoopWaker,
}

impl RunLoopSource {
    pub fn install(callback: impl FnMut() + 'static) -> Self {
        let boxed: Box<Box<dyn FnMut()>> = Box::new(Box::new(callback));
        let ctx_ptr = Box::into_raw(boxed);

        let mut rl_ctx = CFRunLoopSourceContext {
            version: 0,
            info: ctx_ptr as *mut c_void,
            retain: None,
            release: None,
            copyDescription: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: source_perform_cb,
        };

        unsafe {
            let source = CFRunLoopSourceCreate(std::ptr::null(), 0, &mut rl_ctx);
            let runloop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(runloop, source, kCFRunLoopCommonModes);
            CFRetain(source as *const c_void);
            CFRetain(runloop as *const c_void);
            let waker = RunLoopWaker {
                inner: Arc::new(WakerInner { runloop, source }),
            };
            Self {
                source,
                ctx: ctx_ptr,
                waker,
            }
        }
    }

    pub fn waker(&self) -> RunLoopWaker {
        self.waker.clone()
    }
}

impl Drop for RunLoopSource {
    fn drop(&mut self) {
        unsafe {
            CFRunLoopSourceInvalidate(self.source);
            CFRunLoopRemoveSource(CFRunLoopGetCurrent(), self.source, kCFRunLoopCommonModes);
            CFRelease(self.source as *const c_void);
            drop(Box::from_raw(self.ctx));
        }
    }
}

extern "C" fn source_perform_cb(info: *const c_void) {
    if info.is_null() {
        return;
    }
    let cb = unsafe { &mut *(info as *mut Box<dyn FnMut()>) };
    guard::guard("the run-loop source", (), cb);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Calls the C callbacks the way CoreFoundation does. Without `guard`, the panic would hit
    /// the `extern "C"` boundary and abort the whole test binary.
    #[test]
    fn run_loop_callbacks_survive_a_panic() {
        let mut calls = 0;
        let mut cb: Box<dyn FnMut()> = Box::new(|| {
            calls += 1;
            panic!("bug in a run-loop callback");
        });
        let info = &mut cb as *mut Box<dyn FnMut()> as *mut c_void;
        timer_cb(std::ptr::null_mut(), info);
        source_perform_cb(info);
        drop(cb);
        assert_eq!(calls, 2);
    }
}
