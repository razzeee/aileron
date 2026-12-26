use crate::portal::{APP_ID, TASK};
use crate::{
    command,
    report::{self, Check, Outcome},
    services, storage,
};
use aileron_varlink::{models, permissions};
use models::VarlinkClientInterface as _;
use permissions::VarlinkClientInterface as _;
use std::{
    io,
    process::{Command, ExitCode},
    time::{Duration, Instant},
};

fn probe(tool: &str, args: &[&str]) -> Result<String, String> {
    let result = command::run(
        Command::new(tool).args(args).env("LC_ALL", "C"),
        Instant::now() + Duration::from_secs(3),
    )
    .map_err(|error| format!("{tool}: {error}"))?;
    if !result.status.success() && !(tool == "aileronctl" && result.status.code() == Some(1)) {
        return Err(format!("{tool}: {}", result.status));
    }
    String::from_utf8(result.stdout).map_err(|_| format!("{tool}: invalid output"))
}

fn recovery() -> Check {
    let mut check = Check {
        name: "recovery",
        outcome: Outcome::Success,
        evidence: vec![
            "journalctl --list-boots",
            "systemctl --version",
            "rpm-ostree status --json",
            "rpm -q kernel-core",
        ],
        findings: vec![],
        gaps: vec![],
    };
    match crate::boot::records(&mut crate::terminal::Console::plain()) {
        Ok(list) if list.iter().any(|boot| boot.offset < 0) =>
            check.findings.push("Journal retains entries from an earlier boot.".into()),
        _ => check.gaps.push("Earlier journal entries unverified. Check journalctl --list-boots, access and persistent journal storage.".into()),
    }
    match probe("systemctl", &["--version"]) {
        Ok(version) if version.starts_with("systemd ") => {
            check.findings.push("systemctl available.".into())
        }
        _ => check
            .gaps
            .push("Check that systemctl is installed and on PATH.".into()),
    }
    if let Some(entry) = fallback() {
        check.findings.push(format!(
            "{entry}. Verify it in the boot menu before relying on it."
        ));
    } else {
        check.gaps.push("Earlier kernel or deployment unverified. Check rpm-ostree status or rpm -q kernel-core and retain a previous boot entry.".into());
    }
    if !check.gaps.is_empty() {
        check.outcome = Outcome::Unavailable;
    }
    check
}

fn fallback() -> Option<String> {
    if let Ok(status) = probe("rpm-ostree", &["status", "--json"]) {
        let value: serde_json::Value = serde_json::from_str(&status).ok()?;
        let deployments = value["deployments"].as_array()?;
        let current = deployments.iter().position(|d| d["booted"] == true)?;
        let previous = deployments.get(current + 1)?;
        let id = previous["version"]
            .as_str()
            .or_else(|| previous["checksum"].as_str())?;
        return Some(format!("Rollback deployment: {id}"));
    }
    let running = probe("uname", &["-r"]).ok()?;
    let list = probe(
        "rpm",
        &[
            "-q",
            "kernel-core",
            "--qf",
            "%{VERSION}-%{RELEASE}.%{ARCH} %{BUILDTIME}\\n",
        ],
    )
    .ok()?;
    let builds = list.lines().filter_map(|row| {
        let (version, time) = row.split_once(' ')?;
        Some((time.parse::<u64>().ok()?, version))
    });
    let (current, _) = builds
        .clone()
        .find(|(_, version)| *version == running.trim())?;
    let (_, version) = builds.filter(|(time, _)| *time < current).max()?;
    Some(format!("Earlier kernel package: {version} (by build date)"))
}

