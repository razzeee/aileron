mod analyze;
mod baseline;
mod command;
mod export;
mod investigation;
mod portal;
mod services;
mod storage;

use std::{
    env, fs,
    io::{self, Write},
    process::ExitCode,
};

fn text(value: &str) -> String {
    let mut safe = String::new();
    for ch in value.chars() {
        if ch.is_control() {
            safe.extend(ch.escape_default());
        } else {
            safe.push(ch);
        }
    }
    safe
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
    let question = investigation::question(&args);
    let storage_only = args == ["check", "storage"];
    if !args.is_empty() && args != ["check", "services"] && !storage_only && question.is_none() {
        eprintln!(
            "Usage: aileron-assist [check services | check storage | analyze [QUESTION] | baseline save|compare|remove | export | [--] QUESTION]"
        );
        return ExitCode::from(2);
    }

    assess(io::stdout().lock(), question, args.is_empty(), storage_only).unwrap_or_else(|error| {
        if error.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("Cannot write assessment: {error}");
        }
        ExitCode::from(3)
    })
}

fn assess(
    mut out: impl Write,
    question: Option<&str>,
    default: bool,
    storage_only: bool,
) -> io::Result<ExitCode> {
    let boot =
        fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_else(|_| "unknown".into());
    writeln!(out, "Target: local system\nBoot: {}", text(boot.trim()))?;
    let result = services::check();
    if storage_only {
        return storage::check(out, &result);
    }
    let mut status = match &result {
        Ok(report) if report.failed.is_empty() && report.gaps.is_empty() => {
            writeln!(out, "No failed system units.")?;
            ExitCode::SUCCESS
        }
        Ok(report) => {
            for unit in &report.failed {
                writeln!(out, "Failed: {}", text(&unit.name))?;
                if let Some(names) = &unit.requires {
                    if names.is_empty() {
                        writeln!(out, "  Requires: none")?;
                        continue;
                    }
                    writeln!(out, "  Requires: {}", text(names))?;
                    if let Some(name) = report.failed_requirement(names) {
                        writeln!(
                            out,
                            "  Possible cause for {}: {} also failed.",
                            text(&unit.name),
                            text(name)
                        )?;
                    }
                }
            }
            for reason in &report.gaps {
                writeln!(out, "Incomplete: {}", text(reason))?;
            }
            if report.failed.is_empty() {
                ExitCode::from(3)
            } else {
                ExitCode::FAILURE
            }
        }
        Err(reason) => {
            writeln!(out, "System services unavailable: {}", text(reason))?;
            ExitCode::from(3)
        }
    };
    if default {
        let storage = storage::check(&mut out, &result)?;
        if status == ExitCode::SUCCESS || storage == ExitCode::FAILURE {
            status = storage;
        }
    }
    if default || question.is_some() {
        investigation::run(&mut out, question, result.as_ref().ok())?;
    }
    Ok(status)
}
