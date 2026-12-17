//! `MacWindow`: bridges macOS Accessibility windows to `makiwm-layout`'s `LayoutElement`.

use std::cell::{Cell, RefCell};

use makiwm_layout::geometry::{Logical, Size, Transform};
use makiwm_layout::{
    AnimationSnapshot, LayoutElement, ResolvedWindowRules, SizingMode, Transaction,
};
use niri_config::Config;

use crate::platform::ax::{AxElement, WindowKind};
use crate::platform::ffi::{pid_t, CGWindowID};
use crate::platform::windows::DiscoveredWindow;
use crate::wm::{compute_window_rules, WindowInfo, WindowRuleInput};

/// A macOS window managed by `makiwm-layout`.
#[derive(Debug)]
pub struct MacWindow {
    pub id: u64,
    pub wid: CGWindowID,
    pub pid: pid_t,
    pub element: AxElement,
    pub app_id: String,
    #[allow(dead_code)]
    pub app_name: String,
    pub title: String,
    #[allow(dead_code)]
    pub kind: WindowKind,

    pub initial_size: Size<i32, Logical>,
    pub size: Cell<Size<i32, Logical>>,
    requested_size: Cell<Option<Size<i32, Logical>>>,
    /// The smallest size the app has let this window be, per axis (0 = unknown). macOS has no
    /// size hints for other apps' windows, so this is learned from resizes the app refused.
    learned_min_size: Cell<Size<i32, Logical>>,
    sizing_mode: Cell<SizingMode>,
    pending_sizing_mode: Cell<SizingMode>,
    is_windowed_fullscreen: Cell<bool>,
    pending_windowed_fullscreen: Cell<bool>,
    animate_next_configure: Cell<bool>,
    pending_commit: Cell<bool>,
    animation_snapshot: RefCell<Option<AnimationSnapshot>>,

    is_activated: Cell<bool>,
    is_active_in_column: Cell<bool>,
    pub is_floating: Cell<bool>,
    pub is_urgent: Cell<bool>,
    ignoring_opacity_rule: Cell<bool>,
    rules_dirty: Cell<bool>,
    rules: ResolvedWindowRules,
}

impl MacWindow {
    pub fn from_discovered(w: DiscoveredWindow, config: &Config, is_at_startup: bool) -> Self {
        let sz = Size::from((
            w.frame.size.width.round().max(1.0) as i32,
            w.frame.size.height.round().max(1.0) as i32,
        ));
        let is_floating = w.kind == WindowKind::Dialog;
        let mut win = Self {
            id: w.wid as u64,
            wid: w.wid,
            pid: w.pid,
            element: w.element,
            app_id: w.app_id,
            app_name: w.app_name,
            title: w.title,
            kind: w.kind,
            initial_size: sz,
            size: Cell::new(sz),
            requested_size: Cell::new(None),
            learned_min_size: Cell::new(Size::from((0, 0))),
            sizing_mode: Cell::new(SizingMode::Normal),
            pending_sizing_mode: Cell::new(SizingMode::Normal),
            is_windowed_fullscreen: Cell::new(false),
            pending_windowed_fullscreen: Cell::new(false),
            animate_next_configure: Cell::new(false),
            pending_commit: Cell::new(false),
            animation_snapshot: RefCell::new(None),
            is_activated: Cell::new(false),
            is_active_in_column: Cell::new(false),
            is_floating: Cell::new(is_floating),
            is_urgent: Cell::new(false),
            ignoring_opacity_rule: Cell::new(false),
            rules_dirty: Cell::new(false),
            rules: ResolvedWindowRules::default(),
        };
        win.recompute_rules(config, is_at_startup);
        win
    }

    pub fn effective_opacity(&self) -> f32 {
        if self.ignoring_opacity_rule.get() {
            1.0
        } else {
            self.rules.opacity.unwrap_or(1.0).clamp(0.0, 1.0)
        }
    }

    /// Returns `false` when a matching `window-rule` explicitly sets `shadow { off; }`.
    /// macOS windows have native drop shadows on by default unless disabled via the Dock plug-in.
    pub fn effective_shadow(&self) -> bool {
        !self.rules.shadow.off
    }

    pub fn toggle_opacity_rule(&self) {
        self.ignoring_opacity_rule
            .set(!self.ignoring_opacity_rule.get());
    }

    pub fn take_rules_dirty(&self) -> bool {
        self.rules_dirty.replace(false)
    }

    pub fn recompute_rules(&mut self, config: &Config, is_at_startup: bool) {
        self.rules = compute_window_rules(
            config,
            WindowRuleInput {
                app_id: self.app_id.as_str(),
                title: self.title.as_str(),
                is_active: self.is_activated.get(),
                is_active_in_column: self.is_active_in_column.get(),
                is_floating: self.is_floating.get(),
                is_urgent: self.is_urgent.get(),
                is_at_startup,
            },
        );
    }

