use std::{
    io::{self, Write},
    process::{Command, ExitCode},
    time::{Duration, Instant},
};

use crate::{command, services, text};

#[derive(Default)]
struct Space {
    full: Vec<(String, i128)>,
    gaps: Vec<String>,
}

pub fn check(
    mut out: impl Write,
    units: &Result<services::Report, String>,
) -> io::Result<ExitCode> {
    let space = space();
    let mut failed = !space.full.is_empty();
    let mut incomplete = !space.gaps.is_empty();
    for (mount, available) in space.full {
        writeln!(
            out,
            "Full filesystem at {}: {available} bytes available. Services writing here may fail.",
            text(&mount)
        )?;
        writeln!(out, "  Next check: df -h -l")?;
    }
    for reason in space.gaps {
        writeln!(out, "Incomplete: df: {}", text(&reason))?;
    }
    if let Ok(report) = units {
        for reason in &report.gaps {
            incomplete = true;
            writeln!(out, "Incomplete mount information: {}", text(reason))?;
        }
        for unit in report
            .failed
            .iter()
            .filter(|unit| unit.name.ends_with(".mount"))
        {
            failed = true;
            let path = unit.mount_path.as_deref().unwrap_or("unknown path");
            writeln!(out, "Mount failed: {} ({})", text(path), text(&unit.name))?;
            if let Some(names) = &unit.required_by {
                for name in names
                    .split_ascii_whitespace()
                    .filter(|name| name.ends_with(".service"))
                {
                    writeln!(
                        out,
                        "  {} requires this mount and may fail to start.",
                        text(name)
                    )?;
                }
            }
            if unit.mount_path.is_none() || unit.required_by.is_none() {
                writeln!(out, "  Incomplete: systemctl omitted mount details.")?;
            }
            writeln!(out, "  Next check: systemctl --failed --type=mount")?;
        }
    } else if let Err(reason) = units {
        incomplete = true;
        writeln!(out, "Mount failures unavailable: {}", text(reason))?;
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else if incomplete {
        ExitCode::from(3)
    } else {
        writeln!(out, "No full local filesystems or failed mount units.")?;
        ExitCode::SUCCESS
    })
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
