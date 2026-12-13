//! Global `CGEventTap` for keybinds, mouse/wheel binds, and optional focus-follows-mouse.
//!
//! Runs on the main `CFRunLoop` (same thread as the daemon's event handling), so the callback
//! invokes the bind matcher directly without lock contention and immediately swallows matched
//! events (returning NULL) before they reach the focused app.
//!
//! The callback only decides whether to swallow an event. What the event *does* (running an
//! action, which may wait on slow apps over Accessibility) is queued in a [`TapQueue`] and
//! handled on the next run-loop turn, so slow handling never holds the tap and macOS never
//! disables it by timeout because of makiwm's own work (MAKI-55).

#![allow(non_upper_case_globals)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::rc::Rc;

use core_foundation_sys::base::CFRelease;
use core_foundation_sys::mach_port::{
    CFMachPortCreateRunLoopSource, CFMachPortInvalidate, CFMachPortRef,
};
use core_foundation_sys::runloop::{
    kCFRunLoopCommonModes, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRemoveSource,
    CFRunLoopSourceRef,
};
use niri_config::binds::Trigger;

use crate::overlays::OverlayFlags;

use super::ffi::*;
use super::keymap::{modifiers_from_cg_flags, translate_keycode, BindMatcher};

/// Input events dispatched from the `CGEventTap` to the daemon.
#[derive(Debug, Clone)]
pub enum TapEvent {
    BindTriggered(niri_config::Action),
    MouseMoved(CGPoint),
    OverviewHover(CGPoint),
    OverviewClick(CGPoint),
    OverviewMiddleClick(CGPoint),
    OverviewDragBegin(CGPoint),
    OverviewDragUpdate(CGPoint),
    OverviewDragEnd,
    OverviewClose,
    SwitcherHover(CGPoint),
    SwitcherClick(CGPoint),
    /// Input arrived while the hotkey overlay was showing; niri hides it on any key press,
    /// click or scroll, after the input itself is handled.
    HideHotkeyOverlay,
    PickerClick(CGPoint),
    PickerCancel,
    InteractiveMoveBegin(CGPoint),
    InteractiveMoveUpdate(CGPoint),
    InteractiveMoveEnd,
    InteractiveResizeBegin(CGPoint),
    InteractiveResizeUpdate(CGPoint),
    InteractiveResizeEnd,
    /// Native (non-Mod) left-mouse drag passed through to macOS, used to live-track floating
    /// window titlebar/edge drags even for apps that throttle or defer `AXMoved` notifications.
    NativeMouseDrag,
    NativeMouseDragEnd,
    /// A click, or a key press with Command held (Cmd+Tab, Cmd+`), passed through to macOS:
    /// input that can move focus without makiwm asking for it (MAKI-60).
    UserInput,
}

impl TapEvent {
    /// Pointer updates where only the latest position matters, so a queued one is replaced
    /// by the next instead of piling up while the main thread is busy.
    fn is_coalescable(&self) -> bool {
        matches!(
            self,
            Self::MouseMoved(_)
                | Self::OverviewHover(_)
                | Self::OverviewDragUpdate(_)
                | Self::SwitcherHover(_)
                | Self::InteractiveMoveUpdate(_)
                | Self::InteractiveResizeUpdate(_)
                | Self::NativeMouseDrag
                | Self::UserInput
        )
    }
}

/// Tap events waiting to be handled, oldest first (MAKI-55). The tap callback pushes and
/// returns at once; the daemon pops them on the next run-loop turn.
#[derive(Debug, Default)]
pub struct TapQueue {
    events: VecDeque<TapEvent>,
}

impl TapQueue {
    /// Queues `ev`. A pointer update replaces one of the same kind queued right before it.
    pub fn push(&mut self, ev: TapEvent) {
        if let Some(last) = self.events.back_mut() {
            if ev.is_coalescable() && std::mem::discriminant(last) == std::mem::discriminant(&ev) {
                *last = ev;
                return;
            }
        }
        self.events.push_back(ev);
    }

