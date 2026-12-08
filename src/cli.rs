//! Command-line interface for `makiwm`, mirroring `niri`'s CLI & `msg` subcommands.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use niri_ipc::{Action, Request, Response};

#[derive(Parser)]
#[command(
    name = "makiwm",
    author,
    version,
    about = "A niri-faithful scrollable-tiling window manager for macOS"
)]
#[command(args_conflicts_with_subcommands = true)]
#[command(subcommand_value_name = "SUBCOMMAND")]
#[command(subcommand_help_heading = "Subcommands")]
pub struct Cli {
    /// Path to config file (default: `$XDG_CONFIG_HOME/makiwm/config.kdl` or `~/.config/makiwm/config.kdl`).
    #[arg(short, long)]
    pub config: Option<PathBuf>,

    /// Path to the IPC Unix socket (default: `$MAKIWM_SOCKET` or `/tmp/makiwm-<uid>.sock`).
    #[arg(short, long)]
    pub socket: Option<PathBuf>,

    /// Enumerate real displays & windows, compute layout placements, and exit without moving any windows.
    #[arg(long)]
    pub dry_run: bool,

    #[command(subcommand)]
    pub subcommand: Option<Sub>,
}

#[derive(Subcommand)]
pub enum Sub {
    /// Interactive first-run setup: check & prompt macOS permissions and create default config.
    Setup {
        /// Path to config file.
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// Check & trigger permission prompts without waiting for toggles.
        #[arg(long)]
        no_wait: bool,

        /// Sign makiwm.app with a local certificate (`makiwm-cert`, created if missing) so
        /// macOS keeps its permissions across upgrades.
        #[arg(long, conflicts_with_all = ["autostart", "no_autostart"])]
        sign: bool,

        /// Install a LaunchAgent (`~/Library/LaunchAgents/dev.chauveau.makiwm.plist`) so
        /// makiwm starts automatically at login.
        #[arg(long, conflicts_with = "no_autostart")]
        autostart: bool,

        /// Remove the makiwm LaunchAgent so makiwm no longer starts automatically at login.
        #[arg(long)]
        no_autostart: bool,

        /// App bundle to target with --sign or --autostart (default: the running bundle, else
        /// /Applications/makiwm.app).
        #[arg(long)]
        app: Option<PathBuf>,
    },

    /// Print a single diagnostic report (version, signing, permissions, config, daemon, logs).
    Doctor {
        /// Path to config file.
        #[arg(short, long)]
        config: Option<PathBuf>,

        /// Path to the IPC socket.
        #[arg(short, long)]
        socket: Option<PathBuf>,
    },

    /// Communicate with the running makiwm instance.
    Msg {
        /// Path to the IPC socket.
        #[arg(short, long)]
        socket: Option<PathBuf>,

        /// Format output as JSON.
        #[arg(short, long)]
        json: bool,

        #[command(subcommand)]
        msg: Msg,
    },

