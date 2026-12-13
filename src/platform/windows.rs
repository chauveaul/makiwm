//! Window discovery and live `AXObserver` + `NSWorkspace` event subscriptions.
//!
//! Discovers all manageable windows across running regular applications, attaches per-PID
//! `AXObserver`s to the main `CFRunLoop`, and watches `NSWorkspace` notifications for app launch,
//! termination, activation, hiding, and screen parameter changes.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr;
use std::rc::Rc;
use std::time::{Duration, Instant};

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
    enumerate_windows(|_| false).windows
}

/// The result of asking every regular app for its windows.
#[derive(Debug, Default)]
pub struct Enumeration {
    pub windows: Vec<DiscoveredWindow>,
    /// Apps that didn't answer in time, so their windows may be missing.
    pub unanswered: Vec<pid_t>,
}

/// Like [`enumerate_all_windows`], but skips the apps `skip` names (ones known not to answer,
/// which would each cost the main thread a full timeout) and reports the apps that didn't
/// answer this time.
pub fn enumerate_windows(skip: impl Fn(pid_t) -> bool) -> Enumeration {
    let my_pid = std::process::id() as pid_t;
    let ws = NSWorkspace::sharedWorkspace();
    let apps = ws.runningApplications();
    let mut out = Enumeration::default();
    for app in apps.iter() {
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            continue;
        }
        let Some(pid) = resolve_pid(&app) else {
            continue;
        };
        if pid == my_pid || skip(pid) {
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
        match enumerate_app_windows(pid, &app_id, &app_name) {
            Some(windows) => out.windows.extend(windows),
            None => out.unanswered.push(pid),
        }
    }
    out
}

/// How long to wait for an app's answer while setting it up. An app that doesn't answer
/// accessibility requests (busy or hung) otherwise holds up each call for the system default
/// (1.5 s or more), and there are a dozen calls per app.
const SETUP_TIMEOUT: f32 = 0.25;

/// First wait before retrying an app that didn't answer; doubles up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Timeout of the single call that checks whether an app answers again before retrying it,
/// so a still-hung app costs the main thread at most this long per retry (well below the 100 ms
/// slow-handler threshold).
const PROBE_TIMEOUT: f32 = 0.04;

/// Enumerates manageable windows for a single application PID. `None` if the app didn't
/// answer in time (busy, hung or napping), so its windows are unknown rather than absent.
pub fn enumerate_app_windows(
    pid: pid_t,
    app_id: &str,
    app_name: &str,
) -> Option<Vec<DiscoveredWindow>> {
    let app_el = AxElement::application(pid);
    app_el.set_timeout(SETUP_TIMEOUT);
    let mut out = Vec::new();
    let mut windows = match app_el.try_elements("AXWindows") {
        Ok(windows) => windows,
        Err(err) if err == kAXErrorCannotComplete => {
            tracing::info!("{app_name} (pid {pid}) didn't answer for its windows; retrying later");
            return None;
        }
        Err(_) => Vec::new(),
    };
    if windows.is_empty() {
        // Some apps (Discord's Electron build) leave AXWindows empty but still expose their
        // window as the main or focused window.
        for el in [app_el.element("AXMainWindow"), app_el.focused_window()]
            .into_iter()
            .flatten()
        {
            if !windows.iter().any(|w| w.window_id() == el.window_id()) {
                windows.push(el);
            }
        }
    }
    tracing::debug!("{app_name}: {} AX window(s)", windows.len());
    for win_el in windows {
        if let Some(w) = inspect_window(pid, app_id, app_name, win_el) {
            out.push(w);
        }
    }
    Some(out)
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

/// Reads a single window's live WindowServer bounds in global CoreGraphics coordinates
/// without sending an Accessibility IPC into the owning app (typically < 0.05 ms).
pub fn window_bounds(wid: CGWindowID) -> Option<CGRect> {
    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let raw = unsafe { CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, wid) };
    if raw.is_null() {
        return None;
    }
    let list: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let info = list.get(0)?;
    let bounds_key = CFString::from_static_string("kCGWindowBounds");
    let bounds_val = info.find(&bounds_key)?.downcast::<CFDictionary>()?;
    let bounds: CFDictionary<CFString, CFType> =
        unsafe { CFDictionary::wrap_under_get_rule(bounds_val.as_concrete_TypeRef()) };

    let read_f64 = |name: &'static str| -> Option<f64> {
        let key = CFString::from_static_string(name);
        bounds.find(&key)?.downcast::<CFNumber>()?.to_f64()
    };
    Some(CGRect::new(
        read_f64("X")?,
        read_f64("Y")?,
        read_f64("Width")?,
        read_f64("Height")?,
    ))
}

