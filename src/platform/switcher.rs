//! The recent-windows switcher overlay (Alt+Tab): a row of live window thumbnails on a dimmed
//! display, most recently used first, with the selected one highlighted, app icons + captions
//! under each card, mouse hover/click support, and the selected window's full title below.
//! The list and selection come from `crate::mru::Switcher`; this only draws and hit-tests them.

use std::collections::HashMap;

use niri_config::appearance::Color;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;
use objc2_app_kit::NSRunningApplication;
use objc2_core_graphics::CGImage;
use objc2_quartz_core::{CALayer, CATransaction};

use super::displays::Display;
use super::ffi::{pid_t, CGPoint};
use super::panel::{
    cg_color, layer_size, local_rect, place, rect_layer, rgba, text_layer, without_animation,
    Align, OverlayWindow, UI_FONT,
};
use super::thumbnails::{CapturedImage, ThumbnailCapturer};

/// Gap between thumbnails.
const GAP: f64 = 16.0;
/// Space kept clear at the display's left and right edges.
const MARGIN: f64 = 64.0;
/// Minimum card height before the strip scrolls horizontally instead of shrinking further.
const MIN_CARD_HEIGHT: f64 = 120.0;
const MIN_PREVIEW: f64 = 16.0;
/// App icon size under each card.
const ICON_SIZE: f64 = 18.0;
const ICON_TEXT_GAP: f64 = 6.0;
/// Space between the highlight bottom and each card's icon + caption row.
const CAPTION_GAP: f64 = 8.0;
const CAPTION_HEIGHT: f64 = 20.0;
const TITLE_GAP: f64 = 14.0;
const BACKDROP_ALPHA: f64 = 0.75;
/// Duration of the highlight sliding between cards.
const HIGHLIGHT_ANIM_SECS: f64 = 0.12;
/// Above every other makiwm overlay.
const LEVEL: isize = 27;

/// A window to show, with its current size in points.
#[derive(Debug, Clone)]
pub struct SwitcherCard {
    pub id: u64,
    pub pid: pid_t,
    pub title: String,
    pub app_id: Option<String>,
    pub width: f64,
    pub height: f64,
}

/// `recent-windows` look settings.
#[derive(Debug, Clone, Copy)]
pub struct SwitcherStyle {
    pub highlight_color: Color,
    pub highlight_padding: f64,
    pub highlight_radius: f64,
    pub max_height: f64,
    pub max_scale: f64,
}

/// Display-local geometry for one card in the switcher strip.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CardRect {
    id: u64,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    /// Click/hover target (preview + highlight padding + caption row below).
    hit_x: f64,
    hit_y: f64,
    hit_w: f64,
    hit_h: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct SwitcherLayout {
    cards: Vec<CardRect>,
    strip_y: f64,
    strip_h: f64,
    /// Origin of the display this layout was computed on (for global→local hit-testing).
    origin_x: f64,
    origin_y: f64,
    screen_w: f64,
    screen_h: f64,
}

impl SwitcherLayout {
    fn hit_test(&self, pt: CGPoint) -> Option<u64> {
        let lx = pt.x - self.origin_x;
        let ly = pt.y - self.origin_y;
        if lx < 0.0 || ly < 0.0 || lx > self.screen_w || ly > self.screen_h {
            return None;
        }
        self.cards.iter().find_map(|c| {
            let inside = lx >= c.hit_x
                && lx <= c.hit_x + c.hit_w
                && ly >= c.hit_y
                && ly <= c.hit_y + c.hit_h;
            inside.then_some(c.id)
        })
    }
}

