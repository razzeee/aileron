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
    rows: Vec<(String, i128)>,
    gaps: Vec<String>,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    mounts: Vec<Mount>,
    incomplete: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Mount {
    path: Option<String>,
    available: Option<i128>,
    failed: bool,
}

fn public_mount(path: &str) -> bool {
    matches!(
        path,
        "/" | "/boot"
            | "/boot/efi"
            | "/home"
            | "/root"
            | "/tmp"
            | "/usr"
            | "/usr/local"
            | "/var"
            | "/var/log"
            | "/var/tmp"
            | "/var/lib"
            | "/srv"
            | "/srv/data"
            | "/opt"
            | "/data"
            | "/run"
    )
}

impl Mount {
    fn affected(&self) -> bool {
        self.failed || self.available.is_some_and(|bytes| bytes <= 0)
    }

    fn describe(&self) -> String {
        let path = self.path.as_deref().unwrap_or("[private mount]");
        let space = self.available.map_or_else(
            || "space unknown".into(),
            |n| format!("{n} bytes available"),
        );
        let status = if self.failed { "mount failed, " } else { "" };
        format!("{path}: {status}{space}")
    }
}

impl Evidence {
    pub fn valid(&self) -> bool {
        self.mounts.len() <= 64
            && self
                .mounts
                .iter()
                .all(|m| m.affected() && m.path.as_deref().is_none_or(public_mount))
    }

    pub fn affected(&self) -> Self {
        Self {
            mounts: self
                .mounts
                .iter()
                .filter(|m| m.affected())
                .take(64)
                .cloned()
                .collect(),
            incomplete: self.incomplete || self.mounts.iter().filter(|m| m.affected()).count() > 64,
        }
    }

    pub fn findings(&self) -> Vec<String> {
        let mut lines: Vec<_> = self
            .mounts
            .iter()
            .filter(|m| m.affected())
            .map(|m| format!("Live storage: {}.", m.describe()))
            .collect();
        if self.incomplete {
            lines.push("Storage coverage incomplete.".into());
        }
        lines
    }

    pub fn compare(&self, current: Option<&Self>) -> Vec<String> {
        let mut lines = Vec::new();
        if self.incomplete {
            lines.push("Earlier storage coverage incomplete.".into());
        }
        for before in &self.mounts {
            let earlier = before.describe();
            let mut matching = current
                .into_iter()
                .flat_map(|e| &e.mounts)
                .filter(|m| before.path.is_some() && m.path == before.path);
            let Some(now) = matching.next().filter(|_| matching.next().is_none()) else {
                lines.push(format!(
                    "Earlier {earlier}. Current mount and space unknown."
                ));
                continue;
            };
            let outcome = if now.failed {
                "mount failed"
            } else if now.available.is_some_and(|bytes| bytes <= 0) {
                "still full or out of space"
            } else if now.available.is_none() || current.is_none_or(|e| e.incomplete) {
                "recovery unknown because coverage is incomplete"
            } else {
                "storage improved"
            };
            lines.push(format!(
                "Earlier {earlier}. Current {}. Result: {outcome}.",
                now.describe()
            ));
        }
        lines
    }
}

pub fn check(units: &Result<services::Report, String>) -> Check {
    let space = space();
    let mut storage = Evidence::default();
    let mut findings = Vec::new();
    let mut evidence = vec!["df -l -B1 --output=avail,target -x squashfs -x iso9660"];
    let mut gaps: Vec<_> = space
        .gaps
        .into_iter()
        .map(|reason| format!("df: {reason}"))
        .collect();
    for (mount, available) in space.rows {
        if public_mount(&mount) || available <= 0 {
            storage.mounts.push(Mount {
                path: public_mount(&mount).then(|| mount.clone()),
                available: Some(available),
                failed: false,
            });
        }
        if available > 0 {
            continue;
        }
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
            if let Some(mount) = storage
                .mounts
                .iter_mut()
                .find(|m| m.path.as_deref() == Some(path))
            {
                mount.failed = true;
            } else {
                storage.mounts.push(Mount {
                    path: public_mount(path).then(|| path.to_owned()),
                    available: None,
                    failed: true,
                });
            }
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
    storage.incomplete = !gaps.is_empty();
    Check {
        name: "storage",
        storage: Some(storage),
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
            space.rows.push((mount.into(), available));
        } else {
            malformed = true;
        }
    }
    if malformed {
        space.gaps.push("Unexpected filesystem data.".into());
    }
    space
}
