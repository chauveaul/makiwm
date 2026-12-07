//! Bringing windows back on screen when makiwm stops.
//!
//! While it runs, makiwm parks windows of other workspaces and scrolled-away columns at a screen
//! edge or corner (or fully off-screen with the scripting addition). If it exits, by quitting,
//! being stopped or crashing, those windows would stay out of reach. So the daemon starts a
//! watchdog, `makiwm rescue --after-exit <pid>`, in its own process group: once the daemon is
//! gone, however that happened, it moves every window that is mostly off-screen back onto the
//! main display, cascaded. `makiwm rescue` does the same on demand.

use std::time::Duration;

use anyhow::{Context, Result};
use objc2::MainThreadMarker;

use crate::platform::displays::{self, Display};
use crate::platform::ffi::{pid_t, CGPoint, CGRect, CGSize};
use crate::platform::windows;

/// A window counts as reachable when at least this share of it is on some display...
const MIN_VISIBLE_SHARE: f64 = 0.5;
/// ...and the visible part is at least this many points wide and tall.
const MIN_VISIBLE_SIDE: f64 = 80.0;
/// Offset between cascaded rescued windows.
const CASCADE_STEP: f64 = 32.0;
/// How often the watchdog checks whether the daemon is still alive.
const POLL: Duration = Duration::from_millis(250);

/// Starts the watchdog for the running daemon. It lives in its own process group so stopping
/// the daemon's group (as launchd does) doesn't take it down too.
pub fn spawn_watchdog() {
    use std::os::unix::process::CommandExt;

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            tracing::warn!("can't start the window-rescue watchdog: {err}");
            return;
        }
    };
    let pid = std::process::id().to_string();
    match std::process::Command::new(exe)
        .args(["rescue", "--after-exit", &pid])
        .process_group(0)
        .spawn()
    {
        Ok(child) => tracing::debug!("window-rescue watchdog running as pid {}", child.id()),
        Err(err) => tracing::warn!("can't start the window-rescue watchdog: {err}"),
    }
}

/// `makiwm rescue`: optionally waits for `after_exit` to end, then rescues windows.
pub fn run(after_exit: Option<u32>) -> Result<()> {
    if let Some(pid) = after_exit {
        while process_alive(pid as pid_t) {
            std::thread::sleep(POLL);
        }
        tracing::info!("makiwm (pid {pid}) exited; bringing windows back on screen");
    }
    let mtm = MainThreadMarker::new().context("rescue must run on the main thread")?;
    let moved = restore_windows(mtm);
    println!("makiwm: moved {moved} window(s) back on screen.");
    Ok(())
}

