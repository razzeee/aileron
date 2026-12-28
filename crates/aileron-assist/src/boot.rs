use crate::{
    report,
    scope::{self, START_FAILED, UNIT_FAILED, valid_id},
    terminal::Console,
    text,
};
use chrono::DateTime;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    io::{self, BufRead, IsTerminal, Write},
    process::{Command, ExitCode, Stdio},
};

pub struct Entry {
    pub time: DateTime<chrono::Utc>,
    pub message: String,
    pub failed_unit: Option<String>,
}

pub struct Boot {
    pub offset: i32,
    pub id: String,
    pub dates: String,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    working: bool,
    time: String,
    phrase: String,
}

const OTHER_ERROR: &str = "System error (message withheld)";

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Comparison {
    pub affected: String,
    pub working: Option<String>,
    pub failed: Vec<String>,
    pub working_failed: Vec<String>,
    pub incomplete: bool,
    pub transactions: Vec<u64>,
    pub deployments: Vec<(String, String)>,
    #[serde(default)]
    events: Vec<Event>,
}

impl Comparison {
    pub fn valid_events(&self) -> bool {
        [false, true].into_iter().all(|working| {
            let count = self.events.iter().filter(|e| e.working == working).count();
            count <= 20 && (!working || self.working.is_some() || count == 0)
        }) && self.events.iter().all(|e| {
            DateTime::parse_from_rfc3339(&e.time).is_ok()
                && (e.phrase == OTHER_ERROR
                    || crate::investigation::error_phrase(&e.phrase) == Some(e.phrase.as_str()))
        })
    }

    pub fn excerpts(&self) -> impl Iterator<Item = String> + '_ {
        self.events.iter().map(|event| {
            let role = if event.working {
                "Working [W]"
            } else {
                "Affected [A]"
            };
            format!("{role} {}: {}", event.time, event.phrase)
        })
    }

    pub fn omit_excerpts(&mut self) {
        self.events.clear();
    }

    fn record(&mut self, excerpt: &Excerpt, working: bool) {
        self.events
            .extend(excerpt.errors.iter().map(|(time, phrase)| Event {
                working,
                time: time.to_rfc3339(),
                phrase: (*phrase).into(),
            }));
        let names = if working {
            &mut self.working_failed
        } else {
            &mut self.failed
        };
        names.extend(
            excerpt
                .units
                .iter()
                .filter(|name| crate::history::unit_name(name))
                .cloned(),
        );
        self.incomplete |= excerpt.partial || names.len() != excerpt.units.len();
    }

    pub fn summary(&self, share: bool) -> Vec<String> {
        let mut lines = Vec::new();
        let mut aliases = std::collections::BTreeMap::new();
        for (role, alias, id, units) in [
            ("Affected", "[A]", Some(&self.affected), &self.failed),
            (
                "Working",
                "[W]",
                self.working.as_ref(),
                &self.working_failed,
            ),
        ] {
            let Some(id) = id else { continue };
            let identity = if share { alias } else { id.as_str() };
            lines.push(format!(
                "{role} boot {identity}: {} identified unit failures in the journal sample.",
                units.len()
            ));
            for name in units {
                let next = aliases.len() + 1;
                let name = if share {
                    format!("[unit {}]", aliases.entry(name).or_insert(next))
                } else {
                    name.clone()
                };
                lines.push(format!("{role} journal failure: {name}"));
            }
            if let Some((_, checksum)) = self.deployments.iter().find(|(boot, _)| boot == id) {
                lines.push(format!("{role} deployment: {checksum}"));
            }
        }
        for id in &self.transactions {
            lines.push(format!(
                "DNF history: transaction {id} reviewed. Timing alone cannot establish cause."
            ));
        }
        if self.incomplete {
            lines.push("Boot comparison incomplete. Some evidence is missing.".into());
        }
        lines.push("Pending: verify the affected failures after reboot. Cause unknown.".into());
        lines
    }
}

impl Boot {
    pub fn entries(&self, matches: &[&str], out: &mut Console) -> Result<Vec<Entry>, String> {
        self.filtered_entries(matches, None, out)
    }

