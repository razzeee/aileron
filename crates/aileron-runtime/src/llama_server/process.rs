use std::{
    env,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    iterator::{Handle, Signals},
};
use tempfile::TempDir;

use super::transport::Transport;

pub(super) struct Server {
    child: Arc<Mutex<Child>>,
    signals: Handle,
    signal_thread: Option<JoinHandle<()>>,
    logs: Vec<JoinHandle<()>>,
    _directory: TempDir,
    pub snapshot_directory: Option<TempDir>,
    pub transport: Transport,
    pub has_vision: bool,
    pub model_name: String,
}

fn number(name: &str, default: i32, min: i32) -> Result<i32> {
    let value = match env::var(name) {
        Ok(value) => value.parse().with_context(|| format!("invalid {name}"))?,
        Err(env::VarError::NotPresent) => default,
        Err(err) => return Err(err.into()),
    };
    ensure!(value >= min, "{name} must be at least {min}");
    Ok(value)
}

fn single_render_node_vram_bytes() -> Option<u64> {
    let mut devices = std::fs::read_dir("/dev/dri").ok()?.filter_map(|entry| {
        let name = entry.ok()?.file_name();
        name.to_str()?
            .strip_prefix("renderD")?
            .parse::<u32>()
            .ok()?;
        Some(name)
    });
    let device = devices.next()?;
    if devices.next().is_some() {
        return None;
    }
    let path = Path::new("/sys/class/drm")
        .join(device)
        .join("device/mem_info_vram_total");
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|bytes| *bytes > 0)
}

fn physical_batch_size(ctx: i32, model_bytes: u64, vram_bytes: Option<u64>) -> i32 {
    let Some(vram) = vram_bytes else { return ctx };
    // Generation can prefill in pieces. Leave room for the KV cache and the
    // compute graph when weights alone occupy at least half the device.
    ctx.min(if model_bytes >= vram.div_ceil(2) {
        256
    } else {
        1024
    })
}

fn model_weight_bytes(path: &Path) -> Result<u64> {
    let Some(shard) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(crate::gguf::ShardName::parse)
        .filter(|shard| shard.total > 1)
    else {
        return Ok(path.metadata()?.len());
    };
    (1..=shard.total).try_fold(0_u64, |bytes, part| {
        let size = path
            .with_file_name(shard.installed_filename(part))
            .metadata()?
            .len();
        bytes.checked_add(size).context("GGUF shard sizes overflow")
    })
}

fn stop(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    let _ = kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn diagnostic(line: &str) -> String {
    format!("[llama-server] child: {}", line.trim_end())
}

fn drain(
    input: impl std::io::Read + Send + 'static,
    allocation_failed: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        forward_diagnostics(input, |line| {
            if line.contains("graph_reserve: failed to allocate compute buffers") {
                allocation_failed.store(true, Ordering::Relaxed);
            }
            eprintln!("{line}");
        });
    })
}

fn forward_diagnostics(input: impl std::io::Read, mut emit: impl FnMut(String)) {
    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        let result = input.by_ref().take(8192).read_until(b'\n', &mut line);
        if !line.is_empty() {
            emit(diagnostic(&String::from_utf8_lossy(&line)));
        }
        if !matches!(result, Ok(n) if n > 0) {
            break;
        }
        line.clear();
    }
}

#[derive(Debug)]
struct ComputeBufferAllocationFailed;

impl std::fmt::Display for ComputeBufferAllocationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("llama-server could not allocate compute buffers")
    }
}

fn start_with_batch_retry<T>(batch: i32, mut start: impl FnMut(i32) -> Result<T>) -> Result<T> {
    const FALLBACK_BATCH: i32 = 512;
    match start(batch) {
        Err(error) if batch > FALLBACK_BATCH && error.is::<ComputeBufferAllocationFailed>() => {
            start(FALLBACK_BATCH)
        }
        result => result,
    }
}

