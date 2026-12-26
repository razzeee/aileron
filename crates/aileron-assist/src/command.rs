use std::{
    io::{self, Read},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn read(pipe: impl Read + Send + 'static, limit: u64) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .and_then(|size| {
                if size as u64 > limit {
                    Err(io::Error::other(format!(
                        "exceeded the {limit}-byte output limit"
                    )))
                } else {
                    Ok(bytes)
                }
            });
        let _ = send.send(result);
    });
    receive
}

pub fn run(command: &mut Command, deadline: Instant) -> io::Result<Output> {
    run_until(command, deadline, || Ok(false))
}

pub fn run_until(
    command: &mut Command,
    deadline: Instant,
    mut cancelled: impl FnMut() -> io::Result<bool>,
) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = read(child.stdout.take().unwrap(), 64 * 1024);
    let stderr = read(child.stderr.take().unwrap(), 4096);
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let result = (|| {
        let mut collect = |pipe: mpsc::Receiver<io::Result<Vec<u8>>>| loop {
            if cancelled()? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match pipe.recv_timeout(remaining().min(Duration::from_millis(30))) {
                Ok(bytes) => return bytes,
                Err(mpsc::RecvTimeoutError::Timeout) if !remaining().is_zero() => continue,
                Err(_) => return Err(io::ErrorKind::TimedOut.into()),
            }
        };
        let stdout = collect(stdout)?;
        let stderr = collect(stderr)?;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            if cancelled()? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if remaining().is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(remaining().min(Duration::from_millis(5)));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}