/// Reads a single window's live WindowServer opacity (`kCGWindowAlpha`, `0.0..=1.0`) without
/// sending an Accessibility IPC into the owning app.
pub fn window_alpha(wid: CGWindowID) -> Option<f32> {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let raw = unsafe { CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, wid) };
    if raw.is_null() {
        return None;
    }
    let list: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let info = list.get(0)?;
    let key = CFString::from_static_string("kCGWindowAlpha");
    info.find(&key)?
        .downcast::<CFNumber>()?
        .to_f64()
        .map(|a| a as f32)
}

/// A window of a regular app that sits on another macOS Space (desktop): no display shows it,
/// and makiwm can't place it without moving it onto the shown desktop first.
#[derive(Debug, Clone)]
pub struct OtherSpaceWindow {
    pub wid: CGWindowID,
    pub pid: pid_t,
    pub app_name: String,
    /// True when the window sits on another regular user desktop (Space type 0), as opposed to a
    /// native macOS full-screen Space. Only user-desktop windows are pulled onto the current
    /// desktop when the Dock plug-in supports `MoveWindowToSpace` (MAKI-69).
    pub on_user_desktop: bool,
}

/// Finds normal-level windows of regular, visible apps whose Spaces are all ones no display
/// currently shows. Windows on every Space, minimized windows and ordered-out helper windows
/// don't count. Empty if SkyLight's Space functions aren't available.
pub fn windows_on_other_spaces() -> Vec<OtherSpaceWindow> {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let Some(current) = current_spaces() else {
        return Vec::new();
    };
    let user_desktops = user_desktop_space_ids();
    let raw = unsafe { CGWindowListCopyWindowInfo(kCGWindowListOptionAll, kCGNullWindowID) };
    if raw.is_null() {
        return Vec::new();
    }
    let list: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let number = |info: &CFDictionary<CFString, CFType>, key: &'static str| -> Option<f64> {
        info.find(CFString::from_static_string(key))?
            .downcast::<CFNumber>()?
            .to_f64()
    };
    let bounds_key = CFString::from_static_string("kCGWindowBounds");

    // App name per pid for regular, visible apps; looked up only for candidate windows.
    let mut apps: HashMap<pid_t, Option<String>> = HashMap::new();
    let mut out = Vec::new();
    for info in list.iter() {
        let (Some(wid), Some(pid), Some(layer)) = (
            number(&info, "kCGWindowNumber"),
            number(&info, "kCGWindowOwnerPID"),
            number(&info, "kCGWindowLayer"),
        ) else {
            continue;
        };
        let (wid, pid) = (wid as CGWindowID, pid as pid_t);
        if layer != 0.0 || number(&info, "kCGWindowAlpha") == Some(0.0) {
            continue;
        }
        // Tiny windows are helpers, not something to bring over.
        let big_enough = info
            .find(&bounds_key)
            .and_then(|b| b.downcast::<CFDictionary>())
            .map(|b| {
                let b: CFDictionary<CFString, CFType> =
                    unsafe { CFDictionary::wrap_under_get_rule(b.as_concrete_TypeRef()) };
                number(&b, "Width").unwrap_or(0.0) >= 100.0
                    && number(&b, "Height").unwrap_or(0.0) >= 100.0
            })
            .unwrap_or(false);
        if !big_enough {
            continue;
        }
        let spaces = window_spaces(wid);
        if !is_on_other_space(&spaces, &current) {
            continue;
        }
        let on_user_desktop = spaces.iter().any(|s| user_desktops.contains(s));
        let app_name = apps.entry(pid).or_insert_with(|| {
            let app = running_app_for_pid(pid)?;
            (app.activationPolicy() == NSApplicationActivationPolicy::Regular && !app.isHidden())
                .then(|| {
                    app.localizedName()
                        .map(|s| s.to_string())
                        .unwrap_or_default()
                })
        });
        if let Some(app_name) = app_name {
            out.push(OtherSpaceWindow {
                wid,
                pid,
                app_name: app_name.clone(),
                on_user_desktop,
            });
        }
    }
    out.sort_by(|a, b| a.app_name.cmp(&b.app_name).then(a.wid.cmp(&b.wid)));
    out
}

