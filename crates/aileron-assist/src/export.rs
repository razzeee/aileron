use crate::{
    investigation::{Category, Investigation},
    services,
    services::Report,
    terminal::Console,
};
use std::{
    fs::OpenOptions,
    io::{self, BufRead, IsTerminal, Write},
    os::unix::fs::OpenOptionsExt,
    process::ExitCode,
};

pub fn run() -> ExitCode {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!("Export requires a terminal to review the report.");
        return ExitCode::from(2);
    }
    let report = services::check();
    let checks = [crate::storage::check(&report)];
    match save(
        &mut io::stdin().lock(),
        &mut Console::plain(),
        report.as_ref().ok(),
        &Investigation::default(),
        &checks,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Cannot export report: {error}");
            ExitCode::from(3)
        }
    }
}

fn approved(input: &mut impl BufRead, out: &mut Console, label: &str) -> io::Result<bool> {
    Ok(matches!(
        out.ask(input, label)?.as_deref(),
        Some("y" | "Y" | "yes" | "Yes")
    ))
}

fn excerpts(
    input: &mut impl BufRead,
    out: &mut Console,
    report: Option<&Report>,
    investigation: &Investigation<'_>,
) -> io::Result<String> {
    let mut selected = String::new();
    for (index, (category, entries)) in investigation.evidence.iter().enumerate() {
        let Ok(entries) = entries else { continue };
        let source = match category {
            Category::Omitted => continue,
            Category::BootErrors => "boot errors".to_owned(),
            Category::UnitJournal(name) => report
                .and_then(|r| r.failed.iter().position(|u| u.name == *name))
                .map_or_else(|| "unit journal".into(), |i| format!("[{}]", i + 1)),
        };
        let mut candidate = String::new();
        for (line, phrase) in crate::investigation::journal_excerpts(entries) {
            candidate.push_str(&format!(
                "[J{}:{line}] {source} [redacted] {phrase} [redacted]\n",
                index + 1
            ));
        }
        if candidate.is_empty() {
            writeln!(
                out,
                "No recognized error phrases in journal {}. All lines omitted.",
                index + 1
            )?;
        } else {
            writeln!(
                out,
                "Only recognized error phrases are shown. J identifies the journal read and line.\n{candidate}"
            )?;
            if approved(input, out, "Include these excerpts? [y/N]")? {
                selected.push_str(&candidate);
            }
        }
    }
    for comparison in investigation.prior.iter().chain(&investigation.comparison) {
        let candidate = comparison.excerpts().collect::<Vec<_>>().join("\n");
        if !candidate.is_empty() {
            writeln!(out, "Selected boot excerpts with timestamps:\n{candidate}")?;
            if approved(input, out, "Include these boot excerpts? [y/N]")? {
                selected.push_str(&candidate);
                selected.push('\n');
            }
        }
    }
    if selected.is_empty() {
        selected.push_str("None.\n");
    }
    Ok(selected)
}

pub fn save(
    input: &mut impl BufRead,
    out: &mut Console,
    report: Option<&Report>,
    investigation: &Investigation<'_>,
    checks: &[crate::report::Check],
) -> io::Result<()> {
    writeln!(
        out,
        "Automatic redaction can miss sensitive data. Review before sharing. Nothing is uploaded."
    )?;
    let excerpts = excerpts(input, out, report, investigation)?;
    let mut preview = render(report, investigation, &excerpts, false, checks);
    writeln!(out, "\n{preview}")?;
    let mut destination = out.ask(
        input,
        "New file (hide to omit unit names, blank to cancel):",
    )?;
    if destination.as_deref() == Some("hide") {
        preview = render(report, investigation, &excerpts, true, checks);
        writeln!(out, "\n{preview}")?;
        destination = out.ask(input, "New file (blank to cancel):")?;
    }
    let Some(path) = destination.filter(|s| !s.is_empty()) else {
        return writeln!(out, "Cancelled.");
    };
    writeln!(out, "Save this preview to {path:?}?")?;
    if !approved(input, out, "[y/N]")? {
        return writeln!(out, "Cancelled.");
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(preview.as_bytes())?;
    file.sync_all()?;
    writeln!(out, "Report saved.")
}

fn render(
    report: Option<&Report>,
    investigation: &Investigation<'_>,
    excerpts: &str,
    hide_names: bool,
    checks: &[crate::report::Check],
) -> String {
    let mut facts = String::new();
    let mut hypotheses = String::new();
    let mut skipped = String::new();
    for check in checks.iter().filter(|c| c.name != "services") {
        facts.push_str(&format!(
            "{}: {}. Evidence: {}.\n",
            check.name,
            check.outcome.label(),
            check.evidence.join(", ")
        ));
        if !check.gaps.is_empty() {
            skipped.push_str(&format!("{} coverage incomplete.\n", check.name));
        }
        if let Some(storage) = &check.storage {
            for finding in storage.affected().findings() {
                facts.push_str(&finding);
                facts.push('\n');
            }
        }
    }
    if let Some(report) = report {
        for (index, unit) in report.failed.iter().enumerate() {
            let id = index + 1;
            let name = match unit.name.as_str() {
                name @ ("gdm.service"
                | "dbus.service"
                | "lightdm.service"
                | "sddm.service"
                | "display-manager.service")
                    if !hide_names =>
                {
                    name
                }
                _ => "[private unit]",
            };
            facts.push_str(&format!("[{id}] {name} failed.\n"));
            if let Some(required) = unit
                .requires
                .as_deref()
                .and_then(|names| report.failed_requirement(names))
                && let Some(dep) = report.failed.iter().position(|u| u.name == required)
            {
                hypotheses.push_str(&format!(
                    "[{}] may have blocked [{id}] at startup.\n",
                    dep + 1
                ));
            }
        }
        if report.failed.is_empty() && report.gaps.is_empty() {
            facts.push_str("No failed system units.\n");
        }
        if !report.gaps.is_empty() {
            skipped.push_str("Service checks incomplete.\n");
        }
    } else {
        skipped.push_str("Service checks unavailable.\n");
    }
    if investigation.evidence.is_empty() {
        skipped.push_str("Current journal not checked.\n");
    }
    for (i, (_, entries)) in investigation.evidence.iter().enumerate() {
        if entries.is_err() {
            skipped.push_str(&format!("Journal [J{}] unavailable.\n", i + 1));
        }
    }
    for comparison in investigation.prior.iter().chain(&investigation.comparison) {
        facts.push_str("\nSelected boots\n");
        facts.push_str(&comparison.summary(true).join("\n"));
        facts.push('\n');
    }
    if !investigation.recovery_export.is_empty() {
        facts.push_str("\nRecovery verification\n");
        facts.push_str(&investigation.recovery_export.join("\n"));
        facts.push_str("\nThe cause and whether the fix will last remain unknown.\n");
    }
    for section in [&mut facts, &mut hypotheses, &mut skipped] {
        if section.is_empty() {
            section.push_str("None recorded.\n");
        }
    }
    format!(
        "Observed facts (local system, current boot)\n{facts}\nApproved excerpts\n{excerpts}\nHypotheses\n{hypotheses}\nSkipped checks\n{skipped}\nOpen questions\nWhat was the first error during startup?\n"
    )
}
