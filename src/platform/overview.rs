//! Interactive live Overview overlay (`Mod+O`).
//!
//! When Overview opens, captures window thumbnails synchronously (see `capture_thumbnails`),
//! displays a full-screen dimmed backdrop `NSWindow` per monitor
//! (matching niri's `overview { backdrop-color ... }`), and renders every window at its exact
//! zoomed `WindowPlacement` coordinates from `makiwm-layout`.
//!
//! Keyboard navigation (`Mod+H/J/K/L`, `Mod+Down/Up`, `Mod+1..9`, `Escape`, `Return`) updates
//! the zoomed strip smoothly at 120fps, and clicking any thumbnail activates that window and
//! closes Overview.

use std::collections::HashMap;
use std::ffi::c_void;

use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex};
use core_foundation_sys::base::{CFRelease, CFRetain};
use makiwm_layout::WindowPlacement;
use niri_config::appearance::Color;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::{CALayer, CATransaction};

use super::displays::Display;
use super::ffi::{skylight, CGPoint, CGRect, CGWindowID};
use super::focus_ring::cg_to_ns_rect;

/// Retained raw `CGImageRef` captured for a window thumbnail.
pub(super) struct CapturedImage(pub(super) *const c_void);

impl Drop for CapturedImage {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

struct OutputBackdrop {
    frame: CGRect,
    window: Retained<NSWindow>,
    root_layer: Retained<CALayer>,
    cards: HashMap<u64, CardLayers>,
}

struct CardLayers {
    container: Retained<CALayer>,
    image: Retained<CALayer>,
    border: Retained<CALayer>,
}

/// Manages per-monitor Overview backdrop windows, captured thumbnails, and hit-testing.
pub struct OverviewOverlay {
    mtm: MainThreadMarker,
    open: bool,
    backdrop_color: Color,
    ring_color: Color,
    ring_width: f64,
    corner_radius: f64,
    backdrops: HashMap<String, OutputBackdrop>,
    thumbnails: HashMap<u64, CapturedImage>,
    /// Last rendered cards in global CG coordinates for click hit-testing.
    hit_cards: Vec<(u64, CGRect)>,
}

impl OverviewOverlay {
    pub fn new(
        mtm: MainThreadMarker,
        backdrop_color: Color,
        ring_color: Color,
        ring_width: f64,
        corner_radius: f64,
    ) -> Self {
        Self {
            mtm,
            open: false,
            backdrop_color,
            ring_color,
            ring_width: ring_width.max(2.0),
            corner_radius: corner_radius.max(4.0),
            backdrops: HashMap::new(),
            thumbnails: HashMap::new(),
            hit_cards: Vec::new(),
        }
    }

