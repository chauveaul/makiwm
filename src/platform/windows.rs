//! Window discovery and live `AXObserver` + `NSWorkspace` event subscriptions.
//!
//! Discovers all manageable windows across running regular applications, attaches per-PID
//! `AXObserver`s to the main `CFRunLoop`, and watches `NSWorkspace` notifications for app launch,
//! termination, activation, hiding, and screen parameter changes.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr;
use std::rc::Rc;

use block2::RcBlock;

use super::guard::guard;
use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use core_foundation_sys::base::CFRelease;
use core_foundation_sys::runloop::{
    kCFRunLoopCommonModes, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRemoveSource,
};
use core_foundation_sys::string::CFStringRef;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSApplicationDidChangeScreenParametersNotification,
    NSRunningApplication, NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
    NSWorkspaceDidHideApplicationNotification, NSWorkspaceDidLaunchApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification, NSWorkspaceDidUnhideApplicationNotification,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};

use super::ax::{self, AxElement, WindowKind};
use super::ffi::*;

/// An NSWorkspace notification and the event it becomes for the app's pid.
type NotificationSpec<'a> = (
    &'a objc2_foundation::NSNotificationName,
    fn(pid_t) -> WindowEvent,
);

/// Snapshot of a discovered macOS window.
#[derive(Debug, Clone)]
pub struct DiscoveredWindow {
    pub wid: CGWindowID,
    pub pid: pid_t,
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub frame: CGRect,
    pub kind: WindowKind,
    pub is_minimized: bool,
    pub is_native_fullscreen: bool,
    pub element: AxElement,
}

/// Events emitted by the window observer subsystem into the daemon.
#[derive(Debug, Clone)]
pub enum WindowEvent {
    AppLaunched(pid_t),
    AppTerminated(pid_t),
    AppActivated(pid_t),
    AppHidden(pid_t),
    AppUnhidden(pid_t),
    WindowCreated {
        pid: pid_t,
        element: AxElement,
    },
    WindowDestroyed {
        pid: pid_t,
        wid: Option<CGWindowID>,
        element: AxElement,
    },
    FocusedWindowChanged {
        pid: pid_t,
        element: AxElement,
    },
    TitleChanged {
        #[allow(dead_code)]
        pid: pid_t,
        element: AxElement,
    },
    MovedOrResized {
        #[allow(dead_code)]
        pid: pid_t,
        element: AxElement,
    },
    Minimized {
        pid: pid_t,
        element: AxElement,
        minimized: bool,
    },
    DisplaysChanged,
    SpaceChanged,
}

/// Enumerates all manageable windows across all regular running applications.
/// Read-only: does not mutate any window.
pub fn enumerate_all_windows() -> Vec<DiscoveredWindow> {
    let my_pid = std::process::id() as pid_t;
    let ws = NSWorkspace::sharedWorkspace();
    let apps = ws.runningApplications();
    let mut out = Vec::new();
    for app in apps.iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        let pid = app.processIdentifier();
        if pid <= 0 || pid == my_pid {
            continue;
        }
        let app_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let app_name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_default();
        out.extend(enumerate_app_windows(pid, &app_id, &app_name));
    }
    out
}

/// Enumerates manageable windows for a single application PID.
pub fn enumerate_app_windows(pid: pid_t, app_id: &str, app_name: &str) -> Vec<DiscoveredWindow> {
    let app_el = AxElement::application(pid);
    let mut out = Vec::new();
    let windows = app_el.windows();
    tracing::debug!("{app_name}: {} AX window(s)", windows.len());
    for win_el in windows {
        if let Some(w) = inspect_window(pid, app_id, app_name, win_el) {
            out.push(w);
        }
    }
    out
}

/// Inspects a single AX window element and classifies it.
/// System authentication prompts: Touch ID (coreautha) and password/keychain dialogs. They're
/// short-lived modals that macOS positions itself, so tiling one only squeezes it into a column.
/// Their processes also close windows (or exit) without the usual notifications, which used to
/// leave an empty column behind.
const SYSTEM_PROMPT_APP_IDS: &[&str] = &[
    "com.apple.LocalAuthentication.UIAgent",
    "com.apple.SecurityAgent",
];

