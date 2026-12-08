//! `makiwm plugin status|load|unload|sudoers`: makiwm's own Dock plug-in (MAKI-65 / MAKI-68).
//!
//! `load` injects the payload dylib ([`makiwm-dock`](../../crates/makiwm-dock)) into `Dock.app` by
//! attaching `lldb` as root and evaluating `dlopen`. That's much simpler and safer than a
//! hand-written arm64e thread injection: a failed `dlopen` just returns null, so the worst case is
//! the plug-in doesn't load, not a crashed Dock. The payload then opens the socket and
//! [`crate::platform::dock_plugin`] connects to it.
//!
//! To survive Dock restarts (respawn, logout, reboot) without risking a crash loop:
//! - Before injecting, `load` writes a `Pending` marker (`plugin-state.json`) keyed by the
//!   payload's SHA-256 digest and flips it to `Healthy` only after the handshake succeeds. A
//!   failed or unfinished load stays blocked until the payload is rebuilt (or `--force` is passed).
//! - `makiwm plugin sudoers --install` writes a `/etc/sudoers.d/makiwm-plugin` rule pinned to
//!   makiwm's own binary SHA-256 so the daemon can reload via `sudo -n <exe> plugin load` without
//!   prompting.
//! - [`DockReloader`] runs that reload off the main thread whenever the Dock restarts while the
//!   plug-in is expected to be `Healthy`, and trips the crash guard if the Dock dies repeatedly
//!   right after loading.

