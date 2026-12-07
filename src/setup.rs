//! Interactive first-run onboarding (`makiwm setup`).
//!
//! Checks macOS permissions (Accessibility, Input Monitoring, Screen Recording), triggers native
//! system prompts / opens the exact System Settings panes, waits live until permissions turn
//! green, ensures `~/.config/makiwm/config.kdl` exists and validates, and checks for competing
//! window managers (`yabai`, `skhd`, `AeroSpace`).

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::Result;

use crate::config_loader::{resolve_config_path, ConfigWatcher};
use crate::platform::ax;
use crate::platform::ffi::{
    CGPreflightListenEventAccess, CGPreflightScreenCaptureAccess, CGRequestListenEventAccess,
    CGRequestScreenCaptureAccess,
};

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
    println!("  Keep permissions:  makiwm setup --sign   (signs the app so upgrades keep them)");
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