/// On another Space: it belongs to some Space (ordered-out windows belong to none), and none
/// of them is shown right now (windows on every Space list the current one too).
fn is_on_other_space(window_spaces: &[u64], current: &HashSet<u64>) -> bool {
    !window_spaces.is_empty() && !window_spaces.iter().any(|s| current.contains(s))
}

/// True when macOS has `wid` on a desktop that isn't shown right now.
pub fn is_window_on_other_space(wid: CGWindowID) -> bool {
    current_spaces().is_some_and(|current| is_on_other_space(&window_spaces(wid), &current))
}

/// True when every display shows a regular desktop (not a full-screen app or another special
/// Space). Only then is "on another desktop" meaningful for tiled windows.
pub fn shown_spaces_are_desktops() -> bool {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let sl = skylight();
    let (Some(conn), Some(copy)) = (sl.main_connection_id, sl.copy_managed_display_spaces) else {
        return false;
    };
    let raw = unsafe { copy(conn()) };
    if raw.is_null() {
        return false;
    }
    let displays: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let current_key = CFString::from_static_string("Current Space");
    let type_key = CFString::from_static_string("type");
    !displays.is_empty()
        && displays.iter().all(|d| {
            d.find(&current_key)
                .and_then(|c| c.downcast::<CFDictionary>())
                .and_then(|c| {
                    let c: CFDictionary<CFString, CFType> =
                        unsafe { CFDictionary::wrap_under_get_rule(c.as_concrete_TypeRef()) };
                    c.find(&type_key)?.downcast::<CFNumber>()?.to_i64()
                })
                == Some(0)
        })
}

/// The largest number of desktops (regular Spaces, not full-screen apps) on any display.
pub fn max_desktops_per_display() -> usize {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let sl = skylight();
    let (Some(conn), Some(copy)) = (sl.main_connection_id, sl.copy_managed_display_spaces) else {
        return 0;
    };
    let raw = unsafe { copy(conn()) };
    if raw.is_null() {
        return 0;
    }
    let displays: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let spaces_key = CFString::from_static_string("Spaces");
    let type_key = CFString::from_static_string("type");
    displays
        .iter()
        .filter_map(|d| {
            let spaces = d.find(&spaces_key)?.downcast::<CFArray>()?;
            let spaces: CFArray<CFDictionary<CFString, CFType>> =
                unsafe { CFArray::wrap_under_get_rule(spaces.as_concrete_TypeRef()) };
            Some(
                spaces
                    .iter()
                    .filter(|s| {
                        s.find(&type_key)
                            .and_then(|t| t.downcast::<CFNumber>())
                            .and_then(|t| t.to_i64())
                            == Some(0)
                    })
                    .count(),
            )
        })
        .max()
        .unwrap_or(0)
}

/// Tells the user once that makiwm works on a single desktop when they have several.
pub fn notify_multiple_desktops_once(count: usize) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let marker = std::path::PathBuf::from(home)
        .join("Library/Application Support/makiwm/multiple-desktops-notice");
    if marker.exists() {
        return;
    }
    if let Some(dir) = marker.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&marker, b"");
    let script = format!(
        "display notification \"You have {count} desktops. makiwm's workspaces replace them: \
         remove the extra desktops in Mission Control and their windows move to the one \
         left. Windows on other desktops aren't tiled.\" with title \"makiwm\""
    );
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .spawn();
}