/// Computes display-local positions and sizes for `cards`, shrinking all cards by one shared
/// factor so the strip fits within `screen_w - 2 * MARGIN` unless doing so would make the
/// tallest card shorter than `MIN_CARD_HEIGHT` (in which case it scrolls to keep `selected`
/// in view).
fn compute_layout(
    cards: &[(u64, f64, f64)],
    selected: Option<u64>,
    origin_x: f64,
    origin_y: f64,
    screen_w: f64,
    screen_h: f64,
    style: SwitcherStyle,
) -> SwitcherLayout {
    if cards.is_empty() {
        return SwitcherLayout {
            cards: Vec::new(),
            strip_y: (screen_h / 2.0).round(),
            strip_h: 0.0,
            origin_x,
            origin_y,
            screen_w,
            screen_h,
        };
    }

    let max_h = style.max_height.min(screen_h * 0.55).max(MIN_PREVIEW);
    let base_sizes: Vec<(f64, f64)> = cards
        .iter()
        .map(|&(_, w, h)| {
            let (w, h) = (w.max(1.0), h.max(1.0));
            let s = style.max_scale.min(max_h / h);
            ((w * s).max(MIN_PREVIEW), (h * s).max(MIN_PREVIEW))
        })
        .collect();

    let avail = (screen_w - MARGIN * 2.0).max(MIN_PREVIEW);
    let gaps_w = GAP * cards.len().saturating_sub(1) as f64;
    let base_sum_w: f64 = base_sizes.iter().map(|s| s.0).sum();
    let base_strip_w = base_sum_w + gaps_w;

    let fit = if base_strip_w > avail && base_sum_w > 0.0 {
        let needed = ((avail - gaps_w) / base_sum_w).max(0.0);
        let max_base_h = base_sizes.iter().map(|s| s.1).fold(0.0, f64::max);
        let min_fit = if max_base_h > MIN_CARD_HEIGHT {
            MIN_CARD_HEIGHT / max_base_h
        } else {
            1.0
        };
        needed.clamp(min_fit, 1.0)
    } else {
        1.0
    };

    let sizes: Vec<(f64, f64)> = base_sizes
        .iter()
        .map(|&(w, h)| ((w * fit).max(MIN_PREVIEW), (h * fit).max(MIN_PREVIEW)))
        .collect();

    let strip_h = sizes.iter().map(|s| s.1).fold(0.0, f64::max);
    let strip_w =
        sizes.iter().map(|s| s.0).sum::<f64>() + GAP * cards.len().saturating_sub(1) as f64;

    let mut xs = Vec::with_capacity(sizes.len());
    let mut x = 0.0;
    for &(w, _) in &sizes {
        xs.push(x);
        x += w + GAP;
    }

    let offset = if strip_w <= avail {
        (screen_w - strip_w) / 2.0
    } else {
        let sel = cards
            .iter()
            .position(|(id, _, _)| Some(*id) == selected)
            .unwrap_or(0);
        let sel_center = xs[sel] + sizes[sel].0 / 2.0;
        let scroll = (sel_center - avail / 2.0).clamp(0.0, strip_w - avail);
        MARGIN - scroll
    };

    let strip_y = ((screen_h - strip_h) / 2.0).round();
    let pad = style.highlight_padding;
    let hit_y = strip_y - pad;
    let hit_h = strip_h + pad * 2.0 + CAPTION_GAP + CAPTION_HEIGHT;

    let placed = cards
        .iter()
        .zip(&sizes)
        .zip(&xs)
        .map(|((&(id, _, _), &(w, h)), &cx)| {
            let card_x = (offset + cx).round();
            let card_y = (strip_y + (strip_h - h) / 2.0).round();
            let hit_pad_x = pad.min(GAP / 2.0);
            CardRect {
                id,
                x: card_x,
                y: card_y,
                w,
                h,
                hit_x: card_x - hit_pad_x,
                hit_y,
                hit_w: w + hit_pad_x * 2.0,
                hit_h,
            }
        })
        .collect();

    SwitcherLayout {
        cards: placed,
        strip_y,
        strip_h,
        origin_x,
        origin_y,
        screen_w,
        screen_h,
    }
}

struct LayerTree {
    backdrop: Retained<CALayer>,
    highlight: Retained<CALayer>,
    content: Retained<CALayer>,
}

pub struct SwitcherOverlay {
    mtm: MainThreadMarker,
    window: Option<OverlayWindow>,
    layers: Option<LayerTree>,
    highlight_visible: bool,
    layout: Option<SwitcherLayout>,
    thumbnails: HashMap<u64, CapturedImage>,
    icons: HashMap<pid_t, Option<Retained<CGImage>>>,
    capturer: ThumbnailCapturer,
}

