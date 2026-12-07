// Ported from niri src/layout/shadow.rs
// makiwm: rendering removed. Shadows never affect layout; only configuration is kept.
use niri_config::CornerRadius;

use crate::geometry::{Logical, Size};

#[derive(Debug)]
pub struct Shadow {
    config: niri_config::Shadow,
}

impl Shadow {
    pub fn new(config: niri_config::Shadow) -> Self {
        Self { config }
    }

    pub fn update_config(&mut self, config: niri_config::Shadow) {
        self.config = config;
    }

    // makiwm: no-op, kept for API parity.
    pub fn update_render_elements(
        &mut self,
        _win_size: Size<f64, Logical>,
        _is_active: bool,
        _radius: CornerRadius,
        _scale: f64,
        _alpha: f32,
    ) {
    }

    pub fn config(&self) -> &niri_config::Shadow {
        &self.config
    }
}
