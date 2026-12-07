//! Trackpad 3-finger and 4-finger swipe gesture recognition via macOS `MultitouchSupport.framework`.
//!
//! Lazily resolved via `dlopen`/`dlsym` so a missing framework never prevents makiwm from running.
//! - **3-finger horizontal swipe** → niri horizontal column scrolling (`view_offset_gesture_*`)
//! - **3-finger swipe up**         → toggle Overview (same as `Mod+O`)
//! - **3-finger swipe down**       → close Overview (if open)
//! - **4-finger vertical swipe**   → niri workspace switch (`workspace_switch_gesture_*`)
//!
//! Tip: Disable conflicting macOS 3-finger Mission Control / App Exposé gestures in
//! System Settings → Trackpad → More Gestures so macOS doesn't also open Mission Control.

use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation_sys::base::CFRelease;

use super::RunLoopWaker;

/// High-level gesture events delivered to the daemon's main `CFRunLoop`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GestureEvent {
    ViewOffsetBegin,
    ViewOffsetUpdate {
        delta_x: f64,
        timestamp: Duration,
    },
    ViewOffsetEnd,

    WorkspaceBegin,
    WorkspaceUpdate {
        delta_y: f64,
        timestamp: Duration,
    },
    WorkspaceEnd,

    /// Discrete 3-finger swipe up: triggers `toggle-overview` (same as `Mod+O`).
    ToggleOverview,
    /// Discrete 3-finger swipe down: closes Overview if currently open.
    CloseOverview,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MTPoint {
    x: f32,
    y: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MTVector {
    position: MTPoint,
    velocity: MTPoint,
}

/// Stable ABI for macOS `MultitouchSupport` touch frame entries (96 bytes on 64-bit).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MTTouch {
    frame: i32,
    timestamp: f64,
    path_index: i32,
    state: u32,
    finger_id: i32,
    hand_id: i32,
    normalized_vector: MTVector,
    z_total: f32,
    field9: i32,
    angle: f32,
    major_axis: f32,
    minor_axis: f32,
    absolute_vector: MTVector,
    field14: i32,
    field15: i32,
    z_density: f32,
}

const MT_TOUCH_STATE_TOUCHING: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveGesture {
    None,
    /// Fingers are down (3 or 4), waiting for movement past deadzone to lock axis.
    Pending {
        fingers: usize,
    },
    ViewOffset,
    Workspace,
    /// Discrete gesture (e.g. 3-finger swipe up/down) already fired; wait for finger lift.
    Consumed {
        min_fingers: usize,
    },
}

/// Pure gesture state machine (unit-testable without real multitouch hardware).
#[derive(Debug)]
struct GestureRecognizer {
    state: ActiveGesture,
    natural_scroll: bool,
    start_x: f64,
    start_y: f64,
    last_x: f64,
    last_y: f64,
    epoch: Instant,
}

impl GestureRecognizer {
    fn new(natural_scroll: bool) -> Self {
        Self {
            state: ActiveGesture::None,
            natural_scroll,
            start_x: 0.0,
            start_y: 0.0,
            last_x: 0.0,
            last_y: 0.0,
            epoch: Instant::now(),
        }
    }

