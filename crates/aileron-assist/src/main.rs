mod analyze;
mod baseline;
mod command;
mod export;
mod investigation;
mod portal;
mod report;
mod services;
mod storage;

use aileron_portal_client::{Client, ModelPortal};
use report::text;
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

#[derive(Default)]
struct Options {
    json: bool,
    full: bool,
    no_ai: bool,
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [command, rest @ ..] = args.as_slice()
        && command == "analyze"
    {
        return analyze::run(rest);
    }
    if let [command, action] = args.as_slice()
        && command == "baseline"
        && let Some(action @ ("save" | "compare" | "remove")) = action.to_str()
    {
        return baseline::run(action);
    }
    if args == ["export"] {
        return export::run();
    }
    let mut options = Options::default();
    if let Some(question) = investigation::question(&args) {
        return assess(options, "services", Some(question)).unwrap_or_else(report::write_error);
    }
    let mut command = Vec::new();
    for arg in &args {
        match arg.to_str() {
            Some("--json") => options.json = true,
            Some("--full") => options.full = true,
            Some("--no-ai") => options.no_ai = true,
            Some(word) => command.push(word),
            None => return report::usage(),
        }
    }
    match command.as_slice() {
        [] => assess(options, "default", None),
        ["check", name @ ("services" | "storage" | "all")] => assess(options, name, None),
        _ => return report::usage(),
    }
    .unwrap_or_else(report::write_error)
}

fn assess(options: Options, name: &str, question: Option<&str>) -> io::Result<ExitCode> {
    let result = services::check();
    let mut checks = Vec::new();
    if name != "storage" {
        checks.push(report::services(&result));
    }
    if options.full {
        checks.push(report::manager(services::manager_state()));
        if name != "storage" && result.as_ref().is_ok_and(|r| !r.failed.is_empty()) {
            checks.push(report::Check::skipped(
                "service-journal",
                "Reading failed units' journal entries requires authorization.",
            ));
        }
    }
    if name != "services" {
        checks.push(storage::check(&result));
    }
    let ai = if options.no_ai {
        "disabled"
    } else if options.json {
        ai_availability()
    } else {
        "unknown"
    };
    let mut out = io::stdout().lock();
    let status = report::write(&mut out, checks, options.json, ai)?;
    if (name == "default" || question.is_some()) && !options.json {
        investigation::run(&mut out, question, result.as_ref().ok())?;
    }
    Ok(status)
}