    /// Manage makiwm's own Dock plug-in, which moves windows directly (optional; needs SIP partly
    /// disabled).
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },

    /// Validate the KDL config file.
    Validate {
        /// Path to config file.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },

    /// Print the built-in macOS default config to stdout.
    DefaultConfig,

    /// Move every window that is out of reach (parked at a screen edge or off-screen) back onto
    /// the main display. makiwm runs this itself whenever it exits or crashes.
    Rescue {
        /// Wait for this process (the daemon) to exit first.
        #[arg(long, hide = true)]
        after_exit: Option<u32>,

        /// Relaunch this app bundle afterwards if the daemon crashed.
        #[arg(long, hide = true, requires = "after_exit")]
        restart: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum Msg {
    /// Print the version of the running makiwm instance.
    Version,
    /// List connected displays/outputs.
    Outputs,
    /// List workspaces.
    Workspaces,
    /// List managed windows.
    Windows,
    /// Print information about the focused output.
    FocusedOutput,
    /// Print information about the focused window.
    FocusedWindow,
    /// Interactively click a window to inspect its information.
    PickWindow,
    /// Interactively click anywhere on screen to sample its pixel color.
    PickColor,
    /// Print overview state.
    OverviewState,
    /// Print configured keyboard layouts and the active one.
    KeyboardLayouts,
    /// Continuously stream niri-ipc events as they happen.
    EventStream,
    /// Perform a niri action.
    Action {
        #[command(subcommand)]
        action: Action,
    },
    /// Send a raw JSON Request read from stdin.
    RawRequest,
}

pub fn msg_to_request(msg: Msg) -> anyhow::Result<Request> {
    Ok(match msg {
        Msg::Version => Request::Version,
        Msg::Outputs => Request::Outputs,
        Msg::Workspaces => Request::Workspaces,
        Msg::Windows => Request::Windows,
        Msg::FocusedOutput => Request::FocusedOutput,
        Msg::FocusedWindow => Request::FocusedWindow,
        Msg::PickWindow => Request::PickWindow,
        Msg::PickColor => Request::PickColor,
        Msg::OverviewState => Request::OverviewState,
        Msg::KeyboardLayouts => Request::KeyboardLayouts,
        Msg::EventStream => Request::EventStream,
        Msg::Action { action } => Request::Action(action),
        Msg::RawRequest => {
            use std::io::Read;
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            serde_json::from_str(&s)?
        }
    })
}

/// Formats an IPC `Response` for human-readable terminal output (or JSON when `json` is true).
pub fn format_response(resp: &Response, json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(resp).unwrap_or_else(|_| format!("{resp:?}"));
    }

    match resp {
        Response::Handled => "ok".to_string(),
        Response::Version(v) => format!("makiwm {v}"),
        Response::Outputs(outputs) => {
            let mut lines = Vec::new();
            let mut names: Vec<_> = outputs.keys().collect();
            names.sort();
            for name in names {
                let o = &outputs[name];
                if let Some(l) = &o.logical {
                    lines.push(format!(
                        "Output {:?}: {}x{} at ({}, {}) scale {:.2}",
                        o.name, l.width, l.height, l.x, l.y, l.scale
                    ));
                } else {
                    lines.push(format!("Output {:?}", o.name));
                }
            }
            lines.join("\n")
        }
        Response::Workspaces(ws) => {
            let mut lines = Vec::new();
            for w in ws {
                let mark = if w.is_focused {
                    "*"
                } else if w.is_active {
                    "+"
                } else {
                    " "
                };
                let name = w
                    .name
                    .as_deref()
                    .map(|n| format!(" {n:?}"))
                    .unwrap_or_default();
                let urgent_tag = if w.is_urgent { " [urgent]" } else { "" };
                lines.push(format!(
                    "{mark} [{}] idx={}{} output={} active_win={:?}{}",
                    w.id,
                    w.idx,
                    name,
                    w.output.as_deref().unwrap_or("-"),
                    w.active_window_id,
                    urgent_tag
                ));
            }
            lines.join("\n")
        }
        Response::Windows(wins) => {
            let mut lines = Vec::new();
            for w in wins {
                let mark = if w.is_focused { "*" } else { " " };
                let float_tag = if w.is_floating { " [floating]" } else { "" };
                let urgent_tag = if w.is_urgent { " [urgent]" } else { "" };
                lines.push(format!(
                    "{mark} id={} ws={:?} app={:?} title={:?}{}{}",
                    w.id,
                    w.workspace_id,
                    w.app_id.as_deref().unwrap_or(""),
                    w.title.as_deref().unwrap_or(""),
                    float_tag,
                    urgent_tag
                ));
            }
            lines.join("\n")
        }
        Response::FocusedWindow(Some(w)) | Response::PickedWindow(Some(w)) => {
            format!(
                "Window id={}\n  app_id: {:?}\n  title: {:?}\n  pid: {:?}\n  workspace_id: {:?}\n  floating: {}\n  urgent: {}",
                w.id, w.app_id, w.title, w.pid, w.workspace_id, w.is_floating, w.is_urgent
            )
        }
        Response::FocusedWindow(None) => "No focused window.".to_string(),
        Response::PickedWindow(None) => "No window picked.".to_string(),
        Response::PickedColor(Some(c)) => {
            let [r, g, b] = c.rgb.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
            format!(
                "Picked color: rgb({r}, {g}, {b})\n  hex: #{r:02x}{g:02x}{b:02x}\n  float: [{:.4}, {:.4}, {:.4}]",
                c.rgb[0], c.rgb[1], c.rgb[2]
            )
        }
        Response::PickedColor(None) => "No color picked.".to_string(),
        Response::FocusedOutput(Some(o)) => format!("Focused output: {:?}", o.name),
        Response::FocusedOutput(None) => "No focused output.".to_string(),
        Response::OverviewState(s) => format!("Overview open: {}", s.is_open),
        Response::KeyboardLayouts(kl) => {
            let mut lines = Vec::new();
            for (i, name) in kl.names.iter().enumerate() {
                let mark = if i == usize::from(kl.current_idx) {
                    "*"
                } else {
                    " "
                };
                lines.push(format!("{mark} [{i}] {name}"));
            }
            if lines.is_empty() {
                "No keyboard layouts.".to_string()
            } else {
                lines.join("\n")
            }
        }
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| format!("{other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_ipc::PickedColor;

    #[test]
    fn formats_picked_color_and_empty_picks() {
        let formatted = format_response(
            &Response::PickedColor(Some(PickedColor {
                rgb: [1.0, 0.5, 0.0],
            })),
            false,
        );
        assert!(formatted.contains("rgb(255, 128, 0)"), "{formatted}");
        assert!(formatted.contains("#ff8000"), "{formatted}");
        assert_eq!(
            format_response(&Response::PickedColor(None), false),
            "No color picked."
        );
        assert_eq!(
            format_response(&Response::PickedWindow(None), false),
            "No window picked."
        );
    }
}

#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginAction {
    /// Show whether the plug-in can be loaded and whether it's connected.
    Status,
    /// Load the plug-in into the Dock (needs sudo, or a sudoers rule from `plugin sudoers`).
    Load {
        /// Retry even if this exact payload build failed to load last time.
        #[arg(long)]
        force: bool,
    },
    /// Unload the plug-in from the Dock and pause auto-reload until the next `plugin load`.
    Unload,
    /// Print, install, or remove the optional sudoers rule for passwordless Dock reloads.
    Sudoers {
        /// Install `/etc/sudoers.d/makiwm-plugin` (needs sudo; validated with visudo).
        #[arg(long, conflicts_with = "remove")]
        install: bool,
        /// Remove `/etc/sudoers.d/makiwm-plugin` (needs sudo).
        #[arg(long)]
        remove: bool,
    },
}
