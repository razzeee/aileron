use crate::{
    investigation::{Category, Investigation, prompt},
    services,
    services::Report,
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
    match save(
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        report.as_ref().ok(),
        &Investigation::default(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Cannot export report: {error}");
            ExitCode::from(3)
        }
    }
}

fn approved(input: &mut impl BufRead, out: &mut impl Write, label: &str) -> io::Result<bool> {
    Ok(matches!(
        prompt(input, out, label)?.as_deref(),
        Some("y" | "Y" | "yes" | "Yes")
    ))
}

fn excerpts(
    input: &mut impl BufRead,
    out: &mut impl Write,
    report: Option<&Report>,
    investigation: &Investigation<'_>,
) -> io::Result<String> {
    let mut selected = String::new();
    for (index, (category, entries)) in investigation.evidence.iter().enumerate() {
        let Ok(entries) = entries else { continue };
        let source = match category {
            Category::BootErrors => "boot errors".to_owned(),
            Category::UnitJournal(name) => report
                .and_then(|r| r.failed.iter().position(|u| u.name == *name))
                .map_or_else(|| "unit journal".into(), |i| format!("[{}]", i + 1)),
        };
        let mut candidate = String::new();
        for (line, entry) in entries.lines().enumerate() {
            if let Some(phrase) = [
                "Startup failed",
                "Permission denied",
                "No space left on device",
                "Connection refused",
                "Timed out",
                "Failed to start",
                "Out of memory",
            ]
            .iter()
            .find(|phrase| entry.contains(**phrase))
            {
                candidate.push_str(&format!(
                    "[J{}:{}] {source} [redacted] {phrase} [redacted]\n",
                    index + 1,
                    line + 1
                ));
            }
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
    if selected.is_empty() {
        selected.push_str("None.\n");
    }
    Ok(selected)
}

pub fn save(
    input: &mut impl BufRead,
    out: &mut impl Write,
    report: Option<&Report>,
    investigation: &Investigation<'_>,
) -> io::Result<()> {
    writeln!(
        out,
        "Automatic redaction can miss sensitive data. Review before sharing. Nothing is uploaded."
    )?;
    let excerpts = excerpts(input, out, report, investigation)?;
    let mut preview = render(report, investigation, &excerpts, false);
    writeln!(out, "\n{preview}")?;
    let mut destination = prompt(
        input,
        out,
        "New file (hide to omit unit names, blank to cancel):",
    )?;
    if destination.as_deref() == Some("hide") {
        preview = render(report, investigation, &excerpts, true);
        writeln!(out, "\n{preview}")?;
        destination = prompt(input, out, "New file (blank to cancel):")?;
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
) -> String {
    let mut facts = String::new();
    let mut hypotheses = String::new();
    let mut skipped = String::new();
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
        skipped.push_str("Journal not checked.\n");
    }
    for (i, (_, entries)) in investigation.evidence.iter().enumerate() {
        if entries.is_err() {
            skipped.push_str(&format!("Journal [J{}] unavailable.\n", i + 1));
        }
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
