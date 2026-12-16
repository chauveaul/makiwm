//! Interactive live Overview overlay (`Mod+O`).
//!
//! When Overview opens, starts capturing window thumbnails in the background (see
//! `thumbnails`), displays a full-screen dimmed backdrop `NSWindow` per monitor
//! (matching niri's `overview { backdrop-color ... }`), and renders every window at its exact
//! zoomed `WindowPlacement` coordinates from `makiwm-layout`.
//!
//! Keyboard navigation (`Mod+H/J/K/L`, `Mod+Down/Up`, `Mod+1..9`, `Escape`, `Return`) updates
//! the zoomed strip smoothly at 120fps, and clicking any thumbnail activates that window and
//! closes Overview.

use std::collections::HashMap;

use makiwm_layout::WindowPlacement;
use niri_config::appearance::Color;
use niri_ipc::Workspace as IpcWorkspace;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSView, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_graphics::{CGColor, CGImage};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_quartz_core::{CALayer, CATransaction};

use super::displays::Display;
use super::ffi::{pid_t, CGPoint, CGRect};
use super::focus_ring::cg_to_ns_rect;
use super::mover::CaptureOpacity;
use super::panel::{
    app_icon_for_pid, layer_size, local_rect, place, rect_layer, rgba, text_layer, Align, UI_FONT,
};
use super::thumbnails::{CapturedImage, ThumbnailCapturer};

/// Window metadata used to render a fallback app icon + label on an Overview card before its live
/// thumbnail arrives (or when Screen Recording is unavailable).
#[derive(Debug, Clone)]
pub struct OverviewCardInfo {
    pub pid: pid_t,
    pub title: String,
    pub app_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct WorkspaceLabel {
    output_name: String,
    text: String,
    is_active: bool,
    /// Display-local X center and top Y where the pill should sit.
    center_x: f64,
    top_y: f64,
}

struct OutputBackdrop {
    frame: CGRect,
    scale: f64,
    window: Retained<NSWindow>,
    root_layer: Retained<CALayer>,
    label_layer: Retained<CALayer>,
    last_labels: Vec<WorkspaceLabel>,
    cards: HashMap<u64, CardLayers>,
}

struct CardLayers {
    container: Retained<CALayer>,
    placeholder: Retained<CALayer>,
    image: Retained<CALayer>,
    border: Retained<CALayer>,
    has_thumbnail: bool,
}

/// Manages per-monitor Overview backdrop windows, captured thumbnails, hover state, workspace
/// labels, and hit-testing.
pub struct OverviewOverlay {
    mtm: MainThreadMarker,
    open: bool,
    backdrop_color: Color,
    /// `output "…" { backdrop-color }`, by display name.
    output_backdrops: HashMap<String, Color>,
    ring_color: Color,
    ring_width: f64,
    corner_radius: f64,
    backdrops: HashMap<String, OutputBackdrop>,
    thumbnails: HashMap<u64, CapturedImage>,
    icons: HashMap<pid_t, Option<Retained<CGImage>>>,
    capturer: ThumbnailCapturer,
    /// Last rendered cards in global CG coordinates for click/hover/drag hit-testing.
    hit_cards: Vec<(u64, CGRect)>,
    hovered_id: Option<u64>,
}

impl OverviewOverlay {
    /// Puts the Overview backdrops back on their displays if macOS moved them, while open.
    pub fn repin(&self) {
        if !self.open {
            return;
        }
        for bd in self.backdrops.values() {
            super::panel::pin_window_origin(&bd.window, bd.frame);
        }
    }

