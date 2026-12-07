// Ported from niri src/layout/closing_window.rs
// makiwm: textures/snapshots and rendering removed. The closing animation state (waiting on the
// transaction, then animating) and its geometry are kept so the daemon may draw a placeholder.
use crate::animation::Animation;
use crate::geometry::{Logical, Point, Size};
use crate::utils::transaction::TransactionBlocker;

#[derive(Debug)]
pub struct ClosingWindow {
    /// Size of the window geometry.
    geo_size: Size<f64, Logical>,

    /// Position in the workspace.
    pos: Point<f64, Logical>,

    /// The closing animation.
    anim_state: AnimationState,
}

#[derive(Debug)]
enum AnimationState {
    Waiting {
        blocker: TransactionBlocker,
        anim: Animation,
    },
    Animating(Animation),
}

impl AnimationState {
    pub fn new(blocker: TransactionBlocker, anim: Animation) -> Self {
        if !blocker.is_released() {
            Self::Waiting { blocker, anim }
        } else {
            Self::Animating(anim)
        }
    }
}

impl ClosingWindow {
    pub fn new(
        geo_size: Size<f64, Logical>,
        pos: Point<f64, Logical>,
        blocker: TransactionBlocker,
        anim: Animation,
    ) -> Self {
        Self {
            geo_size,
            pos,
            anim_state: AnimationState::new(blocker, anim),
        }
    }

    pub fn advance_animations(&mut self) {
        match &mut self.anim_state {
            AnimationState::Waiting { blocker, anim } => {
                if blocker.is_released() {
                    let anim = anim.restarted(0., 1., 0.);
                    self.anim_state = AnimationState::Animating(anim);
                }
            }
            AnimationState::Animating(_anim) => (),
        }
    }

    pub fn are_animations_ongoing(&self) -> bool {
        match &self.anim_state {
            AnimationState::Waiting { .. } => true,
            AnimationState::Animating(anim) => !anim.is_done(),
        }
    }

    pub fn geo_size(&self) -> Size<f64, Logical> {
        self.geo_size
    }

    pub fn pos(&self) -> Point<f64, Logical> {
        self.pos
    }

    /// Closing progress clamped to 0..1 (0 while waiting).
    pub fn progress(&self) -> f64 {
        match &self.anim_state {
            AnimationState::Waiting { .. } => 0.,
            AnimationState::Animating(anim) => anim.clamped_value().clamp(0., 1.),
        }
    }
}
