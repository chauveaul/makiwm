//! Bringing windows back on screen when makiwm stops.
//!
//! While it runs, makiwm parks windows of other workspaces and scrolled-away columns at a screen
//! edge or corner (or fully off-screen). If it exits, by quitting,
//! being stopped or crashing, those windows would stay out of reach. So the daemon starts a
//! watchdog, `makiwm rescue --after-exit <pid>`, in its own process group: once the daemon is
//! gone, however that happened, it moves every window that is mostly off-screen back onto the
//! main display, cascaded. `makiwm rescue` does the same on demand.
//!
//! When makiwm runs as an app and crashed (it exited without saying it was stopping on purpose),
//! the watchdog then starts it again, unless it already crashed 3 times within a minute. A
//! deliberate stop (the quit action, SIGTERM from launchd or `kill`, SIGINT, SIGHUP) leaves a
//! clean-exit marker behind first; the watchdog can't see the exit status of a process it
//! didn't start.

use std::ffi::CString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use objc2::MainThreadMarker;

use crate::platform::displays::{self, Display};
use crate::platform::dock_plugin::{DirectMoves, DockPlugin};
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
/// Crashes within this window that stop automatic restarts.
const CRASH_WINDOW_SECS: u64 = 60;
const MAX_CRASHES: usize = 3;

/// Marker the daemon `pid` leaves when it stops on purpose.
fn clean_exit_marker(pid: u32) -> PathBuf {
    std::env::temp_dir().join(format!("makiwm-clean-exit-{pid}"))
}

/// Records that this process is stopping on purpose, so the watchdog doesn't restart it.
pub fn mark_clean_exit() {
    let _ = std::fs::write(clean_exit_marker(std::process::id()), b"");
}

static MARKER_PATH: OnceLock<CString> = OnceLock::new();

/// Makes SIGTERM, SIGINT and SIGHUP leave the clean-exit marker before the process ends as it
/// would have without a handler.
pub fn install_exit_signal_handlers() {
    let path = clean_exit_marker(std::process::id());
    let Ok(path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let _ = MARKER_PATH.set(path);

    extern "C" fn on_exit_signal(sig: libc::c_int) {
        // Only async-signal-safe calls in here.
        if let Some(path) = MARKER_PATH.get() {
            unsafe {
                let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CREAT, 0o600);
                if fd >= 0 {
                    libc::close(fd);
                }
            }
        }
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            libc::signal(
                sig,
                on_exit_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            )
        };
    }
}

/// Starts the watchdog for the running daemon. It lives in its own process group so stopping
/// the daemon's group (as launchd does) doesn't take it down too.
///
/// With `restart_on_crash`, and only when running from an app bundle (`brew services` has
/// launchd restart the formula's binary), the watchdog also relaunches the app after a crash.
pub fn spawn_watchdog(restart_on_crash: bool) {
    use std::os::unix::process::CommandExt;

    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            tracing::warn!("can't start the window-rescue watchdog: {err}");
            return;
        }
    };
    let pid = std::process::id().to_string();
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["rescue", "--after-exit", &pid]);
    if let Some(bundle) = restart_on_crash
        .then(crate::platform::running_app_bundle)
        .flatten()
    {
        cmd.arg("--restart").arg(bundle);
    }
    match cmd.process_group(0).spawn() {
        Ok(child) => tracing::debug!("window-rescue watchdog running as pid {}", child.id()),
        Err(err) => tracing::warn!("can't start the window-rescue watchdog: {err}"),
    }
}

/// `makiwm rescue`: optionally waits for `after_exit` to end, then rescues windows. With
/// `restart`, relaunches that app bundle if the daemon crashed.
pub fn run(after_exit: Option<u32>, restart: Option<PathBuf>) -> Result<()> {
    let mut crashed = false;
    if let Some(pid) = after_exit {
        while process_alive(pid as pid_t) {
            std::thread::sleep(POLL);
        }
        let marker = clean_exit_marker(pid);
        crashed = !marker.exists();
        let _ = std::fs::remove_file(marker);
        if crashed {
            tracing::warn!("makiwm (pid {pid}) crashed; bringing windows back on screen");
        } else {
            tracing::info!("makiwm (pid {pid}) exited; bringing windows back on screen");
        }
    }
    let mtm = MainThreadMarker::new().context("rescue must run on the main thread")?;
    let moved = restore_windows(mtm);
    let _ = writeln!(
        std::io::stdout(),
        "makiwm: moved {moved} window(s) back on screen."
    );
    if let (true, Some(bundle)) = (crashed, restart) {
        restart_after_crash(&bundle);
    }
    Ok(())
}

