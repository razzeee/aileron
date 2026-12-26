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
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = read(child.stdout.take().unwrap(), 64 * 1024);
    let stderr = read(child.stderr.take().unwrap(), 4096);
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let result = (|| {
        let stdout = stdout
            .recv_timeout(remaining())
            .map_err(|_| io::ErrorKind::TimedOut)??;
        let stderr = stderr
            .recv_timeout(remaining())
            .map_err(|_| io::ErrorKind::TimedOut)??;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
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
