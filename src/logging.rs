//! Logging to the terminal and, for the long-running processes, to a file.
//!
//! When makiwm runs as an app (Homebrew Cask, login item) its stderr goes nowhere, so the daemon
//! and the rescue watchdog also write to `~/Library/Logs/makiwm/makiwm.log`: INFO and above,
//! plus every panic with a backtrace (including panics `platform::guard` recovers from). The file
//! is rotated at startup once it passes `MAX_LOG_BYTES`, keeping `KEEP_OLD_LOGS` old files.
//!
//! At daemon startup, macOS crash reports for makiwm newer than the previous start are pointed
//! out in the log, so a crash that killed the process outright (e.g. a segfault in a private API)
//! still leaves a trace. Crash reports are only written for real crashes, never for a normal
//! quit or `brew services stop`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

const LOG_FILE: &str = "makiwm.log";
/// Touched at every daemon start; its previous mtime is the last start time.
const LAST_START_FILE: &str = "last-start";
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const KEEP_OLD_LOGS: usize = 5;

/// Which process is starting, to decide where logs go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Process {
    /// The window manager daemon: terminal and log file, rotates the file, checks for crashes.
    Daemon,
    /// The rescue watchdog started by the daemon: terminal and log file.
    Watchdog,
    /// Short-lived CLI commands (`msg`, `validate`, ...): terminal only.
    Cli,
}

/// `~/Library/Logs/makiwm`.
pub fn log_dir() -> Option<PathBuf> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(home.join("Library/Logs/makiwm"))
}

pub fn log_file() -> Option<PathBuf> {
    log_dir().map(|dir| dir.join(LOG_FILE))
}

/// Sets up logging for `process`. Never fails: without a usable log directory, makiwm logs to
/// the terminal only.
pub fn init(process: Process) {
    let terminal = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")));

    let file = match process {
        Process::Cli => None,
        Process::Daemon | Process::Watchdog => open_log_file(process == Process::Daemon),
    };
    let file_path = file.as_ref().map(|(path, _)| path.clone());
    let file_layer = file.map(|(_, file)| {
        tracing_subscriber::fmt::layer()
            .with_target(false)
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .with_filter(LevelFilter::INFO)
    });

    tracing_subscriber::registry()
        .with(terminal)
        .with(file_layer)
        .init();

    if let Some(path) = file_path {
        install_panic_hook(path);
    }
    if process == Process::Daemon {
        report_previous_crashes();
    }
}

/// Opens the log file for appending, rotating it first if `rotate` and it has grown too big.
fn open_log_file(rotate: bool) -> Option<(PathBuf, File)> {
    let dir = log_dir()?;
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(LOG_FILE);
    if rotate {
        rotate_if_large(&path);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    Some((path, file))
}

/// `makiwm.log` → `makiwm.log.1` → ... → `makiwm.log.5` (dropped), once it passes the size limit.
fn rotate_if_large(path: &Path) {
    let too_big = fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG_BYTES);
    if !too_big {
        return;
    }
    for i in (1..KEEP_OLD_LOGS).rev() {
        let _ = fs::rename(numbered(path, i), numbered(path, i + 1));
    }
    let _ = fs::rename(path, numbered(path, 1));
}

fn numbered(path: &Path, i: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{i}"));
    PathBuf::from(name)
}

/// Appends every panic, with its backtrace, to the log file, then runs the default hook (which
/// prints it to the terminal). Writes the file directly rather than through `tracing`, so a
/// panic inside logging itself can't deadlock on the writer's lock.
fn install_panic_hook(path: PathBuf) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(
                file,
                "{} PANIC in thread '{thread}' (pid {}): {info}\n{backtrace}",
                humantime_now(),
                std::process::id(),
            );
        }
        default_hook(info);
    }));
}

static CRASHED_SINCE_LAST_START: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether macOS wrote a crash report for makiwm since the previous daemon start.
pub fn crashed_since_last_start() -> bool {
    CRASHED_SINCE_LAST_START.load(std::sync::atomic::Ordering::Relaxed)
}

