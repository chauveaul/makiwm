mod cli;
mod compat;
mod config_loader;
mod daemon;
mod hotkeys;
mod ipc;
mod mru;
mod platform;
mod rescue;
mod setup;
mod wm;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::{format_response, msg_to_request, Cli, Sub};
use crate::config_loader::resolve_config_path;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();

    match cli.subcommand {
        Some(Sub::Setup { config, no_wait }) => setup::run_setup(config, no_wait),
        Some(Sub::Validate { config }) => {
            let path = resolve_config_path(config);
            let res = path.load();
            match res.config {
                Ok(config) => {
                    let warnings = compat::config_warnings(&config);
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
        Some(Sub::Rescue { after_exit }) => rescue::run(after_exit),
        Some(Sub::SaStatus) => {
            platform::sa::print_status_report();
            Ok(())
        }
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
                daemon::run_daemon(cli.config, cli.socket)
            }
        }
    }
}
