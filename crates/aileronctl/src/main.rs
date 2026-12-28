use std::process::ExitCode;

use aileron_varlink::models::{ErrorKind, VarlinkClient, VarlinkClientInterface};
use clap::{Parser, Subcommand};

mod permissions;
mod resources;
mod tasks;

#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Resources(resources::Command),
    /// Check the local Aileron setup without downloading or running a model.
    Doctor,
    #[command(subcommand, about = "Manage task assignments for installed profiles")]
    Tasks(tasks::Command),
    /// Fetch Hugging Face metadata online and print a pinned model manifest as JSON.
    ExportManifest { profile_id: String },
    /// Inspect or change an application's model access.
    #[command(subcommand)]
    Permissions(permissions::Action),
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Permissions(action) => action.run(),
        Command::Resources(command) => command.run(),
        Command::Tasks(command) => command.run(),
        Command::ExportManifest { profile_id } => {
            let conn = match aileron_ipc::client::connect() {
                Ok(conn) => conn,
                Err(error) => {
                    eprintln!("Cannot connect to aileron-daemon: {error}");
                    return ExitCode::FAILURE;
                }
            };
            match VarlinkClient::new(conn).export_manifest(profile_id).call() {
                Ok(reply) => {
                    println!("{}", reply.manifest);
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    if let ErrorKind::InstallFailed(Some(args)) = error.kind() {
                        eprintln!("Cannot export {}: {}", args.profile_id, args.reason);
                    } else {
                        eprintln!("Cannot export manifest: {error}");
                    }
                    ExitCode::FAILURE
                }
            }
        }
        Command::Doctor => {
            let report = aileronctl::doctor();
            print!("{}", report.text);
            if report.needs_attention {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
    }
}
