//! Keeps a bug in one callback from killing makiwm.
//!
//! Everything makiwm does runs inside callbacks that macOS calls: run-loop timers and sources,
//! the event tap, Accessibility and AppKit notifications, trackpad frames. A Rust panic can't
//! unwind through those C frames, so without a guard any panic aborts the whole process and
//! leaves windows parked out of reach. `guard` catches the panic at the boundary, logs it and
//! returns a fallback, so makiwm carries on.
//!
//! A callback that keeps panicking is a bug makiwm can't recover from: after
//! `GIVE_UP_AFTER` panics within `GIVE_UP_WINDOW`, makiwm exits so the rescue watchdog brings
//! the windows back instead of leaving them stuck in a half-updated layout.

use std::any::Any;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

const GIVE_UP_AFTER: usize = 5;
const GIVE_UP_WINDOW: Duration = Duration::from_secs(10);
/// Exit status when makiwm gives up after repeated panics (EX_SOFTWARE).
const GIVE_UP_EXIT_CODE: i32 = 70;

thread_local! {
    static RECENT_PANICS: RefCell<HashMap<&'static str, VecDeque<Instant>>> =
        RefCell::new(HashMap::new());
}

/// Runs `f`, the body of the callback `name`. If it panics, logs the panic and returns
/// `fallback` instead of letting the panic abort the process.
pub fn guard<R>(name: &'static str, fallback: R, f: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(payload) => {
            let message = panic_message(payload.as_ref());
            tracing::error!("recovered from a panic in {name}: {message}");
            if record_panic(name, Instant::now()) {
                tracing::error!(
                    "{name} panicked {GIVE_UP_AFTER} times within {}s; exiting so the rescue \
                     watchdog can bring windows back on screen",
                    GIVE_UP_WINDOW.as_secs()
                );
                std::process::exit(GIVE_UP_EXIT_CODE);
            }
            fallback
        }
    }
}

/// Records a panic in `name` at `now`. Returns whether that callback has now panicked too often.
fn record_panic(name: &'static str, now: Instant) -> bool {
    RECENT_PANICS.with(|recent| {
        let mut recent = recent.borrow_mut();
        let times = recent.entry(name).or_default();
        times.push_back(now);
        too_many(times, now)
    })
}

/// Drops panics older than the window and says whether enough are left to give up.
fn too_many(times: &mut VecDeque<Instant>, now: Instant) -> bool {
    while times
        .front()
        .is_some_and(|t| now.duration_since(*t) > GIVE_UP_WINDOW)
    {
        times.pop_front();
    }
    times.len() >= GIVE_UP_AFTER
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_the_value_when_nothing_panics() {
        assert_eq!(guard("test", 0, || 42), 42);
    }

    #[test]
    fn returns_the_fallback_after_a_panic() {
        assert_eq!(guard("test-fallback", 7, || -> i32 { panic!("boom") }), 7);
        // The same callback keeps working afterwards.
        assert_eq!(guard("test-fallback", 7, || 1), 1);
    }

    #[test]
    fn reads_panic_messages() {
        let payload = catch_unwind(|| panic!("static {}", "formatted")).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "static formatted");
        let payload = catch_unwind(|| panic!("plain")).unwrap_err();
        assert_eq!(panic_message(payload.as_ref()), "plain");
    }

    #[test]
    fn gives_up_only_on_repeated_panics_in_a_short_time() {
        let t0 = Instant::now();
        let mut times = VecDeque::new();
        for i in 0..GIVE_UP_AFTER - 1 {
            times.push_back(t0 + Duration::from_secs(i as u64));
            assert!(!too_many(&mut times, t0 + Duration::from_secs(i as u64)));
        }
        let now = t0 + Duration::from_secs(GIVE_UP_AFTER as u64);
        times.push_back(now);
        assert!(too_many(&mut times, now));

        // Spread out over more than the window, the same number of panics is fine.
        let mut spread = VecDeque::new();
        for i in 0..GIVE_UP_AFTER as u64 {
            let at = t0 + GIVE_UP_WINDOW * (i as u32 + 1);
            spread.push_back(at);
            assert!(!too_many(&mut spread, at));
        }
    }
}
