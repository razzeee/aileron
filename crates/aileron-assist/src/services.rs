use std::time::{Duration, Instant};
use std::{collections::HashMap, process::Command};

pub struct FailedUnit {
    pub name: String,
    pub requires: Option<String>,
}

pub struct Report {
    pub failed: Vec<FailedUnit>,
    pub gaps: Vec<String>,
}

impl Report {
    pub fn failed_requirement<'a>(&self, requirements: &'a str) -> Option<&'a str> {
        requirements
            .split_ascii_whitespace()
            .find(|name| self.failed.iter().any(|unit| unit.name == *name))
    }
}

fn systemctl(deadline: Instant, args: &[&str]) -> Result<String, String> {
    let output = crate::command::run(
        Command::new("systemctl")
            .arg(args[0])
            .args(["--system", "--no-pager", "--no-ask-password"])
            .args(&args[1..])
            .env("LC_ALL", "C")
            .env("SYSTEMD_COLORS", "0"),
        deadline,
    )
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => "systemctl was not found in PATH.".into(),
        _ => format!("systemctl: {error}"),
    })?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(format!(
            "systemctl {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| "Invalid systemctl output.".into())
}

pub fn manager_state() -> Result<String, String> {
    let state = systemctl(
        Instant::now() + Duration::from_secs(2),
        &["show", "--property=SystemState", "--value"],
    )?;
    match state.trim() {
        "running" | "degraded" | "starting" | "initializing" | "maintenance" | "stopping"
        | "offline" => Ok(state.trim().into()),
        _ => Err("Unexpected systemctl manager state.".into()),
    }
}

pub fn check() -> Result<Report, String> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let listing = systemctl(
        deadline,
        &["list-units", "--failed", "--plain", "--full", "--no-legend"],
    )?;
    let mut report = Report {
        failed: Vec::new(),
        gaps: Vec::new(),
    };
    for row in listing.lines() {
        let mut fields = row.split_ascii_whitespace();
        let name = fields.next().unwrap_or_default();
        if fields.nth(1) != Some("failed") || !name.contains('.') || name.len() > 255 {
            if report.gaps.is_empty() {
                report
                    .gaps
                    .push("Unexpected systemctl unit listing.".into());
            }
            continue;
        }
        if report.failed.len() == 32 {
            report
                .gaps
                .push("Showing only the first 32 failed units.".into());
            break;
        }
        report.failed.push(FailedUnit {
            name: name.into(),
            requires: None,
        });
    }
    if !report.failed.is_empty()
        && let Err(reason) = dependencies(deadline, &mut report.failed)
    {
        report
            .gaps
            .push(format!("Dependencies unavailable: {reason}"));
    }
    Ok(report)
}

fn dependencies(deadline: Instant, units: &mut [FailedUnit]) -> Result<(), String> {
    let mut args = vec!["show", "--all", "--property=Id,Requires", "--"];
    args.extend(units.iter().map(|unit| unit.name.as_str()));
    let output = systemctl(deadline, &args)?;
    let mut requirements = HashMap::new();
    for block in output.split("\n\n") {
        let property = |key: &str| block.lines().find_map(|line| line.strip_prefix(key));
        if let (Some(id), Some(names)) = (property("Id="), property("Requires=")) {
            requirements.insert(id, names);
        }
    }
    for unit in units.iter_mut() {
        unit.requires = requirements.remove(unit.name.as_str()).map(str::to_owned);
    }
    if units.iter().any(|unit| unit.requires.is_none()) {
        return Err("systemctl omitted required unit information.".into());
    }
    Ok(())
}
