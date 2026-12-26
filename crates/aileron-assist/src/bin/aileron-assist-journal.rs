#[path = "../command.rs"]
mod command;
#[path = "../scope.rs"]
mod scope;
use scope::{START_FAILED, UNIT_FAILED, valid_id, valid_service};
use std::{
    env,
    io::{self, Write},
    process::{Command, ExitCode},
    time::{Duration, Instant},
};

fn authorized(line: &str, id: &str, filters: &[&str]) -> bool {
    let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    if row["_BOOT_ID"] != id || !row["MESSAGE"].is_string() {
        return false;
    }
    let error = matches!(row["PRIORITY"].as_str(), Some("0" | "1" | "2" | "3"));
    match filters {
        ["unit", name] => row["_SYSTEMD_UNIT"] == *name,
        ["errors"] => error,
        ["failures"] => {
            error
                || (row["_PID"] == "1"
                    && matches!(row["MESSAGE_ID"].as_str(), Some(START_FAILED | UNIT_FAILED)))
        }
        _ => false,
    }
}

fn main() -> ExitCode {
    let Ok(args) = env::args_os()
        .skip(1)
        .map(|a| a.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        return ExitCode::from(2);
    };
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let Some((&id, filters)) = args.split_first().filter(|(id, _)| valid_id(id)) else {
        return ExitCode::from(2);
    };
    let mut journal = Command::new("/usr/bin/journalctl");
    journal
        .env_clear()
        .env("LC_ALL", "C")
        .current_dir("/")
        .args([
            "--system",
            "--quiet",
            "--no-pager",
            "--lines=20",
            "--output=json",
            "--output-fields=MESSAGE,_PID,MESSAGE_ID,UNIT,_BOOT_ID,PRIORITY,_SYSTEMD_UNIT",
        ])
        .arg(format!("--boot={id}"));
    match filters {
        ["errors"] => journal.arg("--priority=err"),
        ["failures"] => journal.args(scope::failure_filters()),
        ["unit", name] if valid_service(name) => journal.arg(format!("_SYSTEMD_UNIT={name}")),
        _ => return ExitCode::from(2),
    };
    let Ok(output) = command::run(&mut journal, Instant::now() + Duration::from_secs(2)) else {
        return ExitCode::FAILURE;
    };
    let Ok(rows) = String::from_utf8(output.stdout) else {
        return ExitCode::FAILURE;
    };
    if !output.status.success()
        || !output.stderr.is_empty()
        || rows.is_empty()
        || rows.lines().count() > 20
        || !rows.lines().all(|line| authorized(line, id, filters))
    {
        return ExitCode::FAILURE;
    }
    match io::stdout().write_all(rows.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[test]
fn protected_records_must_match_the_authorized_boot_and_filter() {
    let id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let row = r#"{"_BOOT_ID":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","MESSAGE":"service ready","_SYSTEMD_UNIT":"gdm.service","PRIORITY":"6"}"#;
    assert!(authorized(row, id, &["unit", "gdm.service"]));
    assert!(!authorized(row, id, &["unit", "dbus.service"]));
    assert!(!authorized(
        row,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &["unit", "gdm.service"]
    ));
    assert!(!authorized(row, id, &["errors"]));
    assert!(!authorized(row, id, &["failures"]));
}
