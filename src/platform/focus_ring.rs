//! Visual focus-ring overlay drawn with a lightweight transparent, click-through `NSWindow`
//! backed by a CoreAnimation `CALayer`.
//!
//! Honors `layout { focus-ring { off; width; active-color; active-gradient; } }` and
//! `window-rule { geometry-corner-radius ... }` from the user's niri KDL config.

use niri_config::appearance::{Color, FocusRing};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSScreen, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::{CALayer, CATransaction};

use super::ffi::CGRect;

/// Click-through floating rounded-rectangle border tracking the active tiled/floating window.
pub struct FocusRingOverlay {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    ring_layer: Retained<CALayer>,
    visible: bool,
    last_frame: Option<CGRect>,
    width: f64,
    corner_radius: f64,
    color: Color,
    enabled: bool,
}

impl FocusRingOverlay {
    pub fn new(mtm: MainThreadMarker, cfg: &FocusRing, corner_radius: f64) -> Self {
        let initial = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 100.0));
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                initial,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };

        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);
        // Float slightly above standard windows (level 3 = NSFloatingWindowLevel) so the ring
        // frames the active window cleanly without ever stealing focus or clicks.
        window.setLevel(3);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        unsafe { window.setReleasedWhenClosed(false) };

        let content_view = NSView::initWithFrame(NSView::alloc(mtm), initial);
        content_view.setWantsLayer(true);

        let ring_layer = CALayer::new();
        ring_layer.setBackgroundColor(None);
        ring_layer.setMasksToBounds(false);

        if let Some(root) = content_view.layer() {
            root.setBackgroundColor(None);
            root.addSublayer(&ring_layer);
        }
        window.setContentView(Some(&content_view));
        window.orderOut(None);

        let color = resolve_ring_color(cfg);
        let overlay = Self {
            mtm,
            window,
            ring_layer,
            visible: false,
            last_frame: None,
            width: cfg.width.max(1.0),
            corner_radius: corner_radius.max(0.0),
            color,
            enabled: !cfg.off && cfg.width > 0.0,
        };
        overlay.apply_style();
        overlay
    }

    pub fn update_config(&mut self, cfg: &FocusRing, corner_radius: f64) {
        self.enabled = !cfg.off && cfg.width > 0.0;
        self.width = cfg.width.max(1.0);
        self.corner_radius = corner_radius.max(0.0);
        self.color = resolve_ring_color(cfg);
        self.last_frame = None;
        self.apply_style();
        if !self.enabled {
            self.hide();
        }
    }

    fn apply_style(&self) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.ring_layer.setBorderWidth(self.width);
        self.ring_layer
            .setCornerRadius(self.corner_radius + self.width * 0.5);
        let cg_color = CGColor::new_srgb(
            self.color.r as f64,
            self.color.g as f64,
            self.color.b as f64,
            self.color.a as f64,
        );
        self.ring_layer.setBorderColor(Some(&cg_color));
        CATransaction::commit();
    }

    /// Moves and shows the focus ring around `window_rect` (in global CoreGraphics top-left coords),
    /// or hides it if `window_rect` is `None` or the focus ring is disabled.
    ///
    /// The ring is kept inside `bounds` (the window's display), so for a window filling the
    /// display, such as a fullscreen one, it draws just inside the edges instead of off-screen.
    pub fn update(&mut self, window_rect: Option<CGRect>, bounds: Option<CGRect>) {
        if !self.enabled {
            self.hide();
            return;
        }
        let Some(r) = window_rect else {
            self.hide();
            return;
        };

        // Expand outward by ring width so the stroke wraps the outside of the window.
        let pad = self.width;
        let mut outer = CGRect::new(
            r.origin.x - pad,
            r.origin.y - pad,
            r.size.width + pad * 2.0,
            r.size.height + pad * 2.0,
        );
        if let Some(b) = bounds {
            outer = clamp_rect(outer, b);
        }

        let moved = self.last_frame.is_none_or(|prev| {
            (prev.origin.x - outer.origin.x).abs() > 0.25
                || (prev.origin.y - outer.origin.y).abs() > 0.25
                || (prev.size.width - outer.size.width).abs() > 0.25
                || (prev.size.height - outer.size.height).abs() > 0.25
        });

        if moved || !self.visible {
            self.last_frame = Some(outer);
            let ns_rect = cg_to_ns_rect(self.mtm, outer);
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            self.window.setFrame_display(ns_rect, false);
            self.ring_layer.setFrame(objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(0.0, 0.0),
                objc2_core_foundation::CGSize::new(outer.size.width, outer.size.height),
            ));
            CATransaction::commit();
        }

        if !self.visible {
            self.window.orderFrontRegardless();
            self.visible = true;
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            self.window.orderOut(None);
            self.visible = false;
            self.last_frame = None;
        }
    }
}

impl Drop for FocusRingOverlay {
    fn drop(&mut self) {
        self.window.orderOut(None);
    }
}

fn resolve_ring_color(cfg: &FocusRing) -> Color {
    if let Some(grad) = cfg.active_gradient {
        grad.from
    } else {
        cfg.active_color
    }
}

/// Converts a CoreGraphics global top-left `CGRect` into Cocoa bottom-left `NSRect`.
pub fn cg_to_ns_rect(mtm: MainThreadMarker, r: CGRect) -> NSRect {
    let screens = NSScreen::screens(mtm);
    let primary_height = screens
        .iter()
        .next()
        .map(|s| s.frame().size.height)
        .unwrap_or(0.0);
    NSRect::new(
        NSPoint::new(r.origin.x, primary_height - (r.origin.y + r.size.height)),
        NSSize::new(r.size.width.max(1.0), r.size.height.max(1.0)),
    )
}

/// `r` cut down to the part inside `bounds`; unchanged when they don't overlap.
fn clamp_rect(r: CGRect, bounds: CGRect) -> CGRect {
    let x0 = r.origin.x.max(bounds.origin.x);
    let y0 = r.origin.y.max(bounds.origin.y);
    let x1 = (r.origin.x + r.size.width).min(bounds.origin.x + bounds.size.width);
    let y1 = (r.origin.y + r.size.height).min(bounds.origin.y + bounds.size.height);
    if x1 <= x0 || y1 <= y0 {
        return r;
    }
    CGRect::new(x0, y0, x1 - x0, y1 - y0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_ring_to_display() {
        let display = CGRect::new(0.0, 0.0, 1000.0, 800.0);
        let ring = CGRect::new(-4.0, -4.0, 1008.0, 808.0);
        let c = clamp_rect(ring, display);
        assert_eq!(
            (c.origin.x, c.origin.y, c.size.width, c.size.height),
            (0.0, 0.0, 1000.0, 800.0)
        );

        let inside = CGRect::new(96.0, 96.0, 208.0, 108.0);
        let c = clamp_rect(inside, display);
        assert_eq!(
            (c.origin.x, c.size.width),
            (96.0, 208.0),
            "rings inside are untouched"
        );
    }
}