    fn process_frame(
        &mut self,
        active_fingers: usize,
        centroid_x: f64,
        centroid_y: f64,
        now: Instant,
        out: &mut Vec<GestureEvent>,
    ) {
        let ts = now.saturating_duration_since(self.epoch);
        // Normalized trackpad coordinates: x in [0,1] left->right, y in [0,1] bottom->top.
        const DEADZONE: f64 = 0.014;
        const OVERVIEW_SWIPE_THRESHOLD: f64 = 0.04;
        const HORIZ_SCALE: f64 = 1500.0;
        const VERT_SCALE: f64 = 1100.0;

        let sign = if self.natural_scroll { -1.0 } else { 1.0 };

        match self.state {
            ActiveGesture::None => {
                if active_fingers == 3 || active_fingers == 4 {
                    self.state = ActiveGesture::Pending {
                        fingers: active_fingers,
                    };
                    self.start_x = centroid_x;
                    self.start_y = centroid_y;
                    self.last_x = centroid_x;
                    self.last_y = centroid_y;
                }
            }
            ActiveGesture::Pending { fingers } => {
                if active_fingers != fingers {
                    if active_fingers == 3 || active_fingers == 4 {
                        self.state = ActiveGesture::Pending {
                            fingers: active_fingers,
                        };
                        self.start_x = centroid_x;
                        self.start_y = centroid_y;
                        self.last_x = centroid_x;
                        self.last_y = centroid_y;
                    } else {
                        self.state = ActiveGesture::None;
                    }
                    return;
                }

                let total_dx = centroid_x - self.start_x;
                let total_dy = centroid_y - self.start_y;
                if total_dx.hypot(total_dy) < DEADZONE {
                    return;
                }

                if fingers == 3 {
                    if total_dx.abs() >= total_dy.abs() {
                        self.last_x = centroid_x;
                        self.last_y = centroid_y;
                        self.state = ActiveGesture::ViewOffset;
                        out.push(GestureEvent::ViewOffsetBegin);
                        out.push(GestureEvent::ViewOffsetUpdate {
                            delta_x: total_dx * HORIZ_SCALE * sign,
                            timestamp: ts,
                        });
                    } else if total_dy >= OVERVIEW_SWIPE_THRESHOLD {
                        // 3-finger swipe up → trigger toggle-overview (Option+O).
                        self.state = ActiveGesture::Consumed { min_fingers: 3 };
                        out.push(GestureEvent::ToggleOverview);
                    } else if total_dy <= -OVERVIEW_SWIPE_THRESHOLD {
                        // 3-finger swipe down → close overview if open.
                        self.state = ActiveGesture::Consumed { min_fingers: 3 };
                        out.push(GestureEvent::CloseOverview);
                    }
                } else {
                    self.last_x = centroid_x;
                    self.last_y = centroid_y;
                    // 4 fingers: vertical switches workspaces, horizontal scrolls view.
                    if total_dy.abs() >= total_dx.abs() {
                        self.state = ActiveGesture::Workspace;
                        out.push(GestureEvent::WorkspaceBegin);
                        out.push(GestureEvent::WorkspaceUpdate {
                            delta_y: -total_dy * VERT_SCALE * sign,
                            timestamp: ts,
                        });
                    } else {
                        self.state = ActiveGesture::ViewOffset;
                        out.push(GestureEvent::ViewOffsetBegin);
                        out.push(GestureEvent::ViewOffsetUpdate {
                            delta_x: total_dx * HORIZ_SCALE * sign,
                            timestamp: ts,
                        });
                    }
                }
            }
            ActiveGesture::ViewOffset => {
                if active_fingers < 3 {
                    self.state = ActiveGesture::None;
                    out.push(GestureEvent::ViewOffsetEnd);
                    return;
                }
                let dx = centroid_x - self.last_x;
                self.last_x = centroid_x;
                self.last_y = centroid_y;
                if dx.abs() > 1e-6 {
                    out.push(GestureEvent::ViewOffsetUpdate {
                        delta_x: dx * HORIZ_SCALE * sign,
                        timestamp: ts,
                    });
                }
            }
            ActiveGesture::Workspace => {
                if active_fingers < 4 {
                    self.state = ActiveGesture::None;
                    out.push(GestureEvent::WorkspaceEnd);
                    return;
                }
                let dy = centroid_y - self.last_y;
                self.last_x = centroid_x;
                self.last_y = centroid_y;
                if dy.abs() > 1e-6 {
                    out.push(GestureEvent::WorkspaceUpdate {
                        delta_y: -dy * VERT_SCALE * sign,
                        timestamp: ts,
                    });
                }
            }
            ActiveGesture::Consumed { min_fingers } => {
                if active_fingers < min_fingers {
                    self.state = ActiveGesture::None;
                }
            }
        }
    }
}

