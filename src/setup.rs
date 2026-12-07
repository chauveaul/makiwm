//! Interactive first-run onboarding (`makiwm setup`).
//!
//! Checks macOS permissions (Accessibility, Input Monitoring, Screen Recording), triggers native
//! system prompts / opens the exact System Settings panes, waits live until permissions turn
//! green, ensures `~/.config/makiwm/config.kdl` exists and validates, and checks for competing
//! window managers (`yabai`, `skhd`, `AeroSpace`).

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use niri_ipc::{Request, Response};

use crate::config_loader::{resolve_config_path, ConfigWatcher};
use crate::platform::ax;
use crate::platform::ffi::{
    CGPreflightListenEventAccess, CGPreflightScreenCaptureAccess, CGRequestListenEventAccess,
    CGRequestScreenCaptureAccess,
};

const LAUNCH_AGENT_LABEL: &str = "dev.chauveau.makiwm";

pub fn run_setup(config_path: Option<PathBuf>, no_wait: bool) -> Result<()> {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "makiwm".to_string());
    let is_brew = exe.contains("/opt/homebrew/") || exe.contains("/usr/local/Cellar/");

    println!("makiwm setup (v{})", env!("CARGO_PKG_VERSION"));
    println!("  Binary: {exe}\n");

    // 1. Permissions check & interactive prompt
    let mut ax_ok = ax::is_trusted(false);
    let mut input_ok = unsafe { CGPreflightListenEventAccess() };
    let screen_ok = unsafe { CGPreflightScreenCaptureAccess() };

    print_perm_line("Accessibility (required)", ax_ok);
    print_perm_line("Input Monitoring (required)", input_ok);
    print_perm_line(
        "Screen Recording (optional, live Overview thumbnails)",
        screen_ok,
    );

    if !ax_ok {
        println!("\n-> Requesting Accessibility permission and opening System Settings...");
        let _ = ax::is_trusted(true);
        open_privacy_pane("Privacy_Accessibility");
    }
    if !input_ok {
        println!("-> Requesting Input Monitoring permission and opening System Settings...");
        let _ = unsafe { CGRequestListenEventAccess() };
        if ax_ok {
            open_privacy_pane("Privacy_ListenEvent");
        }
    }
    if !screen_ok && !no_wait && ax_ok && input_ok {
        println!(
            "\nTip: Enable Screen Recording for live Overview (`Mod+O`) thumbnails:\n  open \"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture\""
        );
        let _ = unsafe { CGRequestScreenCaptureAccess() };
    }

    if (!ax_ok || !input_ok) && !no_wait {
        println!("\nIf running via `brew services`, add this binary in both panes (Cmd+Shift+G):");
        if is_brew {
            println!("  /opt/homebrew/opt/makiwm/bin/makiwm");
        } else {
            println!("  {exe}");
        }
        print!("\nWaiting for Accessibility + Input Monitoring (Ctrl+C to skip)...");
        let _ = io::stdout().flush();

        let mut opened_input_pane = !ax_ok;
        while !ax_ok || !input_ok {
            std::thread::sleep(Duration::from_millis(500));
            let new_ax = ax::is_trusted(false);
            let new_input = unsafe { CGPreflightListenEventAccess() };

            if new_ax && !ax_ok {
                println!("\n  [ok] Accessibility granted!");
                ax_ok = true;
                if !new_input && opened_input_pane {
                    println!("-> Opening Input Monitoring pane in System Settings...");
                    open_privacy_pane("Privacy_ListenEvent");
                    opened_input_pane = false;
                }
            }
            if new_input && !input_ok {
                println!("\n  [ok] Input Monitoring granted!");
                input_ok = true;
            }
        }
        println!("All required permissions granted!\n");
    } else if ax_ok && input_ok {
        println!();
    }

    // 2. Ensure config exists & validates
    let cfg_path = resolve_config_path(config_path);
    match ConfigWatcher::load(cfg_path, true) {
        Ok((cfg, _)) => {
            println!(
                "Config: valid ({} keybinds, mod-key = {:?})",
                cfg.binds.0.len(),
                cfg.input.mod_key.unwrap_or(niri_config::input::ModKey::Alt)
            );
        }
        Err(err) => {
            println!("Config error:\n{err}");
        }
    }

    // 3. Warn if competing WMs / hotkey daemons are running
    let competing = detect_competing_wms();
    if !competing.is_empty() {
        println!(
            "\nWarning: competing window manager / hotkey daemon(s) detected: {}",
            competing.join(", ")
        );
        println!("Stop them before running makiwm so they don't conflict:");
        if competing.iter().any(|s| s == "yabai") {
            println!("  yabai --stop-service");
        }
        if competing.iter().any(|s| s == "skhd") {
            println!("  skhd --stop-service");
        }
    }

    // 4. Next steps
    println!("\nNext steps:");
    println!("  Read-only check:   makiwm --dry-run");
    println!("  Run foreground:    makiwm");
    println!("  Keep permissions:  makiwm setup --sign      (signs the app so upgrades keep them)");
    println!("  Start at login:    makiwm setup --autostart (installs a LaunchAgent)");
    println!("  Diagnostics:       makiwm doctor");
    if let Some(log) = crate::logging::log_file() {
        println!("  Logs and crashes:  {}", log.display());
    }
    if is_brew {
        println!("  Run on login:      brew services start chauveaul/tap/makiwm");
        println!(
            "\nNote: If you use `brew services`, grant permissions to `/opt/homebrew/opt/makiwm/bin/makiwm` — makiwm will hot-attach automatically once enabled."
        );
    }

    Ok(())
}

