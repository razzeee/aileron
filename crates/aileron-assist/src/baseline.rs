use std::{
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

fn directory() -> io::Result<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".local/state"))
        })
        .map(|path| path.join("aileron-assist"))
        .ok_or_else(|| io::Error::other("Set XDG_STATE_HOME or HOME to an absolute path."))
}

fn read(path: impl AsRef<Path>) -> io::Result<String> {
    let mut value = String::new();
    fs::File::open(path)?
        .take(1025)
        .read_to_string(&mut value)?;
    if value.len() > 1024 || value.trim().is_empty() {
        return Err(io::Error::other("Empty or oversized record."));
    }
    Ok(value.trim().to_owned())
}

fn failures() -> io::Result<String> {
    let report = crate::services::check().map_err(io::Error::other)?;
    if !report.gaps.is_empty() {
        return Err(io::Error::other("Incomplete system unit information."));
    }
    Ok(report.failed.len().to_string())
}

pub fn run(action: &str) -> ExitCode {
    match execute(action, io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "Cannot {action} baseline: {}",
                crate::text(&error.to_string())
            );
            ExitCode::from(3)
        }
    }
}

fn execute(action: &str, mut out: impl Write) -> io::Result<()> {
    let dir = directory()?;
    let file = dir.join("baseline");
    if action == "save" {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
    }
    let owner = fs::metadata("/proc/self")?.uid();
    let storage = fs::symlink_metadata(&dir).map_err(storage_error)?;
    if !storage.is_dir() || storage.uid() != owner || storage.mode() & 0o022 != 0 {
        return Err(io::Error::other("Unsafe baseline directory."));
    }
    if action == "remove" {
        fs::remove_file(file)?;
        return writeln!(out, "Removed baseline.");
    }
    let machine = read("/etc/machine-id")?;
    if machine.len() != 32 || !machine.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(io::Error::other("Local machine identity unavailable."));
    }
    let boot = read("/proc/sys/kernel/random/boot_id").unwrap_or_else(|_| "unknown".into());
    let kernel = || read("/proc/sys/kernel/osrelease");
    if action == "save" {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let record = format!(
            "{machine}\n{time}\n{boot}\n{}\n{}\n",
            kernel()?,
            failures()?
        );
        let pending = dir.join(format!(".baseline-{}", std::process::id()));
        let mut snapshot = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        if let Err(error) = snapshot
            .write_all(record.as_bytes())
            .and_then(|()| snapshot.sync_all())
            .and_then(|()| fs::rename(&pending, file))
        {
            let _ = fs::remove_file(pending);
            return Err(error);
        }
        return writeln!(
            out,
            "Saved local kernel release and failed system unit count."
        );
    }

    let metadata = fs::symlink_metadata(&file).map_err(storage_error)?;
    if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::other("Expected a private baseline file."));
    }
    let record = read(file)?;
    let fields = record.lines().collect::<Vec<_>>();
    let [target, time, saved_boot, release, count] = fields.as_slice() else {
        return Err(io::Error::other("Corrupt baseline."));
    };
    if target.len() != 32
        || !target.bytes().all(|c| c.is_ascii_hexdigit())
        || time.parse::<u64>().is_err()
        || saved_boot.is_empty()
        || release.is_empty()
        || fields
            .iter()
            .any(|field| field.chars().any(char::is_control))
        || count.parse::<u32>().is_err()
    {
        return Err(io::Error::other("Corrupt baseline."));
    }
    if *target != machine {
        return Err(io::Error::other(
            "Target mismatch. The baseline belongs to another system.",
        ));
    }
    writeln!(
        out,
        "Target: local system\nSaved: {time} (Unix seconds)\nSaved boot: {saved_boot}\nBoot: {}",
        crate::text(&boot)
    )?;
    let mut incomplete = false;
    for (name, old, current) in [
        ("kernel", *release, kernel()),
        ("failed system units", *count, failures()),
    ] {
        let current = match current {
            Ok(value) => crate::text(&value),
            Err(error) => {
                incomplete = true;
                writeln!(
                    out,
                    "Unavailable: {name}: {}",
                    crate::text(&error.to_string())
                )?;
                continue;
            }
        };
        if current == old {
            writeln!(out, "Unchanged: {name}: {old}")?;
        } else {
            writeln!(out, "Changed: {name}: {old} to {current}")?;
        }
    }
    if incomplete {
        return Err(io::Error::other("Comparison incomplete."));
    }
    Ok(())
}

fn storage_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        io::Error::other("No saved baseline. Run baseline save first.")
    } else {
        error
    }
}
