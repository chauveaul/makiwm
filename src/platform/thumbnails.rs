//! Window thumbnails for the switcher and the Overview, captured off the main thread.
//!
//! Capturing a window takes 20–85 ms, so capturing every window synchronously when an overlay
//! opened froze input and animations for hundreds of milliseconds. A [`ThumbnailCapturer`]
//! instead hands window ids to a worker thread, and the overlay picks up finished images on the
//! next frame (`poll`), drawing a placeholder until then.

use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex};
use core_foundation_sys::base::{CFRelease, CFRetain};

use super::ffi::{skylight, CGPoint, CGRect, CGWindowID};
use super::mover::CaptureOpacity;
use super::windows::window_alpha;

/// Opacity at or above which WindowServer composites a window at full opacity in thumbnails.
const OPAQUE_THRESHOLD: f32 = 0.99;
/// Maximum time to wait for WindowServer to reflect `SLSSetWindowAlpha(1.0)` sent over the Dock
/// plug-in socket before invoking `CGWindowListCreateImage`.
const ALPHA_SYNC_TIMEOUT: Duration = Duration::from_millis(20);
const ALPHA_SYNC_POLL: Duration = Duration::from_millis(1);

/// Retained raw `CGImageRef` captured for a window thumbnail.
pub(super) struct CapturedImage(pub(super) *const c_void);

// A CGImage is immutable, and retaining/releasing CF objects is thread-safe.
unsafe impl Send for CapturedImage {}

impl Drop for CapturedImage {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

struct Job {
    generation: u64,
    ids: Vec<u64>,
}

/// Captures thumbnails on a worker thread.
pub(super) struct ThumbnailCapturer {
    jobs: Sender<Job>,
    results: Receiver<(u64, CapturedImage)>,
    /// Bumped by [`Self::reset`]; the worker skips jobs from older generations.
    generation: Arc<AtomicU64>,
    requested: HashSet<u64>,
}

impl ThumbnailCapturer {
    pub(super) fn new(opacity: CaptureOpacity) -> Self {
        Self::with_capture(move |id| capture_with_opacity(id, &opacity))
    }

    fn with_capture<F>(capture: F) -> Self
    where
        F: Fn(u64) -> Option<CapturedImage> + Send + 'static,
    {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (result_tx, results) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(0));
        let current = Arc::clone(&generation);
        let spawned = std::thread::Builder::new()
            .name("makiwm-thumbnails".into())
            .spawn(move || {
                for job in job_rx {
                    let started = Instant::now();
                    let mut captured = 0;
                    for &id in &job.ids {
                        if current.load(Ordering::Relaxed) != job.generation {
                            break;
                        }
                        let Some(img) = capture(id) else {
                            tracing::debug!("capture of window {id} returned nothing");
                            continue;
                        };
                        captured += 1;
                        if result_tx.send((id, img)).is_err() {
                            return;
                        }
                    }
                    tracing::debug!(
                        "captured {captured} of {} window thumbnails in {} ms",
                        job.ids.len(),
                        started.elapsed().as_millis()
                    );
                }
            });
        if let Err(err) = spawned {
            tracing::warn!("can't start the thumbnail thread: {err}");
        }
        Self {
            jobs,
            results,
            generation,
            requested: HashSet::new(),
        }
    }

    /// Queues the windows not requested since the last [`Self::reset`], in the given order.
    pub(super) fn request(&mut self, ids: impl IntoIterator<Item = u64>) {
        let ids: Vec<u64> = ids
            .into_iter()
            .filter(|id| self.requested.insert(*id))
            .collect();
        if !ids.is_empty() {
            let generation = self.generation.load(Ordering::Relaxed);
            let _ = self.jobs.send(Job { generation, ids });
        }
    }

    /// Images captured since the last call.
    pub(super) fn poll(&mut self) -> Vec<(u64, CapturedImage)> {
        self.results.try_iter().collect()
    }

    /// Drops queued work (e.g. the overlay closed); the next request captures afresh.
    pub(super) fn reset(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.requested.clear();
        // Images already on their way belong to the old request.
        while self.results.try_recv().is_ok() {}
    }
}

