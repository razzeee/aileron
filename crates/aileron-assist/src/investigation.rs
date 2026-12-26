use crate::{
    boot::{self, Protected},
    history::{self, Snapshot},
    services::Report,
    terminal::Console,
    text,
};
use std::{
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Read, Write},
    process::Command,
};

pub fn question(args: &[OsString]) -> Option<&str> {
    let value = match args {
        [arg] => {
            let value = arg.to_str()?;
            if value.starts_with('-')
                || matches!(
                    value,
                    "check" | "analyze" | "prepare" | "baseline" | "history" | "resume" | "export"
                )
            {
                return None;
            }
            value
        }
        [separator, arg] if separator == "--" => arg.to_str()?,
        _ => return None,
    };
    (!value.trim().is_empty() && value.len() <= 4096).then_some(value)
}

pub fn prompt(
    input: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
) -> io::Result<Option<String>> {
    write!(out, "{label} ")?;
    out.flush()?;
    let mut line = String::new();
    let size = input.take(4097).read_line(&mut line)?;
    if size == 4097 && !line.ends_with('\n') {
        return Err(io::Error::other("Answer exceeds 4096 bytes."));
    }
    Ok((size > 0).then(|| line.trim().to_owned()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Category<'a> {
    UnitJournal(&'a str),
    BootErrors,
    Omitted,
}

impl Category<'_> {
    pub fn description(self) -> String {
        match self {
            Self::UnitJournal(name) => format!("journal entries for {}", text(name)),
            Self::BootErrors => "journal errors across the system".into(),
            Self::Omitted => "private unit omitted".into(),
        }
    }

    fn read(self, out: &mut Console) -> Result<String, String> {
        let mut command = Command::new("journalctl");
        command
            .args([
                "--quiet",
                "--no-pager",
                "--boot=0",
                "--lines=20",
                "--output=short",
            ])
            .env("LC_ALL", "C")
            .env("SYSTEMD_COLORS", "0");
        match self {
            Self::UnitJournal(name) => {
                if name.contains(['*', '?', '[', ']']) || name.chars().any(char::is_control) {
                    return Err("Invalid unit name.".into());
                }
                command.arg(format!("--unit={name}"));
            }
            Self::BootErrors => {
                command.arg("--priority=err");
            }
            Self::Omitted => return Err("Select a unit first.".into()),
        }
        let output = out
            .journal(&mut command)
            .map_err(|error| error.to_string())?;
        if !output.status.success() || !output.stderr.is_empty() {
            return Err(format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let entries = String::from_utf8(output.stdout).map_err(|_| "Invalid journal text.")?;
        if entries.trim().is_empty() || entries.trim() == "-- No entries --" {
            return Err("No matching entries visible to this user.".into());
        }
        Ok(entries)
    }
}

pub fn error_phrase(entry: &str) -> Option<&'static str> {
    [
        "Startup failed",
        "Permission denied",
        "No space left on device",
        "Connection refused",
        "Timed out",
        "Failed to start",
        "Out of memory",
        "driver error",
        "firmware error",
        "I/O error",
    ]
    .into_iter()
    .find(|phrase| entry.contains(phrase))
}

pub fn journal_excerpts(entries: &str) -> impl Iterator<Item = (usize, &'static str)> + '_ {
    entries
        .lines()
        .enumerate()
        .filter_map(|(line, entry)| error_phrase(entry).map(|phrase| (line + 1, phrase)))
}

#[derive(Default)]
pub struct Investigation<'a> {
    approvals: Vec<Category<'a>>,
    pub evidence: Vec<(Category<'a>, Result<String, String>)>,
    pub comparison: Option<boot::Comparison>,
    pub prior: Option<boot::Comparison>,
    pub verification: Vec<String>,
    pub recovery_export: Vec<String>,
}

pub enum Inspection {
    Declined,
    Stopped,
    Unavailable,
    Entries(String),
}

impl<'a> Investigation<'a> {
    pub fn proposed(
        &mut self,
        category: Category<'a>,
        input: &mut impl BufRead,
        out: &mut Console,
    ) -> io::Result<Inspection> {
        if let Some((_, snapshot)) = self.evidence.iter().find(|(scope, _)| *scope == category) {
            writeln!(out, "Using the earlier journal result. No new read.")?;
            return Ok(match snapshot {
                Ok(entries) => Inspection::Entries(entries.clone()),
                Err(_) => Inspection::Unavailable,
            });
        }
        self.approvals.retain(|scope| *scope != category);
        self.inspect(category, input, out)
    }

    pub fn inspect(
        &mut self,
        category: Category<'a>,
        input: &mut impl BufRead,
        out: &mut Console,
    ) -> io::Result<Inspection> {
        if category == Category::Omitted {
            writeln!(
                out,
                "Private unit omitted. Select a finding before reading logs."
            )?;
            return Ok(Inspection::Declined);
        }
        writeln!(
            out,
            "Journal: local system, current boot.\nLast 20 visible {}.",
            category.description()
        )?;
        if !self.approvals.contains(&category) {
            writeln!(
                out,
                "Look for startup errors. Entries may include names and private messages."
            )?;
            let reply = out.ask(input, "Allow this read for this investigation? [y/N]")?;
            if !matches!(reply.as_deref(), Some("y" | "Y" | "yes" | "Yes")) {
                writeln!(out, "Declined. No journal read.")?;
                return Ok(Inspection::Declined);
            }
            self.approvals.push(category);
        }
        let entries = category.read(out);
        if out.stopped() {
            writeln!(out, "Check stopped.")?;
            return Ok(Inspection::Stopped);
        }
        let entries = match entries {
            Ok(entries) => entries,
            Err(reason) => {
                writeln!(out, "Journal unavailable: {}", text(&reason))?;
                let scope = match category {
                    Category::BootErrors => Protected::Errors,
                    Category::UnitJournal(name) => Protected::Service(name),
                    Category::Omitted => return Ok(Inspection::Declined),
                };
                let id = crate::report::current_boot()
                    .unwrap_or_default()
                    .replace('-', "");
                let Some(entries) = boot::protected(&id, scope, input, out)? else {
                    if out.stopped() {
                        return Ok(Inspection::Stopped);
                    }
                    if !self.evidence.iter().any(|(scope, _)| *scope == category) {
                        self.evidence.push((category, Err(reason)));
                    }
                    return Ok(Inspection::Unavailable);
                };
                entries
                    .into_iter()
                    .map(|entry| {
                        format!(
                            "{} {}",
                            entry.time,
                            entry.message.replace(['\r', '\n'], " ")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };
        for line in entries.lines() {
            writeln!(out, "  | {}", text(line))?;
        }
        writeln!(
            out,
            "Next: Compare the first visible error with the failed units."
        )?;
        writeln!(
            out,
            "Earlier entries may be missing. Timing alone cannot prove a cause."
        )?;
        self.evidence.retain(|(scope, _)| *scope != category);
        self.evidence.push((category, Ok(entries.clone())));
        Ok(Inspection::Entries(entries))
    }
}

pub fn run(
    out: &mut Console,
    initial: Option<&str>,
    report: Option<&Report>,
    assessment: &crate::report::Assessment,
    earlier: &[Snapshot],
    no_ai: bool,
) -> io::Result<()> {
    let mut category = earlier.last().map_or(Category::BootErrors, Snapshot::check);
    if let Some(question) = initial {
        category = guide(out, question, report)?;
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(());
    }
    let mut input = io::stdin().lock();
    let mut investigation = Investigation::default();
    let affected = earlier
        .iter()
        .rev()
        .find(|s| s.comparison.is_some())
        .or_else(|| earlier.first());
    investigation.prior = affected.and_then(|s| s.comparison.clone());
    investigation.verification = match affected {
        Some(affected) => crate::verification::run(
            &mut input,
            out,
            affected,
            assessment,
            report,
            category,
            &mut investigation,
        )?,
        None => Vec::new(),
    };
    let mut chat = crate::followup::Chat::default();
    if let Some(report) = report {
        for (i, unit) in report.failed.iter().enumerate() {
            writeln!(out, "{}. {}", i + 1, text(&unit.name))?;
        }
    }
    writeln!(out, "Symptoms: b. Black screen   s. Startup stalled")?;
    writeln!(
        out,
        "Type boot to compare two boots or boot --full to include Fedora package history."
    )?;
    if !no_ai {
        writeln!(
            out,
            "Type ask QUESTION for a plain explanation or detail QUESTION for technical detail."
        )?;
        writeln!(
            out,
            "Type guide QUESTION to let the model suggest the current journal check."
        )?;
        writeln!(
            out,
            "Review what the local model will receive before each answer."
        )?;
    }
    writeln!(
        out,
        "Type log to review the suggested journal check before allowing it."
    )?;
    while let Some(answer) = out.menu(
        &mut input,
        "Finding number, symptom, question, log, save, export or q to quit:",
    )? {
        let question = match answer.as_str() {
            "q" | "quit" => break,
            "" => continue,
            value
                if value.starts_with("ask ")
                    || value.starts_with("detail ")
                    || value.starts_with("guide ") =>
            {
                if no_ai {
                    writeln!(out, "AI disabled. Type a question for the local guide.")?;
                    continue;
                }
                chat.ask(
                    &mut input,
                    out,
                    value,
                    &assessment.checks,
                    &mut investigation,
                    category,
                )?;
                continue;
            }
            "export" => {
                if let Err(error) =
                    crate::export::save(&mut input, out, report, &investigation, &assessment.checks)
                {
                    writeln!(out, "Cannot export report: {error}")?;
                }
                continue;
            }
            "save" => {
                let mut snapshot = Snapshot::capture(assessment, report, category, &investigation);
                snapshot
                    .findings
                    .extend_from_slice(&investigation.verification);
                history::save(&mut input, out, earlier, snapshot)?;
                continue;
            }
            "boot" | "boot --full" => {
                let _ = crate::boot::compare(
                    None,
                    answer == "boot --full",
                    &mut input,
                    out,
                    &mut investigation.comparison,
                )?;
                continue;
            }
            "log" => {
                investigation.inspect(category, &mut input, out)?;
                continue;
            }
            "b" => "Black screen",
            "s" => "Startup stalled",
            value => value,
        };
        category = guide(out, question, report)?;
    }
    Ok(())
}

pub fn guide<'a>(
    out: &mut impl Write,
    question: &str,
    report: Option<&'a Report>,
) -> io::Result<Category<'a>> {
    writeln!(out, "Local guide v1: {}", text(question))?;
    let lower = question.to_ascii_lowercase();
    let mut category = Category::BootErrors;
    let number = question.parse::<usize>().ok();
    if let Some(report) = report
        && let Some((_, unit)) =
            report.failed.iter().enumerate().find(|(i, u)| {
                number == Some(i + 1) || lower.contains(&u.name.to_ascii_lowercase())
            })
    {
        category = Category::UnitJournal(&unit.name);
        writeln!(
            out,
            "Observed: systemd reports that {} failed.",
            text(&unit.name)
        )?;
        if let Some(name) = unit
            .requires
            .as_deref()
            .and_then(|names| report.failed_requirement(names))
        {
            writeln!(
                out,
                "{} needs {}. Both failed.\nThe dependency may have blocked startup.",
                text(&unit.name),
                text(name)
            )?;
        }
        writeln!(out, "Next: Look for the first error in the unit log.")?;
    } else if ["screen", "login", "display", "desktop"]
        .iter()
        .any(|word| lower.contains(word))
    {
        writeln!(
            out,
            "The display manager starts the graphical login screen."
        )?;
        if let Some(unit) = report.and_then(|r| {
            r.failed.iter().find(|u| {
                matches!(
                    u.name.as_str(),
                    "gdm.service" | "sddm.service" | "lightdm.service" | "display-manager.service"
                )
            })
        }) {
            category = Category::UnitJournal(&unit.name);
            writeln!(
                out,
                "Observed: systemd reports that {} failed.",
                text(&unit.name)
            )?;
            writeln!(
                out,
                "Next: Check the display manager log for startup errors."
            )?;
        } else {
            writeln!(
                out,
                "Next: Check boot errors for display or graphics driver failures."
            )?;
        }
    } else {
        writeln!(
            out,
            "Next: Compare failed services with the errors during startup."
        )?;
    }
    writeln!(
        out,
        "Unknown: What caused the problem and whether the failures are related."
    )?;
    Ok(category)
}