fn process_alive(pid: pid_t) -> bool {
    // Signal 0 only checks that the process exists.
    let res = unsafe { libc::kill(pid, 0) };
    res == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Moves every mostly off-screen window onto the main display. Returns how many moved.
pub fn restore_windows(mtm: MainThreadMarker) -> usize {
    let displays = displays::displays(mtm);
    let Some(main) = displays.iter().find(|d| d.is_main).or(displays.first()) else {
        return 0;
    };
    let screens: Vec<CGRect> = displays.iter().map(|d: &Display| d.frame).collect();
    let safe = main.visible_frame;

    let mut moved = 0;
    for w in windows::enumerate_all_windows() {
        if w.is_minimized || w.is_native_fullscreen {
            continue;
        }
        let Some(target) = rescue_target(w.frame, &screens, safe, moved) else {
            continue;
        };
        // Size first so the position isn't clamped against the old size, then position, then
        // size again in case the app limited it while it was off-screen.
        let size = CGSize {
            width: target.size.width,
            height: target.size.height,
        };
        w.element.set_size(size);
        w.element.set_position(CGPoint {
            x: target.origin.x,
            y: target.origin.y,
        });
        w.element.set_size(size);
        tracing::info!("rescued {:?} ({:?})", w.title, w.app_name);
        moved += 1;
    }
    moved
}

/// Where to move a window with `frame` if it is out of reach, given the display frames and the
/// main display's usable area. `index` is how many windows were already moved, for cascading.
/// Returns `None` for a window that is reachable where it is.
pub fn rescue_target(
    frame: CGRect,
    screens: &[CGRect],
    safe: CGRect,
    index: usize,
) -> Option<CGRect> {
    let area = frame.size.width * frame.size.height;
    if area <= 0.0 {
        return None;
    }
    let mut visible_area = 0.0;
    let mut visible_w: f64 = 0.0;
    let mut visible_h: f64 = 0.0;
    for screen in screens {
        if let Some(i) = intersection(frame, *screen) {
            visible_area += i.size.width * i.size.height;
            visible_w = visible_w.max(i.size.width);
            visible_h = visible_h.max(i.size.height);
        }
    }
    let reachable = visible_area >= area * MIN_VISIBLE_SHARE
        && visible_w >= MIN_VISIBLE_SIDE.min(frame.size.width)
        && visible_h >= MIN_VISIBLE_SIDE.min(frame.size.height);
    if reachable {
        return None;
    }

    // Cascade from the top-left of the usable area, starting over once the offset would eat
    // more than a third of the space.
    let max_steps =
        ((safe.size.width.min(safe.size.height) / 3.0) / CASCADE_STEP).max(1.0) as usize;
    let offset = (index % max_steps) as f64 * CASCADE_STEP;
    let w = frame.size.width.min(safe.size.width - offset).max(1.0);
    let h = frame.size.height.min(safe.size.height - offset).max(1.0);
    Some(CGRect::new(
        safe.origin.x + offset,
        safe.origin.y + offset,
        w,
        h,
    ))
}

fn intersection(a: CGRect, b: CGRect) -> Option<CGRect> {
    let x0 = a.origin.x.max(b.origin.x);
    let y0 = a.origin.y.max(b.origin.y);
    let x1 = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let y1 = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    (x1 > x0 && y1 > y0).then(|| CGRect::new(x0, y0, x1 - x0, y1 - y0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: CGRect = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: 1800.0,
            height: 1169.0,
        },
    };
    const SAFE: CGRect = CGRect {
        origin: CGPoint { x: 0.0, y: 38.0 },
        size: CGSize {
            width: 1800.0,
            height: 1131.0,
        },
    };

    fn target(frame: CGRect, index: usize) -> Option<CGRect> {
        rescue_target(frame, &[SCREEN], SAFE, index)
    }

    #[test]
    fn leaves_visible_windows_alone() {
        assert_eq!(target(CGRect::new(16.0, 54.0, 880.0, 1100.0), 0), None);
        // A column scrolled half off the right edge is still reachable.
        assert_eq!(target(CGRect::new(1300.0, 54.0, 900.0, 1100.0), 0), None);
    }

    #[test]
    fn rescues_windows_parked_in_a_corner_or_edge() {
        // Parked in the bottom-right corner with 1px peeking, as for inactive workspaces.
        let parked = CGRect::new(1799.0, 1168.0, 880.0, 1100.0);
        let t = target(parked, 0).expect("rescued");
        assert_eq!((t.origin.x, t.origin.y), (0.0, 38.0));
        assert_eq!((t.size.width, t.size.height), (880.0, 1100.0));

        // Tucked against the left edge.
        assert!(target(CGRect::new(-879.0, 54.0, 880.0, 1100.0), 0).is_some());
        // Fully off-screen, as with the scripting addition.
        assert!(target(CGRect::new(3800.0, 54.0, 880.0, 1100.0), 0).is_some());
    }

    #[test]
    fn cascades_and_shrinks_to_fit() {
        let off = CGRect::new(5000.0, 0.0, 2400.0, 1500.0);
        let first = target(off, 0).unwrap();
        assert_eq!((first.size.width, first.size.height), (1800.0, 1131.0));
        let second = target(off, 1).unwrap();
        assert_eq!((second.origin.x, second.origin.y), (32.0, 70.0));
        assert_eq!((second.size.width, second.size.height), (1768.0, 1099.0));
    }

    #[test]
    fn counts_windows_spanning_two_displays() {
        let right = CGRect::new(1800.0, 0.0, 1920.0, 1080.0);
        let spanning = CGRect::new(1400.0, 100.0, 800.0, 600.0);
        assert_eq!(rescue_target(spanning, &[SCREEN, right], SAFE, 0), None);
    }
}