/// Polls `read_alpha` until WindowServer reports `>= OPAQUE_THRESHOLD` (or `timeout` elapses).
///
/// Acts as a cross-process barrier between Dock.app's `SLSSetWindowAlpha(1.0)` and makiwm's
/// `CGWindowListCreateImage`: if WindowServer already committed the change, returns on the first
/// check with zero sleep.
fn wait_until_opaque(
    wid: CGWindowID,
    mut read_alpha: impl FnMut(CGWindowID) -> Option<f32>,
    timeout: Duration,
    poll: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if read_alpha(wid).is_some_and(|a| a >= OPAQUE_THRESHOLD) {
            return true;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(poll.min(remaining));
    }
}

/// Captures one window, temporarily raising its WindowServer opacity to `1.0` via `opacity` when
/// it is hidden (`alpha = 0.0`, parked off-screen) or translucent (`window-rule { opacity ... }`).
///
/// Uses `CGWindowListCreateImage`, which captures whole windows even when makiwm has parked them
/// off-screen, and falls back to SkyLight's `SLSHWCaptureWindowList`. Rejects fully transparent
/// captures (all-zero alpha) so overlays keep their fallback placeholders instead of drawing
/// blank cards.
fn capture_with_opacity(id: u64, opacity: &CaptureOpacity) -> Option<CapturedImage> {
    let wid = id as CGWindowID;
    let guard = opacity.begin_capture(wid, window_alpha(wid));
    if guard.revealed() {
        wait_until_opaque(wid, window_alpha, ALPHA_SYNC_TIMEOUT, ALPHA_SYNC_POLL);
    }
    capture_raw(wid)
}

fn capture_raw(wid: CGWindowID) -> Option<CapturedImage> {
    let sl = skylight();
    if let Some(create) = sl.window_list_create_image {
        let img = unsafe { capture_whole_window(create, wid) };
        if !img.is_null() {
            if unsafe { image_is_transparent(img) } {
                tracing::debug!(
                    "CGWindowListCreateImage for window {wid} returned a fully transparent image"
                );
                unsafe { CFRelease(img) };
            } else {
                return Some(CapturedImage(img));
            }
        }
    }
    unsafe { capture_visible_part(sl, wid) }
        .filter(|&img| {
            if unsafe { image_is_transparent(img) } {
                tracing::debug!(
                    "SLSHWCaptureWindowList for window {wid} returned a fully transparent image"
                );
                unsafe { CFRelease(img) };
                false
            } else {
                true
            }
        })
        .map(CapturedImage)
}

/// Returns `true` when every sampled pixel of `img` has zero alpha (e.g. a window captured while
/// `SLSSetWindowAlpha` was `0.0`). Downsamples into a 16×16 RGBA grid (~0.05 ms) so any visible
/// UI anywhere in the window produces non-zero alpha; fails open (`false`) if CoreGraphics can't
/// allocate a scratch context.
unsafe fn image_is_transparent(img: *const c_void) -> bool {
    const SIDE: usize = 16;
    // kCGImageAlphaPremultipliedLast (1) | kCGBitmapByteOrder32Big (4 << 12) => [R, G, B, A].
    const BITMAP_INFO_RGBA: u32 = 1 | (4 << 12);

    if img.is_null() {
        return true;
    }
    let mut buf = [0u8; SIDE * SIDE * 4];
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        if space.is_null() {
            return false;
        }
        let ctx = CGBitmapContextCreate(
            buf.as_mut_ptr() as *mut c_void,
            SIDE,
            SIDE,
            8,
            SIDE * 4,
            space,
            BITMAP_INFO_RGBA,
        );
        if ctx.is_null() {
            CGColorSpaceRelease(space);
            return false;
        }
        CGContextDrawImage(ctx, CGRect::new(0.0, 0.0, SIDE as f64, SIDE as f64), img);
        CGContextRelease(ctx);
        CGColorSpaceRelease(space);
    }
    buf.chunks_exact(4).all(|px| px[3] == 0)
}

