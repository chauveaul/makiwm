//! A short-lived notice at the top of a display, like niri's config notification: "Failed to
//! load the config" or "Config reloaded". Click-through, and it hides itself after a while.

use std::time::{Duration, Instant};

use niri_config::BannerPosition;
use objc2::MainThreadMarker;

use super::displays::Display;
use super::ffi::CGRect;
use super::panel::{
    layer_size, local_rect, place, rect_layer, rgba, text_layer, without_animation, Align,
    OverlayWindow, MONO_FONT,
};

const TITLE_SIZE: f64 = 14.0;
const DETAIL_SIZE: f64 = 12.0;
const PADDING_X: f64 = 18.0;
const PADDING_Y: f64 = 12.0;
const LINE_GAP: f64 = 4.0;
/// From the visible frame's edge (under the menu bar, above the Dock).
const MARGIN: f64 = 12.0;
/// NSPopUpMenuWindowLevel: above status-bar-level windows, which is where notch utilities
/// (Alcove, DynamicLake, …) float, so they don't cover an error. Click-through and brief.
const LEVEL: isize = 101;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerKind {
    Error,
    Info,
}

pub struct Banner {
    mtm: MainThreadMarker,
    window: Option<OverlayWindow>,
    hide_at: Option<Instant>,
    position: BannerPosition,
}

impl Banner {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            window: None,
            hide_at: None,
            position: BannerPosition::default(),
        }
    }

    /// `macos { banner-position }`, used from the next banner.
    pub fn set_position(&mut self, position: BannerPosition) {
        self.position = position;
    }

    /// Shows `title` with an optional monospaced `detail` line on `display` for `duration`,
    /// replacing any banner already shown.
    pub fn show(
        &mut self,
        display: &Display,
        kind: BannerKind,
        title: &str,
        detail: Option<&str>,
        duration: Duration,
    ) {
        let window = self
            .window
            .get_or_insert_with(|| OverlayWindow::new(self.mtm, display.frame, LEVEL));
        if window.frame() != display.frame {
            window.set_frame(display.frame);
        }
        let scale = display.scale;
        let screen_w = display.frame.size.width;
        let position = self.position;

        without_animation(|| {
            window.clear();
            let white = rgba(1.0, 1.0, 1.0, 0.95);
            let dim = rgba(1.0, 1.0, 1.0, 0.7);
            let max_text = screen_w * 0.6;
            let title = text_layer(
                title,
                "HelveticaNeue-Bold",
                TITLE_SIZE,
                &white,
                scale,
                Align::Left,
                Some(max_text),
            );
            let detail = detail.map(|d| {
                text_layer(
                    d,
                    MONO_FONT,
                    DETAIL_SIZE,
                    &dim,
                    scale,
                    Align::Left,
                    Some(max_text),
                )
            });
            let (title_w, title_h) = layer_size(&title);
            let (detail_w, detail_h) = detail.as_ref().map_or((0.0, 0.0), |d| layer_size(d));
            let text_w = title_w.max(detail_w);
            let text_h = title_h + detail.as_ref().map_or(0.0, |_| LINE_GAP + detail_h);

            let panel_w = text_w + PADDING_X * 2.0;
            let panel_h = text_h + PADDING_Y * 2.0;
            let (panel_x, top) = panel_origin(position, display, panel_w, panel_h);
            let background = match kind {
                BannerKind::Error => rgba(0.45, 0.10, 0.10, 0.94),
                BannerKind::Info => rgba(0.09, 0.09, 0.11, 0.94),
            };
            let panel = rect_layer(
                local_rect(panel_x, top, panel_w, panel_h),
                &background,
                10.0,
            );
            panel.setBorderWidth(1.0);
            panel.setBorderColor(Some(&rgba(1.0, 1.0, 1.0, 0.15)));
            window.root.addSublayer(&panel);

            place(&title, panel_x + PADDING_X, top + PADDING_Y);
            window.root.addSublayer(&title);
            if let Some(detail) = &detail {
                place(
                    detail,
                    panel_x + PADDING_X,
                    top + PADDING_Y + title_h + LINE_GAP,
                );
                window.root.addSublayer(detail);
            }
        });
        window.show();
        self.hide_at = Some(Instant::now() + duration);
    }

    /// Hides the banner once its time is up; call every frame.
    pub fn tick(&mut self) {
        if self.hide_at.is_some_and(|at| Instant::now() >= at) {
            self.hide();
        }
    }

    pub fn hide(&mut self) {
        self.hide_at = None;
        if let Some(window) = &self.window {
            window.hide();
            without_animation(|| window.clear());
        }
    }
}

