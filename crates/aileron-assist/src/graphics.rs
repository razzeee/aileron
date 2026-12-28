use crate::{
    Options,
    boot::{self, Boot, Entry},
    report,
    terminal::Console,
    text,
};
use std::{
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

pub fn run(options: Options) -> io::Result<ExitCode> {
    let mut out = Console::plain();
    if options.json || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        let skipped = report::Check::skipped(
            "graphics",
            "Run aileron-assist check graphics in a terminal to select boots and approve journal access.",
        );
        return report::write_for_boot(&mut out, vec![skipped], options.json, options.ai(), None)
            .map(|a| a.status());
    }
    interactive(&mut out)
}

pub fn interactive(out: &mut Console) -> io::Result<ExitCode> {
    boot::with_boots(
        None,
        &mut io::stdin().lock(),
        out,
        "Read up to 20 recent system journal entries per category per selected boot: kernel version, graphics modules and display manager startup. Messages may be private.",
        compare,
    )
}

fn excerpt(
    label: &str,
    entries: Result<Vec<Entry>, String>,
    out: &mut Console,
) -> io::Result<Vec<Entry>> {
    writeln!(out, "{label}:")?;
    let entries = match entries {
        Ok(entries) => entries,
        Err(reason) => {
            writeln!(out, "Unavailable: {}", text(&reason))?;
            return Ok(vec![]);
        }
    };
    if entries.len() == 20 {
        writeln!(
            out,
            "Reached the 20-entry limit. Earlier entries may be missing."
        )?;
    }
    for entry in &entries {
        writeln!(out, "  | {} {}", entry.time, text(&entry.message))?;
    }
    Ok(entries)
}

struct Startup {
    kernel: Vec<Entry>,
    modules: Vec<Entry>,
    manager: Vec<Entry>,
}

impl Startup {
    fn incomplete(&self) -> bool {
        [&self.kernel, &self.modules, &self.manager]
            .iter()
            .any(|rows| rows.is_empty() || rows.len() == 20)
    }

    fn diagnose(&self, out: &mut impl Write, id: &str) -> io::Result<ExitCode> {
        let initialized = self
            .modules
            .iter()
            .filter(|e| e.message.contains("[drm] Initialized "))
            .map(|e| e.time)
            .min();
        let failed = self.manager.iter().find_map(|e| {
            let unit = e.failed_unit.as_deref()?;
            matches!(
                unit,
                "gdm.service" | "sddm.service" | "lightdm.service" | "display-manager.service"
            )
            .then_some((e.time, unit))
        });
        let missing = self.modules.iter().any(|e| {
            e.message.contains("Module ")
                && e.message.contains(" not found in directory /lib/modules/")
        });
        let rejected = self.modules.iter().any(|e| {
            e.message.contains("Key was rejected by service")
                || e.message.contains("Loading of unsigned module is rejected")
        });
        if missing && rejected || (missing || rejected) && initialized.is_some() {
            writeln!(
                out,
                "Conflicting module events. Cannot distinguish a retry from different drivers. Compare the module names and timestamps with journalctl -b {id} -k."
            )?;
            return Ok(ExitCode::FAILURE);
        }
        if missing {
            writeln!(
                out,
                "Missing graphics module: the affected boot's loader could not find the module. Check installed files with modinfo -k KERNEL MODULE using the release and module above."
            )?;
            return Ok(ExitCode::FAILURE);
        }
        if rejected {
            writeln!(
                out,
                "Signature rejection: the affected boot refused the module key. Check the installed signer with modinfo -F signer -k KERNEL MODULE using the release and module above."
            )?;
            return Ok(ExitCode::FAILURE);
        }
        if let Some((failure_time, unit)) = failed {
            if initialized.is_some_and(|time| time < failure_time) {
                writeln!(
                    out,
                    "Display manager failed after graphics driver initialization. Check the login service for a desktop startup error."
                )?;
            } else {
                writeln!(
                    out,
                    "Display manager failed. Cannot distinguish a driver problem from a login service failure."
                )?;
            }
            writeln!(out, "Next: journalctl -b {id} -u {unit}")?;
            return Ok(ExitCode::FAILURE);
        }
        if initialized.is_some_and(|time| {
            self.manager
                .iter()
                .any(|e| e.time >= time && e.message.starts_with("Started "))
        }) {
            writeln!(
                out,
                "The graphics driver initialized and the display manager started. This does not confirm a working desktop."
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        writeln!(
            out,
            "Cannot distinguish a missing module, signature rejection or desktop failure. Check kernel messages with journalctl -b {id} -k."
        )?;
        Ok(ExitCode::from(3))
    }
}

fn show(out: &mut Console, role: &str, boot: &Boot) -> io::Result<Startup> {
    writeln!(out, "{role} journal: {}", boot.id)?;
    let kernel = excerpt(
        "Kernel",
        boot.filtered_entries(&["_TRANSPORT=kernel"], Some("^Linux version "), out),
        out,
    )?;
    let sources = [
        "_TRANSPORT=kernel",
        "+",
        "SYSLOG_IDENTIFIER=modprobe",
        "+",
        "_COMM=modprobe",
        "+",
        "_SYSTEMD_UNIT=systemd-modules-load.service",
    ];
    let events = concat!(
        r"(?i)^(?=.*\b(nvidia(?:[_-](?:drm|modeset|uvm))?|amdgpu|nouveau|i915|xe|radeon)\b)",
        r".*(not found|rejected|verification|failed|initialized|loaded)"
    );
    let modules = excerpt(
        "Graphics modules",
        boot.filtered_entries(&sources, Some(events), out),
        out,
    )?;
    let manager = excerpt(
        "Display manager",
        boot.entries(
            &[
                "_PID=1",
                "UNIT=gdm.service",
                "UNIT=sddm.service",
                "UNIT=lightdm.service",
                "UNIT=display-manager.service",
            ],
            out,
        ),
        out,
    )?;
    Ok(Startup {
        kernel,
        modules,
        manager,
    })
}

fn compare(out: &mut Console, affected: &Boot, working: Option<&Boot>) -> io::Result<ExitCode> {
    let current = show(out, "Affected", affected)?;
    let previous = working.map(|boot| show(out, "Working", boot)).transpose()?;
    writeln!(
        out,
        "Affected boot assessment: A kernel change alone cannot establish the cause."
    )?;
    let status = current.diagnose(out, &affected.id)?;
    if current.incomplete() || previous.is_some_and(|p| p.incomplete()) {
        writeln!(out, "Incomplete journal coverage.")?;
        if status == ExitCode::SUCCESS {
            return Ok(ExitCode::from(3));
        }
    }
    Ok(status)
}