/// `CGWindowListCreateImage` for one window: its own bounds, without the shadow, at nominal
/// (1x) resolution, which is plenty for a thumbnail and keeps the capture fast.
unsafe fn capture_whole_window(
    create: unsafe extern "C" fn(CGRect, u32, CGWindowID, u32) -> *const c_void,
    wid: CGWindowID,
) -> *const c_void {
    const INCLUDING_WINDOW: u32 = 1 << 3;
    const BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;
    const NOMINAL_RESOLUTION: u32 = 1 << 4;
    // CGRectNull: capture the window's own bounds.
    let null_rect = CGRect::new(f64::INFINITY, f64::INFINITY, 0.0, 0.0);
    unsafe {
        create(
            null_rect,
            INCLUDING_WINDOW,
            wid,
            BOUNDS_IGNORE_FRAMING | NOMINAL_RESOLUTION,
        )
    }
}

/// `SLSHWCaptureWindowList` for one window; returns an owned `CGImageRef`.
unsafe fn capture_visible_part(
    sl: &super::ffi::SkyLight,
    wid: CGWindowID,
) -> Option<*const c_void> {
    let (conn_fn, cap_fn) = (sl.main_connection_id?, sl.hw_capture_window_list?);
    // 0x200 = kCGSWindowCaptureNominalResolution.
    let arr = unsafe { cap_fn(conn_fn(), &wid, 1, 0x200) };
    if arr.is_null() {
        return None;
    }
    unsafe {
        let mut out = None;
        if CFArrayGetCount(arr) > 0 {
            let img = CFArrayGetValueAtIndex(arr, 0);
            if !img.is_null() {
                CFRetain(img);
                out = Some(img);
            }
        }
        CFRelease(arr as *const c_void);
        out
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
    fn CGColorSpaceRelease(space: *mut c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: *const c_void);
    fn CGContextRelease(ctx: *mut c_void);
}

/// Converts a single 8-bit RGBA pixel to normalized sRGB `[r, g, b]` floats in `0.0..=1.0`.
pub fn rgba_to_rgb_f64(rgba: [u8; 4]) -> [f64; 3] {
    [
        f64::from(rgba[0]) / 255.0,
        f64::from(rgba[1]) / 255.0,
        f64::from(rgba[2]) / 255.0,
    ]
}

/// Samples the on-screen pixel color at global CoreGraphics coordinates `pt`, returning `[r, g, b]`
/// in `0.0..=1.0` (matching `niri_ipc::PickedColor`). Returns `None` if Screen Recording capture
/// is unavailable.
pub fn sample_pixel_rgb(pt: CGPoint) -> Option<[f64; 3]> {
    const ON_SCREEN_ONLY: u32 = 1 << 0;
    const NOMINAL_RESOLUTION: u32 = 1 << 4;
    // kCGImageAlphaPremultipliedLast (1) | kCGBitmapByteOrder32Big (4 << 12) => [R, G, B, A].
    const BITMAP_INFO_RGBA: u32 = 1 | (4 << 12);

    let create = skylight().window_list_create_image?;
    let rect = CGRect::new(pt.x.floor(), pt.y.floor(), 1.0, 1.0);
    let img = unsafe { create(rect, ON_SCREEN_ONLY, 0, NOMINAL_RESOLUTION) };
    if img.is_null() {
        return None;
    }

    let mut pixel = [0u8; 4];
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        if !space.is_null() {
            let ctx = CGBitmapContextCreate(
                pixel.as_mut_ptr() as *mut c_void,
                1,
                1,
                8,
                4,
                space,
                BITMAP_INFO_RGBA,
            );
            if !ctx.is_null() {
                CGContextDrawImage(ctx, CGRect::new(0.0, 0.0, 1.0, 1.0), img);
                CGContextRelease(ctx);
                CGColorSpaceRelease(space);
                CFRelease(img);
                return Some(rgba_to_rgb_f64(pixel));
            }
            CGColorSpaceRelease(space);
        }
        CFRelease(img);
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Waits until `n` images arrived (or `ms` passed) and returns their ids in order.
    fn collect(capturer: &mut ThumbnailCapturer, n: usize, ms: u64) -> Vec<u64> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut ids = Vec::new();
        while ids.len() < n && Instant::now() < deadline {
            ids.extend(capturer.poll().into_iter().map(|(id, _)| id));
            std::thread::sleep(Duration::from_millis(2));
        }
        ids
    }

    fn fake(id: u64) -> Option<CapturedImage> {
        // Odd ids can't be captured.
        id.is_multiple_of(2)
            .then_some(CapturedImage(std::ptr::null()))
    }

    #[test]
    fn captures_in_order_and_only_once() {
        let mut capturer = ThumbnailCapturer::with_capture(fake);
        capturer.request([4, 1, 2, 6]);
        assert_eq!(collect(&mut capturer, 3, 1000), vec![4, 2, 6]);
        // Already requested: nothing new.
        capturer.request([4, 2, 8]);
        assert_eq!(collect(&mut capturer, 1, 1000), vec![8]);
        assert!(collect(&mut capturer, 1, 50).is_empty());
    }

    #[test]
    fn reset_drops_queued_work_and_allows_capturing_again() {
        fn slow(id: u64) -> Option<CapturedImage> {
            std::thread::sleep(Duration::from_millis(20));
            fake(id)
        }
        let mut capturer = ThumbnailCapturer::with_capture(slow);
        capturer.request((0..50).map(|i| i * 2));
        capturer.reset();
        // At most the capture already running when reset finishes.
        assert!(collect(&mut capturer, 50, 100).len() <= 1);
        capturer.request([2]);
        assert!(collect(&mut capturer, 1, 1000).contains(&2));
    }

    /// Captures real on-screen windows on the worker thread. Ignored by default: it needs
    /// windows and, for real contents, Screen Recording permission.
    #[test]
    #[ignore]
    fn captures_real_windows_off_the_main_thread() {
        let ids: Vec<u64> = crate::platform::windows::existing_window_ids()
            .unwrap()
            .into_iter()
            .take(5)
            .map(u64::from)
            .collect();
        let mut capturer = ThumbnailCapturer::new(CaptureOpacity::noop());
        capturer.request(ids.iter().copied());
        let got = collect(&mut capturer, ids.len(), 3000);
        eprintln!("captured {} of {} windows", got.len(), ids.len());
        assert!(!got.is_empty());
    }

    #[test]
    fn converts_rgba_bytes_to_normalized_rgb() {
        let rgb = rgba_to_rgb_f64([0, 128, 255, 255]);
        assert_eq!(rgb[0], 0.0);
        assert!((rgb[1] - 128.0 / 255.0).abs() < 1e-9);
        assert_eq!(rgb[2], 1.0);
    }

    #[test]
    fn detects_fully_transparent_vs_opaque_cgimages() {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGBitmapContextCreateImage(ctx: *mut c_void) -> *const c_void;
        }
        const BITMAP_INFO_RGBA: u32 = 1 | (4 << 12);

        let make_image = |rgba: [u8; 4]| -> *const c_void {
            let mut pixels = vec![0u8; 32 * 32 * 4];
            for px in pixels.chunks_exact_mut(4) {
                px.copy_from_slice(&rgba);
            }
            unsafe {
                let space = CGColorSpaceCreateDeviceRGB();
                let ctx = CGBitmapContextCreate(
                    pixels.as_mut_ptr() as *mut c_void,
                    32,
                    32,
                    8,
                    32 * 4,
                    space,
                    BITMAP_INFO_RGBA,
                );
                let img = CGBitmapContextCreateImage(ctx);
                CGContextRelease(ctx);
                CGColorSpaceRelease(space);
                img
            }
        };

        let blank = make_image([0, 0, 0, 0]);
        let opaque = make_image([255, 40, 40, 255]);
        unsafe {
            assert!(image_is_transparent(blank));
            assert!(!image_is_transparent(opaque));
            CFRelease(blank);
            CFRelease(opaque);
        }
    }

    #[test]
    fn wait_until_opaque_handles_immediate_delayed_and_timed_out_alpha() {
        let mut calls = 0;
        assert!(wait_until_opaque(
            1,
            |_| {
                calls += 1;
                Some(1.0)
            },
            Duration::from_millis(20),
            Duration::from_millis(1),
        ));
        assert_eq!(calls, 1);

        let mut polls = 0;
        assert!(wait_until_opaque(
            1,
            |_| {
                polls += 1;
                Some(if polls >= 3 { 1.0 } else { 0.0 })
            },
            Duration::from_millis(50),
            Duration::from_millis(1),
        ));
        assert_eq!(polls, 3);

        assert!(!wait_until_opaque(
            1,
            |_| Some(0.0),
            Duration::from_millis(5),
            Duration::from_millis(1),
        ));
    }
}