    pub fn pop(&mut self) -> Option<TapEvent> {
        self.events.pop_front()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.events.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    Move,
    Resize,
    OverviewMove,
}

struct TapContext {
    tap: CFMachPortRef,
    matcher: Rc<RefCell<BindMatcher>>,
    on_event: Box<dyn FnMut(TapEvent)>,
    focus_follows_mouse: bool,
    listen_only: bool,
    overview_open: Rc<Cell<bool>>,
    switcher_open: Rc<Cell<bool>>,
    hotkey_overlay_open: Rc<Cell<bool>>,
    picker_active: Rc<Cell<bool>>,
    swallow_switcher_up: bool,
    swallow_picker_up: bool,
    overview_press: Option<CGPoint>,
    drag_mode: Option<DragMode>,
    native_mouse_drag: bool,
    prev_mods: niri_config::binds::Modifiers,
    /// Set to true if any non-modifier key/button was pressed while modifiers were held,
    /// suppressing tap-release modifier-only binds (like bare `Mod` release).
    other_input_while_mod_held: bool,
}

/// Active global `CGEventTap` attached to the current `CFRunLoop`.
pub struct EventTap {
    tap: CFMachPortRef,
    source: CFRunLoopSourceRef,
    ctx: *mut TapContext,
}

impl EventTap {
    /// Installs a `CGEventTap` on the current thread's `CFRunLoop`.
    ///
    /// Returns `None` if Input Monitoring / Accessibility permission is missing.
    pub fn install(
        matcher: Rc<RefCell<BindMatcher>>,
        flags: OverlayFlags,
        focus_follows_mouse: bool,
        listen_only: bool,
        on_event: impl FnMut(TapEvent) + 'static,
    ) -> Option<Self> {
        let events = [
            kCGEventKeyDown,
            kCGEventKeyUp,
            kCGEventFlagsChanged,
            kCGEventScrollWheel,
            kCGEventMouseMoved,
            kCGEventLeftMouseDown,
            kCGEventLeftMouseDragged,
            kCGEventLeftMouseUp,
            kCGEventRightMouseDown,
            kCGEventRightMouseDragged,
            kCGEventRightMouseUp,
            kCGEventOtherMouseDown,
            kCGEventOtherMouseUp,
        ];
        let mask = event_mask(&events);

        let ctx = Box::into_raw(Box::new(TapContext {
            tap: std::ptr::null_mut(),
            matcher,
            on_event: Box::new(on_event),
            focus_follows_mouse,
            listen_only,
            overview_open: flags.overview_open,
            switcher_open: flags.switcher_open,
            hotkey_overlay_open: flags.hotkey_overlay_open,
            picker_active: flags.picker_active,
            swallow_switcher_up: false,
            swallow_picker_up: false,
            overview_press: None,
            drag_mode: None,
            native_mouse_drag: false,
            prev_mods: niri_config::binds::Modifiers::empty(),
            other_input_while_mod_held: false,
        }));

        let options = if listen_only {
            kCGEventTapOptionListenOnly
        } else {
            kCGEventTapOptionDefault
        };

        let tap = unsafe {
            CGEventTapCreate(
                kCGSessionEventTap,
                kCGHeadInsertEventTap,
                options,
                mask,
                tap_callback,
                ctx as *mut c_void,
            )
        };
        if tap.is_null() {
            unsafe { drop(Box::from_raw(ctx)) };
            tracing::debug!(
                "CGEventTapCreate returned null — waiting for Accessibility & Input Monitoring permissions"
            );
            return None;
        }

        unsafe {
            (*ctx).tap = tap;
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            Some(Self { tap, source, ctx })
        }
    }

