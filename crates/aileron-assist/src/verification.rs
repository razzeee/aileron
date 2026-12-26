use crate::{
    boot::{self, Boot, Entry},
    history::{Snapshot, confirmed},
    investigation::{Category, Investigation, journal_excerpts},
    report::Assessment,
    services::Report,
    terminal::Console,
    text,
};
use std::io::{self, BufRead, Write};

fn boot_id(id: &str) -> Option<String> {
    let id = id.replace('-', "").to_ascii_lowercase();
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

fn earlier_entries(
    id: &str,
    category: Category<'_>,
    out: &mut Console,
) -> Result<Vec<Entry>, String> {
    let boots = boot::records(out)?;
    let boot = Boot::select(&boots, id).ok_or("Affected boot missing from visible history.")?;
    match category {
        Category::Omitted => Err("Unit omitted.".into()),
        Category::UnitJournal(name) => boot.entries(
            &[
                &format!("_SYSTEMD_UNIT={name}"),
                "+",
                "_PID=1",
                &format!("UNIT={name}"),
            ],
            out,
        ),
        Category::BootErrors => boot.entries(
            &["PRIORITY=0", "PRIORITY=1", "PRIORITY=2", "PRIORITY=3"],
            out,
        ),
    }
}

pub fn run<'a>(
    input: &mut impl BufRead,
    out: &mut Console,
    affected: &Snapshot,
    assessment: &Assessment,
    report: Option<&Report>,
    category: Category<'a>,
    investigation: &mut Investigation<'a>,
) -> io::Result<Vec<String>> {
    let prior = boot_id(&affected.boot);
    let current = assessment.boot_id.as_deref().and_then(boot_id);
    let mut findings = vec![match (&prior, &current) {
        (Some(a), Some(b)) if a == b => "No reboot since the affected boot.".into(),
        (Some(_), Some(_)) => "Boot changed since the affected boot.".into(),
        _ => "Cannot tell whether the system rebooted.".into(),
    }];
    if affected.failed_units.is_empty() && !affected.services_complete {
        findings
            .push("Earlier service state unknown. Cannot verify which failures cleared.".into());
    }
    if let Some(storage) = &affected.storage {
        findings.extend(storage.compare(assessment.checks.iter().find_map(|c| c.storage.as_ref())));
    }
    investigation.recovery_export.clone_from(&findings);
    for (index, name) in affected.failed_units.iter().enumerate() {
        let status = match report {
            Some(r) if r.failed.iter().any(|u| u.name == *name) => "Still failed",
            Some(r) if r.gaps.is_empty() => "No longer listed as failed",
            _ => "Current state unknown",
        };
        findings.push(format!("{status}: {}", text(name)));
        investigation
            .recovery_export
            .push(format!("{status}: [unit {}]", index + 1));
    }
    for finding in &findings {
        writeln!(out, "{finding}")?;
    }
    let symptom = out.ask(input, "Is the original symptom gone? [y/n/unsure]")?;
    let workaround = out.ask(input, "Are you relying on a workaround? [y/n/unsure]")?;
    let symptom = match symptom.as_deref() {
        Some("y" | "Y" | "yes") => "Symptom cleared.",
        Some("n" | "N" | "no") => "Symptom still present.",
        _ => "Symptom status unknown.",
    };
    let workaround = match workaround.as_deref() {
        Some("y" | "Y" | "yes") => "Using a workaround.",
        Some("n" | "N" | "no") => "No workaround reported.",
        _ => "Workaround status unknown.",
    };
    writeln!(out, "{symptom} {workaround}")?;
    writeln!(
        out,
        "A successful boot with an older kernel does not prove the cause or a lasting fix."
    )?;
    findings.extend([symptom.into(), workaround.into()]);
    investigation
        .recovery_export
        .extend([symptom.into(), workaround.into()]);
    investigation.inspect(category, input, out)?;
    let comparison = match (prior, current, investigation.evidence.last()) {
        (_, _, None) => "Journal check skipped.",
        (_, _, Some((_, Err(_)))) => "Current journal unavailable.",
        (Some(id), Some(now), _) if id == now => "No new boot to compare.",
        (Some(id), Some(_), Some((_, Ok(lines)))) => {
            writeln!(
                out,
                "Local system: list up to 20 boots and read the last 20 visible {} on affected boot {id}. Messages may be private.",
                category.description()
            )?;
            if !confirmed(input, out, "Allow this earlier journal read? [y/N]")? {
                "Declined earlier journal comparison."
            } else {
                match earlier_entries(&id, category, out) {
                    Ok(entries) => {
                        writeln!(out, "Affected boot journal: {id}")?;
                        for entry in &entries {
                            writeln!(out, "  | {} {}", entry.time, text(&entry.message))?;
                        }
                        if journal_excerpts(lines)
                            .any(|(_, phrase)| entries.iter().any(|e| e.message.contains(phrase)))
                        {
                            "A recognized error phrase appears in both journal samples."
                        } else {
                            "No shared error phrase found in these samples. Earlier entries may be missing."
                        }
                    }
                    Err(reason) => {
                        writeln!(out, "Earlier journal unavailable: {}", text(&reason))?;
                        "Journal comparison incomplete."
                    }
                }
            }
        }
        _ => "Boot identity unavailable. Journal comparison incomplete.",
    };
    writeln!(out, "{comparison}")?;
    findings.push(comparison.into());
    investigation.recovery_export.push(comparison.into());
    Ok(findings)
}
