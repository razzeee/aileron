use std::{
    process::Command,
    time::{Duration, Instant},
};

use crate::{
    command,
    report::{Check, Outcome},
    services,
};

#[derive(Default)]
struct Space {
    full: Vec<(String, i128)>,
    gaps: Vec<String>,
}

pub fn check(units: &Result<services::Report, String>) -> Check {
    let space = space();
    let mut findings = Vec::new();
    let mut evidence = vec!["df -l -B1 --output=avail,target -x squashfs -x iso9660"];
    let mut gaps: Vec<_> = space
        .gaps
        .into_iter()
        .map(|reason| format!("df: {reason}"))
        .collect();
    for (mount, available) in space.full {
        findings.push(format!("Full filesystem at {mount}: {available} bytes available. Services writing here may fail."));
        findings.push("  Next check: df -h -l".into());
    }
    if let Ok(report) = units {
        evidence.push("systemctl --system list-units --failed");
        for reason in &report.gaps {
            gaps.push(format!("Mount information: {reason}"));
        }
        if report.failed.iter().any(|unit| unit.mount_path.is_some()) {
            evidence.push("systemctl --system show --property=Id,Requires,Where,RequiredBy");
        }
        for unit in report
            .failed
            .iter()
            .filter(|unit| unit.name.ends_with(".mount"))
        {
            let path = unit.mount_path.as_deref().unwrap_or("unknown path");
            findings.push(format!("Mount failed: {path} ({})", unit.name));
            if let Some(names) = &unit.required_by {
                for name in names
                    .split_ascii_whitespace()
                    .filter(|name| name.ends_with(".service"))
                {
                    findings.push(format!(
                        "  {name} requires this mount and may fail to start."
                    ));
                }
            }
            if unit.mount_path.is_none() || unit.required_by.is_none() {
                gaps.push(format!(
                    "systemctl omitted mount details for {}.",
                    unit.name
                ));
            }
            findings.push("  Next check: systemctl --failed --type=mount".into());
        }
    } else if let Err(reason) = units {
        gaps.push(format!("Mount failures unavailable: {reason}"));
    }
    let outcome = if !findings.is_empty() {
        Outcome::Failure
    } else if !gaps.is_empty() {
        Outcome::Unavailable
    } else {
        findings.push("No full local filesystems or failed mount units.".into());
        Outcome::Success
    };
    Check {
        name: "storage",
        needs_attention: None,
        outcome,
        evidence,
        findings,
        gaps,
    }
}

fn space() -> Space {
    let mut space = Space::default();
    let output = match command::run(
        Command::new("df")
            .args([
                "-l",
                "-B1",
                "--output=avail,target",
                "-x",
                "squashfs",
                "-x",
                "iso9660",
            ])
            .env("LC_ALL", "C"),
        Instant::now() + Duration::from_secs(2),
    ) {
        Ok(output) => output,
        Err(error) => {
            space.gaps.push(error.to_string());
            return space;
        }
    };
    if !output.status.success() || !output.stderr.is_empty() {
        space.gaps.push(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut rows = stdout.lines();
    if rows.next().map(str::trim) != Some("Avail Mounted on") || stdout.lines().nth(1).is_none() {
        space.gaps.push("Missing filesystem listing.".into());
        return space;
    }
    let mut malformed = false;
    for row in rows {
        if let Some((bytes, mount)) = row.trim_start().split_once(' ')
            && let Ok(available) = bytes.parse::<i128>()
            && mount.starts_with('/')
        {
            if available <= 0 {
                space.full.push((mount.into(), available));
            }
        } else {
            malformed = true;
        }
    }
    if malformed {
        space.gaps.push("Unexpected filesystem data.".into());
    }
    space
}
