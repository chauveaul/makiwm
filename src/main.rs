mod cli;
mod compat;
mod config_loader;
mod daemon;
mod exclusive_zone;
mod hotkeys;
mod ipc;
mod logging;
mod mac_window;
mod mru;
mod overlays;
mod platform;
mod plugin_cmd;
mod rescue;
mod session;
mod setup;
mod signing;
mod wm;

use anyhow::Result;
use clap::Parser;

use crate::cli::{format_response, msg_to_request, Cli, Sub};
use crate::config_loader::resolve_config_path;

fn main() -> Result<()> {
    let cli = Cli::parse();
    logging::init(match &cli.subcommand {
        None if !cli.dry_run => logging::Process::Daemon,
        Some(Sub::Rescue {
            after_exit: Some(_),
            ..
        }) => logging::Process::Watchdog,
        _ => logging::Process::Cli,
    });

    match cli.subcommand {
        Some(Sub::Setup {
            sign: true, app, ..
        }) => signing::run(app),
        Some(Sub::Setup {
            autostart: true,
            app,
            ..
        }) => setup::install_autostart(app),
        Some(Sub::Setup {
            no_autostart: true, ..
        }) => setup::uninstall_autostart(),
        Some(Sub::Setup {
            config, no_wait, ..
        }) => setup::run_setup(config, no_wait),
        Some(Sub::Doctor { config, socket }) => setup::run_doctor(config, socket),
        Some(Sub::Plugin { action }) => plugin_cmd::run(action),
        Some(Sub::Validate { config }) => {
            let path = resolve_config_path(config);
            let res = path.load();
            match res.config {
                Ok(config) => {
                    let caps = platform::dock_plugin::DockPlugin::probe_capabilities(
                        config.macos.dock_plugin,
                    );
                    let warnings = compat::config_warnings_with_plugin(
                        &config,
                        compat::PluginFeatures::from_capabilities(caps),
                    );
                    if warnings.is_empty() {
                        println!("makiwm: config is valid.");
                    } else {
                        println!(
                            "makiwm: config is valid, but makiwm will ignore {} of its settings:",
                            warnings.len()
                        );
                        for warning in &warnings {
                            println!("  - {warning}");
                        }
                    }
                    Ok(())
                }
                Err(err) => {
                    eprintln!("{err:?}");
                    std::process::exit(1);
                }
            }
        }
        Some(Sub::DefaultConfig) => {
            print!("{}", include_str!("../crates/resources/default-config.kdl"));
            Ok(())
        }
        Some(Sub::Rescue {
            after_exit,
            restart,
        }) => rescue::run(after_exit, restart),
        Some(Sub::Msg { socket, json, msg }) => {
            if matches!(msg, cli::Msg::EventStream) {
                return ipc::stream_events(socket.as_deref(), json);
            }
            let req = msg_to_request(msg)?;
            let reply = ipc::send_request(socket.as_deref(), req)?;
            match reply {
                Ok(resp) => {
                    println!("{}", format_response(&resp, json));
                    Ok(())
                }
                Err(msg) => {
                    eprintln!("Error: {msg}");
                    std::process::exit(1);
                }
            }
        }
        None => {
            if cli.dry_run {
                daemon::run_dry_run(cli.config)
            } else {
                let result = daemon::run_daemon(cli.config, cli.socket);
                if let Err(err) = &result {
                    // Also goes to the log file, where app users can find it.
                    tracing::error!("makiwm stopped: {err:#}");
                }
                result
            }
        }
    }
}
