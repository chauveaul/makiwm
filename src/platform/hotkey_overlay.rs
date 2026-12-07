//! The "Important Hotkeys" panel (`show-hotkey-overlay`), drawn centered on the active display.
//! What it lists comes from `crate::hotkeys`.

use objc2::MainThreadMarker;

use super::displays::Display;
use super::panel::{
    layer_size, local_rect, place, rect_layer, rgba, text_layer, without_animation, Align,
    OverlayWindow, MONO_FONT, UI_FONT,
};
use crate::hotkeys::{HotkeyRow, TITLE};

const FONT_SIZE: f64 = 14.0;
const TITLE_SIZE: f64 = 17.0;
const PADDING: f64 = 20.0;
const ROW_GAP: f64 = 7.0;
const COLUMN_GAP: f64 = 36.0;
const KEY_GAP: f64 = 14.0;
const KEY_PAD_X: f64 = 6.0;
const KEY_PAD_Y: f64 = 2.0;
/// Above the focus ring and Overview backdrop.
const LEVEL: isize = 26;

pub struct HotkeyOverlay {
    mtm: MainThreadMarker,
    window: Option<OverlayWindow>,
    visible: bool,
}

impl HotkeyOverlay {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            window: None,
            visible: false,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn show(&mut self, display: &Display, rows: &[HotkeyRow]) {
        let window = self
            .window
            .get_or_insert_with(|| OverlayWindow::new(self.mtm, display.frame, LEVEL));
        if window.frame() != display.frame {
            window.set_frame(display.frame);
        }
        let scale = display.scale;
        let (screen_w, screen_h) = (display.frame.size.width, display.frame.size.height);

        without_animation(|| {
            window.clear();

            let white = rgba(1.0, 1.0, 1.0, 0.95);
            let dim = rgba(1.0, 1.0, 1.0, 0.55);
            let key_bg = rgba(1.0, 1.0, 1.0, 0.12);

            let title = text_layer(
                TITLE,
                "HelveticaNeue-Bold",
                TITLE_SIZE,
                &white,
                scale,
                Align::Left,
                None,
            );
            let (title_w, title_h) = layer_size(&title);

            // Lay rows out in columns that fit the screen height.
            let cells: Vec<_> = rows
                .iter()
                .map(|row| {
                    let (key_text, key_color) = match &row.key {
                        Some(k) => (k.as_str(), &white),
                        None => ("(not bound)", &dim),
                    };
                    let key = text_layer(
                        key_text,
                        MONO_FONT,
                        FONT_SIZE - 1.0,
                        key_color,
                        scale,
                        Align::Left,
                        None,
                    );
                    let desc = text_layer(
                        &row.description,
                        UI_FONT,
                        FONT_SIZE,
                        &white,
                        scale,
                        Align::Left,
                        Some(screen_w * 0.35),
                    );
                    (key, desc, row.key.is_some())
                })
                .collect();
            let row_h = cells
                .iter()
                .map(|(k, d, _)| layer_size(k).1.max(layer_size(d).1) + KEY_PAD_Y * 2.0)
                .fold(0.0, f64::max);
            let available = screen_h * 0.85 - PADDING * 2.0 - title_h - ROW_GAP * 2.0;
            let per_column = ((available + ROW_GAP) / (row_h + ROW_GAP)).floor().max(1.0) as usize;
            let columns: Vec<_> = cells.chunks(per_column).collect();

            let col_sizes: Vec<(f64, f64)> = columns
                .iter()
                .map(|col| {
                    let key_w = col
                        .iter()
                        .map(|(k, _, _)| layer_size(k).0)
                        .fold(0.0, f64::max)
                        + KEY_PAD_X * 2.0;
                    let desc_w = col
                        .iter()
                        .map(|(_, d, _)| layer_size(d).0)
                        .fold(0.0, f64::max);
                    (key_w, desc_w)
                })
                .collect();
            let body_w: f64 = col_sizes.iter().map(|(k, d)| k + KEY_GAP + d).sum::<f64>()
                + COLUMN_GAP * (columns.len().saturating_sub(1)) as f64;
            let body_rows = columns.first().map_or(0, |c| c.len()) as f64;
            let body_h = body_rows * row_h + (body_rows - 1.0).max(0.0) * ROW_GAP;

            let panel_w = body_w.max(title_w) + PADDING * 2.0;
            let panel_h = PADDING * 2.0 + title_h + ROW_GAP * 2.0 + body_h;
            let panel_x = ((screen_w - panel_w) / 2.0).round();
            let panel_y = ((screen_h - panel_h) / 2.0).round();

            let panel = rect_layer(
                local_rect(panel_x, panel_y, panel_w, panel_h),
                &rgba(0.09, 0.09, 0.11, 0.94),
                12.0,
            );
            panel.setBorderWidth(1.0);
            panel.setBorderColor(Some(&rgba(1.0, 1.0, 1.0, 0.12)));
            window.root.addSublayer(&panel);

            place(
                &title,
                panel_x + (panel_w - title_w) / 2.0,
                panel_y + PADDING,
            );
            window.root.addSublayer(&title);

            let mut col_x = panel_x + PADDING;
            let body_y = panel_y + PADDING + title_h + ROW_GAP * 2.0;
            for (col, (key_w, desc_w)) in columns.iter().zip(&col_sizes) {
                let mut y = body_y;
                for (key, desc, bound) in col.iter() {
                    let (kw, kh) = layer_size(key);
                    if *bound {
                        let chip = rect_layer(
                            local_rect(col_x, y, kw + KEY_PAD_X * 2.0, row_h),
                            &key_bg,
                            5.0,
                        );
                        window.root.addSublayer(&chip);
                    }
                    place(key, col_x + KEY_PAD_X, y + (row_h - kh) / 2.0);
                    window.root.addSublayer(key);
                    let (_, dh) = layer_size(desc);
                    place(desc, col_x + key_w + KEY_GAP, y + (row_h - dh) / 2.0);
                    window.root.addSublayer(desc);
                    y += row_h + ROW_GAP;
                }
                col_x += key_w + KEY_GAP + desc_w + COLUMN_GAP;
            }
        });

        window.show();
        self.visible = true;
    }

    pub fn hide(&mut self) {
        if let Some(window) = &self.window {
            window.hide();
        }
        self.visible = false;
    }
}