fn resources(check: &mut Check) -> anyhow::Result<bool> {
    let conn = aileron_ipc::client::connect_with_timeout(Duration::from_secs(2))?;
    let permission = permissions::VarlinkClient::new(conn.clone())
        .get_app_permission(APP_ID.into(), "language.generate".into())
        .call()?
        .allowed;
    let allowed = permission == Some(true);
    if allowed {
        check
            .findings
            .push("Assist permission granted for language.generate.".into());
    } else {
        let state = if permission.is_none() {
            "unset"
        } else {
            "denied"
        };
        check.findings.push(format!("Assist permission {state}. To allow access: aileronctl permissions grant {APP_ID} language.generate"));
    }
    let mut client = models::VarlinkClient::new(conn);
    let Some(profile) = client
        .list()
        .call()?
        .profiles
        .into_iter()
        .find(|p| p.assigned_use_cases.iter().any(|t| t == TASK))
    else {
        check.findings.push(format!("{TASK}: unassigned. Run aileronctl tasks show {TASK}, then aileronctl tasks assign {TASK} PROFILE_ID."));
        return Ok(false);
    };
    let source = if profile.source == "system" {
        "distribution"
    } else {
        &profile.source
    };
    check
        .findings
        .push(format!("{TASK}: {} ({source})", profile.profile_id));
    let cpu = profile.runtime_images.iter().find(|i| i.variant == "cpu");
    let gpu = profile.runtime_images.iter().any(|i| i.variant != "cpu");
    let Some(cpu) = cpu else {
        let state = if gpu {
            "GPU-only profile"
        } else {
            "No runtime information"
        };
        check.findings.push(format!("{state}. Assign a CPU-compatible profile with aileronctl tasks assign {TASK} PROFILE_ID."));
        return Ok(false);
    };
    if gpu {
        check.evidence.push("aileron.Models.ListLocalRuntimeImages");
        match client.list_local_runtime_images().call() {
            Ok(local) if local.images.iter().any(|i| i.image_ref == cpu.image_ref) =>
                check.findings.push("A matching CPU image is installed.".into()),
            Ok(local) if local.images.iter().any(|i| profile.runtime_images.iter().any(|p| p.variant != "cpu" && p.image_ref == i.image_ref)) =>
                check.findings.push("Only GPU images matched this profile. Check aileronctl runtimes and install the matching CPU package.".into()),
            _ => check.gaps.push("No matching CPU image verified. Check aileronctl runtimes.".into()),
        }
        check.findings.push(
            "The portal may use a GPU. Assign a CPU-only profile to test CPU inference.".into(),
        );
        return Ok(false);
    }
    if profile.runtime_missing != Some(false) {
        check.findings.push("CPU runtime unavailable. Check aileronctl runtimes and install the matching CPU package.".into());
        return Ok(false);
    }
    check
        .findings
        .push("The daemon reports a local runtime for this CPU-only profile.".into());
    Ok(allowed)
}

#[tokio::main(flavor = "current_thread")]
async fn cpu_request() -> anyhow::Result<()> {
    use tokio::time::timeout;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let session = tokio::select! {
        _ = &mut interrupt => anyhow::bail!("Cancelled"),
        result = timeout(Duration::from_secs(15), crate::portal::open("Answer briefly.")) =>
            result.map_err(|_| anyhow::anyhow!("Portal timed out. Check aileronctl permissions show {APP_ID} language.generate"))??,
    };
    let result = tokio::select! {
        _ = interrupt => Err(anyhow::anyhow!("Cancelled")),
        result = timeout(Duration::from_secs(90), crate::portal::answer(&session, "Reply with OK.", io::sink(), None)) =>
            result.unwrap_or_else(|_| Err(anyhow::anyhow!("Inference timed out"))),
    };
    let _ = timeout(Duration::from_secs(2), session.close()).await;
    result
}

fn diagnostics(test_cpu: bool) -> Check {
    let mut check = Check {
        name: "aileron",
        outcome: Outcome::Success,
        evidence: vec![
            "aileronctl doctor",
            "aileron.Permissions.GetAppPermission",
            "aileron.Models.List",
        ],
        findings: vec![],
        gaps: vec![],
    };
    match probe("aileronctl", &["doctor"]) {
        Ok(report) if !report.trim().is_empty() => {
            check
                .findings
                .push("aileronctl doctor (manager access):".into());
            check.findings.extend(report.lines().map(String::from));
        }
        _ => check
            .gaps
            .push("Cannot run aileronctl doctor. Check the installation and user session.".into()),
    }
    let ready = resources(&mut check);
    if test_cpu && matches!(ready, Ok(true)) {
        check.evidence.push("language.analyze");
        match cpu_request() {
            Ok(()) => check
                .findings
                .push("CPU inference succeeded through language.analyze.".into()),
            Err(error) => check.gaps.push(format!("CPU inference failed: {error:#}")),
        }
    } else {
        if ready.is_err() {
            check.gaps.push("Assignment or Assist permission unknown. Check systemctl --user status aileron-daemon.".into());
        } else if matches!(ready, Ok(false)) {
            check.outcome = Outcome::Warning;
        }
        if test_cpu {
            check
                .gaps
                .push("CPU inference not tested. Resolve the prerequisites above first.".into());
        } else {
            check.findings.push("CPU inference not tested. With a CPU-only profile, run aileron-assist prepare --test-cpu.".into());
        }
    }
    if !check.gaps.is_empty() {
        check.outcome = Outcome::Unavailable;
    }
    check
}

pub fn run(options: crate::Options, test_cpu: bool) -> io::Result<ExitCode> {
    let checks = vec![
        recovery(),
        storage::check(&services::check()),
        diagnostics(test_cpu),
    ];
    Ok(report::write(io::stdout().lock(), checks, options.json, options.ai())?.status())
}
