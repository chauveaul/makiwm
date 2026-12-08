//! `makiwm plugin status|load|unload`: makiwm's own Dock plug-in (MAKI-65).
//!
//! The plug-in itself (the code loaded into `Dock.app`) isn't built yet; this command already
//! checks the Mac's requirements and the connection, so `load` can slot in later without changing
//! how it's used.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Result};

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
        PluginAction::Load | PluginAction::Unload => {
            if action == PluginAction::Load {
                for line in reqs.report() {
                    println!("{line}");
                }
                println!();
            }
            bail!(
                "makiwm's Dock plug-in isn't available yet (MAKI-65). makiwm moves windows \
                 through Accessibility, which needs nothing extra."
            )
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