fn print_perm_line(label: &str, ok: bool) {
    let icon = if ok { "[ok]" } else { "[  ]" };
    println!("  {icon} {label}");
}

fn open_privacy_pane(pane: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
    let _ = Command::new("/usr/bin/open").arg(url).status();
}

fn detect_competing_wms() -> Vec<String> {
    let mut found = Vec::new();
    for name in ["yabai", "skhd", "AeroSpace", "Amethyst"] {
        let ok = Command::new("/usr/bin/pgrep")
            .args(["-x", name])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            found.push(name.to_string());
        }
    }
    found
}

fn launch_agent_path() -> Result<PathBuf> {
    let base = directories::BaseDirs::new()
        .context("couldn't determine home directory for ~/Library/LaunchAgents")?;
    Ok(base
        .home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist")))
}

fn resolve_autostart_program(app: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(bundle) = app {
        let bin = bundle.join("Contents/MacOS/makiwm");
        anyhow::ensure!(
            bin.is_file(),
            "no makiwm binary found inside {}",
            bundle.display()
        );
        return Ok(bin);
    }
    if let Some(bundle) = crate::platform::running_app_bundle() {
        let bin = bundle.join("Contents/MacOS/makiwm");
        if bin.is_file() {
            return Ok(bin);
        }
    }
    let default_app_bin = PathBuf::from("/Applications/makiwm.app/Contents/MacOS/makiwm");
    if default_app_bin.is_file() {
        return Ok(default_app_bin);
    }
    std::env::current_exe().context("couldn't locate current makiwm executable")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Renders the `~/Library/LaunchAgents/dev.chauveau.makiwm.plist` XML for `program`.
pub fn render_launch_agent_plist(program: &Path) -> String {
    let escaped = xml_escape(&program.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCH_AGENT_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{escaped}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <false/>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
</dict>
</plist>
"#
    )
}

/// Installs and bootstraps `~/Library/LaunchAgents/dev.chauveau.makiwm.plist`.
pub fn install_autostart(app: Option<PathBuf>) -> Result<()> {
    let program = resolve_autostart_program(app)?;
    let plist_path = launch_agent_path()?;
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let plist = render_launch_agent_plist(&program);
    std::fs::write(&plist_path, plist)
        .with_context(|| format!("failed to write {}", plist_path.display()))?;

    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    let service = format!("{domain}/{LAUNCH_AGENT_LABEL}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &service])
        .output();
    let status = Command::new("/bin/launchctl")
        .arg("bootstrap")
        .arg(&domain)
        .arg(&plist_path)
        .status()
        .context("failed to run launchctl bootstrap")?;

    println!("Installed LaunchAgent: {}", plist_path.display());
    println!("  Program: {}", program.display());
    if status.success() {
        println!("  Loaded via launchctl ({domain}); makiwm will start automatically at login.");
    } else {
        println!(
            "  Wrote plist, but `launchctl bootstrap` exited with {status} (it will load on next login)."
        );
    }
    Ok(())
}

/// Unloads and removes `~/Library/LaunchAgents/dev.chauveau.makiwm.plist`.
pub fn uninstall_autostart() -> Result<()> {
    let plist_path = launch_agent_path()?;
    let uid = unsafe { libc::getuid() };
    let service = format!("gui/{uid}/{LAUNCH_AGENT_LABEL}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &service])
        .output();
    if plist_path.exists() {
        std::fs::remove_file(&plist_path)
            .with_context(|| format!("failed to remove {}", plist_path.display()))?;
        println!("Removed LaunchAgent: {}", plist_path.display());
    } else {
        println!("No LaunchAgent found at {}.", plist_path.display());
    }
    Ok(())
}

/// Prints a single, paste-friendly diagnostic report covering version, signing, permissions,
/// autostart, scripting addition, config, live daemon IPC, and log/session paths.
pub fn run_doctor(config_path: Option<PathBuf>, socket: Option<PathBuf>) -> Result<()> {
    let exe = std::env::current_exe().ok();
    let app_bundle = crate::platform::running_app_bundle().or_else(|| {
        let p = PathBuf::from("/Applications/makiwm.app");
        p.is_dir().then_some(p)
    });

    println!("makiwm doctor (v{})", env!("CARGO_PKG_VERSION"));
    println!("\nBuild & Signing:");
    println!(
        "  Binary:      {}",
        exe.as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unknown>".to_string())
    );
    if let Some(ref bundle) = app_bundle {
        println!("  App bundle:  {}", bundle.display());
        println!("  Signature:   {}", codesign_summary(bundle));
    } else {
        println!("  App bundle:  not found at /Applications/makiwm.app");
    }

    println!("\nPermissions:");
    print_perm_line("Accessibility", ax::is_trusted(false));
    print_perm_line("Input Monitoring", unsafe {
        CGPreflightListenEventAccess()
    });
    print_perm_line("Screen Recording", unsafe {
        CGPreflightScreenCaptureAccess()
    });

    println!("\nAutostart:");
    match launch_agent_path() {
        Ok(p) if p.is_file() => println!("  LaunchAgent: installed ({})", p.display()),
        Ok(p) => println!("  LaunchAgent: not installed ({})", p.display()),
        Err(err) => println!("  LaunchAgent: {err}"),
    }

    println!("\nConfig:");
    let cfg_path = resolve_config_path(config_path);
    let mut sa_configured = false;
    match cfg_path.load().config {
        Ok(cfg) => {
            sa_configured = cfg.macos.scripting_addition;
            let warnings = crate::compat::config_warnings(&cfg);
            println!(
                "  Status:      valid ({} binds, mod={:?}, menubar={}, restore-layout={}, restart-on-crash={})",
                cfg.binds.0.len(),
                cfg.input.mod_key.unwrap_or(niri_config::input::ModKey::Alt),
                cfg.macos.menubar,
                cfg.macos.restore_layout,
                cfg.macos.restart_on_crash,
            );
            if warnings.is_empty() {
                println!("  Warnings:    none");
            } else {
                println!("  Warnings:    {} ignored setting(s)", warnings.len());
                for w in warnings {
                    println!("    - {w}");
                }
            }
        }
        Err(err) => {
            println!(
                "  Status:      INVALID ({})",
                crate::platform::banner::config_error_summary(&format!("{err:?}"))
            );
        }
    }

    println!("\nScripting Addition:");
    let sip = sip_summary();
    let sa_info = crate::platform::sa::ScriptingAddition::new(false).handshake();
    println!("  SIP:         {sip}");
    println!("  Config:      scripting-addition = {sa_configured}");
    println!(
        "  SA socket:   {}",
        match sa_info {
            Some(info) => format!("active (v{}, caps=0x{:x})", info.version, info.capabilities),
            None => "not loaded".to_string(),
        }
    );

    println!("\nDaemon & IPC:");
    let sock_path = socket
        .clone()
        .unwrap_or_else(crate::ipc::default_socket_path);
    println!("  Socket:      {}", sock_path.display());
    match crate::ipc::send_request(socket.as_deref(), Request::Version) {
        Ok(Ok(Response::Version(v))) => {
            println!("  Running:     yes (makiwm {v})");
            if let Ok(Ok(Response::Outputs(outs))) =
                crate::ipc::send_request(socket.as_deref(), Request::Outputs)
            {
                println!("  Outputs:     {}", outs.len());
            }
            if let Ok(Ok(Response::Workspaces(ws))) =
                crate::ipc::send_request(socket.as_deref(), Request::Workspaces)
            {
                println!("  Workspaces:  {}", ws.len());
            }
            if let Ok(Ok(Response::Windows(wins))) =
                crate::ipc::send_request(socket.as_deref(), Request::Windows)
            {
                println!("  Windows:     {}", wins.len());
            }
        }
        Ok(Ok(other)) => println!("  Running:     yes ({other:?})"),
        Ok(Err(err)) => println!("  Running:     replied with error ({err})"),
        Err(_) => println!("  Running:     no (socket unreachable)"),
    }
    let competing = detect_competing_wms();
    println!(
        "  Competing:   {}",
        if competing.is_empty() {
            "none".to_string()
        } else {
            competing.join(", ")
        }
    );

    println!("\nFiles:");
    if let Some(log) = crate::logging::log_file() {
        println!(
            "  Log file:    {} ({})",
            log.display(),
            if log.exists() {
                "present"
            } else {
                "not yet created"
            }
        );
    }
    if let Some(layout) = crate::session::default_path() {
        println!(
            "  Layout file: {} ({})",
            layout.display(),
            if layout.exists() {
                "present"
            } else {
                "not yet saved"
            }
        );
    }

    Ok(())
}

fn codesign_summary(path: &Path) -> String {
    let Ok(out) = Command::new("/usr/bin/codesign")
        .args(["-dvv"])
        .arg(path)
        .output()
    else {
        return "codesign unavailable".to_string();
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut id = None;
    let mut auth = None;
    for line in stderr.lines() {
        if let Some(v) = line.strip_prefix("Identifier=") {
            id = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("Authority=") {
            auth = Some(v.trim().to_string());
        } else if line.contains("Signature=adhoc") && auth.is_none() {
            auth = Some("adhoc".to_string());
        }
    }
    match (id, auth) {
        (Some(id), Some(auth)) => format!("{auth} (Identifier={id})"),
        (Some(id), None) => format!("Identifier={id}"),
        (None, Some(auth)) => auth,
        (None, None) => "unsigned or unknown".to_string(),
    }
}

fn sip_summary() -> String {
    let Ok(out) = Command::new("/usr/bin/csrutil").arg("status").output() else {
        return "unknown".to_string();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("unknown")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_launch_agent_plist_with_xml_escaping() {
        let plist = render_launch_agent_plist(Path::new(
            "/Applications/makiwm & test.app/Contents/MacOS/makiwm",
        ));
        assert!(plist.contains("<string>dev.chauveau.makiwm</string>"));
        assert!(plist.contains(
            "<string>/Applications/makiwm &amp; test.app/Contents/MacOS/makiwm</string>"
        ));
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(plist.contains("<string>Interactive</string>"));
        assert!(plist.contains("<string>Aqua</string>"));
    }
}