    /// Commits pending layout-requested size/mode into the element state (headless equivalent of
    /// a Wayland surface commit), capturing an `AnimationSnapshot` for smooth resize animations.
    pub fn commit_pending(&self) -> bool {
        if !self.pending_commit.replace(false) {
            return false;
        }
        let mut changed = false;

        if let Some(req) = self.requested_size.get() {
            let mut new_size = self.initial_size;
            if req.w > 0 {
                new_size.w = req.w;
            }
            if req.h > 0 {
                new_size.h = req.h;
            }
            let old_size = self.size.get();
            if old_size != new_size {
                if self.animate_next_configure.get() {
                    self.animation_snapshot.replace(Some(AnimationSnapshot {
                        size: old_size.to_f64(),
                    }));
                }
                self.size.set(new_size);
                changed = true;
            }
        }
        self.animate_next_configure.set(false);

        if self.sizing_mode.get() != self.pending_sizing_mode.get() {
            self.sizing_mode.set(self.pending_sizing_mode.get());
            changed = true;
        }
        if self.is_windowed_fullscreen.get() != self.pending_windowed_fullscreen.get() {
            self.is_windowed_fullscreen
                .set(self.pending_windowed_fullscreen.get());
            changed = true;
        }
        changed
    }
}

impl MacWindow {
    /// Records that the app kept this window at least `w` points wide and/or `h` tall (`None`
    /// leaves that axis alone), so the layout sizes its column and tile to fit, as niri does
    /// with a Wayland client's minimum size. Returns true if the minimum grew.
    pub fn learn_min_size(&self, w: Option<i32>, h: Option<i32>) -> bool {
        let old = self.learned_min_size.get();
        let new = Size::from((
            w.map_or(old.w, |w| old.w.max(w)),
            h.map_or(old.h, |h| old.h.max(h)),
        ));
        self.learned_min_size.set(new);
        new != old
    }
}

impl LayoutElement for MacWindow {
    type Id = u64;

    fn id(&self) -> &Self::Id {
        &self.id
    }

    fn size(&self) -> Size<i32, Logical> {
        self.size.get()
    }

    fn request_size(
        &mut self,
        size: Size<i32, Logical>,
        mode: SizingMode,
        animate: bool,
        _transaction: Option<Transaction>,
    ) {
        if self.requested_size.get() != Some(size) {
            self.requested_size.set(Some(size));
            self.animate_next_configure.set(animate);
            self.pending_commit.set(true);
        }
        if self.pending_sizing_mode.get() != mode {
            self.pending_sizing_mode.set(mode);
            self.pending_commit.set(true);
        }
        if mode.is_fullscreen() && self.pending_windowed_fullscreen.get() {
            self.pending_windowed_fullscreen.set(false);
            self.pending_commit.set(true);
        }
    }

    fn min_size(&self) -> Size<i32, Logical> {
        self.learned_min_size.get()
    }

    fn max_size(&self) -> Size<i32, Logical> {
        Size::from((0, 0))
    }

    fn sizing_mode(&self) -> SizingMode {
        self.sizing_mode.get()
    }

    fn pending_sizing_mode(&self) -> SizingMode {
        self.pending_sizing_mode.get()
    }

    fn requested_size(&self) -> Option<Size<i32, Logical>> {
        self.requested_size.get()
    }

    fn is_windowed_fullscreen(&self) -> bool {
        self.is_windowed_fullscreen.get()
    }

    fn is_pending_windowed_fullscreen(&self) -> bool {
        self.pending_windowed_fullscreen.get()
    }

    fn request_windowed_fullscreen(&mut self, value: bool) {
        if self.pending_windowed_fullscreen.get() != value {
            self.pending_windowed_fullscreen.set(value);
            self.pending_commit.set(true);
        }
    }

    fn rules(&self) -> &ResolvedWindowRules {
        &self.rules
    }

    fn take_animation_snapshot(&mut self) -> Option<AnimationSnapshot> {
        self.animation_snapshot.borrow_mut().take()
    }

    fn set_activated(&mut self, active: bool) {
        if self.is_activated.replace(active) != active {
            self.rules_dirty.set(true);
        }
    }

    fn set_active_in_column(&mut self, active: bool) {
        if self.is_active_in_column.replace(active) != active {
            self.rules_dirty.set(true);
        }
    }

    fn set_floating(&mut self, floating: bool) {
        if self.is_floating.replace(floating) != floating {
            self.rules_dirty.set(true);
        }
    }

    fn is_urgent(&self) -> bool {
        self.is_urgent.get()
    }

    fn is_ignoring_opacity_window_rule(&self) -> bool {
        self.ignoring_opacity_rule.get()
    }

    fn set_preferred_scale_transform(&self, _scale: makiwm_layout::Scale, _transform: Transform) {}
}

impl WindowInfo for MacWindow {
    fn app_id(&self) -> Option<&str> {
        (!self.app_id.is_empty()).then_some(self.app_id.as_str())
    }

    fn title(&self) -> &str {
        &self.title
    }

    fn pid(&self) -> Option<i32> {
        Some(self.pid)
    }

    fn is_floating(&self) -> bool {
        self.is_floating.get()
    }

    fn set_urgent(&mut self, urgent: bool) {
        if self.is_urgent.replace(urgent) != urgent {
            self.rules_dirty.set(true);
        }
    }

    fn set_initial_size(&mut self, size: Size<i32, Logical>) {
        self.initial_size = size;
        self.size.set(size);
    }

    fn set_current_size(&mut self, size: Size<i32, Logical>) -> bool {
        if self.size.get() == size {
            return false;
        }
        self.size.set(size);
        self.requested_size.set(None);
        true
    }
}