    pub fn filtered_entries(
        &self,
        matches: &[&str],
        pattern: Option<&'static str>,
        out: &mut Console,
    ) -> Result<Vec<Entry>, String> {
        let scope = format!("--boot={}", self.id);
        let mut args = vec![
            &scope[..],
            "--output=json",
            "--output-fields=MESSAGE,_PID,MESSAGE_ID,UNIT,_BOOT_ID",
        ];
        let grep;
        if let Some(pattern) = pattern {
            grep = format!("--grep={pattern}");
            args.push(&grep);
        }
        for field in matches {
            if *field != "+" && (field.starts_with('-') || !field.contains('=')) {
                return Err("Invalid journal filter.".into());
            }
            args.push(field);
        }
        parse_entries(&self.id, &journal(&args, out)?)
    }

    pub fn failures(&self, out: &mut Console) -> Result<Vec<Entry>, String> {
        let filters = scope::failure_filters();
        self.entries(&filters.each_ref().map(String::as_str), out)
    }

    fn label(&self) -> String {
        format!("{} {} {}", self.offset, self.id, text(&self.dates))
    }

    pub fn select<'a>(boots: &'a [Self], selector: &str) -> Option<&'a Self> {
        if valid_id(selector) {
            return boots
                .iter()
                .find(|boot| boot.id.eq_ignore_ascii_case(selector));
        }
        let offset = selector.parse::<i32>().ok()?;
        boots.iter().find(|boot| boot.offset == offset)
    }
}

fn parse_entries(id: &str, rows: &str) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    for line in rows.lines() {
        let row: Value = serde_json::from_str(line).map_err(|_| "Invalid journal record.")?;
        if row["_BOOT_ID"] != id || entries.len() == 20 {
            return Err("Journal returned records outside the selected scope.".into());
        }
        let time = row["__REALTIME_TIMESTAMP"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .and_then(DateTime::from_timestamp_micros)
            .ok_or("Missing journal timestamp.")?;
        let message = row["MESSAGE"]
            .as_str()
            .ok_or("Missing or oversized journal message.")?
            .to_owned();
        let failed_unit = if row["_PID"] == "1"
            && matches!(row["MESSAGE_ID"].as_str(), Some(START_FAILED | UNIT_FAILED))
        {
            Some(
                row["UNIT"]
                    .as_str()
                    .ok_or("Missing failed unit name.")?
                    .to_owned(),
            )
        } else {
            None
        };
        entries.push(Entry {
            time,
            message,
            failed_unit,
        });
    }
    if entries.is_empty() {
        return Err(
            "No matching entries visible. Records may have expired or access may be restricted."
                .into(),
        );
    }
    Ok(entries)
}

pub enum Protected<'a> {
    Failures,
    Errors,
    Service(&'a str),
}

pub fn protected(
    id: &str,
    scope: Protected,
    input: &mut impl BufRead,
    out: &mut Console,
) -> io::Result<Option<Vec<Entry>>> {
    const HELPER: &str = "/usr/libexec/aileron-assist-journal";
    let mut auth = Command::new("/usr/bin/pkexec");
    auth.env_clear()
        .arg(HELPER)
        .arg(id)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    let description = match scope {
        Protected::Failures => {
            auth.arg("failures");
            "system errors and systemd unit failures".to_owned()
        }
        Protected::Errors => {
            auth.arg("errors");
            "system errors".to_owned()
        }
        Protected::Service(name) if scope::valid_service(name) => {
            auth.args(["unit", name]);
            format!("messages from {name}")
        }
        Protected::Service(_) => {
            writeln!(out, "Protected reads require an exact service name.")?;
            return Ok(None);
        }
    };
    if !valid_id(id) {
        writeln!(out, "Protected read skipped. Missing boot ID.")?;
        return Ok(None);
    }
    writeln!(
        out,
        "To check startup, read the last 20 protected {description} on the local system for boot {id}. Messages may be private."
    )?;
    let reply = out.ask(
        input,
        "Request system authorization for this read only? [y/N]",
    )?;
    if !matches!(reply.as_deref(), Some("y" | "Y" | "yes" | "Yes")) {
        writeln!(out, "Declined. No protected read.")?;
        return Ok(None);
    }
    if !std::path::Path::new(HELPER).is_file() {
        writeln!(out, "Protected journal helper unavailable.")?;
        return Ok(None);
    }
    match out.authorize(&mut auth) {
        Ok(output) if output.status.success() => {
            if let Ok(rows) = std::str::from_utf8(&output.stdout)
                && let Ok(entries) = parse_entries(id, rows)
            {
                return Ok(Some(entries));
            }
            writeln!(out, "Invalid protected journal response.")?;
        }
        Ok(output) if matches!(output.status.code(), Some(126 | 127)) => writeln!(
            out,
            "System authorization cancelled, denied or unavailable."
        )?,
        Ok(_) => writeln!(out, "No protected entries available for this read.")?,
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            writeln!(out, "System authorization timed out.")?
        }
        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
            writeln!(out, "System authorization cancelled.")?
        }
        Err(_) => writeln!(out, "System authorization unavailable.")?,
    }
    Ok(None)
}