use std::ffi::{c_void, CStr, CString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::cli::PluginAction;
use crate::config_loader::resolve_config_path;
use crate::platform::dock_plugin::{DockPlugin, ProbeError};

/// Path of the optional passwordless sudoers drop-in file.
const SUDOERS_PATH: &str = "/etc/sudoers.d/makiwm-plugin";

/// If the Dock restarts within this many seconds of loading a payload, count it as a rapid
/// restart. One rapid restart is allowed (so testing `killall Dock` right after `load` works);
/// a second consecutive one trips the crash-loop guard.
const RAPID_RESTART_WINDOW_SECS: u64 = 30;
const MAX_RAPID_RELOADS: u32 = 1;

/// Minimum interval between background auto-reload checks while disconnected.
const RELOAD_POLL_INTERVAL: Duration = Duration::from_secs(5);

extern "C" {
    fn CC_SHA256(data: *const c_void, len: u32, md: *mut u8) -> *mut u8;
}

pub fn run(action: PluginAction) -> Result<()> {
    let reqs = Requirements::detect();
    match action {
        PluginAction::Status => {
            status(&reqs);
            Ok(())
        }
        PluginAction::Load { force } => load(&reqs, force),
        PluginAction::Unload => unload(),
        PluginAction::Sudoers { install, remove } => sudoers_cmd(install, remove),
    }
}

/// Persisted state of the Dock plug-in loader under `~/Library/Application Support/makiwm/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LoadStatus {
    /// Written right before `dlopen`; stays `Pending` if the Dock or loader dies mid-load.
    Pending,
    /// Loaded into `dock_pid` and answered the handshake cleanly.
    Healthy,
    /// `dlopen` failed, handshake failed, or the Dock crash-looped right after loading.
    Failed,
    /// Explicitly unloaded by `makiwm plugin unload`; auto-reload stays paused until next `load`.
    Unloaded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LoadState {
    payload_sha256: String,
    status: LoadStatus,
    dock_pid: Option<i32>,
    loaded_at_unix: u64,
    #[serde(default)]
    rapid_reloads: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

/// Decision made by the daemon before auto-reloading after a Dock restart.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AutoReloadDecision {
    /// Never loaded, or explicitly unloaded by the user.
    SkipNotWanted,
    /// Last load of this plug-in failed or did not finish; wait for manual `plugin load`.
    Blocked(String),
    /// Dock restarted repeatedly inside the crash window; trip the guard and mark `Failed`.
    TripCrashGuard(String),
    /// Safe to auto-reload into the new Dock process.
    Reload,
}

/// Checks whether a manual or automatic `makiwm plugin load` is allowed for `payload_sha256`.
fn can_load(state: Option<&LoadState>, payload_sha256: &str, force: bool) -> Result<(), String> {
    if force {
        return Ok(());
    }
    let Some(s) = state else {
        return Ok(());
    };
    if s.payload_sha256 == payload_sha256
        && matches!(s.status, LoadStatus::Pending | LoadStatus::Failed)
    {
        let detail = s.reason.as_deref().unwrap_or(match s.status {
            LoadStatus::Pending => "the previous load did not finish (Dock may have crashed)",
            LoadStatus::Failed => "the previous load failed",
            _ => "",
        });
        return Err(format!(
            "refusing to load this exact payload build ({detail}); rebuild it with \
             `crates/makiwm-dock/build.sh` or pass `--force` to retry"
        ));
    }
    Ok(())
}

/// Computes the `rapid_reloads` count for a new load into `dock_pid`.
fn next_rapid_reloads(
    prev: Option<&LoadState>,
    payload_sha256: &str,
    dock_pid: i32,
    now_unix: u64,
    force: bool,
) -> u32 {
    if force {
        return 0;
    }
    let Some(s) = prev else {
        return 0;
    };
    if s.status != LoadStatus::Healthy || s.payload_sha256 != payload_sha256 {
        return 0;
    }
    let restarted = s.dock_pid.is_some_and(|old| old != dock_pid);
    let elapsed = now_unix.saturating_sub(s.loaded_at_unix);
    if restarted && elapsed < RAPID_RESTART_WINDOW_SECS {
        s.rapid_reloads.saturating_add(1)
    } else {
        0
    }
}

/// Pure policy deciding whether the daemon should auto-reload the plug-in into `current_dock_pid`.
fn decide_auto_reload(
    state: Option<&LoadState>,
    payload_sha256: &str,
    current_dock_pid: i32,
    now_unix: u64,
) -> AutoReloadDecision {
    let Some(s) = state else {
        return AutoReloadDecision::SkipNotWanted;
    };
    match s.status {
        LoadStatus::Unloaded => AutoReloadDecision::SkipNotWanted,
        LoadStatus::Pending => AutoReloadDecision::Blocked(
            "previous load did not finish (Dock may have crashed); run `sudo makiwm plugin load` \
             manually after rebuilding"
                .to_owned(),
        ),
        LoadStatus::Failed => {
            let detail = s
                .reason
                .as_deref()
                .unwrap_or("previous load failed or crashed the Dock");
            AutoReloadDecision::Blocked(format!(
                "{detail}; run `sudo makiwm plugin load` manually after fixing"
            ))
        }
        LoadStatus::Healthy => {
            if s.payload_sha256 == payload_sha256
                && s.dock_pid.is_some_and(|old| old != current_dock_pid)
            {
                let elapsed = now_unix.saturating_sub(s.loaded_at_unix);
                if elapsed < RAPID_RESTART_WINDOW_SECS && s.rapid_reloads >= MAX_RAPID_RELOADS {
                    return AutoReloadDecision::TripCrashGuard(format!(
                        "Dock restarted {} times within {}s of loading this payload",
                        s.rapid_reloads + 1,
                        RAPID_RESTART_WINDOW_SECS
                    ));
                }
            }
            AutoReloadDecision::Reload
        }
    }
}

/// Injects the payload into the Dock.
fn load(reqs: &Requirements, force: bool) -> Result<()> {
    for line in reqs.report() {
        println!("{line}");
    }
    println!();
    if !reqs.met() {
        bail!("this Mac can't load Dock plug-ins (see Requirements above)");
    }

    let payload = locate_payload()?;
    let payload_sha256 =
        sha256_file(&payload).with_context(|| format!("couldn't hash {}", payload.display()))?;
    println!("Payload: {}", payload.display());

    let home = invoking_user_home();
    let state_file = state_path(&home);
    let prev_state = read_load_state(&state_file);
    if let Err(msg) = can_load(prev_state.as_ref(), &payload_sha256, force) {
        bail!("{msg}");
    }

    // lldb attaching to the Dock needs root (task_for_pid on a system process).
    if unsafe { libc::geteuid() } != 0 {
        let exe = canonical_exe_path().unwrap_or_else(|_| PathBuf::from("makiwm"));
        if !force && sudoers_allows_nopasswd(&exe) {
            let status = Command::new("/usr/bin/sudo")
                .args(["-n"])
                .arg(&exe)
                .args(["plugin", "load"])
                .status()
                .context("couldn't run sudo")?;
            if status.success() {
                return Ok(());
            }
            bail!("sudo plugin load exited with {status}");
        }
        println!();
        println!("Loading into the Dock needs root. Run this in your terminal:");
        if force {
            println!("    sudo {} plugin load --force", exe.display());
        } else {
            println!("    sudo {} plugin load", exe.display());
            println!();
            println!(
                "Tip: run `makiwm plugin sudoers` to install an optional sudoers rule so \
                 makiwm can reload automatically when the Dock restarts."
            );
        }
        bail!("not running as root");
    }

    let dock = dock_pid().context("couldn't find the Dock process")?;
    let socket = makiwm_dock_ipc::socket_path(&home);

    // If a plug-in is already answering on the socket, don't call dlopen again (macOS dlopen
    // returns the cached image for the same path without reloading updated bytes).
    if let Ok(info) = DockPlugin::with_socket(socket.clone(), true).probe() {
        let same_build = prev_state
            .as_ref()
            .is_some_and(|s| s.payload_sha256 == payload_sha256);
        if same_build || prev_state.is_none() {
            println!(
                "Already loaded and connected: protocol v{}, capabilities {:#x}.",
                info.protocol_version, info.capabilities.0
            );
            let healthy = LoadState {
                payload_sha256,
                status: LoadStatus::Healthy,
                dock_pid: Some(dock),
                loaded_at_unix: now_unix(),
                rapid_reloads: 0,
                reason: None,
            };
            let _ = write_load_state(&state_file, &healthy);
            return Ok(());
        }
        bail!(
            "a different plug-in build is already loaded in Dock (pid {dock}); run \
             `makiwm plugin unload` first to replace it"
        );
    }

    // The Dock has library validation, so the dylib must carry a signature. Only ad-hoc sign if
    // it isn't already validly signed (e.g. a fresh dev build): re-signing a dylib inside a
    // signed `makiwm.app` bundle would break the bundle's sealed signature and TCC permissions.
    let already_signed = Command::new("codesign")
        .arg("--verify")
        .arg(&payload)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !already_signed {
        let _ = Command::new("codesign")
            .args(["-f", "-s", "-"])
            .arg(&payload)
            .status();
    }

    let now = now_unix();
    let rapid_reloads = next_rapid_reloads(prev_state.as_ref(), &payload_sha256, dock, now, force);

    // Write the safety marker *before* touching the Dock. If lldb or the payload crashes the Dock
    // before the handshake finishes, the marker stays `Pending` and blocks auto-reload loops.
    let pending = LoadState {
        payload_sha256: payload_sha256.clone(),
        status: LoadStatus::Pending,
        dock_pid: Some(dock),
        loaded_at_unix: now,
        rapid_reloads,
        reason: None,
    };
    if let Err(err) = write_load_state(&state_file, &pending) {
        tracing::warn!("couldn't write {}: {err}", state_file.display());
    }

    println!("Injecting into Dock (pid {dock}) via lldb...");
    if let Err(err) = inject_with_lldb(dock, &payload) {
        let failed = LoadState {
            status: LoadStatus::Failed,
            reason: Some(first_line(&err.to_string())),
            ..pending
        };
        let _ = write_load_state(&state_file, &failed);
        return Err(err);
    }

    println!();
    println!("Loaded. Checking the connection...");
    match DockPlugin::with_socket(socket, true).probe() {
        Ok(info) => {
            let healthy = LoadState {
                status: LoadStatus::Healthy,
                loaded_at_unix: now_unix(),
                reason: None,
                ..pending
            };
            let _ = write_load_state(&state_file, &healthy);
            println!(
                "Connected: protocol v{}, capabilities {:#x}.",
                info.protocol_version, info.capabilities.0
            );
            Ok(())
        }
        Err(err) => {
            let failed = LoadState {
                status: LoadStatus::Failed,
                reason: Some(format!("handshake failed: {err}")),
                ..pending
            };
            let _ = write_load_state(&state_file, &failed);
            bail!("payload loaded but didn't answer the socket: {err}")
        }
    }
}

/// Removes the plug-in by restarting the Dock and pauses auto-reload until the next `plugin load`.
/// Injection isn't persistent, so a fresh Dock has no payload. The Dock runs as the user, so this
/// needs no root.
fn unload() -> Result<()> {
    let home = invoking_user_home();
    let state_file = state_path(&home);
    let prev = read_load_state(&state_file);
    let unloaded = LoadState {
        payload_sha256: prev.map(|s| s.payload_sha256).unwrap_or_default(),
        status: LoadStatus::Unloaded,
        dock_pid: None,
        loaded_at_unix: now_unix(),
        rapid_reloads: 0,
        reason: None,
    };
    if let Err(err) = write_load_state(&state_file, &unloaded) {
        tracing::warn!("couldn't update {}: {err}", state_file.display());
    }

    println!("Restarting the Dock to drop the plug-in...");
    let status = Command::new("killall").arg("Dock").status();
    let _ = fs::remove_file(makiwm_dock_ipc::socket_path(&home));

    match status {
        Ok(s) if s.success() => {
            println!(
                "Done; launchd respawns a clean Dock. Auto-reload is paused until `plugin load`."
            );
        }
        Ok(_) => {
            println!("The Dock wasn't running; launchd will start a clean one.");
        }
        Err(e) => bail!("couldn't restart the Dock: {e}"),
    }

    if unsafe { libc::geteuid() } == 0 {
        if Path::new(SUDOERS_PATH).exists() {
            let _ = fs::remove_file(SUDOERS_PATH);
            println!("Removed {SUDOERS_PATH}.");
        }
    } else if let Ok(exe) = canonical_exe_path() {
        if sudoers_allows_nopasswd(&exe) {
            println!(
                "Note: the passwordless sudoers rule is still installed. Remove it with:\n    \
                 sudo {} plugin sudoers --remove",
                exe.display()
            );
        }
    }
    Ok(())
}

/// Prints, installs, or removes `/etc/sudoers.d/makiwm-plugin`, pinned to this binary's SHA-256.
fn sudoers_cmd(install: bool, remove: bool) -> Result<()> {
    let exe = canonical_exe_path().context("couldn't resolve makiwm binary path")?;
    let is_root = unsafe { libc::geteuid() } == 0;

    if remove {
        if !is_root {
            println!("Removing {SUDOERS_PATH} needs root. Run:");
            println!("    sudo {} plugin sudoers --remove", exe.display());
            bail!("not running as root");
        }
        match fs::remove_file(SUDOERS_PATH) {
            Ok(()) => println!("Removed {SUDOERS_PATH}."),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("{SUDOERS_PATH} wasn't installed.");
            }
            Err(e) => bail!("couldn't remove {SUDOERS_PATH}: {e}"),
        }
        return Ok(());
    }

    let user = invoking_user_name().context("couldn't determine invoking username")?;
    let sha256 = sha256_file(&exe).with_context(|| format!("couldn't hash {}", exe.display()))?;
    let contents = format_sudoers_rule(&user, &exe, &sha256);

    if !install {
        println!("Optional sudoers rule ({SUDOERS_PATH}):");
        println!();
        print!("{contents}");
        println!();
        println!("Install it (validated with visudo before writing):");
        println!("    sudo {} plugin sudoers --install", exe.display());
        println!("Remove it later:");
        println!("    sudo {} plugin sudoers --remove", exe.display());
        return Ok(());
    }

    if !is_root {
        println!("Installing {SUDOERS_PATH} needs root. Run:");
        println!("    sudo {} plugin sudoers --install", exe.display());
        bail!("not running as root");
    }

    install_sudoers_file(Path::new(SUDOERS_PATH), &contents)?;
    println!("Installed {SUDOERS_PATH} (validated with visudo).");
    println!("Binary:  {}", exe.display());
    println!("SHA-256: {sha256}");
    println!(
        "Re-run `sudo {} plugin sudoers --install` after updating makiwm.",
        exe.display()
    );
    Ok(())
}

