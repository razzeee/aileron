use crossterm::{
    cursor::MoveTo,
    event::{self, Event, KeyCode, KeyModifiers},
    execute, queue,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthChar;

pub struct Console {
    stdout: io::StdoutLock<'static>,
    screen: Option<Vec<u8>>,
    findings: Option<usize>,
    stopped: bool,
}

impl Write for Console {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.screen {
            Some(contents) => contents.write(buf),
            None => self.stdout.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(contents) = &self.screen {
            let (width, height) = terminal::size()?;
            let transcript = String::from_utf8_lossy(contents);
            let rows = wrap(&transcript, width.saturating_sub(1).max(2).into());
            let start = rows.len().saturating_sub(height.saturating_sub(1).into());
            queue!(self.stdout, MoveTo(0, 0), Clear(ClearType::All))?;
            for (index, row) in rows[start..].iter().enumerate() {
                queue!(self.stdout, MoveTo(0, index as u16))?;
                write!(self.stdout, "{row}")?;
            }
            queue!(self.stdout, MoveTo(0, height.saturating_sub(1)))?;
            write!(self.stdout, "Esc: stop")?;
        }
        self.stdout.flush()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        if self.screen.is_some() {
            let _ = execute!(self.stdout, LeaveAlternateScreen);
            let _ = terminal::disable_raw_mode();
        }
    }
}

fn wrap(text: &str, width: usize) -> Vec<&str> {
    let mut rows = Vec::new();
    for mut line in text.lines() {
        while !line.is_empty() {
            let mut cells = 0;
            let split = line.char_indices().find(|&(_, ch)| {
                cells += ch.width().unwrap_or(0);
                cells > width
            });
            let Some((at, _)) = split else { break };
            let at = line[..at]
                .rfind(' ')
                .filter(|&i| i >= at / 2)
                .map_or(at, |i| i + 1);
            rows.push(&line[..at]);
            line = &line[at..];
        }
        rows.push(line);
    }
    rows
}

impl Console {
    pub fn plain() -> Self {
        Self {
            stdout: io::stdout().lock(),
            screen: None,
            findings: None,
            stopped: false,
        }
    }

    pub fn new(full_screen: bool) -> io::Result<Self> {
        let mut console = Self::plain();
        if full_screen && io::stdin().is_terminal() && console.stdout.is_terminal() {
            terminal::enable_raw_mode()?;
            console.screen = Some(Vec::new());
            execute!(console.stdout, EnterAlternateScreen)?;
        }
        Ok(console)
    }

    pub fn authorize(&mut self, command: &mut Command) -> io::Result<Output> {
        self.authorize_until(command, Instant::now() + Duration::from_secs(60))
    }

    fn authorize_until(&mut self, command: &mut Command, deadline: Instant) -> io::Result<Output> {
        use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
        writeln!(self, "System authorization. Press Ctrl+C to cancel.")?;
        self.flush()?;
        let interrupted = Arc::new(AtomicBool::new(false));
        if self.screen.is_some() {
            execute!(self.stdout, LeaveAlternateScreen)?;
            terminal::disable_raw_mode()?;
        }
        let result = (|| {
            let saved = tcgetattr(io::stdin())?;
            let signal =
                signal_hook::flag::register(signal_hook::consts::SIGINT, interrupted.clone())?;
            let result = crate::command::run_until(command, deadline, Stdio::inherit(), || {
                Ok(interrupted.load(Ordering::Relaxed))
            });
            signal_hook::low_level::unregister(signal);
            tcsetattr(io::stdin(), OptionalActions::Flush, &saved)?;
            result
        })();
        if self.screen.is_some() {
            terminal::enable_raw_mode()?;
            execute!(self.stdout, EnterAlternateScreen)?;
        }
        self.stopped = interrupted.load(Ordering::Relaxed);
        result
    }

    pub fn journal(&mut self, command: &mut Command) -> io::Result<Output> {
        self.stopped = false;
        if self.screen.is_some() {
            execute!(
                self.stdout,
                MoveTo(0, 0),
                Clear(ClearType::All),
                crossterm::style::Print("Reading journal. Esc: stop")
            )?;
        }
        crate::command::run_until(
            command,
            Instant::now() + Duration::from_secs(2),
            Stdio::piped(),
            || {
                self.stopped = self.screen.is_some() && Self::cancelled()?;
                Ok(self.stopped)
            },
        )
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    pub fn interrupt(&self) -> impl Future<Output = io::Result<()>> + use<> {
        let screen = self.screen.is_some();
        async move {
            if !screen {
                return tokio::signal::ctrl_c().await;
            }
            while !Self::cancelled()? {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(())
        }
    }

    fn cancelled() -> io::Result<bool> {
        if event::poll(Duration::ZERO)?
            && let Event::Key(key) = event::read()?
        {
            return Ok(key.code == KeyCode::Esc
                || (key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL)));
        }
        Ok(false)
    }

    pub fn menu(&mut self, input: &mut impl BufRead, label: &str) -> io::Result<Option<String>> {
        if let Some(contents) = &self.screen {
            self.findings.get_or_insert(contents.len());
        }
        let answer = self.ask(input, label)?;
        if let (Some(contents), Some(findings)) = (&mut self.screen, self.findings) {
            contents.truncate(findings);
        }
        Ok(answer)
    }

    pub fn ask(&mut self, input: &mut impl BufRead, label: &str) -> io::Result<Option<String>> {
        let Some(contents) = &self.screen else {
            return crate::investigation::prompt(input, self, label);
        };
        let transcript = String::from_utf8_lossy(contents);
        let mut answer = String::new();
        let mut position = None;
        'draw: loop {
            let size = terminal::size()?;
            let width = usize::from(size.0.saturating_sub(1).max(2));
            let height = usize::from(size.1);
            let rows = wrap(&transcript, width);
            let prompt = format!("{label} {answer}");
            let footer = wrap(&prompt, width);
            let page = height.saturating_sub(footer.len().min(3) + 1).max(1);
            let last = rows.len().saturating_sub(page);
            let offset = position.unwrap_or(last).min(last);
            let out = &mut self.stdout;
            queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
            for (index, row) in rows.iter().skip(offset).take(page).enumerate() {
                queue!(out, MoveTo(0, index as u16))?;
                write!(out, "{row}")?;
            }
            queue!(out, MoveTo(0, page as u16))?;
            let hint = format!(
                "Lines {}-{} of {}  Up/Down PgUp/PgDn Home/End  Esc: findings  Enter: send",
                offset + 1,
                (offset + page).min(rows.len()),
                rows.len()
            );
            write!(out, "{}", wrap(&hint, width)[0])?;
            for (index, row) in footer
                .iter()
                .skip(footer.len().saturating_sub(3))
                .enumerate()
            {
                queue!(out, MoveTo(0, (page + 1 + index) as u16))?;
                write!(out, "{row}")?;
            }
            out.flush()?;
            while !event::poll(Duration::from_millis(200))? {
                if terminal::size()? != size {
                    continue 'draw;
                }
            }
            let Event::Key(key) = event::read()? else {
                continue;
            };
            match key.code {
                KeyCode::Up => position = Some(offset.saturating_sub(1)),
                KeyCode::Down => position = Some(offset + 1),
                KeyCode::PageUp => position = Some(offset.saturating_sub(page)),
                KeyCode::PageDown => position = Some(offset + page),
                KeyCode::Home => position = Some(0),
                KeyCode::End => position = None,
                KeyCode::Esc => return Ok(Some(String::new())),
                KeyCode::Enter => return Ok(Some(answer.trim().to_owned())),
                KeyCode::Backspace => {
                    answer.pop();
                }
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(None);
                }
                KeyCode::Char(ch) if !ch.is_control() => {
                    if answer.len() + ch.len_utf8() > 4096 {
                        return Err(io::Error::other("Answer exceeds 4096 bytes."));
                    }
                    answer.push(ch);
                }
                _ => {}
            }
        }
    }
}

