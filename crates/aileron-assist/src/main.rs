mod command;
mod report;
mod services;

use aileron_portal_client::{Client, ModelPortal};
use std::{env, io, process::ExitCode, time::Duration};

fn ai_availability() -> &'static str {
    if env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() && env::var_os("XDG_RUNTIME_DIR").is_none()
    {
        return "unavailable";
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return "unknown";
    };
    runtime.block_on(async {
        let query = async {
            let client = Client::connect().await?;
            client
                .register_host_app("io.github.razzeee.aileron.Assist")
                .await?;
            client
                .get_use_case_availability(ModelPortal::Language, "language.analyze")
                .await
        };
        match tokio::time::timeout(Duration::from_secs(2), query).await {
            Ok(Ok(reply)) if reply.is_available => "available",
            Ok(Ok(_)) => "unavailable",
            _ => "unknown",
        }
    })
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mut json = false;
    let mut full = false;
    let mut no_ai = false;
    let mut command = Vec::new();
    for arg in &args {
        match arg.to_str() {
            Some("--json") => json = true,
            Some("--full") => full = true,
            Some("--no-ai") => no_ai = true,
            Some(word) => command.push(word),
            None => return report::usage(),
        }
    }
    match command.as_slice() {
        [] | ["check", "services" | "all"] => {
            let services = report::services(services::check());
            let failed = services.outcome == report::Outcome::Failure;
            let mut checks = vec![services];
            if full {
                checks.push(report::manager(services::manager_state()));
                if failed {
                    checks.push(report::Check::skipped(
                        "service-journal",
                        "Reading failed units' journal entries requires authorization.",
                    ));
                }
            }
            let ai = if no_ai {
                "disabled"
            } else if json {
                ai_availability()
            } else {
                "unknown"
            };
            report::write(io::stdout().lock(), checks, json, ai)
        }
        _ => report::usage(),
    }
}