/// Writes `contents` to a temp file next to `dest` with mode `0440` owned by `root:wheel`,
/// validates it with `visudo -c -f`, and atomically renames it into place.
fn install_sudoers_file(dest: &Path, contents: &str) -> Result<()> {
    let parent = dest.parent().context("sudoers path has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("couldn't create {}", parent.display()))?;
    let tmp = parent.join(format!(".makiwm-plugin.tmp.{}", std::process::id()));

    let write_and_validate = (|| -> Result<()> {
        let mut f =
            fs::File::create(&tmp).with_context(|| format!("couldn't create {}", tmp.display()))?;
        f.write_all(contents.as_bytes())
            .context("couldn't write temporary sudoers file")?;
        f.sync_all().ok();
        drop(f);

        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o440))
            .context("couldn't chmod 0440 temporary sudoers file")?;
        chown_path(&tmp, 0, 0);

        let check = Command::new("/usr/sbin/visudo")
            .args(["-c", "-f"])
            .arg(&tmp)
            .output()
            .context("couldn't run /usr/sbin/visudo")?;
        if !check.status.success() {
            let stderr = String::from_utf8_lossy(&check.stderr);
            let stdout = String::from_utf8_lossy(&check.stdout);
            bail!("visudo rejected the generated rule:\n{stdout}{stderr}");
        }

        fs::rename(&tmp, dest).with_context(|| format!("couldn't install {}", dest.display()))?;
        Ok(())
    })();

    if write_and_validate.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_and_validate
}

