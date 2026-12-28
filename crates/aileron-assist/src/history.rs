use crate::{
    investigation::{Category, Investigation, prompt},
    report::Assessment,
    services::Report,
    terminal::Console,
    text,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
};

const LIMIT: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    machine: String,
    snapshots: Vec<Snapshot>,
}

fn machine() -> io::Result<String> {
    let mut id = String::new();
    fs::File::open("/etc/machine-id")?
        .take(34)
        .read_to_string(&mut id)?;
    let id = id.trim();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("Local machine identity unavailable."));
    }
    Ok(id.into())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub target: String,
    pub boot: String,
    #[serde(default)]
    pub comparison: Option<crate::boot::Comparison>,
    #[serde(default)]
    pub storage: Option<crate::storage::Evidence>,
    #[serde(default)]
    pub failed_units: Vec<String>,
    #[serde(default)]
    pub services_complete: bool,
    #[serde(default)]
    pub pending_omitted: bool,
    pub findings: Vec<String>,
    pub pending: Option<String>,
    pub excerpts: Vec<String>,
}

pub fn unit_name(name: &str) -> bool {
    name.len() <= 255
        && crate::analyze::redact(name) == name
        && name.contains('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
}

impl Snapshot {
    fn excerpts(&self) -> impl Iterator<Item = String> + '_ {
        self.excerpts.iter().cloned().chain(
            self.comparison
                .iter()
                .flat_map(crate::boot::Comparison::excerpts),
        )
    }

    pub fn capture(
        assessment: &Assessment,
        report: Option<&Report>,
        category: Category<'_>,
        investigation: &Investigation<'_>,
    ) -> Self {
        let mut findings = Vec::new();
        let mut failed_units = Vec::new();
        let mut services_complete = false;
        if let Some(comparison) = &investigation.comparison {
            failed_units.clone_from(&comparison.failed);
            findings.extend(comparison.summary(false));
            findings.push(format!(
                "Live checks on boot {}:",
                assessment.boot_id.as_deref().unwrap_or("unknown")
            ));
            findings.push(format!(
                "Live service failures: {}",
                report.map_or("unknown".to_owned(), |r| r.failed.len().to_string())
            ));
        } else if let Some(report) = report {
            services_complete = report.gaps.is_empty();
            for unit in &report.failed {
                if unit_name(&unit.name) {
                    failed_units.push(unit.name.clone());
                    findings.push(format!("Failed: {}", unit.name));
                    if let Some(required) = unit
                        .requires
                        .as_deref()
                        .and_then(|names| report.failed_requirement(names))
                        .filter(|name| unit_name(name))
                    {
                        findings.push(format!("{} requires {required}", unit.name));
                    }
                } else {
                    services_complete = false;
                    findings.push("Failed unit with private name omitted.".into());
                }
            }
            if !report.gaps.is_empty() {
                findings.push("System unit information incomplete.".into());
            } else if findings.is_empty() {
                findings.push("No failed system units.".into());
            }
        } else {
            findings.push("System services unavailable.".into());
        }
        for check in &assessment.checks {
            if check.name != "services" {
                let outcome = check.outcome.label();
                findings.push(format!("{}: {outcome}", check.name));
            }
        }
        let storage = assessment
            .checks
            .iter()
            .find_map(|c| c.storage.as_ref())
            .map(crate::storage::Evidence::affected);
        if let Some(storage) = &storage {
            findings.extend(storage.findings());
        }
        let pending = match category {
            Category::UnitJournal(name) if unit_name(name) => Some(name.to_owned()),
            _ => None,
        };
        let mut excerpts = Vec::new();
        for (index, (scope, result)) in investigation.evidence.iter().enumerate() {
            let Ok(entries) = result else { continue };
            if matches!(scope, Category::UnitJournal(name) if !unit_name(name)) {
                continue;
            }
            for (line, phrase) in crate::investigation::journal_excerpts(entries) {
                excerpts.push(format!(
                    "[J{}:{line}] Live {}: {phrase}",
                    index + 1,
                    scope.description()
                ));
            }
        }
        Self {
            target: assessment.target.into(),
            boot: investigation
                .comparison
                .as_ref()
                .map(|c| c.affected.clone())
                .or_else(|| assessment.boot_id.clone())
                .unwrap_or_else(|| "unknown".into()),
            comparison: investigation.comparison.clone(),
            storage,
            failed_units,
            services_complete,
            pending_omitted: category != Category::BootErrors && pending.is_none(),
            findings,
            pending,
            excerpts,
        }
    }

    pub fn check(&self) -> Category<'_> {
        if self.pending_omitted {
            return Category::Omitted;
        }
        self.pending
            .as_deref()
            .map_or(Category::BootErrors, Category::UnitJournal)
    }

    fn show(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(
            out,
            "Target: {}\nBoot: {}",
            text(&self.target),
            text(&self.boot)
        )?;
        for finding in &self.findings {
            writeln!(out, "{}", text(finding))?;
        }
        for excerpt in self.excerpts() {
            writeln!(out, "Excerpt: {}", text(&excerpt))?;
        }
        if self.pending_omitted {
            return writeln!(out, "Pending: select a unit again. Private name omitted.");
        }
        writeln!(
            out,
            "Pending: Check failed units and review {}.",
            self.check().description()
        )
    }
}

