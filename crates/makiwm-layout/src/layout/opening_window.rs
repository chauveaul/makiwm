// Ported from niri src/layout/opening_window.rs
// makiwm: offscreen rendering and the custom shader path removed. The animation state is kept,
// and the parameters of niri's non-shader fallback (rescale around the center + alpha) are exposed
// so the daemon can mimic it.
use crate::animation::Animation;

#[derive(Debug)]
pub struct OpenAnimation {
    anim: Animation,
}

impl OpenAnimation {
    pub fn new(anim: Animation) -> Self {
        Self { anim }
    }

    pub fn is_done(&self) -> bool {
        self.anim.is_done()
    }

    /// Scale applied around the window center (niri: `(progress / 2. + 0.5).max(0.)`).
    pub fn scale(&self) -> f64 {
        (self.anim.value() / 2. + 0.5).max(0.)
    }

    /// Alpha multiplier (niri: clamped progress).
    pub fn alpha(&self) -> f64 {
        self.anim.clamped_value().clamp(0., 1.)
    }
}