    pub fn new(
        mtm: MainThreadMarker,
        backdrop_color: Color,
        ring_color: Color,
        ring_width: f64,
        corner_radius: f64,
        opacity: CaptureOpacity,
    ) -> Self {
        Self {
            mtm,
            open: false,
            backdrop_color,
            output_backdrops: HashMap::new(),
            ring_color,
            ring_width: ring_width.max(2.0),
            corner_radius: corner_radius.max(4.0),
            backdrops: HashMap::new(),
            thumbnails: HashMap::new(),
            icons: HashMap::new(),
            capturer: ThumbnailCapturer::new(opacity),
            hit_cards: Vec::new(),
            hovered_id: None,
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

    /// Per-display backdrop colors overriding `overview { backdrop-color }`.
    pub fn set_output_backdrops(&mut self, colors: HashMap<String, Color>) {
        self.output_backdrops = colors;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Starts capturing window thumbnails and shows per-monitor overview backdrop windows.
    pub fn open(&mut self, displays: &[Display], window_ids: &[u64]) {
        self.capturer.request(window_ids.iter().copied());
        self.ensure_backdrops(displays);

        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for (name, bd) in &self.backdrops {
            let color = self
                .output_backdrops
                .get(name)
                .copied()
                .unwrap_or(self.backdrop_color);
            let bg = CGColor::new_srgb(
                color.r as f64,
                color.g as f64,
                color.b as f64,
                (color.a as f64).min(0.92),
            );
            bd.root_layer.setBackgroundColor(Some(&bg));
            bd.window.orderFrontRegardless();
            super::panel::pin_window_origin(&bd.window, bd.frame);
        }
        CATransaction::commit();
        self.open = true;
    }

    /// Updates the hovered Overview card from global pointer coordinates. Returns `true` when the
    /// hovered card changed so the caller can refresh border highlights.
    pub fn set_hover(&mut self, pt: CGPoint) -> bool {
        let hit = self.hit_test(pt);
        if hit == self.hovered_id {
            return false;
        }
        self.hovered_id = hit;
        true
    }

    /// Updates card positions/sizes/borders and workspace strip labels from `makiwm-layout`'s
    /// zoomed `placements`.
    pub fn sync(
        &mut self,
        displays: &[Display],
        placements: &[WindowPlacement<u64>],
        workspaces: &[IpcWorkspace],
        card_info: &HashMap<u64, OverviewCardInfo>,
    ) {
        if !self.open {
            return;
        }
        self.ensure_backdrops(displays);
        self.hit_cards.clear();

        // Populate icon cache for any new PIDs before mutably borrowing backdrops.
        for p in placements {
            if !p.visible {
                continue;
            }
            if let Some(info) = card_info.get(&p.id) {
                self.icons
                    .entry(info.pid)
                    .or_insert_with(|| app_icon_for_pid(info.pid));
            }
        }

        let active_border = CGColor::new_srgb(
            self.ring_color.r as f64,
            self.ring_color.g as f64,
            self.ring_color.b as f64,
            1.0,
        );
        let hover_border = CGColor::new_srgb(1.0, 1.0, 1.0, 0.72);
        let inactive_border = CGColor::new_srgb(1.0, 1.0, 1.0, 0.14);
        let card_fallback_bg = CGColor::new_srgb(0.16, 0.17, 0.20, 0.96);
        let shadow_color = CGColor::new_srgb(0.0, 0.0, 0.0, 1.0);
        let placeholder_fg = rgba(1.0, 1.0, 1.0, 0.65);
        let hovered_id = self.hovered_id;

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

            let info = card_info.get(&p.id);
            let icon = info.and_then(|i| self.icons.get(&i.pid)?.as_ref());
            let bd_scale = bd.scale;

            let card = bd.cards.entry(p.id).or_insert_with(|| {
                let container = CALayer::new();
                container.setBackgroundColor(Some(&card_fallback_bg));
                container.setShadowColor(Some(&shadow_color));
                container.setShadowOpacity(0.45);
                container.setShadowRadius(14.0);
                container.setMasksToBounds(false);

                let placeholder = build_placeholder_layer(info, icon, &placeholder_fg, bd_scale, w);
                container.addSublayer(&placeholder);

                let image = CALayer::new();
                image.setMasksToBounds(true);
                image.setGeometryFlipped(false);
                let has_thumbnail = if let Some(cap) = self.thumbnails.get(&p.id) {
                    set_image(&image, cap);
                    placeholder.setHidden(true);
                    true
                } else {
                    false
                };
                container.addSublayer(&image);

                let border = CALayer::new();
                border.setBackgroundColor(None);
                container.addSublayer(&border);

                bd.root_layer.addSublayer(&container);
                CardLayers {
                    container,
                    placeholder,
                    image,
                    border,
                    has_thumbnail,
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

            if !card.has_thumbnail {
                let (pw, ph) = layer_size(&card.placeholder);
                place(
                    &card.placeholder,
                    ((w - pw) * 0.5).round(),
                    ((h - ph) * 0.5).round(),
                );
            }

            card.image.setFrame(local_bounds);
            card.image.setCornerRadius(radius);

            let is_hovered = hovered_id == Some(p.id);
            let pad = if p.is_active {
                self.ring_width
            } else if is_hovered {
                2.5
            } else {
                1.0
            };
            card.border.setFrame(objc2_core_foundation::CGRect::new(
                objc2_core_foundation::CGPoint::new(-pad, -pad),
                objc2_core_foundation::CGSize::new(w + pad * 2.0, h + pad * 2.0),
            ));
            card.border.setCornerRadius(radius + pad * 0.5);
            card.border.setBorderWidth(pad);
            card.border.setBorderColor(Some(if p.is_active {
                &active_border
            } else if is_hovered {
                &hover_border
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

        // Draw subtle workspace strip labels above each visible workspace strip.
        let display_frames: HashMap<String, CGRect> = self
            .backdrops
            .iter()
            .map(|(name, bd)| (name.clone(), bd.frame))
            .collect();
        let all_labels = compute_workspace_labels(placements, workspaces, &display_frames);
        let mut labels_by_out: HashMap<String, Vec<WorkspaceLabel>> = HashMap::new();
        for lbl in all_labels {
            labels_by_out
                .entry(lbl.output_name.clone())
                .or_default()
                .push(lbl);
        }

        for (out_name, bd) in &mut self.backdrops {
            let desired = labels_by_out.remove(out_name.as_str()).unwrap_or_default();
            if bd.last_labels != desired {
                unsafe { bd.label_layer.setSublayers(None) };
                let active_bg = rgba(0.16, 0.18, 0.24, 0.88);
                let inactive_bg = rgba(0.10, 0.11, 0.14, 0.72);
                let active_fg = rgba(1.0, 1.0, 1.0, 0.94);
                let inactive_fg = rgba(1.0, 1.0, 1.0, 0.68);
                let pill_border = rgba(1.0, 1.0, 1.0, 0.16);

                for lbl in &desired {
                    let fg = if lbl.is_active {
                        &active_fg
                    } else {
                        &inactive_fg
                    };
                    let bg = if lbl.is_active {
                        &active_bg
                    } else {
                        &inactive_bg
                    };
                    let text =
                        text_layer(&lbl.text, UI_FONT, 12.0, fg, bd.scale, Align::Center, None);
                    let (tw, th) = layer_size(&text);
                    let pad_x = 10.0;
                    let pad_y = 4.0;
                    let pw = tw + pad_x * 2.0;
                    let ph = th + pad_y * 2.0;
                    let px = (lbl.center_x - pw / 2.0)
                        .clamp(12.0, (bd.frame.size.width - pw - 12.0).max(12.0))
                        .round();
                    let py = lbl.top_y.round();
                    let pill = rect_layer(local_rect(px, py, pw, ph), bg, ph * 0.5);
                    pill.setBorderWidth(1.0);
                    pill.setBorderColor(Some(&pill_border));
                    bd.label_layer.addSublayer(&pill);

                    place(&text, px + pad_x, py + pad_y);
                    bd.label_layer.addSublayer(&text);
                }
                bd.last_labels = desired;
            }
        }

        CATransaction::commit();
    }

    /// Shows thumbnails captured since the last call on their cards.
    pub fn poll_thumbnails(&mut self) {
        let new = self.capturer.poll();
        if new.is_empty() {
            return;
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for (id, img) in new {
            for bd in self.backdrops.values_mut() {
                if let Some(card) = bd.cards.get_mut(&id) {
                    set_image(&card.image, &img);
                    card.placeholder.setHidden(true);
                    card.has_thumbnail = true;
                }
            }
            self.thumbnails.insert(id, img);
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
            unsafe { bd.label_layer.setSublayers(None) };
            bd.last_labels.clear();
            bd.window.orderOut(None);
        }
        CATransaction::commit();
        self.thumbnails.clear();
        self.icons.clear();
        self.capturer.reset();
        self.hit_cards.clear();
        self.hovered_id = None;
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
                bd.scale = disp.scale;
                if bd.frame != disp.frame {
                    bd.frame = disp.frame;
                    let ns_rect = cg_to_ns_rect(self.mtm, disp.frame);
                    bd.window.setFrame_display(ns_rect, false);
                    super::panel::pin_window_origin(&bd.window, disp.frame);
                    bd.root_layer.setFrame(local_rect(
                        0.0,
                        0.0,
                        disp.frame.size.width,
                        disp.frame.size.height,
                    ));
                    bd.label_layer.setFrame(local_rect(
                        0.0,
                        0.0,
                        disp.frame.size.width,
                        disp.frame.size.height,
                    ));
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
            root_layer.setFrame(local_rect(
                0.0,
                0.0,
                disp.frame.size.width,
                disp.frame.size.height,
            ));

            let label_layer = CALayer::new();
            label_layer.setFrame(local_rect(
                0.0,
                0.0,
                disp.frame.size.width,
                disp.frame.size.height,
            ));
            label_layer.setZPosition(10.0);
            root_layer.addSublayer(&label_layer);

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
                    scale: disp.scale,
                    window,
                    root_layer,
                    label_layer,
                    last_labels: Vec::new(),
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

fn set_image(layer: &CALayer, img: &CapturedImage) {
    if !img.0.is_null() {
        unsafe {
            let obj = &*(img.0 as *const AnyObject);
            layer.setContents(Some(obj));
        }
    }
}

/// Builds a compact centered placeholder layer (app icon + window/app title) shown inside an
/// Overview card until its live thumbnail arrives.
fn build_placeholder_layer(
    info: Option<&OverviewCardInfo>,
    icon: Option<&Retained<CGImage>>,
    fg: &CGColor,
    scale: f64,
    card_w: f64,
) -> Retained<CALayer> {
    const ICON_SIZE: f64 = 40.0;
    const GAP: f64 = 8.0;

    let group = CALayer::new();
    let label_text = info
        .map(|i| {
            if !i.title.is_empty() {
                i.title.as_str()
            } else {
                i.app_id.as_deref().unwrap_or("")
            }
        })
        .unwrap_or("");
    let max_label_w = (card_w - 24.0).clamp(40.0, 260.0);
    let label = (!label_text.is_empty()).then(|| {
        text_layer(
            label_text,
            UI_FONT,
            12.0,
            fg,
            scale,
            Align::Center,
            Some(max_label_w),
        )
    });

    let (lw, lh) = label.as_ref().map(|l| layer_size(l)).unwrap_or((0.0, 0.0));
    let has_icon = icon.is_some();
    let total_w = if has_icon { lw.max(ICON_SIZE) } else { lw };
    let total_h = match (has_icon, label.is_some()) {
        (true, true) => ICON_SIZE + GAP + lh,
        (true, false) => ICON_SIZE,
        (false, true) => lh,
        (false, false) => 0.0,
    };
    group.setFrame(local_rect(0.0, 0.0, total_w, total_h));

    if let Some(cg_img) = icon {
        let icon_layer = CALayer::new();
        icon_layer.setFrame(local_rect(
            ((total_w - ICON_SIZE) * 0.5).round(),
            0.0,
            ICON_SIZE,
            ICON_SIZE,
        ));
        unsafe {
            icon_layer.setContents(Some(&*(Retained::as_ptr(cg_img) as *const AnyObject)));
        }
        group.addSublayer(&icon_layer);
    }
    if let Some(label) = label {
        let ly = if has_icon { ICON_SIZE + GAP } else { 0.0 };
        place(&label, ((total_w - lw) * 0.5).round(), ly.round());
        group.addSublayer(&label);
    }
    group
}

/// Computes display-local workspace label positions above each visible workspace strip in Overview.
fn compute_workspace_labels(
    placements: &[WindowPlacement<u64>],
    workspaces: &[IpcWorkspace],
    display_frames: &HashMap<String, CGRect>,
) -> Vec<WorkspaceLabel> {
    let ws_by_id: HashMap<u64, &IpcWorkspace> = workspaces.iter().map(|w| (w.id, w)).collect();
    // Keyed by (output_name, workspace_id) -> (min_y, min_x, max_x) in display-local coords.
    let mut strips: HashMap<(&str, u64), (f64, f64, f64)> = HashMap::new();

    for p in placements {
        if !p.visible {
            continue;
        }
        let Some(&frame) = display_frames.get(&p.output_name) else {
            continue;
        };
        let lx0 = p.rect.loc.x - frame.origin.x;
        let lx1 = lx0 + p.rect.size.w.max(20.0);
        let ly0 = p.rect.loc.y - frame.origin.y;
        strips
            .entry((p.output_name.as_str(), p.workspace_id.get()))
            .and_modify(|(min_y, min_x, max_x)| {
                *min_y = min_y.min(ly0);
                *min_x = min_x.min(lx0);
                *max_x = max_x.max(lx1);
            })
            .or_insert((ly0, lx0, lx1));
    }

    let mut labels = Vec::new();
    for ((out_name, ws_id), (min_y, min_x, max_x)) in strips {
        let Some(&frame) = display_frames.get(out_name) else {
            continue;
        };
        let (text, is_active) = match ws_by_id.get(&ws_id) {
            Some(ws) => {
                let text = match ws.name.as_deref() {
                    Some(name) => format!("{} · {name}", ws.idx),
                    None => format!("Workspace {}", ws.idx),
                };
                (text, ws.is_focused || ws.is_active)
            }
            None => (format!("Workspace {ws_id}"), false),
        };
        let center_x = ((min_x + max_x) * 0.5).clamp(0.0, frame.size.width);
        let top_y = (min_y - 30.0).max(10.0);
        labels.push(WorkspaceLabel {
            output_name: out_name.to_string(),
            text,
            is_active,
            center_x,
            top_y,
        });
    }
    labels.sort_by(|a, b| {
        a.output_name
            .cmp(&b.output_name)
            .then_with(|| a.top_y.total_cmp(&b.top_y))
            .then_with(|| a.text.cmp(&b.text))
    });
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use makiwm_layout::geometry::Rectangle;
    use makiwm_layout::WorkspaceId;

    #[test]
    fn computes_workspace_strip_labels_above_visible_cards() {
        let frames = HashMap::from([("A".to_string(), CGRect::new(0.0, 0.0, 1440.0, 900.0))]);
        let ws = vec![
            IpcWorkspace {
                id: 1,
                idx: 1,
                name: Some("code".into()),
                output: Some("A".into()),
                is_urgent: false,
                is_active: true,
                is_focused: true,
                active_window_id: Some(10),
            },
            IpcWorkspace {
                id: 2,
                idx: 2,
                name: None,
                output: Some("A".into()),
                is_urgent: false,
                is_active: false,
                is_focused: false,
                active_window_id: Some(20),
            },
        ];
        let placements = vec![
            WindowPlacement {
                id: 10,
                output_name: "A".into(),
                workspace_id: WorkspaceId::specific(1),
                rect: Rectangle::new((100.0, 200.0).into(), (400.0, 300.0).into()),
                scale: 0.5,
                visible: true,
                is_active: true,
                is_floating: false,
                is_fullscreen: false,
            },
            WindowPlacement {
                id: 11,
                output_name: "A".into(),
                workspace_id: WorkspaceId::specific(1),
                rect: Rectangle::new((520.0, 200.0).into(), (400.0, 300.0).into()),
                scale: 0.5,
                visible: true,
                is_active: false,
                is_floating: false,
                is_fullscreen: false,
            },
            WindowPlacement {
                id: 20,
                output_name: "A".into(),
                workspace_id: WorkspaceId::specific(2),
                rect: Rectangle::new((200.0, 600.0).into(), (400.0, 250.0).into()),
                scale: 0.5,
                visible: true,
                is_active: false,
                is_floating: false,
                is_fullscreen: false,
            },
        ];
        let labels = compute_workspace_labels(&placements, &ws, &frames);
        assert_eq!(labels.len(), 2);
        assert_eq!(labels[0].text, "1 · code");
        assert!(labels[0].is_active);
        assert_eq!(labels[0].top_y, 170.0);
        assert_eq!(labels[0].center_x, (100.0 + 920.0) * 0.5);
        assert_eq!(labels[1].text, "Workspace 2");
        assert!(!labels[1].is_active);
        assert_eq!(labels[1].top_y, 570.0);
    }
}
