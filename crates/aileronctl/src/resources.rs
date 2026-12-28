use aileron_varlink::models::{
    Error, ErrorKind, ProfileInfo, VarlinkClient, VarlinkClientInterface,
};
use clap::Subcommand;
use std::process::ExitCode;
use std::time::Duration;

#[derive(Subcommand)]
pub enum Command {
    #[command(about = "List installed profiles and their runtime requirements")]
    Profiles {
        #[command(subcommand)]
        action: Option<ProfileAction>,
    },
    #[command(about = "List local runtime images and missing hardware variants")]
    Runtimes {
        #[command(subcommand)]
        action: Option<RuntimeAction>,
    },
}

#[derive(Subcommand)]
pub enum ProfileAction {
    #[command(about = "Show profiles in the local catalog and their memory requirements")]
    Catalog,
    #[command(about = "Install a profile and runtime. New profiles may take unassigned tasks")]
    Install(Install),
}

#[derive(Subcommand)]
pub enum RuntimeAction {
    #[command(about = "Install a compatible runtime for an installed profile")]
    Install(Install),
}

#[derive(clap::Args)]
pub struct Install {
    profile_id: String,
    #[arg(long, required = true, help = "Allow downloads for this installation")]
    online: bool,
}

fn source(value: &str) -> &str {
    match value {
        "system" => "distribution",
        other => other,
    }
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
            Self::Runtimes { action: None } => {
                let images = client
                    .list_local_runtime_images()
                    .call()
                    .map_err(reason)?
                    .images;
                let manifests = client
                    .list_runtime_manifests()
                    .call()
                    .map_err(reason)?
                    .runtimes;
                if images.is_empty() {
                    println!("No installed runtimes.");
                }
                for image in &images {
                    println!(
                        "{} {} ({})  {}",
                        image.runtime_id,
                        image.variant,
                        source(&image.source),
                        image.image_ref
                    );
                }
                for runtime in manifests {
                    for variant in runtime.variants {
                        if !images.iter().any(|image| {
                            image.runtime_id == runtime.runtime_id && image.variant == variant
                        }) {
                            println!("{} {variant} (missing)", runtime.runtime_id);
                        }
                    }
                }
            }
            Self::Profiles {
                action: Some(ProfileAction::Catalog),
            } => {
                for p in client.list_catalog().call().map_err(reason)?.profiles {
                    println!(
                        "{}  {}  {} GB RAM, {} GB VRAM  tasks: {}{}",
                        p.profile_id,
                        p.runtime_id,
                        p.min_ram_gb,
                        p.min_vram_gb,
                        p.use_cases.join(", "),
                        if p.installing { " (installing)" } else { "" }
                    );
                }
            }
            Self::Profiles {
                action: Some(ProfileAction::Install(ref args)),
            }
            | Self::Runtimes {
                action: Some(RuntimeAction::Install(ref args)),
            } => {
                let profile_id = &args.profile_id;
                let runtime_only = matches!(self, Self::Runtimes { .. });
                let command = if runtime_only { "runtimes" } else { "profiles" };
                let existing = profile(&mut client, profile_id)?;
                if runtime_only && existing.is_none() {
                    return Err(format!(
                        "Profile {profile_id} is missing. Install it first with aileronctl profiles install <PROFILE_ID> --online."
                    ));
                }
                install(&mut client, profile_id, existing).map_err(|error| format!(
                    "Cannot install {profile_id}: {error}\nRetry the same aileronctl {command} install command with --online."
                ))?;
            }
            Self::Profiles { action: None } => {
                let profiles = client.list().call().map_err(reason)?.profiles;
                if profiles.is_empty() {
                    println!("No installed profiles.");
                }
                for profile in profiles {
                    let variants = profile
                        .runtime_images
                        .iter()
                        .map(|image| image.variant.as_str())
                        .collect::<Vec<_>>();
                    let status = match profile.runtime_missing {
                        Some(true) => "missing",
                        Some(false) if !variants.is_empty() => "installed",
                        _ => "unknown",
                    };
                    println!(
                        "{} ({})  tasks: {}  runtime: {} ({}) {status}",
                        profile.profile_id,
                        source(&profile.source),
                        profile.use_cases.join(", "),
                        profile.runtime_id,
                        variants.join(", ")
                    );
                }
            }
        }
        Ok(())
    }
}

fn profile(client: &mut VarlinkClient, id: &str) -> Result<Option<ProfileInfo>, String> {
    Ok(client
        .list()
        .call()
        .map_err(reason)?
        .profiles
        .into_iter()
        .find(|p| p.profile_id == id))
}

fn install(
    client: &mut VarlinkClient,
    id: &str,
    existing: Option<ProfileInfo>,
) -> Result<(), String> {
    if existing
        .as_ref()
        .is_some_and(|p| p.runtime_missing == Some(false) && !p.runtime_images.is_empty())
    {
        println!("{id} is already installed.");
        return Ok(());
    }
    eprintln!("Installing {id}...");
    let (stop, done) = std::sync::mpsc::channel::<()>();
    let name = id.to_owned();
    let runtime_keys = existing
        .iter()
        .flat_map(|p| &p.runtime_images)
        .map(|image| format!("runtime:{}", image.image_ref))
        .collect::<Vec<_>>();
    std::thread::spawn(move || {
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            done.recv_timeout(Duration::from_secs(1))
        {
            let Ok(conn) = aileron_ipc::client::connect_with_timeout(Duration::from_secs(1)) else {
                continue;
            };
            if let Ok(reply) = VarlinkClient::new(conn).list_installs().call() {
                for item in reply.installs {
                    if item.profile_id == name || runtime_keys.contains(&item.profile_id) {
                        eprintln!(
                            "{}: {} / {} bytes",
                            item.status, item.bytes_pulled, item.total_bytes
                        );
                    }
                }
            }
        }
    });
    if existing.is_some() {
        client
            .reinstall_runtime(id.to_owned())
            .call()
            .map_err(reason)?;
    } else {
        let reply = client
            .install_manifest(id.to_owned())
            .call()
            .map_err(reason)?;
        if !reply.progress.done || reply.progress.profile_id != id {
            return Err("Installation interrupted".into());
        }
        for task in reply.auto_assigned {
            eprintln!("Assigned {task} to {id}.");
        }
    }
    drop(stop);
    let installed = profile(client, id)?.ok_or("Profile is missing after installation")?;
    if installed.runtime_missing != Some(false) || installed.runtime_images.is_empty() {
        return Err("No installed runtime confirmed".into());
    }
    println!("Installed {id} with {}.", installed.runtime_id);
    Ok(())
}

fn reason(error: Error) -> String {
    match error.kind() {
        ErrorKind::InstallFailed(Some(args)) => args.reason.clone(),
        _ => error.to_string(),
    }
}