/// Formats the `/etc/sudoers.d/makiwm-plugin` file pinned to `exe`'s SHA-256 digest.
fn format_sudoers_rule(user: &str, exe: &Path, sha256: &str) -> String {
    let escaped = escape_sudoers_path(exe);
    format!(
        "# Managed by makiwm: lets makiwm reload its Dock plug-in without a password.\n\
         # Pinned to this binary's SHA-256; re-run `sudo makiwm plugin sudoers --install` after upgrading.\n\
         {user} ALL=(root) NOPASSWD: sha256:{sha256} {escaped} plugin load\n"
    )
}

/// Escapes characters that have special meaning in a sudoers `Cmnd` path.
fn escape_sudoers_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | ' ' | '\t' | ',' | ':' | '=') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Returns true when `sudo -n -l` confirms the user can run `<exe> plugin load` without a password.
fn sudoers_allows_nopasswd(exe: &Path) -> bool {
    Command::new("/usr/bin/sudo")
        .args(["-n", "-l"])
        .arg(exe)
        .args(["plugin", "load"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Background auto-reloader driven by the daemon run loop (MAKI-68).
///
/// Never blocks the main thread: `maybe_reload` checks an atomic flag and a 5 s cooldown, then
/// runs `pgrep`, state-file checks, and `sudo -n <exe> plugin load` on a short-lived worker thread.
pub struct DockReloader {
    enabled: bool,
    in_flight: Arc<AtomicBool>,
    last_check: Option<Instant>,
    shared: Arc<Mutex<ReloaderShared>>,
}

#[derive(Default)]
struct ReloaderShared {
    /// Dock PID we already tried to reload (prevents hammering sudo on the same Dock instance).
    last_attempted_pid: Option<i32>,
    /// Avoid repeating the same info/warn log every 5 s.
    last_note: Option<String>,
}

impl DockReloader {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            in_flight: Arc::new(AtomicBool::new(false)),
            last_check: None,
            shared: Arc::new(Mutex::new(ReloaderShared::default())),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Resets per-Dock state once the plug-in is connected again.
    pub fn on_connected(&mut self) {
        if let Ok(mut s) = self.shared.lock() {
            s.last_attempted_pid = None;
            s.last_note = None;
        }
    }

    /// Spawns a non-blocking reload check at most once per [`RELOAD_POLL_INTERVAL`] when the
    /// daemon's plug-in connection is down.
    pub fn maybe_reload(&mut self, plugin: &Arc<DockPlugin>) {
        if !self.enabled {
            return;
        }
        if self
            .last_check
            .is_some_and(|at| at.elapsed() < RELOAD_POLL_INTERVAL)
        {
            return;
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        self.last_check = Some(Instant::now());

        let in_flight = Arc::clone(&self.in_flight);
        let shared = Arc::clone(&self.shared);
        let plugin = Arc::clone(plugin);
        let spawned = std::thread::Builder::new()
            .name("dock-plugin-reload".into())
            .spawn(move || {
                run_auto_reload_once(&shared, &plugin);
                in_flight.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.in_flight.store(false, Ordering::Release);
        }
    }
}

fn run_auto_reload_once(shared: &Mutex<ReloaderShared>, plugin: &DockPlugin) {
    let home = invoking_user_home();
    let state_file = state_path(&home);
    let state = read_load_state(&state_file);

    // Fast path: never loaded or explicitly unloaded — do zero extra work.
    if state
        .as_ref()
        .is_none_or(|s| s.status == LoadStatus::Unloaded)
    {
        return;
    }

    let Ok(payload) = locate_payload() else {
        return;
    };
    let Ok(payload_sha256) = sha256_file(&payload) else {
        return;
    };
    let Some(pid) = dock_pid() else {
        return;
    };

    if let Ok(s) = shared.lock() {
        if s.last_attempted_pid == Some(pid) {
            return;
        }
    }

    let now = now_unix();
    match decide_auto_reload(state.as_ref(), &payload_sha256, pid, now) {
        AutoReloadDecision::SkipNotWanted => {}
        AutoReloadDecision::Blocked(why) => {
            log_once_warn(shared, format!("Dock plug-in auto-reload blocked: {why}"));
            if let Ok(mut s) = shared.lock() {
                s.last_attempted_pid = Some(pid);
            }
        }
        AutoReloadDecision::TripCrashGuard(why) => {
            if let Some(prev) = state {
                let failed = LoadState {
                    status: LoadStatus::Failed,
                    reason: Some(why.clone()),
                    ..prev
                };
                let _ = write_load_state(&state_file, &failed);
            }
            log_once_warn(
                shared,
                format!(
                    "Dock plug-in crash guard tripped ({why}); disabling auto-reload until you \
                     run `sudo makiwm plugin load` manually"
                ),
            );
            if let Ok(mut s) = shared.lock() {
                s.last_attempted_pid = Some(pid);
            }
        }
        AutoReloadDecision::Reload => {
            if let Ok(mut s) = shared.lock() {
                s.last_attempted_pid = Some(pid);
            }
            let Ok(exe) = canonical_exe_path() else {
                return;
            };
            tracing::info!("Dock restarted (pid {pid}); trying to reload Dock plug-in...");
            let out = Command::new("/usr/bin/sudo")
                .args(["-n"])
                .arg(&exe)
                .args(["plugin", "load"])
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    tracing::info!("auto-reloaded Dock plug-in into Dock (pid {pid})");
                    plugin.request_immediate_probe();
                }
                Ok(o) => {
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    if stderr.contains("password is required")
                        || stderr.contains("a password is required")
                    {
                        log_once_info(
                            shared,
                            "Dock restarted; skipping auto-reload (no matching sudoers rule — run \
                             `makiwm plugin sudoers` to enable passwordless reload)"
                                .to_owned(),
                        );
                    } else {
                        let detail = first_line(if !stderr.trim().is_empty() {
                            stderr.trim()
                        } else {
                            stdout.trim()
                        });
                        log_once_warn(shared, format!("Dock plug-in auto-reload failed: {detail}"));
                    }
                }
                Err(err) => {
                    log_once_warn(
                        shared,
                        format!("couldn't invoke sudo for Dock plug-in auto-reload: {err}"),
                    );
                }
            }
        }
    }
}

fn log_once_warn(shared: &Mutex<ReloaderShared>, msg: String) {
    if let Ok(mut s) = shared.lock() {
        if s.last_note.as_deref() == Some(&msg) {
            return;
        }
        s.last_note = Some(msg.clone());
    }
    tracing::warn!("{msg}");
}

fn log_once_info(shared: &Mutex<ReloaderShared>, msg: String) {
    if let Ok(mut s) = shared.lock() {
        if s.last_note.as_deref() == Some(&msg) {
            return;
        }
        s.last_note = Some(msg.clone());
    }
    tracing::info!("{msg}");
}

/// Finds the payload dylib: `MAKIWM_DOCK_PAYLOAD` if set, else next to the running binary.
fn locate_payload() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("MAKIWM_DOCK_PAYLOAD") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
        bail!(
            "MAKIWM_DOCK_PAYLOAD points at {}, which isn't a file",
            p.display()
        );
    }
    let exe = canonical_exe_path().context("couldn't find the running binary")?;
    let dir = exe.parent().context("binary has no parent directory")?;
    for cand in [
        dir.join("libmakiwm_dock.dylib"),
        dir.join("../lib/libmakiwm_dock.dylib"),
    ] {
        if cand.is_file() {
            return Ok(cand);
        }
    }
    bail!(
        "couldn't find libmakiwm_dock.dylib next to {}; build it with `crates/makiwm-dock/build.sh` \
         or set MAKIWM_DOCK_PAYLOAD",
        dir.display()
    )
}

fn canonical_exe_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("couldn't find the running binary")?;
    Ok(fs::canonicalize(&exe).unwrap_or(exe))
}