impl Server {
    pub fn start() -> Result<Self> {
        let model =
            PathBuf::from(env::var("MODEL_PATH").unwrap_or_else(|_| "/model/model.gguf".into()));
        let model = model.canonicalize().context("resolve model file")?;
        ensure!(
            model.starts_with("/model") && model.is_file(),
            "model must be a local file under /model"
        );
        let device = env::var("AILERON_DEVICE").unwrap_or_else(|_| "cpu".into());
        let ctx = number(crate::llama_options::CONTEXT, 4096, 1)?;
        let threads = number("N_THREADS", crate::default_threads_for_device(&device), 1)?;
        let gpu = number(crate::llama_options::GPU_LAYERS, 0, -1)?;
        let projector =
            PathBuf::from(env::var("MMPROJ_PATH").unwrap_or_else(|_| "/model/mmproj.gguf".into()));
        let has_vision = projector.is_file();
        let ubatch = if device == "vulkan"
            && gpu != 0
            && !has_vision
            && env::var("AILERON_TEXT_GENERATION_ONLY").as_deref() == Ok("1")
        {
            physical_batch_size(
                ctx,
                model_weight_bytes(&model)?,
                single_render_node_vram_bytes(),
            )
        } else {
            ctx
        };
        let projector = if has_vision {
            let projector = projector.canonicalize()?;
            ensure!(
                projector.starts_with("/model"),
                "projector must be under /model"
            );
            Some(projector)
        } else {
            None
        };
        let snapshot_directory = super::session_cache::snapshot_directory();
        // Identity lookup is independent of loading. Some GGUFs put their name
        // after a large vocabulary; do not serialize that scan with server startup.
        thread::scope(|scope| {
            let identity = scope.spawn(|| crate::gguf::model_name(&model).unwrap_or_default());
            let mut server = start_with_batch_retry(ubatch, |ubatch| {
                let directory = tempfile::Builder::new()
                    .prefix("aileron-llama-")
                    .tempdir_in("/tmp")?;
                let socket = directory.path().join("server.sock");
                let mut command = Command::new("/usr/local/bin/llama-server");
                if let Some(directory) = &snapshot_directory {
                    command.arg("--slot-save-path").arg(directory.path());
                }
                command
                    .args(["--model"])
                    .arg(&model)
                    .arg("--host")
                    .arg(&socket)
                    .args([
                        "--parallel",
                        "1",
                        "--cache-ram",
                        "0",
                        "--threads-http",
                        "4",
                        // These spellings work on both the native reference revision
                        // and newer servers; older servers do not enable Jinja by default.
                        "--no-webui",
                        "--jinja",
                        "--no-warmup",
                        // The daemon owns resource sizing and GPU fallback. Server-side
                        // fitting repeats model inspection and can change that policy.
                        "--fit",
                        "off",
                        "--ctx-size",
                        &ctx.to_string(),
                        "--threads",
                        &threads.to_string(),
                        "--threads-batch",
                        &threads.to_string(),
                        "--n-gpu-layers",
                        &gpu.to_string(),
                        "--no-context-shift",
                        "--batch-size",
                        &ctx.to_string(),
                        "--ubatch-size",
                        &ubatch.to_string(),
                    ]);
                if env::var("AILERON_SYSTEMONE").as_deref() != Ok("1") {
                    command.args(["--embeddings", "--pooling", "mean"]);
                }
                if let Some(projector) = &projector {
                    command.arg("--mmproj").arg(projector);
                    if gpu == 0 {
                        command.arg("--no-mmproj-offload");
                    }
                }
                command.env_clear();
                for name in [
                    "PATH",
                    "LD_LIBRARY_PATH",
                    "AILERON_DEVICE",
                    "CUDA_VISIBLE_DEVICES",
                    "HIP_VISIBLE_DEVICES",
                    "ROCR_VISIBLE_DEVICES",
                    "VK_ICD_FILENAMES",
                    "VK_DRIVER_FILES",
                    "XDG_CACHE_HOME",
                ] {
                    if let Some(value) = env::var_os(name) {
                        command.env(name, value);
                    }
                }
                Self::spawn(command, directory, &socket, Duration::from_secs(300))
            })?;
            server.has_vision = has_vision;
            server.snapshot_directory = snapshot_directory;
            server.model_name = identity
                .join()
                .map_err(|_| anyhow::anyhow!("model identity reader panicked"))?;
            Ok(server)
        })
    }