/// A one-line summary of a config error report: the most specific message and where it is,
/// e.g. "found `}`, expected `;` (config.kdl:3:43)". The full report (from `makiwm validate` or
/// the log) is a multi-line diagram whose first line only says "error loading config".
pub fn config_error_summary(report: &str) -> String {
    let plain = strip_ansi(report);
    let lines: Vec<&str> = plain.lines().map(str::trim).collect();
    let clean = |l: &str| {
        l.trim_start_matches("Error:")
            .trim()
            .trim_start_matches(['×', '╰', '├', '─', '▶', ' '])
            .trim()
            .to_owned()
    };
    // The detailed diagnostic, then the innermost cause, then whatever comes first.
    let message = lines
        .iter()
        .rev()
        .find(|l| l.starts_with("Error:"))
        .or_else(|| lines.iter().rev().find(|l| l.starts_with("╰─▶")))
        .or_else(|| lines.iter().find(|l| !l.is_empty()))
        .map(|l| clean(l))
        .unwrap_or_default();
    // Continuation lines of the message start with "│".
    let message = match lines.iter().position(|l| clean(l) == message) {
        Some(at) => lines[at + 1..]
            .iter()
            .take_while(|l| l.starts_with('│') && l.len() > 1)
            .fold(message, |acc, l| {
                format!("{acc} {}", l.trim_start_matches('│').trim())
            }),
        None => message,
    };
    // The header names the snippet's first line; the line the pointer (`·`) marks is the one
    // with the error.
    let header = lines.iter().find_map(|l| {
        let start = l.find("╭─[")? + "╭─[".len();
        let end = l[start..].find(']')? + start;
        Some(l[start..end].to_owned())
    });
    let mut numbered = None;
    let mut marked = None;
    for l in &lines {
        if let Some((n, _)) = l.split_once('│') {
            if let Ok(n) = n.trim().parse::<u32>() {
                numbered = Some(n);
            }
        } else if l.starts_with('·') && marked.is_none() {
            marked = numbered;
        }
    }
    let location = header.map(|h| match (h.split(':').next(), marked) {
        (Some(file), Some(line)) => format!("{file}:{line}"),
        _ => h,
    });
    match location {
        Some(loc) => format!("{message} ({loc})"),
        None => message,
    }
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // Skip "[...<letter>".
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Where the banner's panel goes on `display`, relative to the display's top-left corner.
fn panel_origin(position: BannerPosition, display: &Display, w: f64, h: f64) -> (f64, f64) {
    let CGRect { origin, size } = display.visible_frame;
    // The visible frame, relative to the display (it's in global coordinates).
    let left = origin.x - display.frame.origin.x;
    let top = origin.y - display.frame.origin.y;
    let (right, bottom) = (left + size.width, top + size.height);
    let center_x = (left + (size.width - w) / 2.0).round();
    match position {
        BannerPosition::TopCenter => (center_x, top + MARGIN),
        BannerPosition::TopRight => ((right - w - MARGIN).round(), top + MARGIN),
        BannerPosition::BottomCenter => (center_x, (bottom - h - MARGIN).round()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "  × error loading config
  ├─▶ error parsing
  ╰─▶ error parsing KDL

Error:   × found `}`, expected `\"`, `(`, `;`, `{`,
  │ `null`, `true`, letter, newline, whitespace or end of input
   ╭─[broken.kdl:2:1]
 2 │     gaps 16
   ·                                           ╰── unexpected token
";

    #[test]
    fn summarizes_a_parse_error() {
        assert_eq!(
            config_error_summary(REPORT),
            "found `}`, expected `\"`, `(`, `;`, `{`, `null`, `true`, letter, newline, \
             whitespace or end of input (broken.kdl:2)"
        );
    }

    #[test]
    fn falls_back_to_the_innermost_cause_or_first_line() {
        assert_eq!(
            config_error_summary("  × error loading config\n  ╰─▶ No such file"),
            "No such file"
        );
        assert_eq!(config_error_summary("\n  plain message\n"), "plain message");
        assert_eq!(
            config_error_summary("\u{1b}[31m× bad\u{1b}[0m thing"),
            "bad thing"
        );
    }

    #[test]
    fn summarizes_a_real_config_error() {
        let dir = std::env::temp_dir().join(format!("makiwm-banner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.kdl");
        std::fs::write(&path, "binds {\n    Mod+H { focus-column-lef; }\n}\n").unwrap();
        let err = niri_config::Config::load(&path).config.unwrap_err();
        // The daemon gets it as `anyhow!("{err:?}")`.
        let summary = config_error_summary(&format!("{err:?}"));
        std::fs::remove_dir_all(&dir).unwrap();
        eprintln!("{summary}");
        assert!(summary.ends_with("(config.kdl:2)"), "{summary}");
        assert!(!summary.contains("error loading config"), "{summary}");
    }

    #[test]
    fn panel_origin_follows_banner_position() {
        // A 1000x800 display at x=1000, with a 25 pt menu bar and a 75 pt Dock.
        let display = Display {
            id: 1,
            name: "B".into(),
            frame: CGRect::new(1000.0, 0.0, 1000.0, 800.0),
            visible_frame: CGRect::new(1000.0, 25.0, 1000.0, 700.0),
            scale: 2.0,
            is_main: false,
        };
        let at = |p| panel_origin(p, &display, 200.0, 50.0);
        assert_eq!(at(BannerPosition::TopCenter), (400.0, 37.0));
        assert_eq!(at(BannerPosition::TopRight), (788.0, 37.0));
        assert_eq!(at(BannerPosition::BottomCenter), (400.0, 663.0));
    }
}