fn state_path(home: &Path) -> PathBuf {
    home.join("Library/Application Support/makiwm/plugin-state.json")
}

fn read_load_state(path: &Path) -> Option<LoadState> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_load_state(path: &Path, state: &LoadState) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        chown_to_invoking_user(parent);
    }
    let json = serde_json::to_string_pretty(state)?;
    fs::write(path, json)?;
    chown_to_invoking_user(path);
    Ok(())
}

/// When running under `sudo`, restore ownership of files written inside the user's home so the
/// unprivileged daemon and `plugin unload` can read and update them.
fn chown_to_invoking_user(path: &Path) {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let Some(uid) = std::env::var("SUDO_UID")
        .ok()
        .and_then(|u| u.parse::<libc::uid_t>().ok())
    else {
        return;
    };
    let gid = std::env::var("SUDO_GID")
        .ok()
        .and_then(|g| g.parse::<libc::gid_t>().ok())
        .unwrap_or(libc::gid_t::MAX);
    chown_path(path, uid, gid);
}

fn chown_path(path: &Path, uid: libc::uid_t, gid: libc::gid_t) {
    if let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) {
        unsafe {
            libc::chown(cpath.as_ptr(), uid, gid);
        }
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path)?;
    Ok(sha256_bytes(&bytes))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut digest = [0u8; 32];
    let len = u32::try_from(bytes.len()).expect("binary smaller than 4 GiB");
    // SAFETY: CC_SHA256 reads `len` bytes from `bytes.as_ptr()` and writes 32 bytes to `digest`.
    unsafe {
        CC_SHA256(bytes.as_ptr().cast(), len, digest.as_mut_ptr());
    }
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or(s).trim().to_owned()
}

