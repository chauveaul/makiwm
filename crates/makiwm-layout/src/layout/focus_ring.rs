// Ported from niri src/layout/focus_ring.rs
// makiwm: rendering removed (buffers, shaders, render()). Only the configuration and the size
// state that affects layout are kept.
use niri_config::CornerRadius;

use crate::geometry::{Logical, Rectangle, Size};

#[derive(Debug)]
pub struct FocusRing {
    full_size: Size<f64, Logical>,
    is_border: bool,
    is_active: bool,
    config: niri_config::FocusRing,
    thicken_corners: bool,
}

impl FocusRing {
    pub fn new(config: niri_config::FocusRing) -> Self {
        Self {
            full_size: Default::default(),
            is_border: false,
            is_active: false,
            config,
            thicken_corners: true,
        }
    }

    pub fn update_config(&mut self, config: niri_config::FocusRing) {
        self.config = config;
    }

    // makiwm: kept for API parity, only records sizes.
    #[allow(clippy::too_many_arguments)]
    pub fn update_render_elements(
        &mut self,
        win_size: Size<f64, Logical>,
        is_active: bool,
        is_border: bool,
        _is_urgent: bool,
        _view_rect: Rectangle<f64, Logical>,
        _radius: CornerRadius,
        _scale: f64,
        _alpha: f32,
    ) {
        let width = self.config.width;
        self.full_size = win_size + Size::from((width, width)).upscale(2.);
        self.is_border = is_border;
        self.is_active = is_active;
    }

    pub fn full_size(&self) -> Size<f64, Logical> {
        self.full_size
    }

    pub fn width(&self) -> f64 {
        self.config.width
    }

    pub fn is_off(&self) -> bool {
        self.config.off
    }

    pub fn set_thicken_corners(&mut self, value: bool) {
        self.thicken_corners = value;
    }

    pub fn config(&self) -> &niri_config::FocusRing {
        &self.config
    }
}