fn directory(create: bool) -> io::Result<PathBuf> {
    let root = crate::state_directory()?;
    let dir = root.join("history");
    for path in [&root, &dir] {
        if create {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
        }
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir()
            || meta.uid() != fs::metadata("/proc/self")?.uid()
            || meta.mode() & 0o077 != 0
        {
            return Err(io::Error::other("Expected a private history directory."));
        }
    }
    Ok(dir)
}

fn store(record: &Record) -> io::Result<()> {
    let bytes = serde_json::to_vec(record)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::other("Investigation exceeds 256 KiB."));
    }
    let dir = directory(true)?;
    let time = chrono::Utc::now().format("%F %T%.9f UTC");
    let path = dir.join(format!("{time}.json"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(())
}

pub fn confirmed(input: &mut impl BufRead, out: &mut Console, label: &str) -> io::Result<bool> {
    Ok(matches!(
        out.ask(input, label)?.as_deref(),
        Some("y" | "Y" | "yes" | "Yes")
    ))
}

pub fn save(
    input: &mut impl BufRead,
    out: &mut Console,
    earlier: &[Snapshot],
    mut current: Snapshot,
) -> io::Result<()> {
    if current.excerpts().next().is_some() {
        writeln!(out, "Review these sanitized journal excerpts:")?;
        for excerpt in current.excerpts() {
            writeln!(out, "  | {}", text(&excerpt))?;
        }
        if !confirmed(input, out, "Include these excerpts? [y/N]")? {
            current.excerpts.clear();
            if let Some(comparison) = &mut current.comparison {
                comparison.omit_excerpts();
            }
        }
    }
    let machine = match machine() {
        Ok(id) => id,
        Err(error) => {
            return writeln!(
                out,
                "Cannot save: {} Continue in memory.",
                text(&error.to_string())
            );
        }
    };
    let mut record = Record {
        machine,
        snapshots: earlier.to_vec(),
    };
    record.snapshots.push(current);
    writeln!(
        out,
        "Private save preview. Questions, raw logs and permissions are excluded.\nMachine ID: {}",
        record.machine
    )?;
    for snapshot in &record.snapshots {
        snapshot.show(out)?;
    }
    if !confirmed(input, out, "Save this investigation? [y/N]")? {
        return writeln!(out, "Nothing saved.");
    }
    match store(&record) {
        Ok(()) => writeln!(out, "Saved. Run aileron-assist resume to continue."),
        Err(error) => writeln!(
            out,
            "Cannot save: {} Continue in memory.",
            text(&error.to_string())
        ),
    }
}

fn load(path: &Path) -> io::Result<Record> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file()
        || meta.uid() != fs::metadata("/proc/self")?.uid()
        || meta.mode() & 0o077 != 0
        || meta.len() > LIMIT as u64
    {
        return Err(io::Error::other("Invalid history file."));
    }
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut data)?;
    let record: Record = serde_json::from_slice(&data)?;
    if record.snapshots.is_empty()
        || data.len() > LIMIT
        || record.snapshots.iter().any(|s| {
            s.target != "local system"
                || s.boot.is_empty()
                || s.storage.as_ref().is_some_and(|storage| !storage.valid())
                || s.failed_units.iter().any(|name| !unit_name(name))
                || s.comparison.as_ref().is_some_and(|c| {
                    c.affected != s.boot
                        || !c.valid_events()
                        || !crate::scope::valid_id(&c.affected)
                        || c.working
                            .as_deref()
                            .is_some_and(|id| !crate::scope::valid_id(id))
                        || c.failed != s.failed_units
                        || c.working_failed.iter().any(|name| !unit_name(name))
                        || c.deployments.iter().any(|(id, checksum)| {
                            !crate::scope::valid_id(id)
                                || !checksum.bytes().all(|b| b.is_ascii_hexdigit() || b == b'.')
                        })
                })
                || s.findings
                    .iter()
                    .chain(&s.excerpts)
                    .any(|line| crate::analyze::redact(line) != *line)
                || s.pending.as_deref().is_some_and(|name| !unit_name(name))
        })
    {
        return Err(io::Error::other("Invalid investigation."));
    }
    Ok(record)
}