/// Managed Space ID of the currently shown regular desktop (type 0) on the primary display.
/// Returns `None` if SkyLight isn't available or the shown Space is a full-screen app.
pub fn active_desktop_space_id() -> Option<u64> {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let sl = skylight();
    let (conn, copy) = (sl.main_connection_id?, sl.copy_managed_display_spaces?);
    let raw = unsafe { copy(conn()) };
    if raw.is_null() {
        return None;
    }
    let displays: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let current_key = CFString::from_static_string("Current Space");
    let id_key = CFString::from_static_string("ManagedSpaceID");
    let type_key = CFString::from_static_string("type");
    displays.iter().find_map(|d| {
        let cur = d.find(&current_key)?.downcast::<CFDictionary>()?;
        let cur: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(cur.as_concrete_TypeRef()) };
        if cur.find(&type_key)?.downcast::<CFNumber>()?.to_i64() != Some(0) {
            return None;
        }
        cur.find(&id_key)?
            .downcast::<CFNumber>()?
            .to_i64()
            .map(|id| id as u64)
    })
}

/// All regular user desktop Space IDs (type 0) across all displays, excluding native full-screen
/// Spaces (type 4).
fn user_desktop_space_ids() -> HashSet<u64> {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let sl = skylight();
    let (Some(conn), Some(copy)) = (sl.main_connection_id, sl.copy_managed_display_spaces) else {
        return HashSet::new();
    };
    let raw = unsafe { copy(conn()) };
    if raw.is_null() {
        return HashSet::new();
    }
    let displays: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let spaces_key = CFString::from_static_string("Spaces");
    let id_key = CFString::from_static_string("ManagedSpaceID");
    let type_key = CFString::from_static_string("type");
    let mut ids = HashSet::new();
    for d in displays.iter() {
        let Some(spaces) = d.find(&spaces_key).and_then(|s| s.downcast::<CFArray>()) else {
            continue;
        };
        let spaces: CFArray<CFDictionary<CFString, CFType>> =
            unsafe { CFArray::wrap_under_get_rule(spaces.as_concrete_TypeRef()) };
        for s in spaces.iter() {
            let is_user_desktop = s
                .find(&type_key)
                .and_then(|t| t.downcast::<CFNumber>())
                .and_then(|t| t.to_i64())
                == Some(0);
            if !is_user_desktop {
                continue;
            }
            if let Some(id) = s
                .find(&id_key)
                .and_then(|n| n.downcast::<CFNumber>())
                .and_then(|n| n.to_i64())
            {
                ids.insert(id as u64);
            }
        }
    }
    ids
}

/// The Spaces the displays currently show.
fn current_spaces() -> Option<HashSet<u64>> {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;

    let sl = skylight();
    let (conn, copy) = (sl.main_connection_id?, sl.copy_managed_display_spaces?);
    let raw = unsafe { copy(conn()) };
    if raw.is_null() {
        return None;
    }
    let displays: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_create_rule(raw) };
    let current_key = CFString::from_static_string("Current Space");
    let id_key = CFString::from_static_string("ManagedSpaceID");
    let ids: HashSet<u64> = displays
        .iter()
        .filter_map(|d| {
            let cur = d.find(&current_key)?.downcast::<CFDictionary>()?;
            let cur: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(cur.as_concrete_TypeRef()) };
            cur.find(&id_key)?.downcast::<CFNumber>()?.to_i64()
        })
        .map(|id| id as u64)
        .collect();
    (!ids.is_empty()).then_some(ids)
}