/// Ids of every window the window server knows about, on any Space and on or off screen.
/// `None` if the query fails or returns nothing, so a failure is never read as "all closed".
pub fn existing_window_ids() -> Option<HashSet<CGWindowID>> {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let raw = unsafe { CGWindowListCopyWindowInfo(kCGWindowListOptionAll, kCGNullWindowID) };
    if raw.is_null() {
        return None;
    }
    let list: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let key = CFString::from_static_string("kCGWindowNumber");
    let ids: HashSet<CGWindowID> = list
        .iter()
        .filter_map(|info| {
            info.find(&key)?
                .downcast::<CFNumber>()?
                .to_i64()
                .map(|n| n as CGWindowID)
        })
        .collect();
    (!ids.is_empty()).then_some(ids)
}

pub fn inspect_window(
    pid: pid_t,
    app_id: &str,
    app_name: &str,
    element: AxElement,
) -> Option<DiscoveredWindow> {
    if pid == std::process::id() as pid_t {
        return None;
    }
    if SYSTEM_PROMPT_APP_IDS.contains(&app_id) {
        return None;
    }
    let kind = ax::classify(&element);
    if kind == WindowKind::Ignore {
        tracing::debug!(
            "{app_name}: ignoring {:?} (role {:?}, subrole {:?})",
            element.title(),
            element.role(),
            element.subrole()
        );
        return None;
    }
    let wid = element.window_id()?;
    let frame = element.frame()?;
    if frame.size.width < 50.0 || frame.size.height < 50.0 {
        return None;
    }
    let title = element.title().unwrap_or_default();
    let is_minimized = element.is_minimized();
    let is_native_fullscreen = element.is_native_fullscreen();
    Some(DiscoveredWindow {
        wid,
        pid,
        app_id: app_id.to_string(),
        app_name: app_name.to_string(),
        title,
        frame,
        kind,
        is_minimized,
        is_native_fullscreen,
        element,
    })
}

/// Looks up `(bundle_id, localized_name)` for a running PID.
pub fn app_info_for_pid(pid: pid_t) -> (String, String) {
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        let app_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let app_name = app
            .localizedName()
            .map(|s| s.to_string())
            .unwrap_or_default();
        (app_id, app_name)
    } else {
        (String::new(), String::new())
    }
}

/// Returns the currently focused window's `(pid, CGWindowID)`, if any.
pub fn system_focused_window() -> Option<(pid_t, CGWindowID)> {
    let sys = AxElement::system_wide();
    let app = sys.element("AXFocusedApplication")?;
    let pid = app.pid()?;
    let win = app.focused_window()?;
    let wid = win.window_id()?;
    Some((pid, wid))
}

/// Whether the window macOS has focused is in native fullscreen (its own Space), such as a
/// browser playing a video fullscreen.
pub fn system_focused_window_is_native_fullscreen() -> bool {
    AxElement::system_wide()
        .element("AXFocusedApplication")
        .and_then(|app| app.focused_window())
        .is_some_and(|win| win.is_native_fullscreen())
}

const APP_NOTIFICATIONS: &[&str] = &[
    "AXWindowCreated",
    "AXUIElementDestroyed",
    "AXFocusedWindowChanged",
    "AXMainWindowChanged",
    "AXTitleChanged",
    "AXMoved",
    "AXResized",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
];

struct AxCallbackState {
    pid: pid_t,
    sender: Rc<dyn Fn(WindowEvent)>,
}

struct AppObserver {
    observer: AXObserverRef,
    app_el: AxElement,
    ctx: *mut AxCallbackState,
}

impl Drop for AppObserver {
    fn drop(&mut self) {
        unsafe {
            for &notif in APP_NOTIFICATIONS {
                let cf = ax::attr(notif);
                AXObserverRemoveNotification(
                    self.observer,
                    self.app_el.as_ptr(),
                    cf.as_concrete_TypeRef(),
                );
            }
            let src = AXObserverGetRunLoopSource(self.observer);
            if !src.is_null() {
                CFRunLoopRemoveSource(CFRunLoopGetCurrent(), src, kCFRunLoopCommonModes);
            }
            CFRelease(self.observer);
            drop(Box::from_raw(self.ctx));
        }
    }
}