/// The home directory of the user who invoked makiwm, even under `sudo` (where `HOME` is root's).
fn invoking_user_home() -> PathBuf {
    if let Some(uid) = std::env::var("SUDO_UID").ok().and_then(|u| u.parse().ok()) {
        // SAFETY: getpwuid returns a pointer into a static buffer or null; we copy out pw_dir
        // before any further libc call.
        unsafe {
            let pw = libc::getpwuid(uid);
            if !pw.is_null() && !(*pw).pw_dir.is_null() {
                let dir = CStr::from_ptr((*pw).pw_dir);
                if let Ok(s) = dir.to_str() {
                    return PathBuf::from(s);
                }
            }
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// The username of the user who invoked makiwm, even under `sudo`.
fn invoking_user_name() -> Option<String> {
    if let Ok(u) = std::env::var("SUDO_USER") {
        if !u.is_empty() && u != "root" {
            return Some(u);
        }
    }
    let uid = unsafe { libc::getuid() };
    // SAFETY: getpwuid returns a pointer into a static buffer or null; we copy out pw_name.
    unsafe {
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            if let Ok(s) = CStr::from_ptr((*pw).pw_name).to_str() {
                return Some(s.to_owned());
            }
        }
    }
    std::env::var("USER").ok().filter(|u| !u.is_empty())
}

fn dock_pid() -> Option<i32> {
    let out = Command::new("pgrep").args(["-x", "Dock"]).output().ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Attaches lldb to the Dock, calls `dlopen` on the payload, and detaches. A null return means the
/// load failed (we print `dlerror()` to say why); the Dock is left running either way.
fn inject_with_lldb(dock: i32, payload: &Path) -> Result<()> {
    let payload = payload.to_str().context("payload path isn't valid UTF-8")?;
    // RTLD_NOW (0x2) | RTLD_GLOBAL (0x8): resolve now so a bad payload fails here, not later.
    let dlopen = format!("expr (void *)dlopen(\"{payload}\", 0xa)");
    let out = Command::new("lldb")
        .args(["-p", &dock.to_string(), "--batch"])
        .args(["-o", &dlopen])
        .args(["-o", "expr (char *)dlerror()"])
        .args(["-o", "detach"])
        .args(["-o", "quit"])
        .output()
        .context("couldn't run lldb (install the Xcode command-line tools)")?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    tracing::debug!("lldb stdout:\n{stdout}\nlldb stderr:\n{stderr}");

    // lldb prints the dlopen result as `(void *) $0 = 0x...`. A non-null handle means success.
    let handle = stdout
        .lines()
        .find_map(|l| l.split("= 0x").nth(1))
        .map(|h| h.split_whitespace().next().unwrap_or("0"));
    match handle {
        Some(h) if h.trim_matches('0').is_empty() => {
            let err = stdout
                .lines()
                .skip_while(|l| !l.contains("$1"))
                .find(|l| l.contains("char *"))
                .and_then(|l| l.split_once("= ").map(|(_, e)| e.trim()))
                .unwrap_or("(no dlerror)");
            bail!("dlopen returned null: {err}\n--- lldb output ---\n{stdout}{stderr}");
        }
        Some(_) => Ok(()),
        None => {
            bail!("couldn't tell whether dlopen succeeded from lldb's output:\n{stdout}{stderr}")
        }
    }
}

fn status(reqs: &Requirements) {
    let enabled = resolve_config_path(None)
        .load()
        .config
        .map(|c| c.macos.dock_plugin)
        .unwrap_or(true);
    let home = invoking_user_home();
    let plugin = DockPlugin::with_socket(makiwm_dock_ipc::socket_path(&home), enabled);
    println!("Dock plug-in");
    println!("  socket:       {}", display(plugin.socket_path()));
    match locate_payload() {
        Ok(p) => println!("  payload:      {}", display(&p)),
        Err(_) => println!("  payload:      not built (run `crates/makiwm-dock/build.sh`)"),
    }
    println!(
        "  config:       {}",
        if enabled {
            "on (macos { dock-plugin true; })"
        } else {
            "off (macos { dock-plugin false; })"
        }
    );
    match plugin.probe() {
        Ok(info) => println!(
            "  connection:   connected, protocol v{}, capabilities {:#x}",
            info.protocol_version, info.capabilities.0
        ),
        Err(ProbeError::NotLoaded(_)) => {
            println!("  connection:   not loaded: makiwm uses Accessibility")
        }
        Err(err) => println!("  connection:   {err}"),
    }

    let state = read_load_state(&state_path(&home));
    let nopasswd = canonical_exe_path().is_ok_and(|exe| sudoers_allows_nopasswd(&exe));
    println!(
        "  auto-reload:  {}",
        describe_auto_reload(state.as_ref(), nopasswd)
    );

    println!();
    for line in reqs.report() {
        println!("{line}");
    }
}

fn describe_auto_reload(state: Option<&LoadState>, nopasswd: bool) -> String {
    match state.map(|s| s.status) {
        Some(LoadStatus::Failed) => {
            let reason = state
                .and_then(|s| s.reason.as_deref())
                .unwrap_or("last load failed");
            format!("blocked ({reason})")
        }
        Some(LoadStatus::Pending) => {
            "blocked (previous load did not finish; rebuild or pass --force)".to_owned()
        }
        Some(LoadStatus::Unloaded) => {
            "paused (unloaded; run `makiwm plugin load` to resume)".to_owned()
        }
        Some(LoadStatus::Healthy) => {
            if nopasswd {
                "ready (sudoers rule matches this binary)".to_owned()
            } else {
                "needs sudoers rule (run `makiwm plugin sudoers`)".to_owned()
            }
        }
        None => {
            if nopasswd {
                "sudoers rule installed; inactive until first `makiwm plugin load`".to_owned()
            } else {
                "inactive (run `makiwm plugin load`, then `makiwm plugin sudoers`)".to_owned()
            }
        }
    }
}

fn display(path: &Path) -> String {
    match std::env::var_os("HOME") {
        Some(home) => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        None => path.display().to_string(),
    }
}

/// What the Mac must allow before anything can be loaded into the Dock.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Requirements {
    sip: SipState,
    apple_silicon: bool,
    /// `-arm64e_preview_abi` in the boot arguments (needed on Apple Silicon).
    preview_abi: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SipState {
    Enabled,
    /// Fully or partly disabled, with enough turned off for Dock plug-ins.
    AllowsPlugins,
    /// Partly disabled, but debugging restrictions still apply.
    BlocksPlugins,
    Unknown,
}

impl Requirements {
    fn detect() -> Self {
        let sip = output("csrutil", &["status"])
            .map(|o| parse_sip(&o))
            .unwrap_or(SipState::Unknown);
        let apple_silicon = std::env::consts::ARCH == "aarch64";
        let preview_abi = apple_silicon.then(|| {
            output("nvram", &["boot-args"]).is_some_and(|o| o.contains("-arm64e_preview_abi"))
        });
        Self {
            sip,
            apple_silicon,
            preview_abi,
        }
    }

    fn met(&self) -> bool {
        self.sip == SipState::AllowsPlugins && self.preview_abi != Some(false)
    }

    fn report(&self) -> Vec<String> {
        let mut lines = vec!["Requirements".to_owned()];
        lines.push(format!(
            "  SIP:          {}",
            match self.sip {
                SipState::Enabled => "enabled: blocks Dock plug-ins",
                SipState::AllowsPlugins => "partly disabled: OK",
                SipState::BlocksPlugins =>
                    "partly disabled, but debugging restrictions are still on: blocks Dock plug-ins",
                SipState::Unknown => "unknown (csrutil didn't answer)",
            }
        ));
        if self.apple_silicon {
            lines.push(format!(
                "  boot-arg:     {}",
                match self.preview_abi {
                    Some(true) => "-arm64e_preview_abi set: OK",
                    _ => "-arm64e_preview_abi missing: needed on Apple Silicon",
                }
            ));
        }
        lines.push(format!(
            "  result:       {}",
            if self.met() {
                "this Mac can load Dock plug-ins"
            } else {
                "this Mac can't load Dock plug-ins; makiwm works fine without one"
            }
        ));
        lines
    }
}

/// Reads `csrutil status`. A custom configuration lists each protection; Dock plug-ins need at
/// least debugging restrictions off.
fn parse_sip(out: &str) -> SipState {
    let lower = out.to_ascii_lowercase();
    if lower.contains("status: disabled") {
        return SipState::AllowsPlugins;
    }
    if lower.contains("debugging restrictions: disabled") {
        return SipState::AllowsPlugins;
    }
    if lower.contains("custom configuration") || lower.contains("unknown (custom") {
        return SipState::BlocksPlugins;
    }
    if lower.contains("status: enabled") {
        return SipState::Enabled;
    }
    SipState::Unknown
}

fn output(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_csrutil_status() {
        assert_eq!(
            parse_sip("System Integrity Protection status: enabled.\n"),
            SipState::Enabled
        );
        assert_eq!(
            parse_sip("System Integrity Protection status: disabled.\n"),
            SipState::AllowsPlugins
        );
        let partial = "System Integrity Protection status: unknown (Custom Configuration).\n\n\
                       Configuration:\n\tApple Internal: disabled\n\tKext Signing: enabled\n\t\
                       Filesystem Protections: disabled\n\tDebugging Restrictions: disabled\n\t\
                       DTrace Restrictions: enabled\n\tNVRAM Protections: disabled\n";
        assert_eq!(parse_sip(partial), SipState::AllowsPlugins);
        let partial_debug_on = partial.replace(
            "Debugging Restrictions: disabled",
            "Debugging Restrictions: enabled",
        );
        assert_eq!(parse_sip(&partial_debug_on), SipState::BlocksPlugins);
        assert_eq!(parse_sip(""), SipState::Unknown);
    }

    #[test]
    fn requirements_need_sip_and_the_boot_arg_on_apple_silicon() {
        let mut reqs = Requirements {
            sip: SipState::AllowsPlugins,
            apple_silicon: true,
            preview_abi: Some(true),
        };
        assert!(reqs.met());
        reqs.preview_abi = Some(false);
        assert!(!reqs.met());
        reqs.preview_abi = Some(true);
        reqs.sip = SipState::Enabled;
        assert!(!reqs.met());
        let intel = Requirements {
            sip: SipState::AllowsPlugins,
            apple_silicon: false,
            preview_abi: None,
        };
        assert!(intel.met());
        assert!(!intel.report().iter().any(|l| l.contains("boot-arg")));
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn formats_sudoers_rule_and_escapes_special_chars() {
        let sha = "a".repeat(64);
        let rule = format_sudoers_rule(
            "lucas",
            Path::new("/Applications/Maki WM.app/Contents/MacOS/makiwm"),
            &sha,
        );
        let expected = format!(
            "lucas ALL=(root) NOPASSWD: sha256:{sha} \
             /Applications/Maki\\ WM.app/Contents/MacOS/makiwm plugin load"
        );
        assert!(
            rule.lines().any(|l| l == expected),
            "rule didn't contain expected line:\n{rule}"
        );
    }

    #[test]
    fn safety_marker_blocks_failed_or_unfinished_build_until_rebuilt_or_forced() {
        let failed = LoadState {
            payload_sha256: "hash_bad".into(),
            status: LoadStatus::Failed,
            dock_pid: Some(100),
            loaded_at_unix: 1000,
            rapid_reloads: 0,
            reason: Some("handshake failed".into()),
        };
        assert!(can_load(Some(&failed), "hash_bad", false).is_err());
        assert!(can_load(Some(&failed), "hash_bad", true).is_ok());
        // Rebuilding produces a new hash, which is allowed immediately.
        assert!(can_load(Some(&failed), "hash_new", false).is_ok());

        let pending = LoadState {
            status: LoadStatus::Pending,
            reason: None,
            ..failed
        };
        assert!(can_load(Some(&pending), "hash_bad", false).is_err());
        assert!(can_load(Some(&pending), "hash_new", false).is_ok());
    }

    #[test]
    fn auto_reload_respects_unload_failure_and_crash_loop_window() {
        assert_eq!(
            decide_auto_reload(None, "h1", 200, 1000),
            AutoReloadDecision::SkipNotWanted
        );

        let unloaded = LoadState {
            payload_sha256: "h1".into(),
            status: LoadStatus::Unloaded,
            dock_pid: None,
            loaded_at_unix: 1000,
            rapid_reloads: 0,
            reason: None,
        };
        assert_eq!(
            decide_auto_reload(Some(&unloaded), "h1", 200, 2000),
            AutoReloadDecision::SkipNotWanted
        );

        let failed = LoadState {
            status: LoadStatus::Failed,
            reason: Some("dlopen failed".into()),
            ..unloaded.clone()
        };
        assert!(matches!(
            decide_auto_reload(Some(&failed), "h1", 200, 2000),
            AutoReloadDecision::Blocked(_)
        ));

        // Healthy load into Dock 100; first quick restart (e.g. `killall Dock` right after load)
        // is allowed so testing works smoothly.
        let healthy = LoadState {
            payload_sha256: "h1".into(),
            status: LoadStatus::Healthy,
            dock_pid: Some(100),
            loaded_at_unix: 1000,
            rapid_reloads: 0,
            reason: None,
        };
        assert_eq!(
            decide_auto_reload(Some(&healthy), "h1", 200, 1005),
            AutoReloadDecision::Reload
        );
        let after_first = LoadState {
            dock_pid: Some(200),
            loaded_at_unix: 1005,
            rapid_reloads: next_rapid_reloads(Some(&healthy), "h1", 200, 1005, false),
            ..healthy.clone()
        };
        assert_eq!(after_first.rapid_reloads, 1);

        // Second rapid restart within the window trips the crash-loop guard.
        assert!(matches!(
            decide_auto_reload(Some(&after_first), "h1", 300, 1010),
            AutoReloadDecision::TripCrashGuard(_)
        ));

        // After the window passes, rapid_reloads resets and reloads stay allowed.
        assert_eq!(
            decide_auto_reload(
                Some(&after_first),
                "h1",
                300,
                1005 + RAPID_RESTART_WINDOW_SECS + 1
            ),
            AutoReloadDecision::Reload
        );
        assert_eq!(
            next_rapid_reloads(
                Some(&after_first),
                "h1",
                300,
                1005 + RAPID_RESTART_WINDOW_SECS + 1,
                false
            ),
            0
        );
    }

    #[test]
    fn load_state_round_trips_on_disk() {
        let dir = PathBuf::from(format!("/tmp/mkplugin-state-{}", std::process::id()));
        let path = dir.join("plugin-state.json");
        let state = LoadState {
            payload_sha256: "deadbeef".into(),
            status: LoadStatus::Healthy,
            dock_pid: Some(4242),
            loaded_at_unix: 1_700_000_000,
            rapid_reloads: 1,
            reason: None,
        };
        write_load_state(&path, &state).unwrap();
        assert_eq!(read_load_state(&path), Some(state));
        let _ = fs::remove_dir_all(&dir);
    }
}
