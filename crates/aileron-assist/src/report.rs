use crate::services;
use serde::Serialize;
use std::{
    fs,
    io::{self, Write},
    process::ExitCode,
};

pub fn usage() -> ExitCode {
    eprintln!(
        "Usage: aileron-assist [check services|storage|graphics|all] [--full] [--json] [--no-ai]\n       aileron-assist check boot [--previous | --boot ID|OFFSET] [--full] [--json] [--no-ai]\n       aileron-assist prepare [--test-cpu] [--json]\n       aileron-assist analyze [--preview] [--exclude LINE] [QUESTION]\n       aileron-assist baseline save|compare|remove\n       aileron-assist history|resume|export\n       aileron-assist [--full-screen] [[--] QUESTION]"
    );
    ExitCode::from(2)
}

pub fn text(value: &str) -> String {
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

#[derive(Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Success,
    Warning,
    Failure,
    Unavailable,
    Skipped,
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Success => "passed",
            Self::Warning => "warning",
            Self::Failure => "failed",
            Self::Unavailable => "unavailable",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Serialize)]
pub struct Check {
    pub name: &'static str,
    #[serde(skip)]
    pub storage: Option<crate::storage::Evidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_attention: Option<bool>,
    pub outcome: Outcome,
    pub evidence: Vec<&'static str>,
    pub findings: Vec<String>,
    pub gaps: Vec<String>,
}

impl Check {
    pub fn skipped(name: &'static str, reason: &str) -> Self {
        Self {
            outcome: Outcome::Skipped,
            ..Self::unavailable(name, reason.into())
        }
    }

    fn unavailable(name: &'static str, reason: String) -> Self {
        Self {
            name,
            needs_attention: None,
            storage: None,
            outcome: Outcome::Unavailable,
            evidence: vec![],
            findings: vec![],
            gaps: vec![reason],
        }
    }
}

pub fn manager(result: Result<String, String>) -> Check {
    let state = match result {
        Ok(state) => state,
        Err(reason) => return Check::unavailable("manager", reason),
    };
    Check {
        name: "manager",
        needs_attention: None,
        storage: None,
        outcome: match state.as_str() {
            "running" => Outcome::Success,
            "degraded" => Outcome::Failure,
            _ => Outcome::Warning,
        },
        evidence: vec!["systemctl --system show --property=SystemState"],
        findings: vec![format!("System manager state: {state}")],
        gaps: vec![],
    }
}

pub fn services(result: &Result<services::Report, String>) -> Check {
    let report = match result {
        Ok(report) => report,
        Err(reason) => {
            return Check::unavailable(
                "services",
                format!("System services unavailable: {reason}"),
            );
        }
    };
    let mut check = Check {
        name: "services",
        needs_attention: None,
        storage: None,
        outcome: Outcome::Unavailable,
        evidence: vec!["systemctl --system list-units --failed"],
        findings: vec![],
        gaps: vec![],
    };
    if report.failed.is_empty() && report.gaps.is_empty() {
        check.outcome = Outcome::Success;
        check.findings.push("No failed system units.".into());
    }
    if report.failed.iter().any(|unit| unit.requires.is_some()) {
        check
            .evidence
            .push("systemctl --system show --property=Id,Requires");
    }
    for unit in &report.failed {
        check.outcome = Outcome::Failure;
        check.findings.push(format!("Failed: {}", unit.name));
        if let Some(names) = &unit.requires {
            if names.is_empty() {
                check.findings.push("  Requires: none".into());
                continue;
            }
            check.findings.push(format!("  Requires: {names}"));
            if let Some(name) = report.failed_requirement(names) {
                check.findings.push(format!(
                    "  Possible cause for {}: {name} also failed.",
                    unit.name
                ));
            }
        }
    }
    check.gaps.clone_from(&report.gaps);
    check
}

#[derive(Serialize)]
pub struct Assessment {
    pub target: &'static str,
    pub boot_id: Option<String>,
    ai_availability: &'static str,
    pub checks: Vec<Check>,
}

impl Assessment {
    fn render(&self, mut out: impl Write, json: bool) -> io::Result<()> {
        if json {
            for check in &self.checks {
                if check.outcome == Outcome::Skipped {
                    continue;
                }
                for gap in &check.gaps {
                    eprintln!("{}: {}", check.name, text(gap));
                }
            }
            serde_json::to_writer(&mut out, self)?;
            return writeln!(out);
        }
        writeln!(
            out,
            "Target: {}\nBoot: {}",
            self.target,
            text(self.boot_id.as_deref().unwrap_or("unknown"))
        )?;
        for check in &self.checks {
            for finding in &check.findings {
                writeln!(out, "{}", text(finding))?;
            }
            for gap in &check.gaps {
                if check.outcome == Outcome::Skipped {
                    writeln!(out, "Skipped {}: {}", check.name, text(gap))?;
                } else {
                    writeln!(out, "Incomplete: {}", text(gap))?;
                }
            }
        }
        Ok(())
    }

    pub fn status(&self) -> ExitCode {
        if self.checks.iter().any(|c| c.outcome == Outcome::Failure) {
            ExitCode::FAILURE
        } else if self
            .checks
            .iter()
            .any(|c| c.outcome == Outcome::Unavailable || !c.gaps.is_empty())
        {
            ExitCode::from(3)
        } else {
            ExitCode::SUCCESS
        }
    }
}

pub fn write(
    out: impl Write,
    checks: Vec<Check>,
    json: bool,
    ai_availability: &'static str,
) -> io::Result<Assessment> {
    write_for_boot(out, checks, json, ai_availability, current_boot())
}

pub fn current_boot() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
}

pub fn write_for_boot(
    out: impl Write,
    checks: Vec<Check>,
    json: bool,
    ai_availability: &'static str,
    boot_id: Option<String>,
) -> io::Result<Assessment> {
    let assessment = Assessment {
        target: "local system",
        boot_id,
        ai_availability,
        checks,
    };
    assessment.render(out, json)?;
    Ok(assessment)
}

pub fn write_error(error: io::Error) -> ExitCode {
    if error.kind() != io::ErrorKind::BrokenPipe {
        eprintln!("Cannot write assessment: {error}");
    }
    ExitCode::from(3)
}