fn window_spaces(wid: CGWindowID) -> Vec<u64> {
    use core_foundation::array::CFArray;
    use core_foundation::base::TCFType;
    use core_foundation::number::CFNumber;

    let sl = skylight();
    let (Some(conn), Some(copy)) = (sl.main_connection_id, sl.copy_spaces_for_windows) else {
        return Vec::new();
    };
    let ids = CFArray::from_CFTypes(&[CFNumber::from(wid as i64)]);
    // 0x7: every kind of Space.
    let spaces = unsafe { copy(conn(), 0x7, ids.as_concrete_TypeRef()) };
    if spaces.is_null() {
        return Vec::new();
    }
    let spaces: CFArray<CFNumber> = unsafe { CFArray::wrap_under_create_rule(spaces) };
    spaces
        .iter()
        .filter_map(|n| n.to_i64())
        .map(|n| n as u64)
        .collect()
}

/// Logs why `inspect_window` turned an element down. Menus, popovers and helper windows are
/// turned down all the time, so those stay at debug. A standard app window being turned down
/// is what makes a window go missing from the layout and the switcher, so that's logged at
/// info, once per window.
fn log_rejected(element: &AxElement, app_name: &str, why: &str, standard: bool) {
    static LOGGED: std::sync::OnceLock<std::sync::Mutex<HashSet<CGWindowID>>> =
        std::sync::OnceLock::new();
    let wid = element.window_id();
    let first_time = standard
        && wid.is_some_and(|wid| {
            let mut logged = LOGGED
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if logged.len() > 4096 {
                logged.clear();
            }
            logged.insert(wid)
        });
    if first_time {
        tracing::info!(
            "{app_name}: not managing window {} {:?}: {why}",
            wid.unwrap_or_default(),
            element.title().unwrap_or_default()
        );
    } else {
        tracing::debug!(
            "{app_name}: ignoring {:?} (role {:?}, subrole {:?}): {why}",
            element.title(),
            element.role(),
            element.subrole()
        );
    }
}

pub fn inspect_window(
    pid: pid_t,
    app_id: &str,
    app_name: &str,
    element: AxElement,
) -> Option<DiscoveredWindow> {
    try_inspect_window(pid, app_id, app_name, element).ok()
}

/// Why [`try_inspect_window`] turned a window down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// It isn't a window makiwm manages, and won't become one.
    Final,
    /// It may not be ready yet (no subrole, no frame, still tiny, position locked): worth
    /// looking at again shortly (MAKI-58).
    NotReady,
}