    #[allow(dead_code)]
    pub fn set_focus_follows_mouse(&self, enabled: bool) {
        unsafe {
            (*self.ctx).focus_follows_mouse = enabled;
        }
    }
}

impl Drop for EventTap {
    fn drop(&mut self) {
        unsafe {
            CGEventTapEnable(self.tap, false);
            CFRunLoopRemoveSource(CFRunLoopGetCurrent(), self.source, kCFRunLoopCommonModes);
            CFMachPortInvalidate(self.tap);
            CFRelease(self.source as *const c_void);
            CFRelease(self.tap as *const c_void);
            drop(Box::from_raw(self.ctx));
        }
    }
}

unsafe extern "C" fn tap_callback(
    _proxy: CGEventTapProxy,
    etype: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    let ctx = unsafe { &mut *(user_info as *mut TapContext) };
    // On a panic, let the event through untouched rather than lose the user's input.
    super::guard::guard("the event tap", event, || unsafe {
        tap_event(ctx, etype, event)
    })
}

unsafe fn tap_event(ctx: &mut TapContext, etype: u32, event: CGEventRef) -> CGEventRef {
    let hides_hotkey_overlay = ctx.hotkey_overlay_open.get()
        && matches!(
            etype,
            kCGEventKeyDown
                | kCGEventLeftMouseDown
                | kCGEventRightMouseDown
                | kCGEventOtherMouseDown
                | kCGEventScrollWheel
        );
    let result = unsafe { handle_event(ctx, etype, event) };
    if hides_hotkey_overlay {
        (ctx.on_event)(TapEvent::HideHotkeyOverlay);
    }
    if !result.is_null() && can_move_focus(etype, unsafe { CGEventGetFlags(event) }) {
        (ctx.on_event)(TapEvent::UserInput);
    }
    result
}

/// Whether an input event passed through to macOS can move focus by itself: a click, or a key
/// press with Command held (Cmd+Tab, Cmd+`, Cmd+N). Plain typing can't, so it doesn't count.
fn can_move_focus(etype: u32, flags: u64) -> bool {
    match etype {
        kCGEventLeftMouseDown | kCGEventRightMouseDown | kCGEventOtherMouseDown => true,
        kCGEventKeyDown => flags & kCGEventFlagMaskCommand != 0,
        _ => false,
    }
}

unsafe fn handle_event(ctx: &mut TapContext, etype: u32, event: CGEventRef) -> CGEventRef {
    if etype == kCGEventTapDisabledByTimeout || etype == kCGEventTapDisabledByUserInput {
        tracing::warn!("CGEventTap disabled by macOS (type={etype:#x}); re-enabling");
        if !ctx.tap.is_null() {
            unsafe { CGEventTapEnable(ctx.tap, true) };
        }
        return event;
    }

    if ctx.swallow_picker_up && etype == kCGEventLeftMouseUp {
        ctx.swallow_picker_up = false;
        if !ctx.listen_only {
            return std::ptr::null();
        }
    }

    if ctx.picker_active.get() {
        match etype {
            kCGEventLeftMouseDown => {
                ctx.swallow_picker_up = true;
                let loc = unsafe { CGEventGetLocation(event) };
                (ctx.on_event)(TapEvent::PickerClick(loc));
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            kCGEventRightMouseDown => {
                (ctx.on_event)(TapEvent::PickerCancel);
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            kCGEventKeyDown => {
                // Virtual keycode 53 = Escape on macOS.
                let keycode =
                    unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) };
                if keycode == 53 {
                    (ctx.on_event)(TapEvent::PickerCancel);
                    if !ctx.listen_only {
                        return std::ptr::null();
                    }
                }
            }
            _ => {}
        }
    }

    if etype == kCGEventMouseMoved {
        if ctx.switcher_open.get() {
            let loc = unsafe { CGEventGetLocation(event) };
            (ctx.on_event)(TapEvent::SwitcherHover(loc));
        } else if ctx.overview_open.get() {
            let loc = unsafe { CGEventGetLocation(event) };
            (ctx.on_event)(TapEvent::OverviewHover(loc));
        } else if ctx.focus_follows_mouse {
            let loc = unsafe { CGEventGetLocation(event) };
            (ctx.on_event)(TapEvent::MouseMoved(loc));
        }
        return event;
    }

    if ctx.swallow_switcher_up && etype == kCGEventLeftMouseUp {
        ctx.swallow_switcher_up = false;
        if !ctx.listen_only {
            return std::ptr::null();
        }
    }

    if ctx.switcher_open.get() && etype == kCGEventLeftMouseDown {
        ctx.swallow_switcher_up = true;
        let loc = unsafe { CGEventGetLocation(event) };
        (ctx.on_event)(TapEvent::SwitcherClick(loc));
        if !ctx.listen_only {
            return std::ptr::null();
        }
    }

    // Active Mod+Drag interactive move / resize continuation & end.
    if let Some(mode) = ctx.drag_mode {
        match (mode, etype) {
            (DragMode::Move, kCGEventLeftMouseDragged) => {
                let loc = unsafe { CGEventGetLocation(event) };
                (ctx.on_event)(TapEvent::InteractiveMoveUpdate(loc));
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            (DragMode::Move, kCGEventLeftMouseUp) => {
                ctx.drag_mode = None;
                (ctx.on_event)(TapEvent::InteractiveMoveEnd);
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            (DragMode::Resize, kCGEventRightMouseDragged) => {
                let loc = unsafe { CGEventGetLocation(event) };
                (ctx.on_event)(TapEvent::InteractiveResizeUpdate(loc));
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            (DragMode::Resize, kCGEventRightMouseUp) => {
                ctx.drag_mode = None;
                (ctx.on_event)(TapEvent::InteractiveResizeEnd);
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            (DragMode::OverviewMove, kCGEventLeftMouseDragged) => {
                let loc = unsafe { CGEventGetLocation(event) };
                (ctx.on_event)(TapEvent::OverviewDragUpdate(loc));
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            (DragMode::OverviewMove, kCGEventLeftMouseUp) => {
                ctx.drag_mode = None;
                ctx.overview_press = None;
                (ctx.on_event)(TapEvent::OverviewDragEnd);
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            _ => {}
        }
    }

    // Upgrade a pressed Overview card into a drag once the pointer moves past the drag threshold,
    // or finalize it as a plain click on mouse-up.
    if let Some(origin) = ctx.overview_press {
        match etype {
            kCGEventLeftMouseDragged => {
                let loc = unsafe { CGEventGetLocation(event) };
                let dist = (loc.x - origin.x).hypot(loc.y - origin.y);
                if dist >= 6.0 {
                    ctx.drag_mode = Some(DragMode::OverviewMove);
                    (ctx.on_event)(TapEvent::OverviewDragBegin(origin));
                    (ctx.on_event)(TapEvent::OverviewDragUpdate(loc));
                }
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            kCGEventLeftMouseUp => {
                ctx.overview_press = None;
                let loc = unsafe { CGEventGetLocation(event) };
                (ctx.on_event)(TapEvent::OverviewClick(loc));
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
            _ => {}
        }
    }

    let flags = unsafe { CGEventGetFlags(event) };
    let mods = modifiers_from_cg_flags(flags);

    // While Overview is open, intercept plain left press (click or drag-to-reorder), middle click
    // (close card), and bare Escape / Return (close Overview).
    if ctx.overview_open.get() {
        if etype == kCGEventLeftMouseDown && mods.is_empty() {
            let loc = unsafe { CGEventGetLocation(event) };
            ctx.overview_press = Some(loc);
            if !ctx.listen_only {
                return std::ptr::null();
            }
        } else if etype == kCGEventOtherMouseDown && mods.is_empty() {
            let btn = unsafe { CGEventGetIntegerValueField(event, kCGMouseEventButtonNumber) };
            if btn == 2 {
                let loc = unsafe { CGEventGetLocation(event) };
                (ctx.on_event)(TapEvent::OverviewMiddleClick(loc));
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
        } else if etype == kCGEventKeyDown && mods.is_empty() {
            let keycode =
                unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) } as u16;
            // 0x35 = Escape, 0x24 = Return
            if keycode == 0x35 || keycode == 0x24 {
                ctx.overview_press = None;
                (ctx.on_event)(TapEvent::OverviewClose);
                if !ctx.listen_only {
                    return std::ptr::null();
                }
            }
        }
    }

    if !ctx.overview_open.get() && !ctx.switcher_open.get() && ctx.drag_mode.is_none() {
        match etype {
            kCGEventLeftMouseDragged => {
                ctx.native_mouse_drag = true;
                (ctx.on_event)(TapEvent::NativeMouseDrag);
                return event;
            }
            kCGEventLeftMouseUp if ctx.native_mouse_drag => {
                ctx.native_mouse_drag = false;
                (ctx.on_event)(TapEvent::NativeMouseDragEnd);
            }
            _ => {}
        }
    }

    let matched = match etype {
        kCGEventFlagsChanged => {
            let prev = ctx.prev_mods;
            ctx.prev_mods = mods;

            // Letting go of the switcher's modifier picks the selected window.
            let confirm = ctx.matcher.borrow().modifiers_changed(mods);
            if let Some(action) = confirm {
                ctx.other_input_while_mod_held = false;
                note_switcher_action(ctx, &action);
                (ctx.on_event)(TapEvent::BindTriggered(action));
                return event;
            }

            let added = mods.difference(prev);
            let removed = prev.difference(mods);

            if !added.is_empty() {
                if prev.is_empty() {
                    ctx.other_input_while_mod_held = false;
                }
                modifier_bit_to_mod_key(added).and_then(|mk| {
                    ctx.matcher
                        .borrow_mut()
                        .match_trigger(Trigger::Modifier(mk), mods, true)
                })
            } else if !removed.is_empty() {
                let suppressed = ctx.other_input_while_mod_held;
                if mods.is_empty() {
                    ctx.other_input_while_mod_held = false;
                }
                if suppressed {
                    None
                } else {
                    modifier_bit_to_mod_key(removed).and_then(|mk| {
                        ctx.matcher
                            .borrow_mut()
                            .match_trigger(Trigger::Modifier(mk), prev, false)
                    })
                }
            } else {
                None
            }
        }
        kCGEventKeyDown | kCGEventKeyUp => {
            if etype == kCGEventKeyDown {
                ctx.other_input_while_mod_held = true;
            }
            let keycode =
                unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) } as u16;
            let is_repeat =
                unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventAutorepeat) } != 0;
            let (base, shifted) = translate_keycode(keycode);
            ctx.matcher.borrow_mut().match_key(
                base,
                shifted,
                mods,
                etype == kCGEventKeyDown,
                is_repeat,
            )
        }
        kCGEventScrollWheel => {
            // Only match scroll binds when at least one modifier is held so normal scrolling
            // never gets intercepted unless explicitly bound.
            let is_continuous =
                unsafe { CGEventGetIntegerValueField(event, kCGScrollWheelEventIsContinuous) } != 0;
            let dy = unsafe { CGEventGetIntegerValueField(event, kCGScrollWheelEventDeltaAxis1) };
            let dx = unsafe { CGEventGetIntegerValueField(event, kCGScrollWheelEventDeltaAxis2) };
            let trigger = if dy.abs() >= dx.abs() && dy != 0 {
                match (is_continuous, dy > 0) {
                    (false, true) => Some(Trigger::WheelScrollUp),
                    (false, false) => Some(Trigger::WheelScrollDown),
                    (true, true) => Some(Trigger::TouchpadScrollUp),
                    (true, false) => Some(Trigger::TouchpadScrollDown),
                }
            } else if dx != 0 {
                match (is_continuous, dx > 0) {
                    (false, true) => Some(Trigger::WheelScrollLeft),
                    (false, false) => Some(Trigger::WheelScrollRight),
                    (true, true) => Some(Trigger::TouchpadScrollLeft),
                    (true, false) => Some(Trigger::TouchpadScrollRight),
                }
            } else {
                None
            };
            trigger.and_then(|t| ctx.matcher.borrow_mut().match_trigger(t, mods, true))
        }
        kCGEventLeftMouseDown | kCGEventLeftMouseUp => {
            let m = ctx.matcher.borrow_mut().match_trigger(
                Trigger::MouseLeft,
                mods,
                etype == kCGEventLeftMouseDown,
            );
            if m.is_none() && etype == kCGEventLeftMouseDown {
                let mod_bits = ctx.matcher.borrow().compositor_mod().to_modifiers();
                if mods == mod_bits {
                    ctx.other_input_while_mod_held = true;
                    ctx.drag_mode = Some(DragMode::Move);
                    let loc = unsafe { CGEventGetLocation(event) };
                    (ctx.on_event)(TapEvent::InteractiveMoveBegin(loc));
                    if !ctx.listen_only {
                        return std::ptr::null();
                    }
                }
            }
            m
        }
        kCGEventRightMouseDown | kCGEventRightMouseUp => {
            let m = ctx.matcher.borrow_mut().match_trigger(
                Trigger::MouseRight,
                mods,
                etype == kCGEventRightMouseDown,
            );
            if m.is_none() && etype == kCGEventRightMouseDown {
                let mod_bits = ctx.matcher.borrow().compositor_mod().to_modifiers();
                if mods == mod_bits {
                    ctx.other_input_while_mod_held = true;
                    ctx.drag_mode = Some(DragMode::Resize);
                    let loc = unsafe { CGEventGetLocation(event) };
                    (ctx.on_event)(TapEvent::InteractiveResizeBegin(loc));
                    if !ctx.listen_only {
                        return std::ptr::null();
                    }
                }
            }
            m
        }
        kCGEventOtherMouseDown | kCGEventOtherMouseUp => {
            let btn = unsafe { CGEventGetIntegerValueField(event, kCGMouseEventButtonNumber) };
            let trigger = match btn {
                2 => Some(Trigger::MouseMiddle),
                3 => Some(Trigger::MouseBack),
                4 => Some(Trigger::MouseForward),
                _ => None,
            };
            trigger.and_then(|t| {
                ctx.matcher
                    .borrow_mut()
                    .match_trigger(t, mods, etype == kCGEventOtherMouseDown)
            })
        }
        _ => None,
    };

    if let Some(m) = matched {
        note_switcher_action(ctx, &m.action);
        (ctx.on_event)(TapEvent::BindTriggered(m.action));
        if !ctx.listen_only && !m.pass_through {
            return std::ptr::null();
        }
    }

    event
}

/// The matcher decides from whether the switcher is open (the Option release confirms it, its
/// keys only work while it's open). The daemon opens or closes it only when it handles the
/// queued action (MAKI-55), so the matcher is told now, before the next event is matched; the
/// daemon corrects it after handling (when the switcher had nothing to show, say).
fn note_switcher_action(ctx: &TapContext, action: &niri_config::Action) {
    use niri_config::Action;
    match action {
        Action::MruAdvance { .. } => ctx.matcher.borrow_mut().set_switcher_open(true),
        Action::MruConfirm | Action::MruCancel => ctx.matcher.borrow_mut().set_switcher_open(false),
        _ => {}
    }
}

fn modifier_bit_to_mod_key(
    bit: niri_config::binds::Modifiers,
) -> Option<niri_config::input::ModKey> {
    use niri_config::binds::Modifiers;
    use niri_config::input::ModKey;
    if bit == Modifiers::CTRL {
        Some(ModKey::Ctrl)
    } else if bit == Modifiers::SHIFT {
        Some(ModKey::Shift)
    } else if bit == Modifiers::ALT {
        Some(ModKey::Alt)
    } else if bit == Modifiers::SUPER {
        Some(ModKey::Super)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(x: f64) -> CGPoint {
        CGPoint { x, y: 0.0 }
    }

    #[test]
    fn queue_keeps_order_and_coalesces_pointer_updates() {
        let mut q = TapQueue::default();
        q.push(TapEvent::MouseMoved(pt(1.0)));
        q.push(TapEvent::MouseMoved(pt(2.0)));
        q.push(TapEvent::SwitcherClick(pt(3.0)));
        q.push(TapEvent::SwitcherHover(pt(4.0)));
        q.push(TapEvent::SwitcherHover(pt(5.0)));
        q.push(TapEvent::OverviewClose);
        q.push(TapEvent::OverviewClose);
        assert_eq!(q.len(), 5);
        assert!(matches!(q.pop(), Some(TapEvent::MouseMoved(p)) if p.x == 2.0));
        assert!(matches!(q.pop(), Some(TapEvent::SwitcherClick(p)) if p.x == 3.0));
        assert!(matches!(q.pop(), Some(TapEvent::SwitcherHover(p)) if p.x == 5.0));
        // Discrete events are never merged, even when repeated.
        assert!(matches!(q.pop(), Some(TapEvent::OverviewClose)));
        assert!(matches!(q.pop(), Some(TapEvent::OverviewClose)));
        assert!(q.pop().is_none());
    }

    #[test]
    fn only_clicks_and_command_keys_count_as_focus_input() {
        assert!(can_move_focus(kCGEventLeftMouseDown, 0));
        assert!(can_move_focus(kCGEventOtherMouseDown, 0));
        assert!(can_move_focus(kCGEventKeyDown, kCGEventFlagMaskCommand));
        assert!(!can_move_focus(kCGEventKeyDown, kCGEventFlagMaskShift));
        assert!(!can_move_focus(kCGEventKeyUp, kCGEventFlagMaskCommand));
        assert!(!can_move_focus(kCGEventLeftMouseUp, 0));
        assert!(!can_move_focus(
            kCGEventFlagsChanged,
            kCGEventFlagMaskCommand
        ));
    }
}