/// Owns all active per-app `AXObserver`s and `NSWorkspace` notification tokens.
pub struct WindowWatcher {
    sender: Rc<dyn Fn(WindowEvent)>,
    app_observers: HashMap<pid_t, AppObserver>,
    ws_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    default_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl WindowWatcher {
    pub fn start(on_event: impl Fn(WindowEvent) + 'static) -> Self {
        let sender: Rc<dyn Fn(WindowEvent)> = Rc::new(on_event);
        let mut watcher = Self {
            sender,
            app_observers: HashMap::new(),
            ws_tokens: Vec::new(),
            default_tokens: Vec::new(),
        };
        watcher.install_workspace_observers();
        watcher.watch_all_running_apps();
        watcher
    }

    fn install_workspace_observers(&mut self) {
        let ws = NSWorkspace::sharedWorkspace();
        let ws_center = ws.notificationCenter();

        let make_app_handler = |sender: Rc<dyn Fn(WindowEvent)>, mk: fn(pid_t) -> WindowEvent| {
            RcBlock::new(move |notif: std::ptr::NonNull<NSNotification>| {
                guard("an app notification", (), || {
                    let notif = unsafe { notif.as_ref() };
                    if let Some(pid) = pid_from_workspace_notification(notif) {
                        sender(mk(pid));
                    }
                })
            })
        };

        unsafe {
            let specs: [NotificationSpec; 5] = [
                (
                    NSWorkspaceDidLaunchApplicationNotification,
                    WindowEvent::AppLaunched,
                ),
                (
                    NSWorkspaceDidTerminateApplicationNotification,
                    WindowEvent::AppTerminated,
                ),
                (
                    NSWorkspaceDidActivateApplicationNotification,
                    WindowEvent::AppActivated,
                ),
                (
                    NSWorkspaceDidHideApplicationNotification,
                    WindowEvent::AppHidden,
                ),
                (
                    NSWorkspaceDidUnhideApplicationNotification,
                    WindowEvent::AppUnhidden,
                ),
            ];
            for (name, mk) in specs {
                let block = make_app_handler(Rc::clone(&self.sender), mk);
                let token = ws_center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    None,
                    &block,
                );
                self.ws_tokens.push(token);
            }

            let space_sender = Rc::clone(&self.sender);
            let space_block = RcBlock::new(move |_notif: std::ptr::NonNull<NSNotification>| {
                guard("the Space-changed notification", (), || {
                    space_sender(WindowEvent::SpaceChanged)
                });
            });
            let space_token = ws_center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceActiveSpaceDidChangeNotification),
                None,
                None,
                &space_block,
            );
            self.ws_tokens.push(space_token);

            let default_center = NSNotificationCenter::defaultCenter();
            let sender = Rc::clone(&self.sender);
            let screen_block = RcBlock::new(move |_notif: std::ptr::NonNull<NSNotification>| {
                guard("the displays-changed notification", (), || {
                    sender(WindowEvent::DisplaysChanged)
                });
            });
            let screen_token = default_center.addObserverForName_object_queue_usingBlock(
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
                None,
                &screen_block,
            );
            self.default_tokens.push(screen_token);
        }
    }

    pub fn watch_all_running_apps(&mut self) {
        let ws = NSWorkspace::sharedWorkspace();
        for app in ws.runningApplications().iter() {
            if app.activationPolicy() == NSApplicationActivationPolicy::Regular {
                let pid = app.processIdentifier();
                if pid > 0 {
                    self.watch_app(pid);
                }
            }
        }
    }

    pub fn watch_app(&mut self, pid: pid_t) {
        if self.app_observers.contains_key(&pid) || pid <= 0 || pid == std::process::id() as pid_t {
            return;
        }
        let mut observer: AXObserverRef = ptr::null();
        let err = unsafe { AXObserverCreate(pid, ax_observer_callback, &mut observer) };
        if err != kAXErrorSuccess || observer.is_null() {
            tracing::debug!("AXObserverCreate failed for pid {pid}: err={err}");
            return;
        }

        let app_el = AxElement::application(pid);
        let ctx = Box::into_raw(Box::new(AxCallbackState {
            pid,
            sender: Rc::clone(&self.sender),
        }));

        unsafe {
            for &notif in APP_NOTIFICATIONS {
                let cf = ax::attr(notif);
                let e = AXObserverAddNotification(
                    observer,
                    app_el.as_ptr(),
                    cf.as_concrete_TypeRef(),
                    ctx as *mut c_void,
                );
                if e != kAXErrorSuccess && e != kAXErrorNotificationAlreadyRegistered {
                    tracing::trace!("AXObserverAddNotification({notif}) pid={pid}: err={e}");
                }
            }
            let src = AXObserverGetRunLoopSource(observer);
            if !src.is_null() {
                CFRunLoopAddSource(CFRunLoopGetCurrent(), src, kCFRunLoopCommonModes);
            }
        }

        self.app_observers.insert(
            pid,
            AppObserver {
                observer,
                app_el,
                ctx,
            },
        );
    }

    pub fn unwatch_app(&mut self, pid: pid_t) {
        self.app_observers.remove(&pid);
    }
}