impl SwitcherOverlay {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            window: None,
            layers: None,
            highlight_visible: false,
            layout: None,
            thumbnails: HashMap::new(),
            icons: HashMap::new(),
            capturer: ThumbnailCapturer::new(),
        }
    }

    /// Draws the switcher; call again whenever the selection, scope or list changes.
    pub fn show(
        &mut self,
        display: &Display,
        cards: &[SwitcherCard],
        selected: Option<u64>,
        scope_label: &str,
        style: SwitcherStyle,
    ) {
        // Capture each window once per opening, in the background and in switcher order (the
        // selected and nearest cards first). Cards show the app name until their image arrives.
        self.capturer.request(cards.iter().map(|c| c.id));

        // Cache app icons per PID for this opening.
        for card in cards {
            self.icons
                .entry(card.pid)
                .or_insert_with(|| app_icon_for_pid(card.pid));
        }

        let window = self
            .window
            .get_or_insert_with(|| OverlayWindow::new(self.mtm, display.frame, LEVEL));
        if window.frame() != display.frame {
            window.set_frame(display.frame);
        }

        let layers = self.layers.get_or_insert_with(|| {
            let backdrop = CALayer::new();
            backdrop.setZPosition(0.0);
            let highlight = CALayer::new();
            highlight.setZPosition(1.0);
            highlight.setHidden(true);
            let content = CALayer::new();
            content.setZPosition(2.0);
            without_animation(|| {
                window.clear();
                window.root.addSublayer(&backdrop);
                window.root.addSublayer(&highlight);
                window.root.addSublayer(&content);
            });
            LayerTree {
                backdrop,
                highlight,
                content,
            }
        });

        let scale = display.scale;
        let (screen_w, screen_h) = (display.frame.size.width, display.frame.size.height);
        let dims: Vec<(u64, f64, f64)> = cards.iter().map(|c| (c.id, c.width, c.height)).collect();
        let layout = compute_layout(
            &dims,
            selected,
            display.frame.origin.x,
            display.frame.origin.y,
            screen_w,
            screen_h,
            style,
        );

        let thumbnails = &self.thumbnails;
        let icons = &self.icons;
        let mut selected_highlight = None;

        without_animation(|| {
            layers
                .backdrop
                .setFrame(local_rect(0.0, 0.0, screen_w, screen_h));
            layers
                .backdrop
                .setBackgroundColor(Some(&rgba(0.0, 0.0, 0.0, BACKDROP_ALPHA)));

            layers
                .content
                .setFrame(local_rect(0.0, 0.0, screen_w, screen_h));
            // SAFETY: `None` detaches every sublayer before rebuilding the cards container.
            unsafe { layers.content.setSublayers(None) };

            let white = rgba(1.0, 1.0, 1.0, 0.95);
            let dim = rgba(1.0, 1.0, 1.0, 0.65);
            let fallback_bg = rgba(0.16, 0.17, 0.20, 0.96);
            let pad = style.highlight_padding;

            let scope = text_layer(scope_label, UI_FONT, 13.0, &dim, scale, Align::Center, None);
            let (scope_w, scope_h) = layer_size(&scope);
            place(
                &scope,
                (screen_w - scope_w) / 2.0,
                layout.strip_y - pad - TITLE_GAP - scope_h,
            );
            layers.content.addSublayer(&scope);

            let caption_y = layout.strip_y + layout.strip_h + pad + CAPTION_GAP;

            for (card, rect) in cards.iter().zip(&layout.cards) {
                if Some(card.id) == selected {
                    selected_highlight = Some(local_rect(
                        rect.x - pad,
                        rect.y - pad,
                        rect.w + pad * 2.0,
                        rect.h + pad * 2.0,
                    ));
                }

                let preview = rect_layer(
                    local_rect(rect.x, rect.y, rect.w, rect.h),
                    &fallback_bg,
                    6.0,
                );
                preview.setMasksToBounds(true);
                match thumbnails.get(&card.id).filter(|img| !img.0.is_null()) {
                    Some(img) => unsafe {
                        preview.setContents(Some(&*(img.0 as *const AnyObject)));
                    },
                    None => {
                        let name = card.app_id.as_deref().unwrap_or(&card.title);
                        let label = text_layer(
                            name,
                            UI_FONT,
                            12.0,
                            &dim,
                            scale,
                            Align::Center,
                            Some((rect.w - 8.0).max(1.0)),
                        );
                        let (lw, lh) = layer_size(&label);
                        place(&label, (rect.w - lw) / 2.0, (rect.h - lh) / 2.0);
                        preview.addSublayer(&label);
                    }
                }
                layers.content.addSublayer(&preview);

                // App icon + truncated caption under each card.
                let icon = icons.get(&card.pid).and_then(|i| i.as_ref());
                let caption_text = if !card.title.is_empty() {
                    card.title.as_str()
                } else {
                    card.app_id.as_deref().unwrap_or("")
                };
                let caption_color = if Some(card.id) == selected {
                    &white
                } else {
                    &dim
                };
                let icon_w = if icon.is_some() {
                    ICON_SIZE + ICON_TEXT_GAP
                } else {
                    0.0
                };
                let max_text_w = (rect.w - icon_w).max(0.0);
                let caption_layer = (!caption_text.is_empty() && max_text_w >= 16.0).then(|| {
                    text_layer(
                        caption_text,
                        UI_FONT,
                        12.0,
                        caption_color,
                        scale,
                        Align::Left,
                        Some(max_text_w),
                    )
                });
                let text_w = caption_layer
                    .as_ref()
                    .map(|l| layer_size(l).0)
                    .unwrap_or(0.0);
                let row_w = if icon.is_some() && caption_layer.is_some() {
                    ICON_SIZE + ICON_TEXT_GAP + text_w
                } else if icon.is_some() {
                    ICON_SIZE
                } else {
                    text_w
                };
                let mut cur_x = (rect.x + (rect.w - row_w) / 2.0).round();

                if let Some(cg_img) = icon {
                    let icon_layer = CALayer::new();
                    icon_layer.setFrame(local_rect(
                        cur_x,
                        caption_y + (CAPTION_HEIGHT - ICON_SIZE) / 2.0,
                        ICON_SIZE,
                        ICON_SIZE,
                    ));
                    unsafe {
                        icon_layer
                            .setContents(Some(&*(Retained::as_ptr(cg_img) as *const AnyObject)));
                    }
                    layers.content.addSublayer(&icon_layer);
                    cur_x += ICON_SIZE + ICON_TEXT_GAP;
                }
                if let Some(caption) = caption_layer {
                    let (_, ch) = layer_size(&caption);
                    place(&caption, cur_x, caption_y + (CAPTION_HEIGHT - ch) / 2.0);
                    layers.content.addSublayer(&caption);
                }
            }

            // Big title of the selected window below the captions row.
            if let Some(card) = cards.iter().find(|c| Some(c.id) == selected) {
                let heading = if !card.title.is_empty() {
                    card.title.as_str()
                } else {
                    card.app_id.as_deref().unwrap_or("")
                };
                if !heading.is_empty() {
                    let title = text_layer(
                        heading,
                        UI_FONT,
                        15.0,
                        &white,
                        scale,
                        Align::Center,
                        Some(screen_w * 0.8),
                    );
                    let (tw, _) = layer_size(&title);
                    place(
                        &title,
                        ((screen_w - tw) / 2.0).round(),
                        caption_y + CAPTION_HEIGHT + TITLE_GAP,
                    );
                    layers.content.addSublayer(&title);
                }
            }

            // Highlight style never animates; only its frame glides when switching cards.
            layers
                .highlight
                .setBackgroundColor(Some(&cg_color(style.highlight_color)));
            layers.highlight.setCornerRadius(style.highlight_radius);
        });

        match selected_highlight {
            Some(target) if !self.highlight_visible => {
                without_animation(|| {
                    layers.highlight.setFrame(target);
                    layers.highlight.setHidden(false);
                });
                self.highlight_visible = true;
            }
            Some(target) => {
                if layers.highlight.frame() != target {
                    CATransaction::begin();
                    CATransaction::setDisableActions(false);
                    CATransaction::setAnimationDuration(HIGHLIGHT_ANIM_SECS);
                    layers.highlight.setFrame(target);
                    CATransaction::commit();
                }
            }
            None => {
                without_animation(|| layers.highlight.setHidden(true));
                self.highlight_visible = false;
            }
        }

        self.layout = Some(layout);
        window.show();
    }

    /// Returns the card id under `pt` (global CoreGraphics coordinates), or `None` if `pt` is
    /// over the backdrop or outside the switcher.
    pub fn hit_test(&self, pt: CGPoint) -> Option<u64> {
        self.layout.as_ref()?.hit_test(pt)
    }

    pub fn hide(&mut self) {
        if let Some(window) = &self.window {
            window.hide();
            without_animation(|| window.clear());
        }
        self.layers = None;
        self.highlight_visible = false;
        self.layout = None;
        self.thumbnails.clear();
        self.icons.clear();
        self.capturer.reset();
    }

    /// Takes thumbnails captured since the last call. Returns true if there were any, in which
    /// case the switcher should be drawn again.
    pub fn poll_thumbnails(&mut self) -> bool {
        let new = self.capturer.poll();
        let any = !new.is_empty();
        self.thumbnails.extend(new);
        any
    }
}

