// Ported from niri src/layout/insert_hint_element.rs
// makiwm: rendering removed. The element keeps its config and last computed size so the daemon
// can draw it (the insert hint rect itself is computed by ScrollingSpace / Monitor).
use niri_config::CornerRadius;

use crate::geometry::{Logical, Rectangle, Size};

#[derive(Debug)]
pub struct InsertHintElement {
    config: niri_config::InsertHint,
    size: Size<f64, Logical>,
}

impl InsertHintElement {
    pub fn new(config: niri_config::InsertHint) -> Self {
        Self {
            config,
            size: Size::default(),
        }
    }

    pub fn update_config(&mut self, config: niri_config::InsertHint) {
        self.config = config;
    }

    pub fn update_render_elements(
        &mut self,
        size: Size<f64, Logical>,
        _view_rect: Rectangle<f64, Logical>,
        _radius: CornerRadius,
        _scale: f64,
    ) {
        self.size = size;
    }

    pub fn size(&self) -> Size<f64, Logical> {
        self.size
    }

    pub fn config(&self) -> &niri_config::InsertHint {
        &self.config
    }
}