    pub fn update_style(
        &mut self,
        backdrop_color: Color,
        ring_color: Color,
        ring_width: f64,
        corner_radius: f64,
    ) {
        self.backdrop_color = backdrop_color;
        self.ring_color = ring_color;
        self.ring_width = ring_width.max(2.0);
        self.corner_radius = corner_radius.max(4.0);
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Captures live window thumbnails and shows per-monitor overview backdrop windows.
    pub fn open(&mut self, displays: &[Display], window_ids: &[u64]) {
        self.thumbnails = capture_thumbnails(window_ids);
        self.ensure_backdrops(displays);

        let bg = CGColor::new_srgb(
            self.backdrop_color.r as f64,
            self.backdrop_color.g as f64,
            self.backdrop_color.b as f64,
            (self.backdrop_color.a as f64).min(0.92),
        );

        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for bd in self.backdrops.values() {
            bd.root_layer.setBackgroundColor(Some(&bg));
            bd.window.orderFrontRegardless();
        }
        CATransaction::commit();
        self.open = true;
    }

    /// Updates card positions/sizes/active-border from `makiwm-layout`'s zoomed `placements`.
    pub fn sync(&mut self, displays: &[Display], placements: &[WindowPlacement<u64>]) {
        if !self.open {
            return;
        }
        self.ensure_backdrops(displays);
        self.hit_cards.clear();

        let active_border = CGColor::new_srgb(
            self.ring_color.r as f64,
            self.ring_color.g as f64,
            self.ring_color.b as f64,
            1.0,
        );
        let inactive_border = CGColor::new_srgb(1.0, 1.0, 1.0, 0.14);
        let card_fallback_bg = CGColor::new_srgb(0.16, 0.17, 0.20, 0.96);
        let shadow_color = CGColor::new_srgb(0.0, 0.0, 0.0, 1.0);

        // Track which card IDs remain present on each output so closed windows are removed.
        let mut seen_per_out: HashMap<String, Vec<u64>> = HashMap::new();

        CATransaction::begin();
        CATransaction::setDisableActions(true);

        for p in placements {
            if !p.visible {
                continue;
            }
            let Some(bd) = self.backdrops.get_mut(&p.output_name) else {
                continue;
            };
            seen_per_out
                .entry(p.output_name.clone())
                .or_default()
                .push(p.id);

            let local_x = p.rect.loc.x - bd.frame.origin.x;
            let local_y = p.rect.loc.y - bd.frame.origin.y;
            let w = p.rect.size.w.max(20.0);
            let h = p.rect.size.h.max(20.0);
            let radius = (self.corner_radius * p.scale).clamp(4.0, 18.0);

            self.hit_cards
                .push((p.id, CGRect::new(p.rect.loc.x, p.rect.loc.y, w, h)));

            let card = bd.cards.entry(p.id).or_insert_with(|| {
                let container = CALayer::new();
                container.setBackgroundColor(Some(&card_fallback_bg));
                container.setShadowColor(Some(&shadow_color));
                container.setShadowOpacity(0.45);
                container.setShadowRadius(14.0);
                container.setMasksToBounds(false);

                let image = CALayer::new();
                image.setMasksToBounds(true);
                image.setGeometryFlipped(false);
                if let Some(cap) = self.thumbnails.get(&p.id) {
                    if !cap.0.is_null() {
                        unsafe {
                            let obj = &*(cap.0 as *const AnyObject);
                            image.setContents(Some(obj));
                        }
                    }
                }
                container.addSublayer(&image);

                let border = CALayer::new();
                border.setBackgroundColor(None);
                container.addSublayer(&border);

                bd.root_layer.addSublayer(&container);
                CardLayers {
                    container,
                    image,
                    border,
                }
            });

            let cg_frame = objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(local_x, local_y),
                objc2_core_foundation::CGSize::new(w, h),
            );
            let local_bounds = objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(0.0, 0.0),
                objc2_core_foundation::CGSize::new(w, h),
            );

            card.container.setFrame(cg_frame);
            card.container.setCornerRadius(radius);

            card.image.setFrame(local_bounds);
            card.image.setCornerRadius(radius);

            let pad = if p.is_active { self.ring_width } else { 1.0 };
            card.border.setFrame(objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(-pad, -pad),
                objc2_core_foundation::CGSize::new(w + pad * 2.0, h + pad * 2.0),
            ));
            card.border.setCornerRadius(radius + pad * 0.5);
            card.border.setBorderWidth(pad);
            card.border.setBorderColor(Some(if p.is_active {
                &active_border
            } else {
                &inactive_border
            }));
        }

        // Remove stale cards that are no longer visible in the overview.
        for (out_name, bd) in &mut self.backdrops {
            let keep = seen_per_out.get(out_name);
            bd.cards.retain(|id, card| {
                let alive = keep.is_some_and(|v| v.contains(id));
                if !alive {
                    card.container.removeFromSuperlayer();
                }
                alive
            });
        }