fn app_icon_for_pid(pid: pid_t) -> Option<Retained<CGImage>> {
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

    fn default_style() -> SwitcherStyle {
        SwitcherStyle {
            highlight_color: Color::from_rgba8_unpremul(127, 200, 255, 255),
            highlight_padding: 8.0,
            highlight_radius: 8.0,
            max_height: 400.0,
            max_scale: 0.5,
        }
    }

    #[test]
    fn fits_cards_within_screen_with_shared_scale() {
        // 6 windows of 1440x900 on a 1800x1169 display: at base size each would be 640x400
        // (total > 3800 pt), so they should shrink uniformly to fit inside 1800 - 2*64 = 1672 pt.
        let cards: Vec<(u64, f64, f64)> = (1..=6).map(|id| (id, 1440.0, 900.0)).collect();
        let layout = compute_layout(&cards, Some(2), 0.0, 0.0, 1800.0, 1169.0, default_style());
        assert_eq!(layout.cards.len(), 6);

        let first = layout.cards.first().unwrap();
        let last = layout.cards.last().unwrap();
        assert!(
            first.x >= MARGIN - 1.0,
            "left edge within margin: {}",
            first.x
        );
        assert!(
            last.x + last.w <= 1800.0 - MARGIN + 1.0,
            "right edge within margin: {}",
            last.x + last.w
        );
        // All cards stay above the minimum height floor and keep their 16:10 aspect ratio.
        for card in &layout.cards {
            assert!(card.h >= MIN_CARD_HEIGHT);
            assert!((card.w / card.h - 1.6).abs() < 0.02);
        }
    }

    #[test]
    fn preserves_relative_proportions_across_mixed_card_sizes() {
        // Wide + tall windows shrink by the same shared factor.
        let cards = vec![(1, 2000.0, 900.0), (2, 1000.0, 900.0), (3, 2000.0, 900.0)];
        let layout = compute_layout(&cards, Some(1), 0.0, 0.0, 1800.0, 1169.0, default_style());
        let ratio = layout.cards[0].w / layout.cards[1].w;
        assert!(
            (ratio - 2.0).abs() < 0.02,
            "expected 2:1 width ratio, got {ratio}"
        );
        assert!(layout.cards[2].x + layout.cards[2].w <= 1800.0 - MARGIN + 1.0);
    }

    #[test]
    fn scrolls_when_cards_would_shrink_below_min_height() {
        // 15 windows of 1440x900 on 1800x1169 would shrink below 120 pt to fit, so they clamp
        // at MIN_CARD_HEIGHT and scroll to keep the selected card in view.
        let cards: Vec<(u64, f64, f64)> = (1..=15).map(|id| (id, 1440.0, 900.0)).collect();
        let layout = compute_layout(&cards, Some(15), 0.0, 0.0, 1800.0, 1169.0, default_style());
        for card in &layout.cards {
            assert!(
                (card.h - MIN_CARD_HEIGHT).abs() < 0.5,
                "expected min height {MIN_CARD_HEIGHT}, got {}",
                card.h
            );
        }
        let selected = layout.cards.last().unwrap();
        assert!(selected.x >= MARGIN - 1.0);
        assert!(selected.x + selected.w <= 1800.0 - MARGIN + 1.0);
        // The first card scrolled off the left side.
        assert!(layout.cards[0].x < 0.0);
    }

    #[test]
    fn hit_test_matches_cards_and_captions_and_misses_backdrop() {
        let cards = vec![(10, 1440.0, 900.0), (20, 1440.0, 900.0)];
        let layout = compute_layout(
            &cards,
            Some(10),
            100.0,
            50.0,
            1800.0,
            1169.0,
            default_style(),
        );
        let c0 = layout.cards[0];
        let c1 = layout.cards[1];

        // Center of card 10 preview (global coords = origin + local).
        assert_eq!(
            layout.hit_test(CGPoint {
                x: 100.0 + c0.x + c0.w / 2.0,
                y: 50.0 + c0.y + c0.h / 2.0,
            }),
            Some(10)
        );
        // Caption area directly under card 20.
        assert_eq!(
            layout.hit_test(CGPoint {
                x: 100.0 + c1.x + c1.w / 2.0,
                y: 50.0 + c1.hit_y + c1.hit_h - 4.0,
            }),
            Some(20)
        );
        // Backdrop corner returns None.
        assert_eq!(layout.hit_test(CGPoint { x: 110.0, y: 60.0 }), None);
    }
}