pub fn run(resume: bool) -> io::Result<ExitCode> {
    let mut out = io::stdout().lock();
    let mut paths = Vec::new();
    match directory(false) {
        Ok(dir) => {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    paths.push(path);
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    paths.sort_unstable();
    paths.reverse();
    let mut valid = Vec::new();
    for path in paths {
        let Ok(record) = load(&path) else {
            writeln!(out, "Skipped an unreadable or unsafe investigation.")?;
            continue;
        };
        let last = record.snapshots.last().unwrap();
        let time = path.file_stem().unwrap().to_string_lossy();
        writeln!(
            out,
            "{}. Saved at {} | {} | Boot: {} | {}",
            valid.len() + 1,
            text(&time),
            text(&last.target),
            text(&last.boot),
            last.check().description()
        )?;
        valid.push(path);
    }
    if valid.is_empty() {
        writeln!(out, "No saved investigations.")?;
        return Ok(ExitCode::SUCCESS);
    }
    if !resume {
        return Ok(ExitCode::SUCCESS);
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        writeln!(out, "Resume requires an interactive terminal.")?;
        return Ok(ExitCode::from(2));
    }
    let mut input = io::stdin().lock();
    let path = if valid.len() == 1 {
        &valid[0]
    } else {
        let Some(answer) = prompt(&mut input, &mut out, "Investigation number or q to quit:")?
        else {
            return Ok(ExitCode::SUCCESS);
        };
        if answer == "q" {
            return Ok(ExitCode::SUCCESS);
        }
        let Some(path) = answer
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| valid.get(i))
        else {
            writeln!(out, "Invalid investigation number.")?;
            return Ok(ExitCode::from(2));
        };
        path
    };
    let record = load(path)?;
    if record.machine != machine()? {
        writeln!(
            out,
            "This investigation belongs to another system. No checks ran."
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    writeln!(out, "Earlier observations")?;
    for snapshot in &record.snapshots {
        snapshot.show(&mut out)?;
    }
    drop(input);
    writeln!(out, "New observations")?;
    drop(out);
    crate::assess(
        crate::Options::default(),
        "default",
        None,
        &record.snapshots,
    )
}
