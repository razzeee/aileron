use crate::{boot::Boot, command, terminal::Console, text};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io::{self, BufRead, Write},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
struct Transaction {
    id: u64,
    start_time: Option<i64>,
    end_time: Option<i64>,
    status: String,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    action: String,
    nevra: String,
}

fn traditional_fedora() -> bool {
    if Path::new("/run/ostree-booted").try_exists().unwrap_or(true) {
        return false;
    }
    let Ok(result) = command::run(
        Command::new("cat").arg("/etc/os-release"),
        Instant::now() + Duration::from_secs(1),
    ) else {
        return false;
    };
    result.status.success()
        && String::from_utf8_lossy(&result.stdout)
            .lines()
            .any(|line| matches!(line, "ID=fedora" | "ID=\"fedora\"" | "ID='fedora'"))
}

fn history() -> Result<Vec<Transaction>, String> {
    let result = command::run(
        Command::new("dnf5")
            .args([
                "--cacheonly",
                "--no-plugins",
                "history",
                "info",
                "--json",
                "last-4..last",
            ])
            .env("DNF5_PLUGINS_DIR", "")
            .env("LC_ALL", "C"),
        Instant::now() + Duration::from_secs(3),
    )
    .map_err(|e| e.to_string())?;
    if !result.status.success() {
        return Err(result.status.to_string());
    }
    let records: Vec<Transaction> =
        serde_json::from_slice(&result.stdout).map_err(|_| "Invalid DNF5 history.")?;
    if records.is_empty() || records.len() > 5 {
        return Err("Missing or unexpected transaction records.".into());
    }
    Ok(records)
}

fn first_record(boot: &Boot) -> Option<DateTime<Utc>> {
    let mut fields = boot.dates.split_whitespace();
    fields.next()?;
    let date = format!("{} {}", fields.next()?, fields.next()?);
    NaiveDateTime::parse_from_str(&date, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|t| t.and_utc())
}

pub fn compare(
    input: &mut impl BufRead,
    out: &mut Console,
    working: Option<&Boot>,
    affected: &Boot,
    event: DateTime<Utc>,
    units: &BTreeSet<String>,
    ids: &mut Vec<u64>,
) -> io::Result<bool> {
    writeln!(
        out,
        "Check the local Fedora edition and read up to 5 recent DNF5 transactions offline. The 64 KiB limit includes user and command details."
    )?;
    let reply = out.ask(input, "Allow package history access? [y/N]")?;
    if !matches!(reply.as_deref(), Some("y" | "Y" | "yes" | "Yes")) {
        writeln!(out, "Declined. No package history read.")?;
        return Ok(false);
    }
    if !traditional_fedora() {
        writeln!(
            out,
            "Package comparison requires traditional Fedora. No DNF5 history read."
        )?;
        return Ok(false);
    }
    let since = working.and_then(first_record);
    if first_record(affected).is_none_or(|start| {
        start > event
            || working.is_some_and(|boot| {
                boot.offset >= affected.offset || since.is_none_or(|s| s >= start)
            })
    }) {
        writeln!(
            out,
            "Boot order or timestamps disagree. Check the clock and boot IDs before comparing changes."
        )?;
        return Ok(false);
    }
    let transactions = match history() {
        Ok(history) => history,
        Err(e) => {
            writeln!(out, "DNF5 history unavailable: {}", text(&e))?;
            return Ok(false);
        }
    };
    writeln!(
        out,
        "Local DNF5 history for boot {} event at {event}:",
        affected.offset
    )?;
    if let Some(start) = since {
        writeln!(out, "Since the first working boot record at {start}.")?;
    }
    let mut complete = true;
    let mut shown = false;
    let timestamp = |seconds| DateTime::from_timestamp(seconds, 0).filter(|_| seconds > 0);
    for transaction in transactions {
        let start = transaction.start_time.and_then(timestamp);
        let end = transaction.end_time.and_then(timestamp);
        let id = transaction.id;
        if matches!((start,end), (Some(a),Some(b)) if a > b) {
            writeln!(
                out,
                "Transaction {id} ends before it starts. Check the clock. Timing is uncertain."
            )?;
            complete = false;
            continue;
        }
        if start.is_some_and(|t| t > event) || since.zip(end).is_some_and(|(s, e)| e < s) {
            continue;
        }
        shown = true;
        ids.push(id);
        write!(out, "Transaction {id} ({})", text(&transaction.status))?;
        if let Some(start) = start {
            write!(out, ", started {start}")?;
        }
        if let Some(end) = end {
            write!(out, ", ended {end}")?;
        }
        writeln!(out)?;
        if transaction.status != "Ok" || start.is_none() || end.is_none_or(|t| t >= event) {
            writeln!(
                out,
                "  Incomplete evidence: completion unknown at the event. Listed actions may not have taken effect."
            )?;
            complete = false;
        }
        for package in transaction.packages {
            write!(out, "  {} {}", text(&package.action), text(&package.nevra))?;
            if let Some((name, _)) = package
                .nevra
                .rsplit_once('-')
                .and_then(|(nv, _)| nv.rsplit_once('-'))
                && units.contains(&format!("{name}.service"))
            {
                write!(out, " (name matches failed {}.service)", text(name))?;
            }
            writeln!(out)?;
        }
    }
    if !shown {
        writeln!(out, "No transactions could be placed in this interval.")?;
    }
    writeln!(
        out,
        "Older transactions may be missing. Check current package ownership with rpm -qf on the unit file. Compare the unit's journal messages across boots."
    )?;
    Ok(complete)
}