        CATransaction::commit();
    }

    /// Closes the overview overlay and frees captured thumbnails.
    pub fn close(&mut self) {
        if !self.open {
            return;
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for bd in self.backdrops.values_mut() {
            for (_, card) in bd.cards.drain() {
                card.container.removeFromSuperlayer();
            }
            bd.window.orderOut(None);
        }
        CATransaction::commit();
        self.thumbnails.clear();
        self.hit_cards.clear();
        self.open = false;
    }

    /// Hit-tests a global CoreGraphics click point against the rendered overview cards.
    pub fn hit_test(&self, pt: CGPoint) -> Option<u64> {
        if !self.open {
            return None;
        }
        self.hit_cards
            .iter()
            .rev()
            .find(|(_, r)| {
                pt.x >= r.origin.x
                    && pt.x <= r.origin.x + r.size.width
                    && pt.y >= r.origin.y
                    && pt.y <= r.origin.y + r.size.height
            })
            .map(|(id, _)| *id)
    }

    fn ensure_backdrops(&mut self, displays: &[Display]) {
        let active_names: Vec<String> = displays.iter().map(|d| d.name.clone()).collect();
        self.backdrops.retain(|name, bd| {
            let keep = active_names.contains(name);
            if !keep {
                bd.window.orderOut(None);
            }
            keep
        });

        for disp in displays {
            if let Some(bd) = self.backdrops.get_mut(&disp.name) {
                if bd.frame != disp.frame {
                    bd.frame = disp.frame;
                    let ns_rect = cg_to_ns_rect(self.mtm, disp.frame);
                    bd.window.setFrame_display(ns_rect, false);
                }
                continue;
            }

            let ns_rect = cg_to_ns_rect(self.mtm, disp.frame);
            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(self.mtm),
                    ns_rect,
                    NSWindowStyleMask::Borderless,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            window.setOpaque(false);
            window.setBackgroundColor(Some(&NSColor::clearColor()));
            window.setHasShadow(false);
            window.setIgnoresMouseEvents(true);
            // Above floating windows & focus ring so the overview covers the entire monitor cleanly.
            window.setLevel(20);
            window.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );
            unsafe { window.setReleasedWhenClosed(false) };

            let view_frame = NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(disp.frame.size.width, disp.frame.size.height),
            );
            let content_view = NSView::initWithFrame(NSView::alloc(self.mtm), view_frame);
            content_view.setWantsLayer(true);

            let root_layer = CALayer::new();
            root_layer.setGeometryFlipped(true);
            root_layer.setFrame(objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(0.0, 0.0),
                objc2_core_foundation::CGSize::new(disp.frame.size.width, disp.frame.size.height),
            ));

            if let Some(view_layer) = content_view.layer() {
                view_layer.setBackgroundColor(None);
                view_layer.addSublayer(&root_layer);
            }
            window.setContentView(Some(&content_view));
            window.orderOut(None);

            self.backdrops.insert(
                disp.name.clone(),
                OutputBackdrop {
                    frame: disp.frame,
                    window,
                    root_layer,
                    cards: HashMap::new(),
                },
            );
        }
    }
}

impl Drop for OverviewOverlay {
    fn drop(&mut self) {
        self.close();
    }
}

/// Captures `CGImageRef` thumbnails for the given window IDs. Uses `CGWindowListCreateImage`,
/// which captures whole windows even when makiwm has parked them off-screen, and falls back to
/// SkyLight's `SLSHWCaptureWindowList`, which only captures the part of a window that is on
/// screen. Windows that can't be captured (e.g. without Screen Recording permission) are left out.
pub(super) fn capture_thumbnails(window_ids: &[u64]) -> HashMap<u64, CapturedImage> {
    let mut out = HashMap::new();
    let sl = skylight();
    for &id in window_ids {
        let wid = id as CGWindowID;
        let img = sl
            .window_list_create_image
            .map(|create| unsafe { capture_whole_window(create, wid) })
            .filter(|img| !img.is_null())
            .or_else(|| unsafe { capture_visible_part(sl, wid) });
        match img {
            Some(img) => {
                out.insert(id, CapturedImage(img));
            }
            None => tracing::debug!("capture of window {id} returned nothing"),
        }
    }
    let permitted = unsafe { super::ffi::CGPreflightScreenCaptureAccess() };
    tracing::debug!(
        "captured {} of {} window thumbnails (screen recording permitted: {permitted})",
        out.len(),
        window_ids.len()
    );
    out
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
