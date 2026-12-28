use crate::{boot::Boot, command, terminal::Console, text};
use serde::Deserialize;
use std::{
    io::{self, Write},
    process::Command,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
struct Status {
    deployments: Vec<Deployment>,
}

#[derive(Deserialize)]
struct Deployment {
    osname: String,
    version: Option<String>,
    checksum: String,
    serial: u32,
    #[serde(default)]
    booted: bool,
    #[serde(default)]
    staged: bool,
}

impl Deployment {
    fn label(&self) -> String {
        format!(
            "{} {}.{}",
            text(self.version.as_deref().unwrap_or("unknown version")),
            self.checksum,
            self.serial
        )
    }
}

fn installed() -> Option<Status> {
    let output = command::run(
        Command::new("rpm-ostree").args(["status", "--json"]),
        Instant::now() + Duration::from_secs(2),
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse(&output.stdout)
}

fn parse(data: &[u8]) -> Option<Status> {
    let Status { mut deployments } = serde_json::from_slice(data).ok()?;
    let mut active = deployments.iter().filter(|d| d.booted);
    let booted = active.next()?;
    if active.next().is_some() || booted.staged || booted.osname.is_empty() {
        return None;
    }
    let os = booted.osname.clone();
    deployments.retain(|d| d.osname == os);
    deployments
        .iter()
        .all(|d| d.checksum.len() == 64 && d.checksum.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(Status { deployments })
}

pub fn rollback(data: &str) -> Option<String> {
    let status = parse(data.as_bytes())?;
    let mut deployments = status.deployments.iter();
    deployments.find(|d| d.booted)?;
    deployments.find(|d| !d.staged).map(Deployment::label)
}

pub fn compare(
    out: &mut Console,
    affected: &Boot,
    working: Option<&Boot>,
    recorded: &mut Vec<(String, String)>,
) -> io::Result<bool> {
    let Some(status) = installed() else {
        writeln!(out, "Local rpm-ostree deployment metadata unavailable.")?;
        return Ok(false);
    };
    writeln!(out, "Local rpm-ostree status in boot order:")?;
    let mut seen_booted = false;
    let mut previous = false;
    for d in &status.deployments {
        let role = if d.booted {
            seen_booted = true;
            "Booted"
        } else if d.staged || !seen_booted {
            "Pending"
        } else {
            previous = true;
            "Previous"
        };
        writeln!(out, "{role}: {}", d.label())?;
    }
    let mut missing = false;
    for (role, boot) in [("Affected", Some(affected)), ("Working", working)] {
        let Some(boot) = boot else { continue };
        if let Some(deployment) = status.recorded(boot, out) {
            recorded.push((
                boot.id.clone(),
                format!("{}.{}", deployment.checksum, deployment.serial),
            ));
            writeln!(
                out,
                "{role} deployment: {} (OSTree root for {})",
                deployment.label(),
                boot.id
            )?;
        } else if out.stopped() {
            return Ok(true);
        } else {
            missing = true;
            writeln!(
                out,
                "{role} deployment: unknown. The OSTree journal for {} does not identify a unique installed deployment.",
                boot.id
            )?;
        }
    }
    if previous {
        writeln!(
            out,
            "Local guide v1: Save your work. For a one-time test, manually select the previous version in the boot menu without changing the default. Skip this if you cannot identify the entry."
        )?;
        writeln!(
            out,
            "This starts the previous system image with its kernel. It may lack security fixes or fail to start. Shared /var and home data stay in place and may be incompatible."
        )?;
        writeln!(
            out,
            "After login, verify the booted checksum with rpm-ostree status and retry the failed action. Success suggests a workaround. Select the original entry on the next boot to return."
        )?;
    } else {
        writeln!(out, "No previous deployment listed for this OS.")?;
    }
    Ok(missing)
}

impl Status {
    fn recorded(&self, boot: &Boot, out: &mut Console) -> Option<&Deployment> {
        let entries = boot
            .entries(&["_SYSTEMD_UNIT=ostree-prepare-root.service"], out)
            .ok()?;
        let mut roots = entries
            .iter()
            .filter_map(|entry| entry.message.strip_prefix("Resolved OSTree target to: "));
        let root = roots.next()?;
        if entries.len() == 20 || roots.any(|other| other != root) {
            return None;
        }
        self.deployments.iter().find(|d| {
            root == format!(
                "/sysroot/ostree/deploy/{}/deploy/{}.{}",
                d.osname, d.checksum, d.serial
            )
        })
    }
}