/// Like [`inspect_window`], but says whether a rejected window is worth checking again.
pub fn try_inspect_window(
    pid: pid_t,
    app_id: &str,
    app_name: &str,
    element: AxElement,
) -> Result<DiscoveredWindow, Rejection> {
    if pid == std::process::id() as pid_t {
        return Err(Rejection::Final);
    }
    if SYSTEM_PROMPT_APP_IDS.contains(&app_id) {
        return Err(Rejection::Final);
    }
    // Cap per-window AX calls so a busy or napping app can't stall a mover thread for macOS's
    // default messaging timeout.
    element.set_timeout(0.5);
    let class = ax::classify(&element);
    let kind = class.kind;
    if kind == WindowKind::Ignore {
        log_rejected(&element, app_name, class.why, class.standard);
        return Err(if class.may_settle() {
            Rejection::NotReady
        } else {
            Rejection::Final
        });
    }
    let Some(wid) = element.window_id() else {
        log_rejected(&element, app_name, "it has no window id", class.standard);
        return Err(Rejection::NotReady);
    };
    let Some(frame) = element.frame() else {
        log_rejected(
            &element,
            app_name,
            "its frame can't be read",
            class.standard,
        );
        return Err(Rejection::NotReady);
    };
    if frame.size.width < 50.0 || frame.size.height < 50.0 {
        log_rejected(&element, app_name, "smaller than 50×50", class.standard);
        return Err(Rejection::NotReady);
    }
    let title = element.title().unwrap_or_default();
    let is_minimized = element.is_minimized();
    let is_native_fullscreen = element.is_native_fullscreen();
    Ok(DiscoveredWindow {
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
    if let Some(app) = running_app_for_pid(pid) {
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

/// Unhides an app hidden with Cmd+H (MAKI-57). Returns whether macOS accepted the request.
pub fn unhide_app(pid: pid_t) -> bool {
    running_app_for_pid(pid).is_some_and(|app| app.unhide())
}

/// Whether the app is hidden (Cmd+H).
pub fn app_is_hidden(pid: pid_t) -> bool {
    running_app_for_pid(pid).is_some_and(|app| app.isHidden())
}

/// The `NSRunningApplication` for a pid, including apps LaunchServices lists without a pid
/// (see [`resolve_pid`]), which `runningApplicationWithProcessIdentifier` can't find.
fn running_app_for_pid(pid: pid_t) -> Option<Retained<NSRunningApplication>> {
    if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
        return Some(app);
    }
    let exe = executable_path(pid)?;
    NSWorkspace::sharedWorkspace()
        .runningApplications()
        .iter()
        .find(|app| {
            app.processIdentifier() <= 0
                && app_executable(app)
                    .and_then(|p| std::fs::canonicalize(p).ok())
                    .is_some_and(|p| p == exe)
        })
}

/// The real pid of a running app. NSWorkspace normally knows it, but some apps start through a
/// launcher that runs the real binary from elsewhere (Discord: `/Applications/Discord.app`
/// starts `~/Library/Application Support/discord/app-*/Discord.app`), and LaunchServices then
/// lists them with pid -1. Find the process running the app's executable instead.
fn resolve_pid(app: &NSRunningApplication) -> Option<pid_t> {
    let pid = app.processIdentifier();
    if pid > 0 {
        return Some(pid);
    }
    let exe = std::fs::canonicalize(app_executable(app)?).ok()?;
    let found = all_pids()
        .into_iter()
        .find(|&pid| executable_path(pid).is_some_and(|p| p == exe));
    tracing::debug!(
        "NSWorkspace has no pid for {}; found {found:?}",
        exe.display()
    );
    found
}

fn app_executable(app: &NSRunningApplication) -> Option<std::path::PathBuf> {
    Some(app.executableURL()?.path()?.to_string().into())
}

fn all_pids() -> Vec<pid_t> {
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    // Room for processes started between the two calls.
    let mut pids = vec![0 as pid_t; count as usize + 64];
    let size = (pids.len() * std::mem::size_of::<pid_t>()) as libc::c_int;
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(count.max(0) as usize);
    pids.retain(|&pid| pid > 0);
    pids
}

/// The resolved path of the executable a process is running.
fn executable_path(pid: pid_t) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    buf.truncate(len as usize);
    Some(std::ffi::OsString::from_vec(buf).into())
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
    /// Apps that didn't answer when we tried to observe them: when to retry, and the wait after.
    unresponsive: HashMap<pid_t, (Instant, Duration)>,
    ws_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    default_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl WindowWatcher {
    pub fn start(on_event: impl Fn(WindowEvent) + 'static) -> Self {
        let sender: Rc<dyn Fn(WindowEvent)> = Rc::new(on_event);
        let mut watcher = Self {
            sender,
            app_observers: HashMap::new(),
            unresponsive: HashMap::new(),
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
                if let Some(pid) = resolve_pid(&app) {
                    self.watch_app(pid);
                }
            }
        }
    }

    /// Starts observing an app's windows. Returns false if the app didn't answer; it's then
    /// retried by [`Self::retry_unresponsive`].
    pub fn watch_app(&mut self, pid: pid_t) -> bool {
        if self.app_observers.contains_key(&pid) || pid <= 0 || pid == std::process::id() as pid_t {
            return true;
        }
        let mut observer: AXObserverRef = ptr::null();
        let err = unsafe { AXObserverCreate(pid, ax_observer_callback, &mut observer) };
        if err != kAXErrorSuccess || observer.is_null() {
            tracing::debug!("AXObserverCreate failed for pid {pid}: err={err}");
            return true;
        }

        let app_el = AxElement::application(pid);
        app_el.set_timeout(SETUP_TIMEOUT);
        let ctx = Box::into_raw(Box::new(AxCallbackState {
            pid,
            sender: Rc::clone(&self.sender),
        }));

        let mut timed_out = 0;
        unsafe {
            for &notif in APP_NOTIFICATIONS {
                let cf = ax::attr(notif);
                let e = AXObserverAddNotification(
                    observer,
                    app_el.as_ptr(),
                    cf.as_concrete_TypeRef(),
                    ctx as *mut c_void,
                );
                if e == kAXErrorCannotComplete {
                    timed_out += 1;
                    if timed_out == 2 {
                        // Not answering: don't wait out the remaining notifications.
                        break;
                    }
                } else if e != kAXErrorSuccess && e != kAXErrorNotificationAlreadyRegistered {
                    tracing::trace!("AXObserverAddNotification({notif}) pid={pid}: err={e}");
                }
            }
        }
        if timed_out > 0 {
            unsafe {
                drop(Box::from_raw(ctx));
                CFRelease(observer);
            }
            let wait = self
                .unresponsive
                .get(&pid)
                .map_or(RETRY_FIRST, |&(_, last)| (last * 2).min(RETRY_MAX));
            tracing::debug!(
                "pid {pid} isn't answering accessibility requests; retrying in {wait:?}"
            );
            self.unresponsive.insert(pid, (Instant::now() + wait, wait));
            return false;
        }
        self.unresponsive.remove(&pid);
        // Back to the default timeout for everything else done with this element.
        app_el.set_timeout(0.0);
        unsafe {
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
        true
    }

    /// Retries the apps that didn't answer earlier and are due. Returns the ones now watched,
    /// so their windows can be adopted.
    pub fn retry_unresponsive(&mut self) -> Vec<pid_t> {
        let now = Instant::now();
        // Probe at most one unresponsive app per tick so several hung apps never stack up on
        // the main thread.
        let due: Vec<pid_t> = self
            .unresponsive
            .iter()
            .filter(|(_, &(at, _))| at <= now)
            .map(|(&pid, _)| pid)
            .take(1)
            .collect();
        let mut ready = Vec::new();
        for pid in due {
            if unsafe { libc::kill(pid, 0) } != 0 {
                self.unresponsive.remove(&pid);
                continue;
            }
            let app_el = AxElement::application(pid);
            app_el.set_timeout(PROBE_TIMEOUT);
            if app_el.copy_attr("AXRole") == Err(kAXErrorCannotComplete) {
                let wait = self.unresponsive[&pid].1;
                let wait = (wait * 2).min(RETRY_MAX);
                self.unresponsive.insert(pid, (now + wait, wait));
                continue;
            }
            if self.app_observers.contains_key(&pid) {
                // Observed already; it only missed a window scan.
                self.unresponsive.remove(&pid);
                tracing::info!("pid {pid} answers accessibility requests again");
                ready.push(pid);
                continue;
            }
            if self.watch_app(pid) {
                tracing::info!("pid {pid} answers accessibility requests again; watching it");
                ready.push(pid);
            }
        }
        ready
    }

    /// Whether `pid` didn't answer recently and is waiting for [`Self::retry_unresponsive`].
    /// Window scans skip it so they don't wait out its timeout again.
    pub fn is_unresponsive(&self, pid: pid_t) -> bool {
        self.unresponsive.contains_key(&pid)
    }

    /// Records that `pid` didn't answer a window scan. [`Self::retry_unresponsive`] checks it
    /// again later (backing off), and reports it once it answers so its windows get adopted.
    pub fn mark_unresponsive(&mut self, pid: pid_t) {
        if self.unresponsive.contains_key(&pid) {
            return;
        }
        self.unresponsive
            .insert(pid, (Instant::now() + RETRY_FIRST, RETRY_FIRST));
    }

    pub fn unwatch_app(&mut self, pid: pid_t) {
        self.unresponsive.remove(&pid);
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

/// Tracks windows sitting on other macOS Spaces (desktops) so the daemon stops moving managed
/// ones until their desktop is shown and logs/notifies about unmanaged ones once.
#[derive(Default)]
pub struct OtherSpacesTracker {
    pub managed: HashSet<u64>,
    unmanaged: Vec<CGWindowID>,
}

impl OtherSpacesTracker {
    pub fn refresh(&mut self, is_managed: impl Fn(u64) -> bool, at_startup: bool) -> bool {
        let others = windows_on_other_spaces();
        let (managed, unmanaged): (Vec<_>, Vec<_>) =
            others.into_iter().partition(|w| is_managed(w.wid as u64));

        let managed_ids: HashSet<u64> = managed.iter().map(|w| w.wid as u64).collect();
        let changed = managed_ids != self.managed;
        if changed && !managed.is_empty() {
            tracing::info!(
                "not moving {} managed window(s) that macOS has on other desktops: {}",
                managed.len(),
                describe_other_space_windows(&managed)
            );
        }
        self.managed = managed_ids;

        let unmanaged_ids: Vec<CGWindowID> = unmanaged.iter().map(|w| w.wid).collect();
        if unmanaged_ids != self.unmanaged {
            if !unmanaged.is_empty() {
                tracing::info!(
                    "{} window(s) on other desktops aren't managed until you switch there: {}",
                    unmanaged.len(),
                    describe_other_space_windows(&unmanaged)
                );
            }
            self.unmanaged = unmanaged_ids;
        }
        if at_startup && !unmanaged.is_empty() {
            notify_other_spaces_once(unmanaged.len());
        }
        changed
    }
}

fn describe_other_space_windows(windows: &[OtherSpaceWindow]) -> String {
    let mut names: Vec<&str> = windows.iter().map(|w| w.app_name.as_str()).collect();
    names.dedup();
    names.join(", ")
}

fn notify_other_spaces_once(count: usize) {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let marker = std::path::PathBuf::from(home)
        .join("Library/Application Support/makiwm/other-spaces-notice");
    if marker.exists() {
        return;
    }
    if let Some(dir) = marker.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&marker, b"");
    let script = format!(
        "display notification \"{count} window(s) are on other desktops. makiwm tiles the desktop \
         you're on: switch to a desktop to tile its windows, or move them here in Mission \
         Control.\" with title \"makiwm\""
    );
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .spawn();
}

fn pid_from_workspace_notification(notif: &NSNotification) -> Option<pid_t> {
    let info = notif.userInfo()?;
    let key = unsafe { NSWorkspaceApplicationKey };
    let val = info.objectForKey(key)?;
    let app = val.downcast::<NSRunningApplication>().ok()?;
    resolve_pid(&app)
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

    /// Reads the real desktops: `cargo test -- --ignored live_desktop_queries --nocapture`.
    #[test]
    #[ignore]
    fn live_desktop_queries() {
        let desktops = max_desktops_per_display();
        let shown = shown_spaces_are_desktops();
        println!("desktops per display: {desktops}, shown Space is a desktop: {shown}");
        assert!(desktops >= 1);
        for w in windows_on_other_spaces() {
            assert!(
                is_window_on_other_space(w.wid),
                "{} ({})",
                w.app_name,
                w.wid
            );
        }
    }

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

    /// Lists windows on other Spaces on this machine. Ignored by default: it depends on what's
    /// open. `cargo test -- --ignored other_spaces --nocapture`
    #[test]
    #[ignore]
    fn lists_windows_on_other_spaces() {
        // The first call loads SkyLight and warms up the window server connection.
        windows_on_other_spaces();
        let started = std::time::Instant::now();
        let found = windows_on_other_spaces();
        eprintln!("{} window(s) in {:?}", found.len(), started.elapsed());
        for w in &found {
            eprintln!("  {} window {}", w.app_name, w.wid);
        }
    }

    #[test]
    fn other_space_means_no_current_space() {
        let current: HashSet<u64> = [13].into();
        assert!(is_on_other_space(&[6], &current));
        assert!(!is_on_other_space(&[13], &current));
        // On every Space: lists the current one too.
        assert!(!is_on_other_space(&[6, 13], &current));
        // Ordered out: no Space at all.
        assert!(!is_on_other_space(&[], &current));
    }
}
