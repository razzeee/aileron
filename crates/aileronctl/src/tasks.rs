use std::process::ExitCode;

use aileron_varlink::SUPPORTED_USE_CASES;
use aileron_varlink::models::{ErrorKind, VarlinkClient, VarlinkClientInterface};
use clap::builder::PossibleValuesParser;

fn tasks() -> PossibleValuesParser {
    PossibleValuesParser::new(SUPPORTED_USE_CASES.iter().copied())
}

#[derive(clap::Subcommand)]
pub enum Command {
    #[command(about = "Show the active assignment and compatible installed profiles")]
    Show {
        #[arg(value_parser = tasks())]
        task: String,
    },
    #[command(about = "Assign an installed profile to a task")]
    Assign {
        #[arg(value_parser = tasks())]
        task: String,
        profile_id: String,
    },
    #[command(about = "Remove the explicit assignment for a task")]
    Unassign {
        #[arg(value_parser = tasks())]
        task: String,
    },
}

impl Command {
    pub fn run(self) -> ExitCode {
        match self.execute() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        }
    }

    fn execute(self) -> Result<(), String> {
        let conn = aileron_ipc::client::connect()
            .map_err(|error| format!("Cannot connect to aileron-daemon: {error}"))?;
        let mut client = VarlinkClient::new(conn);
        match self {
            Self::Unassign { task } => {
                client
                    .unassign_use_case(task.clone())
                    .call()
                    .map_err(|error| match error.kind() {
                        ErrorKind::UnassignmentFailed(Some(args)) => {
                            format!("Cannot unassign {task}: {}", args.reason)
                        }
                        _ => format!("Cannot unassign {task}: {error}"),
                    })?;
                println!("Removed the explicit assignment for {task}.");
            }
            Self::Assign { task, profile_id } => {
                client
                    .assign_use_case(profile_id.clone(), task.clone())
                    .call()
                    .map_err(|error| match error.kind() {
                        ErrorKind::ProfileNotFound(_) => {
                            format!("Profile not installed: {profile_id}")
                        }
                        ErrorKind::UnsupportedUseCase(_) => {
                            format!("{profile_id} does not support {task}")
                        }
                        ErrorKind::AssignmentFailed(Some(args)) => {
                            format!("Cannot assign {task}: {}", args.reason)
                        }
                        _ => format!("Cannot assign {task}: {error}"),
                    })?;
                println!("{task}: {profile_id}");
            }
            Self::Show { task } => {
                let mut profiles = client
                    .list()
                    .call()
                    .map_err(|error| format!("Cannot list installed profiles: {error}"))?
                    .profiles;
                let active = profiles
                    .iter()
                    .find(|p| p.assigned_use_cases.contains(&task))
                    .map_or("unassigned", |p| p.profile_id.as_str());
                println!("{task}: {active}");
                profiles.retain(|p| p.use_cases.contains(&task));
                profiles.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
                if profiles.is_empty() {
                    println!("No compatible profiles installed.");
                } else {
                    println!("Compatible installed profiles:");
                    for profile in profiles {
                        println!("  {} ({})", profile.profile_id, profile.source);
                    }
                }
            }
        }
        Ok(())
    }
}