    fn spawn(
        mut command: Command,
        directory: TempDir,
        socket: &Path,
        timeout: Duration,
    ) -> Result<Self> {
        let transport = Transport::new(socket)?;
        let mut signals = Signals::new([SIGTERM, SIGINT])?;
        let handle = signals.handle();
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("start private llama-server")?;
        let allocation_failed = Arc::new(AtomicBool::new(false));
        let logs = vec![
            drain(child.stdout.take().unwrap(), allocation_failed.clone()),
            drain(child.stderr.take().unwrap(), allocation_failed.clone()),
        ];
        let child = Arc::new(Mutex::new(child));
        let signal_child = child.clone();
        let signal_thread = thread::spawn(move || {
            if let Some(signal) = signals.forever().next() {
                stop(&mut signal_child.lock().unwrap());
                std::process::exit(128 + signal);
            }
        });
        let mut server = Self {
            child,
            signals: handle,
            signal_thread: Some(signal_thread),
            logs,
            _directory: directory,
            snapshot_directory: None,
            transport,
            has_vision: false,
            model_name: String::new(),
        };
        let deadline = Instant::now() + timeout;
        loop {
            if let Err(error) = server.ensure_running() {
                drop(server);
                return if allocation_failed.load(Ordering::Relaxed) {
                    Err(error.context(ComputeBufferAllocationFailed))
                } else {
                    Err(error)
                };
            }
            if server.transport.healthy() {
                return Ok(server);
            }
            ensure!(Instant::now() < deadline, "llama-server startup timed out");
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn ensure_running(&mut self) -> Result<()> {
        if let Some(status) = self.child.lock().unwrap().try_wait()? {
            anyhow::bail!("llama-server exited: {status}");
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.signals.close();
        if let Some(thread) = self.signal_thread.take() {
            let _ = thread.join();
        }
        stop(&mut self.child.lock().unwrap());
        for thread in self.logs.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_only_compute_buffer_allocation_with_a_smaller_batch() {
        let allocation_error = "graph_reserve: failed to allocate compute buffers";
        for (initial, diagnostic, expected) in [
            (31101, allocation_error, &[31101, 512][..]),
            (512, allocation_error, &[512][..]),
            (31101, "could not load model", &[31101][..]),
        ] {
            let mut batches = Vec::new();
            let result = start_with_batch_retry(initial, |batch| {
                batches.push(batch);
                if batches.len() > 1 {
                    return Ok(());
                }
                let directory = tempfile::tempdir().unwrap();
                let socket = directory.path().join("socket");
                let mut command = Command::new("sh");
                command.args(["-c", "echo \"$1\" >&2; exit 1", "sh", diagnostic]);
                Server::spawn(command, directory, &socket, Duration::from_secs(2))?;
                Ok(())
            });
            assert_eq!(batches, expected);
            assert_eq!(result.is_ok(), expected.len() == 2);
        }
    }

    #[test]
    fn vulkan_batch_counts_all_model_shards() {
        let dir = tempfile::tempdir().unwrap();
        let standalone = dir.path().join("model-00001-OF-00001.GGUF");
        std::fs::write(&standalone, [0; 7]).unwrap();
        assert_eq!(model_weight_bytes(&standalone).unwrap(), 7);
        let legacy = dir.path().join("model-00001-OF-00002.GGUF");
        std::fs::write(&legacy, [0; 2]).unwrap();
        std::fs::write(dir.path().join("model-00002-OF-00002.GGUF"), [0; 4]).unwrap();
        assert_eq!(model_weight_bytes(&legacy).unwrap(), 6);
        let first = dir.path().join("model-00001-of-00002.gguf");
        std::fs::write(&first, [0; 2]).unwrap();
        assert!(model_weight_bytes(&first).is_err());
        std::fs::write(dir.path().join("model-00002-of-00002.gguf"), [0; 4]).unwrap();
        assert_eq!(
            physical_batch_size(4096, model_weight_bytes(&first).unwrap(), Some(10)),
            256
        );
    }

    #[test]
    fn vulkan_generation_batch_respects_context_and_known_capacity() {
        assert_eq!(physical_batch_size(16384, 5, Some(6)), 256);
        assert_eq!(physical_batch_size(16384, 3, Some(6)), 256);
        assert_eq!(physical_batch_size(16384, 1, Some(6)), 1024);
        assert_eq!(physical_batch_size(128, 3, Some(6)), 128);
        assert_eq!(physical_batch_size(16384, 3, None), 16384);
    }

    #[test]
    fn child_logs_cannot_trigger_early_readiness() {
        for line in [
            "ready",
            "[producer] ready",
            "already loaded",
            "loading tensors",
        ] {
            assert_eq!(diagnostic(line), format!("[llama-server] child: {line}"));
        }
    }

    #[test]
    fn child_diagnostics_keep_the_final_unterminated_line() {
        let mut output = Vec::new();
        forward_diagnostics(&b"loading\nfailed to load weights"[..], |line| {
            output.push(line)
        });
        assert_eq!(
            output,
            [
                "[llama-server] child: loading",
                "[llama-server] child: failed to load weights"
            ]
        );
    }

    #[test]
    fn early_child_exit_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("server.sock");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 7"]);
        let error = Server::spawn(command, directory, &socket, Duration::from_secs(2))
            .err()
            .unwrap();
        assert!(error.to_string().contains("exited"), "{error}");
    }

    #[test]
    fn stop_reaps_child_that_ignores_term() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; echo initialized; exec sleep 30"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "initialized");
        stop(&mut child);
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn health_readiness_and_drop_reap_the_server() {
        use std::{io::Write, os::unix::net::UnixListener};
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("server.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let health = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut input = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                input.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
        });
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let server = Server::spawn(command, directory, &socket, Duration::from_secs(2)).unwrap();
        let child = server.child.clone();
        drop(server);
        assert!(child.lock().unwrap().try_wait().unwrap().is_some());
        health.join().unwrap();
    }

    #[test]
    fn readiness_has_a_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("server.sock");
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let error = Server::spawn(command, directory, &socket, Duration::from_millis(50))
            .err()
            .unwrap();
        assert!(error.to_string().contains("timed out"), "{error}");
    }

    #[test]
    fn signal_worker() {
        let Some(parent) = env::var_os("AILERON_SIGNAL_TEST_DIRECTORY") else {
            return;
        };
        let directory = tempfile::tempdir_in(&parent).unwrap();
        let socket = directory.path().join("server.sock");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "echo $$ > \"$1\"; exec sleep 30", "signal-test"])
            .arg(Path::new(&parent).join("child.pid"));
        let _server = Server::spawn(command, directory, &socket, Duration::from_secs(30)).unwrap();
        panic!("fake child must not become healthy");
    }

    #[test]
    fn termination_during_startup_reaps_child() {
        let directory = tempfile::tempdir().unwrap();
        let mut worker = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "llama_server::process::tests::signal_worker",
                "--nocapture",
            ])
            .env("AILERON_SIGNAL_TEST_DIRECTORY", directory.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid_file = directory.path().join("child.pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        let child_pid = loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                break pid;
            }
            if Instant::now() >= deadline {
                let _ = worker.kill();
                let _ = worker.wait();
                panic!("signal test child did not start");
            }
            thread::sleep(Duration::from_millis(10));
        };
        kill(Pid::from_raw(worker.id() as i32), Signal::SIGTERM).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = worker.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = worker.kill();
                let _ = worker.wait();
                let _ = kill(Pid::from_raw(child_pid), Signal::SIGKILL);
                panic!("adapter signal handler did not exit");
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(128 + SIGTERM));
        assert_eq!(
            kill(Pid::from_raw(child_pid), None),
            Err(nix::errno::Errno::ESRCH)
        );
    }
}
