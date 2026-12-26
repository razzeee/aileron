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
    io::{self, IsTerminal},
    process::{Command, ExitCode},
    time::{Duration, Instant},
};

fn probe(tool: &str, args: &[&str]) -> Result<String, String> {
    let result = command::run(
        Command::new(tool).args(args).env("LC_ALL", "C"),
        Instant::now() + Duration::from_secs(3),
    )
    .map_err(|error| format!("{tool}: {error}"))?;
    if !result.status.success() {
        return Err(format!("{tool}: {}", result.status));
    }
    String::from_utf8(result.stdout).map_err(|_| format!("{tool}: invalid output"))
}

fn recovery() -> Check {
    let mut check = Check {
        name: "recovery",
        storage: None,
        needs_attention: None,
        outcome: Outcome::Success,
        evidence: vec![
            "systemctl --version",
            "rpm-ostree status --json",
            "rpm -q kernel-core",
        ],
        findings: vec![],
        gaps: vec![],
    };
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
        let id = crate::deployments::rollback(&status)?;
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
    let installed = profile.installed_candidate_variants.as_deref();
    let cpu = profile.runtime_images.iter().any(|i| i.variant == "cpu");
    let gpu = profile.runtime_images.iter().any(|i| i.variant != "cpu");
    if !cpu && !installed.is_some_and(|variants| variants.iter().any(|v| v == "cpu")) {
        let state = if gpu {
            "GPU-only profile"
        } else {
            "No runtime information"
        };
        check.findings.push(format!("{state}. Assign a CPU-compatible profile with aileronctl tasks assign {TASK} PROFILE_ID."));
        return Ok(false);
    }
    if installed.map_or(gpu, |variants| variants.iter().any(|v| v != "cpu")) {
        check.findings.push(
            "The portal may use a GPU. Assign a CPU-only profile to test CPU inference.".into(),
        );
        return Ok(false);
    }
    if profile.runtime_missing != Some(false) || installed.is_some_and(<[_]>::is_empty) {
        check.findings.push("CPU runtime unavailable. Check aileronctl runtimes and install the matching CPU package.".into());
        return Ok(false);
    }
    check
        .findings
        .push("Only CPU runtime candidates are installed for this profile on this host.".into());
    Ok(allowed)
}

fn cpu_request() -> anyhow::Result<()> {
    crate::portal::with_session(
        "Answer briefly.",
        &mut crate::terminal::Console::plain(),
        async |session, _| crate::portal::answer(session, "Reply with OK.", io::sink(), None).await,
    )
}

fn diagnostics(test_cpu: bool) -> Check {
    let mut check = Check {
        name: "aileron",
        storage: None,
        needs_attention: None,
        outcome: Outcome::Success,
        evidence: vec![
            "aileronctl doctor",
            "aileron.Permissions.GetAppPermission",
            "aileron.Models.List",
        ],
        findings: vec![],
        gaps: vec![],
    };
    match command::run(
        Command::new("aileronctl").arg("doctor").env("LC_ALL", "C"),
        Instant::now() + Duration::from_secs(5),
    ) {
        Ok(output) if matches!(output.status.code(), Some(0 | 1)) => {
            check.needs_attention = Some(!output.status.success());
            if !output.status.success() {
                check.outcome = Outcome::Failure;
                check
                    .findings
                    .push("aileronctl doctor found problems.".into());
            }
            let report = String::from_utf8_lossy(&output.stdout);
            if report.trim().is_empty() {
                check.gaps.push("Empty diagnostic report.".into());
            }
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
        } else if matches!(ready, Ok(false)) && check.outcome == Outcome::Success {
            check.outcome = Outcome::Warning;
        }
        if test_cpu {
            check
                .gaps
                .push("CPU inference not tested. Resolve the prerequisites above first.".into());
        } else {
            check.findings.push("CPU inference not tested. With only CPU candidates installed, run aileron-assist prepare --test-cpu.".into());
        }
    }
    check.findings.push("Text login: with a user bus and a Language1-enabled portal installed, run systemctl --user start aileron-daemon.service xdg-desktop-portal.service, then aileronctl doctor. If unavailable, use aileron-assist --no-ai.".into());
    if !check.gaps.is_empty() && check.outcome != Outcome::Failure {
        check.outcome = Outcome::Unavailable;
    }
    check
}

pub fn run(options: crate::Options, test_cpu: bool) -> io::Result<ExitCode> {
    let mut out = crate::terminal::Console::plain();
    let retention = if !options.json
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && crate::history::confirmed(
            &mut io::stdin().lock(),
            &mut out,
            "Check retention with journalctl --list-boots? Read dates and IDs for up to 20 local boots. [y/N]",
        )? {
        let retained =
            crate::boot::records(&mut out).is_ok_and(|list| list.iter().any(|b| b.offset < 0));
        Check {
            name: "retention",
            storage: None,
            needs_attention: None,
            outcome: if retained {
                Outcome::Success
            } else {
                Outcome::Unavailable
            },
            evidence: vec!["journalctl --list-boots"],
            findings: if retained {
                vec!["Journal retains entries from an earlier boot.".into()]
            } else {
                vec![]
            },
            gaps: if retained {
                vec![]
            } else {
                vec!["Earlier journal entries unverified. Check journal access and persistent storage.".into()]
            },
        }
    } else {
        Check::skipped(
            "retention",
            "journalctl --list-boots requires interactive approval.",
        )
    };
    let checks = vec![
        recovery(),
        retention,
        storage::check(&services::check()),
        diagnostics(test_cpu),
    ];
    Ok(report::write(io::stdout().lock(), checks, options.json, options.ai())?.status())
}