fn journal(args: &[&str], out: &mut Console) -> Result<String, String> {
    let output = out
        .journal(
            Command::new("journalctl")
                .args(["--system", "--no-pager", "--utc", "--lines=20"])
                .args(args)
                .env("LC_ALL", "C")
                .env("SYSTEMD_COLORS", "0"),
        )
        .map_err(|e| e.to_string())?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|_| "Invalid journal text.".into())
}

pub fn records(out: &mut Console) -> Result<Vec<Boot>, String> {
    let mut boots = Vec::new();
    for line in journal(&["--list-boots"], out)?.lines() {
        let mut fields = line.split_whitespace();
        let Some(index) = fields.next() else { continue };
        if index == "IDX" {
            continue;
        }
        let offset = index.parse().map_err(|_| "Invalid boot index.")?;
        let id = fields
            .next()
            .filter(|id| valid_id(id))
            .ok_or("Invalid boot ID.")?;
        let dates = fields.collect::<Vec<_>>().join(" ");
        if dates.is_empty() || boots.len() == 20 {
            return Err("Invalid boot history.".into());
        }
        boots.push(Boot {
            offset,
            id: id.into(),
            dates,
        });
    }
    Ok(boots)
}

fn approve(input: &mut impl BufRead, out: &mut Console) -> io::Result<bool> {
    let reply = out.ask(input, "Allow this journal read? [y/N]")?;
    Ok(matches!(reply.as_deref(), Some("y" | "Y" | "yes" | "Yes")))
}

fn incomplete(out: &mut impl Write, reason: &str) -> io::Result<ExitCode> {
    writeln!(
        out,
        "{reason}\nNext: Run aileron-assist check services for live failures."
    )?;
    Ok(ExitCode::from(3))
}

pub fn run(args: &[&str], options: crate::Options) -> io::Result<ExitCode> {
    let selector = match args {
        [] => Some("0"),
        ["--previous"] => Some("-1"),
        ["--boot", value] => {
            Some(*value).filter(|s| valid_id(s) || s.parse::<i32>().is_ok_and(|n| n <= 0))
        }
        _ => None,
    };
    let Some(selector) = selector else {
        eprintln!("Usage: aileron-assist check boot [--previous | --boot ID|OFFSET] [--full]");
        return Ok(ExitCode::from(2));
    };
    let mut out = Console::plain();
    if options.json || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let id = match selector {
            "0" => report::current_boot(),
            id if valid_id(id) => Some(id.to_owned()),
            _ => None,
        };
        let mut checks = vec![report::Check::skipped(
            "boot",
            "Journal access requires interactive approval. Run aileron-assist check services for live failures.",
        )];
        if options.full {
            checks.push(report::Check::skipped(
                "packages",
                "Local DNF5 history requires interactive approval.",
            ));
        }
        return report::write_for_boot(&mut out, checks, options.json, options.ai(), id)
            .map(|assessment| assessment.status());
    }
    compare(
        Some(selector),
        options.full,
        &mut io::stdin().lock(),
        &mut out,
        &mut None,
    )
}

pub fn compare(
    selector: Option<&str>,
    full: bool,
    input: &mut impl BufRead,
    out: &mut Console,
    comparison: &mut Option<Comparison>,
) -> io::Result<ExitCode> {
    with_selection(
        selector,
        input,
        out,
        "Read local rpm-ostree status. For each selected boot, compare the last 20 visible system journal errors and unit failures and the last 20 OSTree root preparation entries. Messages may be private.",
        Some(comparison),
        |input, out, affected, working, result| {
            compare_failures(input, out, affected, working, full, result)
        },
    )
}