fn restart_after_crash(bundle: &Path) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let history_path = crash_history_path();
    let history = history_path
        .as_deref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let (restart, recent) = should_restart(&history, now);
    if let Some(path) = &history_path {
        let text: String = recent.iter().map(|t| format!("{t}\n")).collect();
        let _ = std::fs::write(path, text);
    }
    if !restart {
        tracing::error!(
            "makiwm crashed {MAX_CRASHES} times within {CRASH_WINDOW_SECS} s; not restarting it"
        );
        let log = crate::logging::log_file()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let script = format!(
            "display notification \"makiwm crashed {MAX_CRASHES} times in a minute and was not \
             restarted. Details: {log}\" with title \"makiwm\""
        );
        let _ = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .status();
        return;
    }
    tracing::info!("restarting {}", bundle.display());
    // `-n`: this watchdog runs from the same bundle, so LaunchServices might otherwise just
    // activate it instead of starting the app.
    if let Err(err) = std::process::Command::new("/usr/bin/open")
        .arg("-n")
        .arg(bundle)
        .status()
    {
        tracing::warn!("couldn't restart makiwm: {err}");
    }
}

fn crash_history_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = PathBuf::from(home).join("Library/Application Support/makiwm");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("crash-times"))
}

/// Given the saved crash times (one Unix time per line) and now, whether to restart, and the
/// crash times to keep (the recent ones, now included).
fn should_restart(history: &str, now: u64) -> (bool, Vec<u64>) {
    let mut recent: Vec<u64> = history
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .filter(|&t: &u64| t <= now && now - t < CRASH_WINDOW_SECS)
        .collect();
    recent.push(now);
    (recent.len() < MAX_CRASHES, recent)
}

fn process_alive(pid: pid_t) -> bool {
    // Signal 0 only checks that the process exists.
    let res = unsafe { libc::kill(pid, 0) };
    res == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Moves every mostly off-screen window onto the main display and restores opacity/transform on
/// all windows if the Dock plug-in is loaded. Returns how many moved.
pub fn restore_windows(mtm: MainThreadMarker) -> usize {
    let displays = displays::displays(mtm);
    let Some(main) = displays.iter().find(|d| d.is_main).or(displays.first()) else {
        return 0;
    };
    let screens: Vec<CGRect> = displays.iter().map(|d: &Display| d.frame).collect();
    let safe = main.visible_frame;

    let plugin = DockPlugin::new(true);
    let _ = plugin.probe();

    let mut moved = 0;
    for w in windows::enumerate_all_windows() {
        if w.is_minimized || w.is_native_fullscreen {
            continue;
        }
        if plugin.can_set_opacity() {
            plugin.set_opacity(w.wid, 1.0);
        }
        if plugin.can_set_shadow() {
            plugin.set_shadow(w.wid, true);
        }
        let Some(target) = rescue_target(w.frame, &screens, safe, moved) else {
            // Heal any lingering animation transform back to exact identity (-x, -y).
            if plugin.is_active() {
                plugin.move_window(
                    w.wid,
                    w.frame.origin.x.round() as i32,
                    w.frame.origin.y.round() as i32,
                );
            }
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
    fn restarts_until_three_crashes_in_a_minute() {
        assert_eq!(should_restart("", 1000), (true, vec![1000]));
        assert_eq!(should_restart("990\n", 1000), (true, vec![990, 1000]));
        // The third crash within a minute stops the restarts.
        assert!(!should_restart("950\n990\n", 1000).0);
        // Old crashes and garbage don't count.
        assert_eq!(
            should_restart("100\nxyz\n990\n", 1000),
            (true, vec![990, 1000])
        );
    }

    /// Runs in a child process started by `termination_signal_leaves_the_marker`.
    #[test]
    #[ignore]
    fn signal_child() {
        if std::env::var_os("MAKIWM_SIGNAL_CHILD").is_none() {
            return;
        }
        install_exit_signal_handlers();
        unsafe { libc::raise(libc::SIGTERM) };
        unreachable!("SIGTERM should have ended the process");
    }

    #[test]
    fn termination_signal_leaves_the_marker() {
        use std::os::unix::process::ExitStatusExt;
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "rescue::tests::signal_child",
                "--ignored",
                "--nocapture",
            ])
            .env("MAKIWM_SIGNAL_CHILD", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let status = child.wait_with_output().unwrap().status;
        // It still dies from the signal, as it would without the handler...
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        // ...after leaving the marker.
        let marker = clean_exit_marker(pid);
        assert!(marker.exists());
        std::fs::remove_file(marker).unwrap();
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
        // Fully off-screen.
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
