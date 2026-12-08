//! `makiwm plugin status|load|unload`: makiwm's own Dock plug-in (MAKI-65).
//!
//! `load` injects the payload dylib ([`makiwm-dock`](../../crates/makiwm-dock)) into `Dock.app` by
//! attaching `lldb` as root and evaluating `dlopen`. That's much simpler and safer than a
//! hand-written arm64e thread injection: a failed `dlopen` just returns null, so the worst case is
//! the plug-in doesn't load, not a crashed Dock. The payload then opens the socket and
//! [`crate::platform::dock_plugin`] connects to it.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::cli::PluginAction;
use crate::config_loader::resolve_config_path;
use crate::platform::dock_plugin::{DockPlugin, ProbeError};

pub fn run(action: PluginAction) -> Result<()> {
    let reqs = Requirements::detect();
    match action {
        PluginAction::Status => {
            status(&reqs);
            Ok(())
        }
        PluginAction::Load => load(&reqs),
        PluginAction::Unload => unload(),
    }
}

/// Injects the payload into the Dock.
fn load(reqs: &Requirements) -> Result<()> {
    for line in reqs.report() {
        println!("{line}");
    }
    println!();
    if !reqs.met() {
        bail!("this Mac can't load Dock plug-ins (see Requirements above)");
    }

    let payload = locate_payload()?;
    println!("Payload: {}", payload.display());
    // The Dock has library validation, so the dylib must carry a signature. Ad-hoc is enough on a
    // SIP-relaxed Mac; ignore failure and let the dlopen below report a signing problem.
    let _ = Command::new("codesign")
        .args(["-f", "-s", "-"])
        .arg(&payload)
        .status();

    // lldb attaching to the Dock needs root (task_for_pid on a system process).
    if unsafe { libc::geteuid() } != 0 {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("makiwm"));
        println!();
        println!("Loading into the Dock needs root. Run this in your terminal:");
        println!("    sudo {} plugin load", exe.display());
        bail!("not running as root");
    }

    let dock = dock_pid().context("couldn't find the Dock process")?;
    println!("Injecting into Dock (pid {dock}) via lldb...");
    inject_with_lldb(dock, &payload)?;

    println!();
    println!("Loaded. Checking the connection...");
    // The payload runs in the Dock as the logged-in user and binds the socket under that user's
    // home. When we're under sudo our own HOME is root's, so resolve the invoking user's home.
    let socket = makiwm_dock_ipc::socket_path(&invoking_user_home());
    match DockPlugin::with_socket(socket, true).probe() {
        Ok(info) => {
            println!(
                "Connected: protocol v{}, capabilities {:#x}.",
                info.protocol_version, info.capabilities.0
            );
            Ok(())
        }
        Err(err) => bail!("payload loaded but didn't answer the socket: {err}"),
    }
}

/// Removes the plug-in by restarting the Dock. Injection isn't persistent, so a fresh Dock has no
/// payload. The Dock runs as the user, so this needs no root.
fn unload() -> Result<()> {
    println!("Restarting the Dock to drop the plug-in...");
    let status = Command::new("killall").arg("Dock").status();
    match status {
        Ok(s) if s.success() => {
            println!("Done; launchd respawns a clean Dock.");
            Ok(())
        }
        Ok(_) => {
            println!("The Dock wasn't running; launchd will start a clean one.");
            Ok(())
        }
        Err(e) => bail!("couldn't restart the Dock: {e}"),
    }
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
    let exe = std::env::current_exe().context("couldn't find the running binary")?;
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
        "couldn't find libmakiwm_dock.dylib next to {}; build it with `cargo build -p makiwm-dock` \
         or set MAKIWM_DOCK_PAYLOAD",
        dir.display()
    )
}

/// The home directory of the user who invoked makiwm, even under `sudo` (where `HOME` is root's).
fn invoking_user_home() -> PathBuf {
    if let Some(uid) = std::env::var("SUDO_UID").ok().and_then(|u| u.parse().ok()) {
        // SAFETY: getpwuid returns a pointer into a static buffer or null; we copy out pw_dir
        // before any further libc call.
        unsafe {
            let pw = libc::getpwuid(uid);
            if !pw.is_null() && !(*pw).pw_dir.is_null() {
                let dir = std::ffi::CStr::from_ptr((*pw).pw_dir);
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
    let plugin = DockPlugin::new(enabled);
    println!("Dock plug-in");
    println!("  socket:       {}", display(plugin.socket_path()));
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
    println!();
    for line in reqs.report() {
        println!("{line}");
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
}
