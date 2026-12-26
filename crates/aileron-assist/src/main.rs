mod analyze;
mod baseline;
mod boot;
mod command;
mod deployments;
mod export;
mod followup;
mod graphics;
mod history;
mod investigation;
mod packages;
mod portal;
mod prepare;
mod report;
mod scope;
mod services;
mod storage;
mod terminal;
mod verification;

use aileron_portal_client::ModelPortal;
use report::text;
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

fn state_directory() -> io::Result<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".local/state"))
        })
        .map(|path| path.join("aileron-assist"))
        .ok_or_else(|| io::Error::other("Set XDG_STATE_HOME or HOME to an absolute path."))
}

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
            let client = portal::registered().await?;
            client
                .get_use_case_availability(ModelPortal::Language, portal::TASK)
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
    full_screen: bool,
}

impl Options {
    fn ai(&self) -> &'static str {
        if self.no_ai {
            "disabled"
        } else if self.json {
            ai_availability()
        } else {
            "unknown"
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args == ["history"] || args == ["resume"] {
        return history::run(args == ["resume"]).unwrap_or_else(|error| {
            eprintln!("Cannot open history: {}", text(&error.to_string()));
            ExitCode::from(3)
        });
    }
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
    let mut args = args.as_slice();
    while let Some((flag, rest)) = args.split_first() {
        match flag.to_str() {
            Some("--full-screen") => options.full_screen = true,
            Some("--no-ai") => options.no_ai = true,
            _ => break,
        }
        args = rest;
    }
    if let Some(question) = investigation::question(args) {
        return assess(options, "services", Some(question), &[])
            .unwrap_or_else(report::write_error);
    }
    let mut command = Vec::new();
    for arg in args {
        match arg.to_str() {
            Some("--json") => options.json = true,
            Some("--full") => options.full = true,
            Some("--no-ai") => options.no_ai = true,
            Some("--full-screen") => options.full_screen = true,
            Some(word) => command.push(word),
            None => return report::usage(),
        }
    }
    match command.as_slice() {
        [] => assess(options, "default", None, &[]),
        ["check", name @ ("services" | "storage" | "all")] => assess(options, name, None, &[]),
        ["check", "boot", rest @ ..] => boot::run(rest, options),
        ["check", "graphics"] => graphics::run(options),
        ["prepare"] => prepare::run(options, false),
        ["prepare", "--test-cpu"] if !options.no_ai => prepare::run(options, true),
        _ => return report::usage(),
    }
    .unwrap_or_else(report::write_error)
}

fn assess(
    options: Options,
    name: &str,
    question: Option<&str>,
    earlier: &[history::Snapshot],
) -> io::Result<ExitCode> {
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
    let interactive_all =
        name == "all" && !options.json && io::stdin().is_terminal() && io::stdout().is_terminal();
    if name == "all" && !interactive_all {
        for check in ["boot", "graphics"] {
            checks.push(report::Check::skipped(
                check,
                &format!(
                    "Journal approval required. Run aileron-assist check {check} interactively."
                ),
            ));
        }
        if options.full {
            checks.push(report::Check::skipped("packages", "DNF history requires approval. Run aileron-assist check boot --full interactively."));
        }
    }
    let ai = options.ai();
    let interactive = (name == "default" || question.is_some()) && !options.json;
    let mut out = terminal::Console::new(interactive && options.full_screen)?;
    let assessment = report::write(&mut out, checks, options.json, ai)?;
    if interactive_all {
        writeln!(out, "Boot check")?;
        let boot = boot::compare(
            None,
            options.full,
            &mut io::stdin().lock(),
            &mut out,
            &mut None,
        )?;
        writeln!(out, "Graphics check")?;
        let graphics = graphics::interactive(&mut out)?;
        let results = [assessment.status(), boot, graphics];
        return Ok(if results.contains(&ExitCode::FAILURE) {
            ExitCode::FAILURE
        } else if results.contains(&ExitCode::from(3)) {
            ExitCode::from(3)
        } else {
            ExitCode::SUCCESS
        });
    }
    if interactive {
        investigation::run(
            &mut out,
            question,
            result.as_ref().ok(),
            &assessment,
            earlier,
            options.no_ai,
        )?;
    }
    Ok(assessment.status())
}