#[test]
fn authorization_restores_echo_and_screen_on_timeout_and_interrupt() {
    if std::env::var_os("ASSIST_TEST_AUTH_TTY").is_some() {
        let mut console = Console::new(true).unwrap();
        for (command, kind) in [
            ("stty -echo <&2; exec sleep 10", io::ErrorKind::TimedOut),
            (
                "stty -echo <&2; kill -INT \"$PPID\"; exec sleep 10",
                io::ErrorKind::Interrupted,
            ),
        ] {
            let err = console
                .authorize_until(
                    Command::new("sh").args(["-c", command]),
                    Instant::now() + Duration::from_millis(500),
                )
                .unwrap_err();
            assert_eq!(err.kind(), kind);
            assert!(terminal::is_raw_mode_enabled().unwrap());
        }
        return;
    }
    let status = Command::new("python3").args(["-c", r#"
import os, subprocess, sys, termios
master, slave = os.openpty()
termios.tcsetwinsize(slave, (24,80))
before = termios.tcgetattr(slave)
subprocess.run([sys.argv[1], 'authorization_restores_echo', '--nocapture'],
               stdin=slave, stdout=slave, stderr=slave, check=True, timeout=4, start_new_session=True)
assert termios.tcgetattr(slave) == before
"#]).arg(std::env::current_exe().unwrap()).env("ASSIST_TEST_AUTH_TTY","1").status().unwrap();
    assert!(status.success());
}