pub fn with_boots(
    selector: Option<&str>,
    input: &mut impl BufRead,
    out: &mut Console,
    scope: &str,
    check: impl FnOnce(&mut Console, &Boot, Option<&Boot>) -> io::Result<ExitCode>,
) -> io::Result<ExitCode> {
    with_selection(
        selector,
        input,
        out,
        scope,
        None,
        |_, out, affected, working, _| check(out, affected, working),
    )
}

fn with_selection<R: BufRead>(
    selector: Option<&str>,
    input: &mut R,
    out: &mut Console,
    scope: &str,
    comparison: Option<&mut Option<Comparison>>,
    check: impl FnOnce(
        &mut R,
        &mut Console,
        &Boot,
        Option<&Boot>,
        &mut Comparison,
    ) -> io::Result<ExitCode>,
) -> io::Result<ExitCode> {
    writeln!(
        out,
        "Local journal: list dates and IDs for up to 20 recent boots to select a comparison."
    )?;
    if !approve(input, out)? {
        return incomplete(out, "Declined. No journal read.");
    }
    let boots = match records(out) {
        Ok(boots) => boots,
        Err(_) if out.stopped() => return incomplete(out, "Check stopped."),
        Err(e) => {
            writeln!(out, "Boot history unavailable: {}", text(&e))?;
            Vec::new()
        }
    };
    if boots.is_empty() {
        let Some(comparison) = comparison else {
            return incomplete(out, "No boot history available.");
        };
        let id = match selector {
            Some("0") | None => report::current_boot().map(|id| id.replace('-', "")),
            Some(id) if valid_id(id) => Some(id.to_ascii_lowercase()),
            _ => None,
        };
        let Some(id) = id.filter(|id| valid_id(id)) else {
            return incomplete(out, "Cannot resolve the boot offset. Specify a boot ID.");
        };
        writeln!(
            out,
            "No boot list. Check only local boot {id} for the last 20 system errors and unit failures. Messages may be private."
        )?;
        if !approve(input, out)? {
            return incomplete(out, "Declined. No journal entries read.");
        }
        let Some(entries) = protected(&id, Protected::Failures, input, out)? else {
            return incomplete(out, "No entries read.");
        };
        let excerpt = display(out, entries)?;
        let mut result = Comparison {
            affected: id,
            incomplete: true,
            ..Default::default()
        };
        result.record(&excerpt, false);
        *comparison = Some(result);
        writeln!(
            out,
            "Boot comparison unavailable. Timing alone cannot prove a cause."
        )?;
        return Ok(if excerpt.units.is_empty() {
            ExitCode::from(3)
        } else {
            ExitCode::FAILURE
        });
    }
    for boot in &boots {
        writeln!(out, "{}", boot.label())?;
    }
    let answer;
    let selector = if let Some(value) = selector {
        value
    } else {
        answer = out
            .ask(input, "Which boot was affected? Enter its offset or ID:")?
            .unwrap_or_default();
        &answer
    };
    let Some(affected) = Boot::select(&boots, selector) else {
        return incomplete(
            out,
            "Boot unavailable. Older records may have expired or the journal may not be persistent.",
        );
    };
    writeln!(out, "Affected: {}", affected.label())?;
    let reply = out.ask(input, "Which boot last worked? Enter its offset or ID, or press Enter to check only the affected boot:")?.unwrap_or_default();
    let working = if reply.is_empty() {
        None
    } else {
        let Some(boot) = Boot::select(&boots, &reply).filter(|b| b.id != affected.id) else {
            return incomplete(out, "Choose a different listed boot.");
        };
        writeln!(out, "Working: {}", boot.label())?;
        Some(boot)
    };
    writeln!(out, "{scope}")?;
    if !approve(input, out)? {
        return incomplete(out, "Declined. No journal entries read.");
    }
    let mut result = Comparison {
        affected: affected.id.clone(),
        working: working.map(|b| b.id.clone()),
        ..Default::default()
    };
    let code = check(input, out, affected, working, &mut result)?;
    if let Some(comparison) = comparison
        && !out.stopped()
    {
        *comparison = Some(result);
    }
    Ok(code)
}

