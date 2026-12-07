//! The recent-windows switcher overlay (Alt+Tab): a row of live window thumbnails on a dimmed
//! display, most recently used first, with the selected one highlighted and its title below.
//! The list and selection come from `crate::mru::Switcher`; this only draws them.

use std::collections::HashMap;

use niri_config::appearance::Color;
use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;

use super::displays::Display;
use super::panel::{
    cg_color, layer_size, local_rect, place, rect_layer, rgba, text_layer, without_animation,
    Align, OverlayWindow, UI_FONT,
};
use super::thumbnails::{CapturedImage, ThumbnailCapturer};

/// Gap between thumbnails.
const GAP: f64 = 16.0;
/// Space kept clear at the display's left and right edges.
const MARGIN: f64 = 64.0;
const MIN_PREVIEW: f64 = 16.0;
const TITLE_GAP: f64 = 14.0;
const BACKDROP_ALPHA: f64 = 0.75;
/// Above every other makiwm overlay.
const LEVEL: isize = 27;

/// A window to show, with its current size in points.
#[derive(Debug, Clone)]
pub struct SwitcherCard {
    pub id: u64,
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

pub struct SwitcherOverlay {
    mtm: MainThreadMarker,
    window: Option<OverlayWindow>,
    thumbnails: HashMap<u64, CapturedImage>,
    capturer: ThumbnailCapturer,
}

impl SwitcherOverlay {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            window: None,
            thumbnails: HashMap::new(),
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

        let window = self
            .window
            .get_or_insert_with(|| OverlayWindow::new(self.mtm, display.frame, LEVEL));
        if window.frame() != display.frame {
            window.set_frame(display.frame);
        }
        let scale = display.scale;
        let (screen_w, screen_h) = (display.frame.size.width, display.frame.size.height);
        let thumbnails = &self.thumbnails;

        without_animation(|| {
            window.clear();
            window.root.addSublayer(&rect_layer(
                local_rect(0.0, 0.0, screen_w, screen_h),
                &rgba(0.0, 0.0, 0.0, BACKDROP_ALPHA),
                0.0,
            ));

            let white = rgba(1.0, 1.0, 1.0, 0.95);
            let dim = rgba(1.0, 1.0, 1.0, 0.6);

            // Size every preview: scaled down by `max-scale`, no taller than `max-height`.
            let sizes: Vec<(f64, f64)> = cards
                .iter()
                .map(|c| {
                    let (w, h) = (c.width.max(1.0), c.height.max(1.0));
                    let s = style
                        .max_scale
                        .min(style.max_height / h)
                        .min(screen_h * 0.6 / h);
                    ((w * s).max(MIN_PREVIEW), (h * s).max(MIN_PREVIEW))
                })
                .collect();
            let strip_h = sizes.iter().map(|s| s.1).fold(0.0, f64::max);
            let strip_w =
                sizes.iter().map(|s| s.0).sum::<f64>() + GAP * cards.len().saturating_sub(1) as f64;

            // Center the strip; when it is wider than the screen, scroll it so the selection
            // stays in view.
            let avail = screen_w - MARGIN * 2.0;
            let mut xs = Vec::with_capacity(sizes.len());
            let mut x = 0.0;
            for (w, _) in &sizes {
                xs.push(x);
                x += w + GAP;
            }
            let offset = if strip_w <= avail {
                (screen_w - strip_w) / 2.0
            } else {
                let sel = cards
                    .iter()
                    .position(|c| Some(c.id) == selected)
                    .unwrap_or(0);
                let sel_center = xs[sel] + sizes[sel].0 / 2.0;
                let scroll = (sel_center - avail / 2.0).clamp(0.0, strip_w - avail);
                MARGIN - scroll
            };
            let strip_y = ((screen_h - strip_h) / 2.0).round();

            let scope = text_layer(scope_label, UI_FONT, 13.0, &dim, scale, Align::Center, None);
            let (scope_w, scope_h) = layer_size(&scope);
            place(
                &scope,
                (screen_w - scope_w) / 2.0,
                strip_y - style.highlight_padding - TITLE_GAP - scope_h,
            );
            window.root.addSublayer(&scope);

            let highlight = cg_color(style.highlight_color);
            let fallback_bg = rgba(0.16, 0.17, 0.20, 0.96);
            for ((card, (w, h)), cx) in cards.iter().zip(&sizes).zip(&xs) {
                let x = (offset + cx).round();
                let y = strip_y + (strip_h - h) / 2.0;
                if Some(card.id) == selected {
                    let pad = style.highlight_padding;
                    window.root.addSublayer(&rect_layer(
                        local_rect(x - pad, y - pad, w + pad * 2.0, h + pad * 2.0),
                        &highlight,
                        style.highlight_radius,
                    ));
                }

                let preview = rect_layer(local_rect(x, y, *w, *h), &fallback_bg, 6.0);
                preview.setMasksToBounds(true);
                match thumbnails.get(&card.id).filter(|img| !img.0.is_null()) {
                    Some(img) => unsafe {
                        preview.setContents(Some(&*(img.0 as *const AnyObject)));
                    },
                    None => {
                        // No capture (e.g. no Screen Recording permission): name the app.
                        let name = card.app_id.as_deref().unwrap_or(&card.title);
                        let label = text_layer(
                            name,
                            UI_FONT,
                            12.0,
                            &dim,
                            scale,
                            Align::Center,
                            Some(*w - 8.0),
                        );
                        let (lw, lh) = layer_size(&label);
                        place(&label, (w - lw) / 2.0, (h - lh) / 2.0);
                        preview.addSublayer(&label);
                    }
                }
                window.root.addSublayer(&preview);
            }

            if let Some(card) = cards.iter().find(|c| Some(c.id) == selected) {
                let title = text_layer(
                    &card.title,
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
                    strip_y + strip_h + style.highlight_padding + TITLE_GAP,
                );
                window.root.addSublayer(&title);
            }
        });

        window.show();
    }

    pub fn hide(&mut self) {
        if let Some(window) = &self.window {
            window.hide();
            without_animation(|| window.clear());
        }
        self.thumbnails.clear();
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