impl Drop for WindowWatcher {
    fn drop(&mut self) {
        let ws_center = NSWorkspace::sharedWorkspace().notificationCenter();
        for token in self.ws_tokens.drain(..) {
            let obj: &objc2::runtime::AnyObject = token.as_ref();
            unsafe { ws_center.removeObserver(obj) };
        }
        let default_center = NSNotificationCenter::defaultCenter();
        for token in self.default_tokens.drain(..) {
            let obj: &objc2::runtime::AnyObject = token.as_ref();
            unsafe { default_center.removeObserver(obj) };
        }
        self.app_observers.clear();
    }
}

fn pid_from_workspace_notification(notif: &NSNotification) -> Option<pid_t> {
    let info = notif.userInfo()?;
    let key = unsafe { NSWorkspaceApplicationKey };
    let val = info.objectForKey(key)?;
    let app = val.downcast::<NSRunningApplication>().ok()?;
    let pid = app.processIdentifier();
    (pid > 0).then_some(pid)
}

unsafe extern "C" fn ax_observer_callback(
    _observer: AXObserverRef,
    element: AXUIElementRef,
    notification: CFStringRef,
    refcon: *mut c_void,
) {
    if refcon.is_null() || element.is_null() || notification.is_null() {
        return;
    }
    let state = unsafe { &*(refcon as *const AxCallbackState) };
    super::guard::guard("an Accessibility notification", (), || unsafe {
        ax_notification(state, element, notification)
    });
}

unsafe fn ax_notification(
    state: &AxCallbackState,
    element: AXUIElementRef,
    notification: CFStringRef,
) {
    let Some(el) = (unsafe { AxElement::from_get(element) }) else {
        return;
    };
    let name = unsafe { CFString::wrap_under_get_rule(notification) }.to_string();

    let ev = match name.as_str() {
        "AXWindowCreated" => WindowEvent::WindowCreated {
            pid: state.pid,
            element: el,
        },
        "AXUIElementDestroyed" => WindowEvent::WindowDestroyed {
            pid: state.pid,
            wid: el.window_id(),
            element: el,
        },
        "AXFocusedWindowChanged" | "AXMainWindowChanged" => WindowEvent::FocusedWindowChanged {
            pid: state.pid,
            element: el,
        },
        "AXTitleChanged" => WindowEvent::TitleChanged {
            pid: state.pid,
            element: el,
        },
        "AXMoved" | "AXResized" => WindowEvent::MovedOrResized {
            pid: state.pid,
            element: el,
        },
        "AXWindowMiniaturized" => WindowEvent::Minimized {
            pid: state.pid,
            element: el,
            minimized: true,
        },
        "AXWindowDeminiaturized" => WindowEvent::Minimized {
            pid: state.pid,
            element: el,
            minimized: false,
        },
        _ => return,
    };

    (state.sender)(ev);
}

#[cfg(test)]
mod tests {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;

    use super::*;

    /// Needs a logged-in GUI session, so it doesn't run in CI: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn existing_window_ids_includes_on_screen_windows() {
        let all = existing_window_ids().expect("window server query failed");
        let on_screen = unsafe {
            CFArray::<CFType>::wrap_under_create_rule(CGWindowListCopyWindowInfo(
                kCGWindowListOptionOnScreenOnly,
                kCGNullWindowID,
            ))
        };
        assert!(!on_screen.is_empty());
        assert!(all.len() >= on_screen.len() as usize);
    }
}