fn compare_failures(
    input: &mut impl BufRead,
    out: &mut Console,
    affected: &Boot,
    working: Option<&Boot>,
    full: bool,
    result: &mut Comparison,
) -> io::Result<ExitCode> {
    let mut missing = crate::deployments::compare(out, affected, working, &mut result.deployments)?;
    if out.stopped() {
        return incomplete(out, "Check stopped.");
    }
    let failures = show(input, out, "Affected", affected)?;
    if let Some(sample) = &failures {
        result.record(sample, false);
    }
    if out.stopped() {
        return incomplete(out, "Check stopped.");
    }
    missing |= failures.as_ref().is_none_or(|f| f.partial);
    if let Some(boot) = working {
        let previous = show(input, out, "Working", boot)?;
        if let Some(sample) = &previous {
            result.record(sample, true);
        }
        if out.stopped() {
            return incomplete(out, "Check stopped.");
        }
        missing |= previous.as_ref().is_none_or(|f| f.partial);
        if let (Some(current), Some(working)) = (&failures, &previous) {
            let (units, before) = (&current.units, &working.units);
            for unit in units.difference(before) {
                writeln!(
                    out,
                    "Failure seen only in the affected excerpt: {}",
                    text(unit)
                )?;
            }
            for unit in units.intersection(before) {
                writeln!(out, "Failure seen in both excerpts: {}", text(unit))?;
            }
            for unit in before.difference(units) {
                writeln!(
                    out,
                    "Failure seen only in the working excerpt: {}",
                    text(unit)
                )?;
            }
        }
    }
    writeln!(
        out,
        "Earlier records may be missing. Timing alone cannot prove a cause."
    )?;
    if missing {
        writeln!(
            out,
            "Incomplete journal coverage. Next: Run aileron-assist check services for live failures."
        )?;
    }
    if full && let Some(excerpt) = &failures {
        missing |= !crate::packages::compare(
            input,
            out,
            working,
            affected,
            excerpt.event,
            &excerpt.units,
            &mut result.transactions,
        )?;
    }
    result.incomplete |= missing;
    Ok(if failures.is_some_and(|f| !f.units.is_empty()) {
        ExitCode::FAILURE
    } else if missing {
        ExitCode::from(3)
    } else {
        ExitCode::SUCCESS
    })
}

struct Excerpt {
    event: DateTime<chrono::Utc>,
    errors: Vec<(DateTime<chrono::Utc>, &'static str)>,
    units: BTreeSet<String>,
    partial: bool,
}

fn show(
    input: &mut impl BufRead,
    out: &mut Console,
    role: &str,
    boot: &Boot,
) -> io::Result<Option<Excerpt>> {
    writeln!(out, "{role} journal: {}", boot.label())?;
    let entries = match boot.failures(out) {
        Ok(entries) => entries,
        Err(_) if out.stopped() => return Ok(None),
        Err(reason) => {
            writeln!(out, "Journal unavailable: {}", text(&reason))?;
            let Some(entries) = protected(&boot.id, Protected::Failures, input, out)? else {
                return Ok(None);
            };
            entries
        }
    };
    display(out, entries).map(Some)
}

fn display(out: &mut impl Write, entries: Vec<Entry>) -> io::Result<Excerpt> {
    let mut units = BTreeSet::new();
    let mut errors = Vec::new();
    let partial = entries.len() == 20;
    if partial {
        writeln!(
            out,
            "Reached the 20-entry limit. This excerpt may be partial."
        )?;
    }
    let event = entries
        .iter()
        .find(|e| e.failed_unit.is_some())
        .unwrap_or(&entries[0])
        .time;
    for entry in entries {
        if let Some(unit) = entry.failed_unit {
            let label = if units.is_empty() {
                "Earliest observed unit failure"
            } else {
                "Unit failure"
            };
            writeln!(out, "{label}: {}", text(&unit))?;
            units.insert(unit);
        } else {
            errors.push((
                entry.time,
                crate::investigation::error_phrase(&entry.message).unwrap_or(OTHER_ERROR),
            ));
        }
        writeln!(out, "  | {} {}", entry.time, text(&entry.message))?;
    }
    if units.is_empty() {
        writeln!(out, "No systemd unit failures identified in this excerpt.")?;
    }
    Ok(Excerpt {
        units,
        errors,
        partial,
        event,
    })
}