/// Logs any macOS crash report for makiwm written since the previous daemon start.
fn report_previous_crashes() {
    let Some(dir) = log_dir() else { return };
    let marker = dir.join(LAST_START_FILE);
    let previous_start = fs::metadata(&marker).and_then(|m| m.modified()).ok();
    // Touch the marker for the next start.
    let _ = File::create(&marker);

    let Some(previous_start) = previous_start else {
        return;
    };
    let Some(home) = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf()) else {
        return;
    };
    let reports_dir = home.join("Library/Logs/DiagnosticReports");
    let Ok(entries) = fs::read_dir(&reports_dir) else {
        return;
    };
    let reports: Vec<(PathBuf, SystemTime)> = entries
        .flatten()
        .filter_map(|e| {
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((e.path(), modified))
        })
        .collect();
    for report in crash_reports_since(&reports, previous_start) {
        CRASHED_SINCE_LAST_START.store(true, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            "makiwm crashed since it last started; macOS crash report: {}",
            report.display()
        );
    }
}

/// The makiwm crash reports (`makiwm-*.ips`) among `reports` modified after `since`, oldest
/// first.
fn crash_reports_since(reports: &[(PathBuf, SystemTime)], since: SystemTime) -> Vec<PathBuf> {
    let mut found: Vec<&(PathBuf, SystemTime)> = reports
        .iter()
        .filter(|(path, modified)| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            is_daemon_crash_report(name) && *modified > since
        })
        .collect();
    found.sort_by_key(|(_, modified)| *modified);
    found.into_iter().map(|(path, _)| path.clone()).collect()
}

/// macOS names crash reports `<executable>-<YYYY-MM-DD-HHMMSS>.ips`. Only `makiwm-<date>` is the
/// daemon; test binaries are called `makiwm-<hash>-<date>`.
fn is_daemon_crash_report(name: &str) -> bool {
    name.strip_prefix("makiwm-")
        .and_then(|rest| rest.strip_suffix(".ips"))
        .is_some_and(|date| {
            date.len() >= 10
                && date.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                && date.as_bytes()[4] == b'-'
        })
}

/// The current time as `YYYY-MM-DDTHH:MM:SSZ` (UTC), without pulling in a date crate.
fn humantime_now() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_utc(secs)
}

fn format_utc(secs: u64) -> String {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn finds_only_new_makiwm_crash_reports() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let later = |s| t0 + Duration::from_secs(s);
        let reports = vec![
            (PathBuf::from("/r/makiwm-2026-12-07-174048.ips"), later(20)),
            (
                PathBuf::from("/r/makiwm-2026-12-06-090000.ips"),
                later(0) - Duration::from_secs(5),
            ),
            (PathBuf::from("/r/kitty-2026-12-07-174048.ips"), later(30)),
            (PathBuf::from("/r/makiwm-2026-12-07-180000.ips"), later(10)),
            (PathBuf::from("/r/makiwm.diag"), later(40)),
            (
                PathBuf::from("/r/makiwm-ea0680991d7ec0ab-2026-12-07-181504.ips"),
                later(50),
            ),
        ];
        assert_eq!(
            crash_reports_since(&reports, t0),
            vec![
                PathBuf::from("/r/makiwm-2026-12-07-180000.ips"),
                PathBuf::from("/r/makiwm-2026-12-07-174048.ips"),
            ]
        );
    }

    #[test]
    fn rotates_large_logs_and_keeps_five() {
        let dir = std::env::temp_dir().join(format!("makiwm-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join(LOG_FILE);

        // Small logs are left alone.
        fs::write(&log, "small").unwrap();
        rotate_if_large(&log);
        assert!(log.exists());
        assert!(!numbered(&log, 1).exists());

        // Each rotation shifts the old files along and drops the oldest.
        for round in 0..7 {
            fs::write(&log, vec![b'x'; MAX_LOG_BYTES as usize + 1]).unwrap();
            fs::write(dir.join("round"), round.to_string()).unwrap();
            rotate_if_large(&log);
            assert!(!log.exists());
        }
        for i in 1..=KEEP_OLD_LOGS {
            assert!(numbered(&log, i).exists(), "missing {LOG_FILE}.{i}");
        }
        assert!(!numbered(&log, KEEP_OLD_LOGS + 1).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats_utc_timestamps() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        // 2026-12-07T17:18:26Z, the v0.2.4 tag push.
        assert_eq!(format_utc(1_796_663_906), "2026-12-07T17:18:26Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
    }
}