type MTDeviceRef = *const c_void;
type MTContactCallback = unsafe extern "C" fn(
    device: MTDeviceRef,
    data: *const MTTouch,
    n_fingers: i32,
    timestamp: f64,
    frame: i32,
) -> i32;

struct MtFns {
    create_list: unsafe extern "C" fn() -> CFArrayRef,
    register_cb: unsafe extern "C" fn(MTDeviceRef, MTContactCallback),
    unregister_cb: unsafe extern "C" fn(MTDeviceRef, MTContactCallback),
    start: unsafe extern "C" fn(MTDeviceRef, i32),
    stop: unsafe extern "C" fn(MTDeviceRef),
}

struct GlobalMtState {
    recognizer: GestureRecognizer,
    tx: Sender<GestureEvent>,
    waker: RunLoopWaker,
}

static MT_STATE: Mutex<Option<GlobalMtState>> = Mutex::new(None);

/// Locks `MT_STATE`. A panic while it was held (caught by `guard`) poisons the lock, but the
/// state is still usable, so recover it rather than panic or turn gestures off.
fn mt_state() -> std::sync::MutexGuard<'static, Option<GlobalMtState>> {
    MT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

unsafe extern "C" fn mt_frame_callback(
    _device: MTDeviceRef,
    data: *const MTTouch,
    n_fingers: i32,
    _timestamp: f64,
    _frame: i32,
) -> i32 {
    if data.is_null() || n_fingers < 0 {
        return 0;
    }
    let touches = unsafe { std::slice::from_raw_parts(data, n_fingers as usize) };
    super::guard::guard("the trackpad callback", 0, || mt_frame(touches))
}

fn mt_frame(touches: &[MTTouch]) -> i32 {
    let mut count = 0usize;
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    for t in touches {
        if t.state == MT_TOUCH_STATE_TOUCHING {
            count += 1;
            sum_x += t.normalized_vector.position.x as f64;
            sum_y += t.normalized_vector.position.y as f64;
        }
    }
    let (cx, cy) = if count > 0 {
        (sum_x / count as f64, sum_y / count as f64)
    } else {
        (0.0, 0.0)
    };

    // A panic while the lock was held poisons it; the state is still usable, so recover it
    // instead of turning gestures off for good.
    let mut guard = match MT_STATE.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return 0,
    };
    let Some(state) = guard.as_mut() else {
        return 0;
    };

    let mut events = Vec::new();
    state
        .recognizer
        .process_frame(count, cx, cy, Instant::now(), &mut events);
    if !events.is_empty() {
        for ev in events {
            let _ = state.tx.send(ev);
        }
        state.waker.wake();
    }
    0
}

fn load_mt_fns() -> Option<MtFns> {
    unsafe {
        let handle = libc::dlopen(
            c"/System/Library/PrivateFrameworks/MultitouchSupport.framework/MultitouchSupport"
                .as_ptr(),
            libc::RTLD_LAZY,
        );
        if handle.is_null() {
            return None;
        }
        let get = |name: &std::ffi::CStr| -> Option<*mut c_void> {
            let p = libc::dlsym(handle, name.as_ptr());
            (!p.is_null()).then_some(p)
        };
        Some(MtFns {
            create_list: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> CFArrayRef>(
                get(c"MTDeviceCreateList")?,
            ),
            register_cb: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(MTDeviceRef, MTContactCallback),
            >(get(c"MTRegisterContactFrameCallback")?),
            unregister_cb: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(MTDeviceRef, MTContactCallback),
            >(get(c"MTUnregisterContactFrameCallback")?),
            start: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(MTDeviceRef, i32)>(get(
                c"MTDeviceStart",
            )?),
            stop: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(MTDeviceRef)>(get(
                c"MTDeviceStop",
            )?),
        })
    }
}

