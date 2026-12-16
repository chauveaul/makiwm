//! Visual window decorations overlay drawn with one lightweight transparent, click-through
//! `NSWindow` per display, holding reusable CoreAnimation `CALayer`s keyed by window id.
//!
//! Honors:
//! - `layout { focus-ring { off; width; active-color; active-gradient; urgent-color; ... } }`
//! - `layout { border { on; width; active-color; inactive-color; urgent-color; ... } }`
//! - `layout { insert-hint { off; color; gradient; } }` (shown during `Mod+Drag` interactive move)
//! - `window-rule { geometry-corner-radius ... }`

use std::collections::{HashMap, HashSet};

use makiwm_layout::InsertHintPlacement;
use niri_config::appearance::{Border, BorderRule, FocusRing, InsertHint};
use niri_config::utils::MergeWith as _;
use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::CALayer;

use super::displays::Display;
use super::ffi::CGRect;
use super::panel::{
    cg_color, local_rect, paint_fill_layer, paint_ring_layer, without_animation, OverlayWindow,
    Paint,
};

/// Float slightly above standard windows (level 3 = NSFloatingWindowLevel) so rings, borders,
/// and insert hints frame windows cleanly without stealing focus or clicks.
const LEVEL: isize = 3;

/// Per-window geometry and state needed to draw borders and focus rings.
#[derive(Debug, Clone)]
pub struct DecoratedWindow {
    pub id: u64,
    pub output_name: String,
    pub rect: CGRect,
    pub is_active: bool,
    pub is_floating: bool,
    pub is_fullscreen: bool,
    pub is_urgent: bool,
    pub focus_ring_rule: BorderRule,
    pub border_rule: BorderRule,
    pub corner_radius: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecorationsStyle {
    pub focus_ring: FocusRing,
    pub border: Border,
    pub insert_hint: InsertHint,
    pub corner_radius: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RingKind {
    Border,
    FocusRing,
}

#[derive(Debug, Clone, PartialEq)]
struct DesiredRing {
    output_name: String,
    key: (u64, RingKind),
    /// Display-local top-left coordinates.
    local_rect: CGRect,
    width: f64,
    radius: f64,
    paint: Paint,
    z: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct DesiredHint {
    output_name: String,
    /// Display-local top-left coordinates.
    local_rect: CGRect,
    radius: f64,
    paint: Paint,
}

struct CachedRing {
    layer: Retained<CALayer>,
    rect: CGRect,
    width: f64,
    radius: f64,
    paint: Paint,
    z: f64,
}

struct CachedHint {
    layer: Retained<CALayer>,
    rect: CGRect,
    radius: f64,
    paint: Paint,
}

struct DisplayDecorations {
    window: OverlayWindow,
    visible: bool,
    rings: HashMap<(u64, RingKind), CachedRing>,
    hint: Option<CachedHint>,
}

/// Click-through per-display overlay drawing focus rings, window borders, and drag insert hints.
pub struct DecorationsOverlay {
    mtm: MainThreadMarker,
    displays: HashMap<String, DisplayDecorations>,
    style: DecorationsStyle,
}

impl DecorationsOverlay {
    pub fn new(mtm: MainThreadMarker, style: DecorationsStyle) -> Self {
        Self {
            mtm,
            displays: HashMap::new(),
            style,
        }
    }

    pub fn update_config(&mut self, style: DecorationsStyle) {
        self.style = style;
    }

    /// Updates focus rings, window borders, and the interactive-move insert hint across all
    /// displays, reusing existing `CALayer`s and only touching layers whose geometry or style
    /// actually changed.
    pub fn update(
        &mut self,
        displays: &HashMap<String, Display>,
        windows: &[DecoratedWindow],
        insert_hint: Option<&InsertHintPlacement>,
    ) {
        let display_frames: HashMap<String, CGRect> =
            displays.iter().map(|(k, d)| (k.clone(), d.frame)).collect();
        let desired_rings = compute_window_decorations(windows, &display_frames, &self.style);
        let desired_hint = compute_insert_hint(insert_hint, &display_frames, &self.style);

        let mut rings_by_output: HashMap<&str, Vec<&DesiredRing>> = HashMap::new();
        for ring in &desired_rings {
            rings_by_output
                .entry(ring.output_name.as_str())
                .or_default()
                .push(ring);
        }

        // Drop overlays for disconnected displays (Drop hides their NSWindow).
        self.displays.retain(|name, _| displays.contains_key(name));

        // Hide displays with nothing to draw.
        for (name, dd) in &mut self.displays {
            let has_rings = rings_by_output.contains_key(name.as_str());
            let has_hint = desired_hint
                .as_ref()
                .is_some_and(|h| h.output_name == *name);
            if !has_rings && !has_hint {
                if dd.visible {
                    dd.window.hide();
                    dd.visible = false;
                }
                if !dd.rings.is_empty() || dd.hint.is_some() {
                    without_animation(|| {
                        for (_, ring) in dd.rings.drain() {
                            ring.layer.removeFromSuperlayer();
                        }
                        if let Some(h) = dd.hint.take() {
                            h.layer.removeFromSuperlayer();
                        }
                    });
                }
            }
        }

        // Collect all outputs that have at least one ring or insert hint.
        let mut active_outputs: HashSet<&str> = rings_by_output.keys().copied().collect();
        if let Some(ref h) = desired_hint {
            active_outputs.insert(h.output_name.as_str());
        }

        for name in active_outputs {
            let Some(display) = displays.get(name) else {
                continue;
            };
            let dd = self
                .displays
                .entry(name.to_owned())
                .or_insert_with(|| DisplayDecorations {
                    window: OverlayWindow::new(self.mtm, display.frame, LEVEL),
                    visible: false,
                    rings: HashMap::new(),
                    hint: None,
                });
            if dd.window.frame() != display.frame {
                dd.window.set_frame(display.frame);
            }

            let want_rings = rings_by_output.get(name).map(Vec::as_slice).unwrap_or(&[]);
            let want_keys: HashSet<(u64, RingKind)> = want_rings.iter().map(|r| r.key).collect();
            let want_hint = desired_hint.as_ref().filter(|h| h.output_name == name);

            let stale_keys: Vec<(u64, RingKind)> = dd
                .rings
                .keys()
                .copied()
                .filter(|k| !want_keys.contains(k))
                .collect();

            let view_size = (display.frame.size.width, display.frame.size.height);

            let rings_dirty = !stale_keys.is_empty()
                || want_rings.iter().any(|r| match dd.rings.get(&r.key) {
                    None => true,
                    Some(c) => {
                        !rects_close(c.rect, r.local_rect)
                            || (c.width - r.width).abs() > 0.01
                            || (c.radius - r.radius).abs() > 0.01
                            || c.paint != r.paint
                            || (c.z - r.z).abs() > 0.01
                    }
                });

            let hint_dirty = match (&dd.hint, want_hint) {
                (None, None) => false,
                (Some(c), Some(w)) => {
                    !rects_close(c.rect, w.local_rect)
                        || (c.radius - w.radius).abs() > 0.01
                        || c.paint != w.paint
                }
                _ => true,
            };

            if rings_dirty || hint_dirty {
                without_animation(|| {
                    for key in stale_keys {
                        if let Some(old) = dd.rings.remove(&key) {
                            old.layer.removeFromSuperlayer();
                        }
                    }

                    for r in want_rings {
                        let can_update_solid = matches!(r.paint, Paint::Solid(_))
                            && dd
                                .rings
                                .get(&r.key)
                                .is_some_and(|c| matches!(c.paint, Paint::Solid(_)));

                        if can_update_solid {
                            let c = dd.rings.get_mut(&r.key).unwrap();
                            if !rects_close(c.rect, r.local_rect) {
                                c.layer.setFrame(local_rect(
                                    r.local_rect.origin.x,
                                    r.local_rect.origin.y,
                                    r.local_rect.size.width,
                                    r.local_rect.size.height,
                                ));
                                c.rect = r.local_rect;
                            }
                            if (c.width - r.width).abs() > 0.01 {
                                c.layer.setBorderWidth(r.width);
                                c.width = r.width;
                            }
                            if (c.radius - r.radius).abs() > 0.01 {
                                c.layer.setCornerRadius(r.radius);
                                c.radius = r.radius;
                            }
                            if c.paint != r.paint {
                                if let Paint::Solid(col) = r.paint {
                                    let cg = cg_color(col);
                                    c.layer.setBorderColor(Some(&cg));
                                }
                                c.paint = r.paint;
                            }
                            if (c.z - r.z).abs() > 0.01 {
                                c.layer.setZPosition(r.z);
                                c.z = r.z;
                            }
                        } else {
                            let needs_rebuild = match dd.rings.get(&r.key) {
                                None => true,
                                Some(c) => {
                                    !rects_close(c.rect, r.local_rect)
                                        || (c.width - r.width).abs() > 0.01
                                        || (c.radius - r.radius).abs() > 0.01
                                        || c.paint != r.paint
                                        || (c.z - r.z).abs() > 0.01
                                }
                            };
                            if needs_rebuild {
                                if let Some(old) = dd.rings.remove(&r.key) {
                                    old.layer.removeFromSuperlayer();
                                }
                                let layer = paint_ring_layer(
                                    r.local_rect,
                                    r.paint,
                                    view_size,
                                    r.width,
                                    r.radius,
                                );
                                layer.setZPosition(r.z);
                                dd.window.root.addSublayer(&layer);
                                dd.rings.insert(
                                    r.key,
                                    CachedRing {
                                        layer,
                                        rect: r.local_rect,
                                        width: r.width,
                                        radius: r.radius,
                                        paint: r.paint,
                                        z: r.z,
                                    },
                                );
                            }
                        }
                    }

                    match want_hint {
                        Some(w) => {
                            let can_update_solid = matches!(w.paint, Paint::Solid(_))
                                && dd
                                    .hint
                                    .as_ref()
                                    .is_some_and(|c| matches!(c.paint, Paint::Solid(_)));
                            if can_update_solid {
                                let c = dd.hint.as_mut().unwrap();
                                if !rects_close(c.rect, w.local_rect) {
                                    c.layer.setFrame(local_rect(
                                        w.local_rect.origin.x,
                                        w.local_rect.origin.y,
                                        w.local_rect.size.width,
                                        w.local_rect.size.height,
                                    ));
                                    c.rect = w.local_rect;
                                }
                                if (c.radius - w.radius).abs() > 0.01 {
                                    c.layer.setCornerRadius(w.radius);
                                    c.radius = w.radius;
                                }
                                if c.paint != w.paint {
                                    if let Paint::Solid(col) = w.paint {
                                        let cg = cg_color(col);
                                        c.layer.setBackgroundColor(Some(&cg));
                                    }
                                    c.paint = w.paint;
                                }
                            } else {
                                if let Some(old) = dd.hint.take() {
                                    old.layer.removeFromSuperlayer();
                                }
                                let layer =
                                    paint_fill_layer(w.local_rect, w.paint, view_size, w.radius);
                                layer.setZPosition(-1.0);
                                dd.window.root.addSublayer(&layer);
                                dd.hint = Some(CachedHint {
                                    layer,
                                    rect: w.local_rect,
                                    radius: w.radius,
                                    paint: w.paint,
                                });
                            }
                        }
                        None => {
                            if let Some(old) = dd.hint.take() {
                                old.layer.removeFromSuperlayer();
                            }
                        }
                    }
                });
            }

            // Always re-assert front ordering when rings change (or when becoming visible) so
            // macOS Space switches, fullscreen exits, popups, or Dock restarts can't leave the
            // level-3 focus ring buried behind normal windows while `dd.visible` is still true.
            if !dd.visible || rings_dirty || hint_dirty {
                dd.window.show();
                dd.visible = true;
            }
        }
    }

    /// Re-orders visible decoration overlays to the front of their window level without stealing
    /// focus (e.g. after a Space change or app activation).
    pub fn reassert_order(&self) {
        for dd in self.displays.values() {
            if dd.visible {
                dd.window.show();
            }
        }
    }

    /// Puts visible decoration overlays back on their displays if macOS moved them.
    pub fn repin(&self) {
        for dd in self.displays.values().filter(|dd| dd.visible) {
            dd.window.repin();
        }
    }

    pub fn hide(&mut self) {
        for dd in self.displays.values_mut() {
            if dd.visible {
                dd.window.hide();
                dd.visible = false;
            }
        }
    }
}

fn compute_window_decorations(
    windows: &[DecoratedWindow],
    display_frames: &HashMap<String, CGRect>,
    style: &DecorationsStyle,
) -> Vec<DesiredRing> {
    let mut out = Vec::new();

    for w in windows {
        let Some(&bounds) = display_frames.get(&w.output_name) else {
            continue;
        };
        let mut border = style.border;
        border.merge_with(&w.border_rule);
        let mut focus_ring = style.focus_ring;
        focus_ring.merge_with(&w.focus_ring_rule);
        let corner_radius = w.corner_radius.unwrap_or(style.corner_radius).max(0.0);

        let border_on = !border.off && border.width > 0.0;
        let ring_on = !focus_ring.off && focus_ring.width > 0.0;

        let draw_border = border_on && !w.is_fullscreen;
        if draw_border {
            let bw = border.width;
            let outer = clamp_rect(expand_rect(w.rect, bw), bounds);
            let local = to_local(outer, bounds);
            let paint = resolve_border_paint(&border, w.is_active, w.is_urgent);
            let z = if w.is_active {
                2.0
            } else if w.is_floating {
                1.0
            } else {
                0.0
            };
            out.push(DesiredRing {
                output_name: w.output_name.clone(),
                key: (w.id, RingKind::Border),
                local_rect: local,
                width: bw,
                radius: corner_radius + bw * 0.5,
                paint,
                z,
            });
        }

        // Focus ring frames the active window (and urgent inactive windows, matching niri).
        let draw_ring = ring_on && (w.is_active || w.is_urgent);
        if draw_ring {
            let rw = focus_ring.width;
            let outer_pad = rw + if draw_border { border.width } else { 0.0 };
            let outer = clamp_rect(expand_rect(w.rect, outer_pad), bounds);
            let local = to_local(outer, bounds);
            let paint = resolve_ring_paint(&focus_ring, w.is_active, w.is_urgent);
            let z = if w.is_active { 3.0 } else { 1.5 };
            out.push(DesiredRing {
                output_name: w.output_name.clone(),
                key: (w.id, RingKind::FocusRing),
                local_rect: local,
                width: rw,
                radius: corner_radius + outer_pad * 0.5,
                paint,
                z,
            });
        }
    }

    out
}

fn compute_insert_hint(
    hint: Option<&InsertHintPlacement>,
    display_frames: &HashMap<String, CGRect>,
    style: &DecorationsStyle,
) -> Option<DesiredHint> {
    if style.insert_hint.off {
        return None;
    }
    let hint = hint?;
    let &bounds = display_frames.get(&hint.output_name)?;
    let global = CGRect::new(
        hint.rect.loc.x,
        hint.rect.loc.y,
        hint.rect.size.w.max(1.0),
        hint.rect.size.h.max(1.0),
    );
    let clamped = clamp_rect(global, bounds);
    let paint = Paint::from_opt(style.insert_hint.gradient, style.insert_hint.color);
    Some(DesiredHint {
        output_name: hint.output_name.clone(),
        local_rect: to_local(clamped, bounds),
        radius: style.corner_radius.max(0.0),
        paint,
    })
}

fn resolve_ring_paint(cfg: &FocusRing, is_active: bool, is_urgent: bool) -> Paint {
    if is_urgent {
        Paint::from_opt(cfg.urgent_gradient, cfg.urgent_color)
    } else if is_active {
        Paint::from_opt(cfg.active_gradient, cfg.active_color)
    } else {
        Paint::from_opt(cfg.inactive_gradient, cfg.inactive_color)
    }
}

fn resolve_border_paint(cfg: &Border, is_active: bool, is_urgent: bool) -> Paint {
    if is_urgent {
        Paint::from_opt(cfg.urgent_gradient, cfg.urgent_color)
    } else if is_active {
        Paint::from_opt(cfg.active_gradient, cfg.active_color)
    } else {
        Paint::from_opt(cfg.inactive_gradient, cfg.inactive_color)
    }
}

fn expand_rect(r: CGRect, pad: f64) -> CGRect {
    CGRect::new(
        r.origin.x - pad,
        r.origin.y - pad,
        r.size.width + pad * 2.0,
        r.size.height + pad * 2.0,
    )
}

fn to_local(r: CGRect, bounds: CGRect) -> CGRect {
    CGRect::new(
        r.origin.x - bounds.origin.x,
        r.origin.y - bounds.origin.y,
        r.size.width,
        r.size.height,
    )
}

fn rects_close(a: CGRect, b: CGRect) -> bool {
    (a.origin.x - b.origin.x).abs() <= 0.25
        && (a.origin.y - b.origin.y).abs() <= 0.25
        && (a.size.width - b.size.width).abs() <= 0.25
        && (a.size.height - b.size.height).abs() <= 0.25
}

/// Converts a CoreGraphics global top-left `CGRect` into Cocoa bottom-left `NSRect`.
/// Converts a CoreGraphics global rect (top-left origin) to Cocoa's (bottom-left origin of the
/// primary display). The primary display's height comes from CoreGraphics: AppKit's `NSScreen`
/// list can lag behind display changes in makiwm's bare `CFRunLoop`.
pub fn cg_to_ns_rect(mtm: MainThreadMarker, r: CGRect) -> NSRect {
    let cg_height = unsafe { super::ffi::CGDisplayBounds(super::ffi::CGMainDisplayID()) }
        .size
        .height;
    let primary_height = if cg_height > 0.0 {
        cg_height
    } else {
        NSScreen::screens(mtm)
            .iter()
            .next()
            .map(|s| s.frame().size.height)
            .unwrap_or(0.0)
    };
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
    use makiwm_layout::geometry::Rectangle;
    use niri_config::Config;

    fn displays_a() -> HashMap<String, CGRect> {
        HashMap::from([("A".to_string(), CGRect::new(0.0, 0.0, 1000.0, 800.0))])
    }

    fn style_from(kdl: &str) -> DecorationsStyle {
        let cfg = Config::parse_mem(kdl).expect("test config parses");
        DecorationsStyle {
            focus_ring: cfg.layout.focus_ring,
            border: cfg.layout.border,
            insert_hint: cfg.layout.insert_hint,
            corner_radius: 8.0,
        }
    }

    fn win(id: u64, x: f64, is_active: bool, is_urgent: bool) -> DecoratedWindow {
        DecoratedWindow {
            id,
            output_name: "A".to_string(),
            rect: CGRect::new(x, 100.0, 400.0, 600.0),
            is_active,
            is_floating: false,
            is_fullscreen: false,
            is_urgent,
            focus_ring_rule: BorderRule::default(),
            border_rule: BorderRule::default(),
            corner_radius: None,
        }
    }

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

    #[test]
    fn borders_frame_every_visible_window_with_active_inactive_and_urgent_colors() {
        let style = style_from(
            r##"
            layout {
                focus-ring { off; }
                border {
                    on
                    width 3
                    active-color "#00ff00"
                    inactive-color "#555555"
                    urgent-color "#ff0000"
                }
            }
            "##,
        );
        let wins = vec![
            win(1, 20.0, true, false),
            win(2, 440.0, false, false),
            win(3, 500.0, false, true),
        ];
        let rings = compute_window_decorations(&wins, &displays_a(), &style);
        assert_eq!(rings.len(), 3);
        assert_eq!(rings[0].paint, Paint::Solid(style.border.active_color));
        assert_eq!(rings[1].paint, Paint::Solid(style.border.inactive_color));
        assert_eq!(rings[2].paint, Paint::Solid(style.border.urgent_color));
        assert_eq!(rings[0].width, 3.0);
    }

    #[test]
    fn focus_ring_wraps_outside_border_when_both_are_on() {
        let style = style_from(
            r##"
            layout {
                focus-ring { width 4; }
                border { on; width 2; }
            }
            "##,
        );
        let wins = vec![win(1, 100.0, true, false), win(2, 520.0, false, false)];
        let rings = compute_window_decorations(&wins, &displays_a(), &style);
        // Active window gets both border (pad=2) and focus ring (pad=6); inactive gets border only.
        assert_eq!(rings.len(), 3);
        let border = rings
            .iter()
            .find(|r| r.key == (1, RingKind::Border))
            .unwrap();
        let ring = rings
            .iter()
            .find(|r| r.key == (1, RingKind::FocusRing))
            .unwrap();
        assert_eq!(border.local_rect.origin.x, 98.0);
        assert_eq!(ring.local_rect.origin.x, 94.0);
    }

    #[test]
    fn insert_hint_clamps_to_display_and_respects_off() {
        let hint = InsertHintPlacement {
            output_name: "A".to_string(),
            rect: Rectangle::new((-10.0, 20.0).into(), (40.0, 760.0).into()),
        };
        let on_style = style_from("");
        let drawn = compute_insert_hint(Some(&hint), &displays_a(), &on_style).unwrap();
        assert_eq!(drawn.local_rect.origin.x, 0.0);
        assert_eq!(drawn.local_rect.size.width, 30.0);
        assert_eq!(drawn.paint, Paint::Solid(on_style.insert_hint.color));

        let off_style = style_from("layout { insert-hint { off; }; }");
        assert!(compute_insert_hint(Some(&hint), &displays_a(), &off_style).is_none());

        let grad_style = style_from(
            r##"
            layout {
                focus-ring {
                    active-gradient from="#ff00aa" to="#00aaff" angle=45
                }
                insert-hint {
                    gradient from="#80c8ff80" to="#bbddff80" angle=90
                }
            }
            "##,
        );
        let grad_hint = compute_insert_hint(Some(&hint), &displays_a(), &grad_style).unwrap();
        assert_eq!(
            grad_hint.paint,
            Paint::Gradient(grad_style.insert_hint.gradient.unwrap())
        );
        let grad_rings =
            compute_window_decorations(&[win(1, 20.0, true, false)], &displays_a(), &grad_style);
        assert_eq!(
            grad_rings[0].paint,
            Paint::Gradient(grad_style.focus_ring.active_gradient.unwrap())
        );
    }

    #[test]
    fn per_window_rules_override_border_focus_ring_and_corner_radius() {
        let cfg = Config::parse_mem(
            r##"
            layout {
                focus-ring { width 4; active-color "#7fc8ff"; }
                border { off; }
            }
            window-rule {
                match app-id="kitty"
                focus-ring { off; }
                border {
                    on
                    width 3
                    active-color "#ff8800"
                }
                geometry-corner-radius 16
            }
            window-rule {
                match is-floating=true
                focus-ring {
                    width 6
                    active-color "#00ff88"
                }
            }
            "##,
        )
        .expect("test config parses");

        let style = DecorationsStyle {
            focus_ring: cfg.layout.focus_ring,
            border: cfg.layout.border,
            insert_hint: cfg.layout.insert_hint,
            corner_radius: 8.0,
        };

        let kitty_rules = crate::wm::compute_window_rules(
            &cfg,
            crate::wm::WindowRuleInput {
                app_id: "kitty",
                title: "term",
                is_active: true,
                is_active_in_column: true,
                is_floating: false,
                is_urgent: false,
                is_at_startup: false,
            },
        );
        let float_rules = crate::wm::compute_window_rules(
            &cfg,
            crate::wm::WindowRuleInput {
                app_id: "other",
                title: "dialog",
                is_active: true,
                is_active_in_column: true,
                is_floating: true,
                is_urgent: false,
                is_at_startup: false,
            },
        );
        let plain_rules = crate::wm::compute_window_rules(
            &cfg,
            crate::wm::WindowRuleInput {
                app_id: "other",
                title: "normal",
                is_active: true,
                is_active_in_column: true,
                is_floating: false,
                is_urgent: false,
                is_at_startup: false,
            },
        );

        let mut w_kitty = win(1, 20.0, true, false);
        w_kitty.focus_ring_rule = kitty_rules.focus_ring;
        w_kitty.border_rule = kitty_rules.border;
        w_kitty.corner_radius = kitty_rules
            .geometry_corner_radius
            .map(|cr| cr.top_left as f64);

        let mut w_float = win(2, 200.0, true, false);
        w_float.is_floating = true;
        w_float.focus_ring_rule = float_rules.focus_ring;
        w_float.border_rule = float_rules.border;
        w_float.corner_radius = float_rules
            .geometry_corner_radius
            .map(|cr| cr.top_left as f64);

        let mut w_plain = win(3, 400.0, true, false);
        w_plain.focus_ring_rule = plain_rules.focus_ring;
        w_plain.border_rule = plain_rules.border;
        w_plain.corner_radius = plain_rules
            .geometry_corner_radius
            .map(|cr| cr.top_left as f64);

        let rings = compute_window_decorations(&[w_kitty, w_float, w_plain], &displays_a(), &style);

        // kitty: focus ring off, border on (width 3, radius 16 + 1.5, orange)
        assert!(rings.iter().all(|r| r.key != (1, RingKind::FocusRing)));
        let kitty_border = rings
            .iter()
            .find(|r| r.key == (1, RingKind::Border))
            .expect("kitty border drawn");
        assert_eq!(kitty_border.width, 3.0);
        assert_eq!(kitty_border.radius, 17.5);
        assert_eq!(
            kitty_border.paint,
            Paint::Solid(niri_config::appearance::Color::from_rgba8_unpremul(
                0xff, 0x88, 0x00, 0xff
            ))
        );

        // floating window: custom focus ring (width 6, green), no border
        assert!(rings.iter().all(|r| r.key != (2, RingKind::Border)));
        let float_ring = rings
            .iter()
            .find(|r| r.key == (2, RingKind::FocusRing))
            .expect("floating focus ring drawn");
        assert_eq!(float_ring.width, 6.0);
        assert_eq!(float_ring.radius, 8.0 + 3.0);
        assert_eq!(
            float_ring.paint,
            Paint::Solid(niri_config::appearance::Color::from_rgba8_unpremul(
                0x00, 0xff, 0x88, 0xff
            ))
        );

        // plain window: global focus ring (width 4, blue), no border
        let plain_ring = rings
            .iter()
            .find(|r| r.key == (3, RingKind::FocusRing))
            .expect("plain focus ring drawn");
        assert_eq!(plain_ring.width, 4.0);
        assert_eq!(
            plain_ring.paint,
            Paint::Solid(style.focus_ring.active_color)
        );
    }
}
