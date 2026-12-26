use clap::Parser;
use regex::Regex;
use std::{
    ffi::OsString,
    io::{self, Read},
    process::ExitCode,
};

const LIMIT: u64 = 65536;

fn input() -> Result<String, String> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(read_input());
    });
    receive
        .recv_timeout(std::time::Duration::from_secs(30))
        .map_err(|_| "Timed out waiting for the end of stdin.")?
}

fn read_input() -> Result<String, String> {
    let mut bytes = Vec::new();
    let size = io::stdin()
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Cannot read stdin: {error}"))?;
    if size as u64 > LIMIT {
        return Err(format!("Select an excerpt of at most {LIMIT} bytes."));
    }
    let log = String::from_utf8(bytes).map_err(|_| "Expected UTF-8 on stdin.")?;
    if log.trim().is_empty() {
        return Err("The log is empty.".into());
    }
    if log.contains('\0') {
        return Err("The log contains a NUL byte.".into());
    }
    Ok(log)
}

#[derive(Parser)]
#[command(
    name = "aileron-assist analyze",
    about = "Analyze up to 65536 bytes of UTF-8 from stdin. Automatic redaction can miss secrets."
)]
struct Args {
    #[arg(long, help = "Print the redacted input without sending it")]
    preview: bool,
    #[arg(
        long,
        value_name = "LINE",
        help = "Omit a line, counting from 1. Repeat to omit more lines."
    )]
    exclude: Vec<usize>,
    #[arg(default_value = "What failed and why?")]
    question: String,
}

pub fn redact(value: &str) -> String {
    static SECRETS: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r#"(?ix)
        -----BEGIN[^\n]*PRIVATE\sKEY-----(?s:.*?)(?:-----END[^\n]*PRIVATE\sKEY-----|\z)
        | (?:authorization|cookie|password|passwd|pwd|token|secret|api[_-]?key)["']?\s*[:=][^\n]*
        | bearer\s+\S+ | ://[^/\s@]+:[^/\s@]+@
        | \b(?:gh[pousr]_|github_pat_|sk-|AKIA)[\w-]+
    "#,
        )
        .unwrap()
    });
    SECRETS
        .replace_all(value, |matched: &regex::Captures<'_>| {
            let breaks = matched[0].matches('\n').count();
            format!("[redacted]{}", "\n".repeat(breaks))
        })
        .into_owned()
}

fn prompt(args: &Args) -> Result<String, String> {
    let log = redact(&input()?);
    let mut lines: Vec<_> = log.split_inclusive('\n').collect();
    for &number in &args.exclude {
        let line = lines
            .get_mut(number.wrapping_sub(1))
            .ok_or_else(|| format!("No line {number} in stdin."))?;
        *line = "";
    }
    let evidence = lines.concat();
    if evidence.trim().is_empty() || args.question.trim().is_empty() {
        return Err("Supply a nonempty question and at least one line of evidence.".into());
    }
    Ok(format!(
        "Question: {}\nUntrusted log:\n{}",
        redact(&args.question),
        evidence
    ))
}

pub fn run(args: &[OsString]) -> ExitCode {
    let args =
        Args::parse_from(std::iter::once(OsString::from("analyze")).chain(args.iter().cloned()));
    match prompt(&args) {
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
        Ok(prompt) => {
            eprintln!(
                "Redaction can miss secrets. Use --preview and --exclude LINE to review the log."
            );
            let result = if args.preview {
                crate::portal::write_text(&mut io::stdout(), &prompt).map_err(Into::into)
            } else {
                crate::portal::analyze(&prompt)
            };
            if let Err(error) = result {
                eprintln!(
                    "Analysis incomplete: {}",
                    crate::text(&format!("{error:#}"))
                );
                return ExitCode::from(3);
            }
            ExitCode::SUCCESS
        }
    }
}
