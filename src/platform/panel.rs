//! Building blocks shared by the switcher and hotkey overlays: a click-through borderless window
//! covering one display, whose root layer uses top-left coordinates like CoreGraphics, and
//! helpers for colors and text layers.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSRunningApplication, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{CFRetained, CFType, CGPoint as CfPoint, CGRect as CfRect, CGSize};
use objc2_core_graphics::{CGColor, CGImage, CGPath};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::{
    kCAAlignmentCenter, kCAAlignmentLeft, kCATruncationEnd, CAGradientLayer, CALayer, CAShapeLayer,
    CATextLayer, CATransaction,
};

use niri_config::appearance::{Color, Gradient, GradientRelativeTo};

use super::ffi::{pid_t, CGRect};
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
        pin_window_origin(&self.window, frame);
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
        pin_window_origin(&self.window, self.frame);
    }

    /// Moves the window back onto its display if macOS moved it elsewhere (see
    /// [`pin_window_origin`]).
    pub fn repin(&self) {
        pin_window_origin(&self.window, self.frame);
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

/// Makes sure one of makiwm's own windows really sits at `frame`'s origin (CoreGraphics global
/// coordinates). AppKit moves a window it believes is off every screen back onto one, and its
/// `NSScreen` list can lag behind display changes in makiwm's bare `CFRunLoop` (a monitor just
/// plugged in or rearranged): an overlay meant for that monitor then lands on another one. The
/// WindowServer knows better, so the window is moved there directly when AppKit got it wrong.
pub fn pin_window_origin(window: &NSWindow, frame: CGRect) {
    let sl = super::ffi::skylight();
    let (Some(conn), Some(get_bounds), Some(move_window)) =
        (sl.main_connection_id, sl.get_window_bounds, sl.move_window)
    else {
        return;
    };
    let Ok(wid) = u32::try_from(window.windowNumber()) else {
        return;
    };
    if wid == 0 {
        return;
    }
    let cid = unsafe { conn() };
    let mut actual = CGRect::default();
    if unsafe { get_bounds(cid, wid, &mut actual) } != 0 {
        return;
    }
    if (actual.origin.x - frame.origin.x).abs() < 0.5
        && (actual.origin.y - frame.origin.y).abs() < 0.5
    {
        return;
    }
    tracing::debug!(
        "overlay window {wid} landed at {:?} instead of {:?}; moving it",
        actual.origin,
        frame.origin
    );
    unsafe { move_window(cid, wid, &frame.origin) };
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

/// A solid color or linear gradient resolved from niri's appearance config.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Paint {
    Solid(Color),
    Gradient(Gradient),
}

impl Paint {
    pub fn from_opt(gradient: Option<Gradient>, fallback: Color) -> Self {
        match gradient {
            Some(g) => Self::Gradient(g),
            None => Self::Solid(fallback),
        }
    }
}

/// Computes `CAGradientLayer` `(startPoint, endPoint)` in layer-local unit coordinates matching
/// CSS/niri's `linear-gradient` angle (`0` = bottom→top, `90` = left→right, `180` = top→bottom)
/// and `relative-to` (`window` vs `workspace-view`).
pub fn gradient_points(
    angle_deg: i16,
    local_rect: CGRect,
    view_size: (f64, f64),
    relative_to: GradientRelativeTo,
) -> (CfPoint, CfPoint) {
    let rad = (angle_deg as f64).to_radians();
    // Top-left coordinate system: +x right, +y down. 0° points up (0, -1); 90° points right (1, 0).
    let dx = rad.sin();
    let dy = -rad.cos();
    let half_span = 0.5 * (dx.abs() + dy.abs());
    let sx = 0.5 - dx * half_span;
    let sy = 0.5 - dy * half_span;
    let ex = 0.5 + dx * half_span;
    let ey = 0.5 + dy * half_span;

    match relative_to {
        GradientRelativeTo::Window => (CfPoint::new(sx, sy), CfPoint::new(ex, ey)),
        GradientRelativeTo::WorkspaceView => {
            let (vw, vh) = (view_size.0.max(1.0), view_size.1.max(1.0));
            let w = local_rect.size.width.max(1.0);
            let h = local_rect.size.height.max(1.0);
            let x0 = local_rect.origin.x;
            let y0 = local_rect.origin.y;
            (
                CfPoint::new((sx * vw - x0) / w, (sy * vh - y0) / h),
                CfPoint::new((ex * vw - x0) / w, (ey * vh - y0) / h),
            )
        }
    }
}

/// Creates a `CAGradientLayer` covering `rect` with `grad`.
fn make_gradient_layer(
    rect: CGRect,
    grad: Gradient,
    view_size: (f64, f64),
) -> Retained<CAGradientLayer> {
    let layer = CAGradientLayer::new();
    layer.setFrame(local_rect(
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    ));
    let from = cg_color(grad.from);
    let to = cg_color(grad.to);
    // SAFETY: `CGColor` is toll-free bridged to an Objective-C object and both `from` and `to`
    // remain alive while `NSArray::from_slice` retains them.
    let arr: Retained<NSArray<AnyObject>> = unsafe {
        NSArray::from_slice(&[
            &*(CFRetained::as_ptr(&from).as_ptr() as *const AnyObject),
            &*(CFRetained::as_ptr(&to).as_ptr() as *const AnyObject),
        ])
    };
    unsafe { layer.setColors(Some(&arr)) };
    let (start, end) = gradient_points(grad.angle, rect, view_size, grad.relative_to);
    layer.setStartPoint(start);
    layer.setEndPoint(end);
    layer
}

/// A filled, optionally rounded rectangle painted with either a solid color or a linear gradient.
pub fn paint_fill_layer(
    rect: CGRect,
    paint: Paint,
    view_size: (f64, f64),
    radius: f64,
) -> Retained<CALayer> {
    match paint {
        Paint::Solid(color) => {
            let c = cg_color(color);
            rect_layer(
                local_rect(
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                ),
                &c,
                radius,
            )
        }
        Paint::Gradient(grad) => {
            let layer = make_gradient_layer(rect, grad, view_size);
            layer.setCornerRadius(radius);
            layer.setMasksToBounds(true);
            Retained::into_super(layer)
        }
    }
}

/// A stroked, rounded ring/border layer painted with either a solid color or a linear gradient
/// (masked with a `CAShapeLayer` stroke).
pub fn paint_ring_layer(
    rect: CGRect,
    paint: Paint,
    view_size: (f64, f64),
    width: f64,
    radius: f64,
) -> Retained<CALayer> {
    match paint {
        Paint::Solid(color) => {
            let layer = CALayer::new();
            layer.setBackgroundColor(None);
            layer.setMasksToBounds(false);
            layer.setFrame(local_rect(
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
            ));
            layer.setBorderWidth(width);
            layer.setCornerRadius(radius);
            let col = cg_color(color);
            layer.setBorderColor(Some(&col));
            layer
        }
        Paint::Gradient(grad) => {
            let layer = make_gradient_layer(rect, grad, view_size);
            let mask = CAShapeLayer::new();
            mask.setFrame(local_rect(0.0, 0.0, rect.size.width, rect.size.height));
            mask.setFillColor(None);
            let white = rgba(1.0, 1.0, 1.0, 1.0);
            mask.setStrokeColor(Some(&white));
            mask.setLineWidth(width);

            let half = width * 0.5;
            let inner_w = (rect.size.width - width).max(0.0);
            let inner_h = (rect.size.height - width).max(0.0);
            let inner_r = (radius - half)
                .max(0.0)
                .min(inner_w * 0.5)
                .min(inner_h * 0.5);
            // SAFETY: `inner_r` is clamped to at most half the inset rect's width and height, and
            // `mask` is freshly allocated and not shared with any other layer.
            unsafe {
                let path = CGPath::with_rounded_rect(
                    local_rect(half, half, inner_w, inner_h),
                    inner_r,
                    inner_r,
                    std::ptr::null(),
                );
                mask.setPath(Some(&path));
                layer.setMask(Some(&mask));
            }
            Retained::into_super(layer)
        }
    }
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

/// Returns the application icon for `pid` as a `CGImage`, if the process is a running app.
pub fn app_icon_for_pid(pid: pid_t) -> Option<Retained<CGImage>> {
    if pid <= 0 {
        return None;
    }
    let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    let icon = app.icon()?;
    unsafe { icon.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "expected {b}, got {a}");
    }

    #[test]
    fn gradient_points_match_css_angles_for_window() {
        let r = CGRect::new(100.0, 200.0, 400.0, 300.0);
        let view = (1000.0, 800.0);

        // 180° = top to bottom
        let (s, e) = gradient_points(180, r, view, GradientRelativeTo::Window);
        approx(s.x, 0.5);
        approx(s.y, 0.0);
        approx(e.x, 0.5);
        approx(e.y, 1.0);

        // 0° = bottom to top
        let (s, e) = gradient_points(0, r, view, GradientRelativeTo::Window);
        approx(s.x, 0.5);
        approx(s.y, 1.0);
        approx(e.x, 0.5);
        approx(e.y, 0.0);

        // 90° = left to right
        let (s, e) = gradient_points(90, r, view, GradientRelativeTo::Window);
        approx(s.x, 0.0);
        approx(s.y, 0.5);
        approx(e.x, 1.0);
        approx(e.y, 0.5);

        // 45° = bottom-left to top-right
        let (s, e) = gradient_points(45, r, view, GradientRelativeTo::Window);
        approx(s.x, 0.0);
        approx(s.y, 1.0);
        approx(e.x, 1.0);
        approx(e.y, 0.0);
    }

    #[test]
    fn gradient_points_map_workspace_view_into_layer_unit_space() {
        // Window occupies the right half of a 1000x800 viewport.
        let r = CGRect::new(500.0, 0.0, 500.0, 800.0);
        let view = (1000.0, 800.0);
        // 90° left-to-right across the full viewport: x=0 maps to u=-1.0, x=1000 maps to u=1.0.
        let (s, e) = gradient_points(90, r, view, GradientRelativeTo::WorkspaceView);
        approx(s.x, -1.0);
        approx(s.y, 0.5);
        approx(e.x, 1.0);
        approx(e.y, 0.5);
    }
}
