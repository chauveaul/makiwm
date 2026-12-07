//! Building blocks shared by the switcher and hotkey overlays: a click-through borderless window
//! covering one display, whose root layer uses top-left coordinates like CoreGraphics, and
//! helpers for colors and text layers.

use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CFRetained, CFType, CGPoint as CfPoint, CGRect as CfRect, CGSize};
use objc2_core_graphics::CGColor;
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::{
    kCAAlignmentCenter, kCAAlignmentLeft, kCATruncationEnd, CALayer, CATextLayer, CATransaction,
};

use niri_config::appearance::Color;

use super::ffi::CGRect;
use super::focus_ring::cg_to_ns_rect;

/// Font for overlay text; present on every macOS install.
pub const UI_FONT: &str = "Helvetica Neue";
pub const MONO_FONT: &str = "Menlo";

/// A borderless, click-through window covering one display.
pub struct OverlayWindow {
    mtm: MainThreadMarker,
    window: Retained<NSWindow>,
    content_view: Retained<NSView>,
    /// Root layer in display-local, top-left-origin coordinates.
    pub root: Retained<CALayer>,
    frame: CGRect,
}

impl OverlayWindow {
    /// `level` orders it among other windows; the Overview backdrop uses 20.
    pub fn new(mtm: MainThreadMarker, frame: CGRect, level: isize) -> Self {
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                cg_to_ns_rect(mtm, frame),
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);
        window.setLevel(level);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        unsafe { window.setReleasedWhenClosed(false) };

        let content_view = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(
                NSPoint::new(0.0, 0.0),
                NSSize::new(frame.size.width, frame.size.height),
            ),
        );
        content_view.setWantsLayer(true);
        let root = CALayer::new();
        root.setGeometryFlipped(true);
        if let Some(view_layer) = content_view.layer() {
            view_layer.setBackgroundColor(None);
            view_layer.addSublayer(&root);
        }
        window.setContentView(Some(&content_view));
        window.orderOut(None);

        let mut this = Self {
            mtm,
            window,
            content_view,
            root,
            frame,
        };
        this.set_frame(frame);
        this
    }

    pub fn frame(&self) -> CGRect {
        self.frame
    }

    /// Moves the window onto a display, e.g. after it changed resolution.
    pub fn set_frame(&mut self, frame: CGRect) {
        self.frame = frame;
        self.window
            .setFrame_display(cg_to_ns_rect(self.mtm, frame), false);
        self.content_view.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(frame.size.width, frame.size.height),
        ));
        self.root
            .setFrame(local_rect(0.0, 0.0, frame.size.width, frame.size.height));
    }

    /// Removes every layer under the root, to draw afresh.
    pub fn clear(&self) {
        // Replace the list wholesale: removing layers one by one while iterating `sublayers`
        // mutates the array under the iterator, which panics.
        // SAFETY: `None` is a valid value for `sublayers` and detaches every sublayer.
        unsafe { self.root.setSublayers(None) };
    }

    pub fn show(&self) {
        self.window.orderFrontRegardless();
    }

    pub fn hide(&self) {
        self.window.orderOut(None);
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        self.window.orderOut(None);
    }
}

/// Runs `f` with implicit Core Animation animations off, so layers move without easing.
pub fn without_animation(f: impl FnOnce()) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    f();
    CATransaction::commit();
}

pub fn local_rect(x: f64, y: f64, w: f64, h: f64) -> CfRect {
    CfRect::new(CfPoint::new(x, y), CGSize::new(w.max(0.0), h.max(0.0)))
}

pub fn cg_color(color: Color) -> CFRetained<CGColor> {
    rgba(
        color.r as f64,
        color.g as f64,
        color.b as f64,
        color.a as f64,
    )
}

pub fn rgba(r: f64, g: f64, b: f64, a: f64) -> CFRetained<CGColor> {
    CGColor::new_srgb(r, g, b, a)
}

/// A filled, optionally rounded rectangle.
pub fn rect_layer(rect: CfRect, color: &CGColor, radius: f64) -> Retained<CALayer> {
    let layer = CALayer::new();
    layer.setFrame(rect);
    layer.setBackgroundColor(Some(color));
    layer.setCornerRadius(radius);
    layer
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
}

/// A one-line text layer, sized to fit its text unless `max_width` cuts it short with an
/// ellipsis. `scale` is the display's backing scale, so text stays sharp on Retina.
pub fn text_layer(
    text: &str,
    font: &str,
    size: f64,
    color: &CGColor,
    scale: f64,
    align: Align,
    max_width: Option<f64>,
) -> Retained<CATextLayer> {
    let layer = CATextLayer::new();
    let string = NSString::from_str(text);
    let font_name = NSString::from_str(font);
    unsafe {
        layer.setString(Some(&string));
        // NSString is toll-free bridged to CFString, which CATextLayer accepts as a font name.
        layer.setFont(Some(&*(Retained::as_ptr(&font_name) as *const CFType)));
    }
    layer.setFontSize(size);
    layer.setForegroundColor(Some(color));
    layer.setContentsScale(scale.max(1.0));
    layer.setWrapped(false);
    unsafe {
        layer.setTruncationMode(kCATruncationEnd);
        layer.setAlignmentMode(match align {
            Align::Left => kCAAlignmentLeft,
            Align::Center => kCAAlignmentCenter,
        });
    }
    let fit = layer.preferredFrameSize();
    let width = max_width.map_or(fit.width, |max| fit.width.min(max));
    layer.setFrame(local_rect(0.0, 0.0, width.ceil(), fit.height.ceil()));
    layer
}

/// Width and height a text layer takes; see [`text_layer`].
pub fn layer_size(layer: &CALayer) -> (f64, f64) {
    let f = layer.frame();
    (f.size.width, f.size.height)
}

/// Moves a layer's top-left corner to `(x, y)`, keeping its size.
pub fn place(layer: &CALayer, x: f64, y: f64) {
    let (w, h) = layer_size(layer);
    layer.setFrame(local_rect(x, y, w, h));
}