/// Active multitouch gesture listener attached to all macOS trackpads.
pub struct TrackpadGestures {
    fns: MtFns,
    devices: Vec<MTDeviceRef>,
    rx: Receiver<GestureEvent>,
}

impl TrackpadGestures {
    pub fn start(natural_scroll: bool, waker: RunLoopWaker) -> Option<Self> {
        let fns = load_mt_fns()?;
        let (tx, rx) = mpsc::channel();
        {
            let mut guard = mt_state();
            *guard = Some(GlobalMtState {
                recognizer: GestureRecognizer::new(natural_scroll),
                tx,
                waker,
            });
        }

        let mut devices = Vec::new();
        unsafe {
            let list = (fns.create_list)();
            if !list.is_null() {
                let count = CFArrayGetCount(list);
                for i in 0..count {
                    let dev = CFArrayGetValueAtIndex(list, i);
                    if !dev.is_null() {
                        core_foundation_sys::base::CFRetain(dev);
                        (fns.register_cb)(dev, mt_frame_callback);
                        (fns.start)(dev, 0);
                        devices.push(dev);
                    }
                }
                CFRelease(list as *const c_void);
            }
        }

        if devices.is_empty() {
            tracing::debug!("no multitouch trackpad devices found");
            let mut guard = mt_state();
            *guard = None;
            return None;
        }

        tracing::info!(
            "attached MultitouchSupport trackpad gestures ({} device(s))",
            devices.len()
        );
        Some(Self { fns, devices, rx })
    }

    pub fn set_natural_scroll(&self, natural_scroll: bool) {
        if let Some(st) = mt_state().as_mut() {
            st.recognizer.natural_scroll = natural_scroll;
        }
    }

    pub fn try_recv(&self) -> Option<GestureEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for TrackpadGestures {
    fn drop(&mut self) {
        for dev in self.devices.drain(..) {
            unsafe {
                (self.fns.unregister_cb)(dev, mt_frame_callback);
                (self.fns.stop)(dev);
                CFRelease(dev);
            }
        }
        *mt_state() = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_three_finger_horizontal_and_vertical_overview() {
        let mut rec = GestureRecognizer::new(true);
        let t0 = Instant::now();
        let mut evs = Vec::new();

        // 3 fingers land
        rec.process_frame(3, 0.5, 0.5, t0, &mut evs);
        assert!(evs.is_empty());

        // Move horizontally past deadzone -> ViewOffsetBegin + ViewOffsetUpdate
        rec.process_frame(3, 0.55, 0.502, t0 + Duration::from_millis(16), &mut evs);
        assert!(matches!(evs[0], GestureEvent::ViewOffsetBegin));
        assert!(matches!(evs[1], GestureEvent::ViewOffsetUpdate { .. }));
        evs.clear();

        // Lift fingers -> ViewOffsetEnd
        rec.process_frame(0, 0.0, 0.0, t0 + Duration::from_millis(32), &mut evs);
        assert_eq!(evs, vec![GestureEvent::ViewOffsetEnd]);
        evs.clear();

        // 3 fingers swipe up -> discrete ToggleOverview once (latched until lift)
        rec.process_frame(3, 0.5, 0.5, t0 + Duration::from_millis(60), &mut evs);
        rec.process_frame(3, 0.5, 0.56, t0 + Duration::from_millis(80), &mut evs);
        assert_eq!(evs, vec![GestureEvent::ToggleOverview]);
        evs.clear();
        rec.process_frame(3, 0.5, 0.62, t0 + Duration::from_millis(95), &mut evs);
        assert!(evs.is_empty());
        rec.process_frame(0, 0.0, 0.0, t0 + Duration::from_millis(110), &mut evs);

        // 3 fingers swipe down -> CloseOverview
        rec.process_frame(3, 0.5, 0.5, t0 + Duration::from_millis(140), &mut evs);
        rec.process_frame(3, 0.5, 0.44, t0 + Duration::from_millis(160), &mut evs);
        assert_eq!(evs, vec![GestureEvent::CloseOverview]);
    }
}
