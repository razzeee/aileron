use std::process::ExitCode;
use std::time::Duration;

use aileron_varlink::permissions::{Error, ErrorKind, VarlinkClient, VarlinkClientInterface};
use clap::{Args, Subcommand};

#[derive(Subcommand)]
pub enum Action {
    /// List saved decisions by application and capability.
    List,
    /// Check access before requesting a model, including without a graphical login.
    Show(Target),
    /// Allow this capability until revoked. Sandbox entitlements still apply.
    Grant(Target),
    /// Deny this capability and stop affected sessions.
    Revoke(Target),
}

#[derive(Args)]
pub struct Target {
    #[arg(value_parser = app_id)]
    app_id: String,
    /// Use language.generate for language.analyze and other text generation tasks.
    #[arg(value_parser = ["language.generate", "language.embed", "language.audio_input",
        "speech.transcribe", "speech.translate", "vision.image_to_text", "vision.detect",
        "vision.segment", "vision.depth"])]
    capability: String,
}

fn app_id(value: &str) -> Result<String, String> {
    if gio::Application::id_is_valid(value) {
        Ok(value.to_owned())
    } else {
        Err("expected an application ID such as org.example.App".into())
    }
}

impl Action {
    pub fn run(self) -> ExitCode {
        let connection = match aileron_ipc::client::connect_with_timeout(Duration::from_secs(5)) {
            Ok(connection) => connection,
            Err(error) => {
                eprintln!("Cannot connect to aileron-daemon: {error}");
                return ExitCode::FAILURE;
            }
        };
        match self.execute(VarlinkClient::new(connection)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                match error.kind() {
                    ErrorKind::UpdateFailed(Some(args)) if args.applied => eprintln!(
                        "Permission changed but may not survive a restart: {}",
                        args.reason.escape_debug()
                    ),
                    ErrorKind::UpdateFailed(Some(args)) => {
                        eprintln!("Cannot change permission: {}", args.reason.escape_debug())
                    }
                    _ => eprintln!("Cannot manage model permissions: {error}"),
                }
                ExitCode::FAILURE
            }
        }
    }

    fn execute(self, mut client: VarlinkClient) -> Result<(), Error> {
        let (Target { app_id, capability }, decision) = match self {
            Self::List => {
                let mut entries = client.list_app_permissions().call()?.permissions;
                entries.sort_by(|a, b| (&a.app_id, &a.capability).cmp(&(&b.app_id, &b.capability)));
                if entries.is_empty() {
                    println!("No saved model permissions.");
                }
                for entry in entries {
                    print_decision(&entry.app_id, &entry.capability, entry.allowed);
                }
                return Ok(());
            }
            Self::Show(target) => (target, None),
            Self::Grant(target) => (target, Some(true)),
            Self::Revoke(target) => (target, Some(false)),
        };
        let allowed = if let Some(allowed) = decision {
            client
                .set_app_permission(app_id.clone(), capability.clone(), allowed, Some(false))
                .call()?;
            Some(allowed)
        } else {
            client
                .get_app_permission(app_id.clone(), capability.clone())
                .call()?
                .allowed
        };
        match allowed {
            Some(allowed) => print_decision(&app_id, &capability, allowed),
            None => {
                println!("{app_id} {capability} unset");
                println!("To allow access without a graphical prompt, run:");
                println!("aileronctl permissions grant {app_id} {capability}");
            }
        }
        Ok(())
    }
}

fn print_decision(app_id: &str, capability: &str, allowed: bool) {
    let state = if allowed { "allowed" } else { "denied" };
    println!(
        "{} {} {state}",
        app_id.escape_debug(),
        capability.escape_debug()
    );
}
