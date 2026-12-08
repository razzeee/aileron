use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LockResult, Mutex, MutexGuard, TryLockError, TryLockResult};
use std::thread;

use aileron_runtime::llama_options::{CONTEXT, GPU_LAYERS};
use aileron_runtime_wire::InputMedia;
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};
use uuid::Uuid;

use crate::hardware::Variant;
use crate::observability;
use crate::profiles::RuntimeCandidate;

const NVIDIA_LIBRARY_DIR: &str = "/usr/local/nvidia/lib64";
#[cfg(test)]
use crate::manifests::LLAMA_RUNTIME_ID;
const VULKAN_ICD_DIR: &str = "/usr/share/vulkan/icd.d";
pub const MAX_SYNTHESIS_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_SYNTHESIS_VOICE_ID_BYTES: usize = 128;
pub const MAX_SYNTHESIS_LANGUAGE_HINT_BYTES: usize = 64;
pub const MAX_AUDIO_CHUNK_DECODED_BYTES: usize = 256 * 1024;
pub const MAX_AUDIO_CHANNELS: i64 = 2;
pub const MAX_AUDIO_SAMPLE_RATE: i64 = 192_000;
pub(crate) const STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
const RUNTIME_PROTOCOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
const STARTUP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const MIN_AUDIO_SAMPLE_RATE: i64 = 8_000;
const NVIDIA_DRIVER_LIBRARIES: &[&str] = &[
    "libcuda.so.1",
    "libcuda.so",
    "libnvidia-ml.so.1",
    "libnvidia-ml.so",
    "libnvidia-ptxjitcompiler.so.1",
    "libnvidia-ptxjitcompiler.so",
    "libnvidia-nvvm.so.4",
    "libnvidia-nvvm.so",
];
const NVIDIA_DEVICE_PATHS: &[&str] = &[
    "/dev/nvidia0",
    "/dev/nvidia1",
    "/dev/nvidiactl",
    "/dev/nvidia-modeset",
    "/dev/nvidia-uvm",
    "/dev/nvidia-uvm-tools",
    "/dev/nvidia-caps",
];
const COMMON_LIBRARY_DIRS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/usr/lib",
    "/lib/x86_64-linux-gnu",
    "/lib64",
    "/run/opengl-driver/lib",
];
const VULKAN_ICD_DIRS: &[&str] = &[
    "/run/opengl-driver/share/vulkan/icd.d",
    "/etc/vulkan/icd.d",
    "/usr/local/share/vulkan/icd.d",
    "/usr/share/vulkan/icd.d",
];
pub struct Container {
    #[cfg(test)]
    container_id: Option<String>,
    pub runtime_metadata: Option<Value>,
    pub image_identity: String,
    pub variant: Variant,
    runtime_id: String,
    profile_epoch: u64,
    pub image_ref: String,
    pub artifact_path: PathBuf,
    runtime_options: HashMap<String, String>,
    process: Arc<RuntimeProcessHandle>,
    socket: UnixStream,
    pub last_used: std::time::Instant,
}

impl Drop for Container {
    fn drop(&mut self) {
        self.process.terminate();
    }
}

struct RuntimeProcessHandle {
    process: Mutex<Option<RuntimeProcess>>,
    terminating: AtomicBool,
    finished: tokio::sync::watch::Sender<bool>,
}

static CLEANUP_QUEUE: std::sync::LazyLock<std::sync::mpsc::Sender<Arc<RuntimeProcessHandle>>> =
    std::sync::LazyLock::new(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Arc<RuntimeProcessHandle>>();
        let rx = Arc::new(Mutex::new(rx));
        for index in 0..2 {
            let rx = rx.clone();
            thread::Builder::new()
                .name(format!("runtime-cleanup-{index}"))
                .spawn(move || {
                    loop {
                        let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok(handle) = job else { break };
                        let process = handle
                            .process
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take();
                        drop(process);
                        handle.finished.send_replace(true);
                    }
                })
                .expect("spawn runtime cleanup worker");
        }
        tx
    });

impl RuntimeProcessHandle {
    fn new(process: RuntimeProcess) -> Arc<Self> {
        std::sync::LazyLock::force(&CLEANUP_QUEUE);
        Arc::new(Self {
            process: Mutex::new(Some(process)),
            terminating: AtomicBool::new(false),
            finished: tokio::sync::watch::channel(false).0,
        })
    }

    fn terminate(self: &Arc<Self>) {
        if !self.terminating.swap(true, Ordering::SeqCst) {
            CLEANUP_QUEUE
                .send(self.clone())
                .unwrap_or_else(|_| panic!("runtime cleanup workers stopped"));
        }
    }

    async fn wait_terminated(&self) {
        let mut finished = self.finished.subscribe();
        let _ = finished.wait_for(|finished| *finished).await;
    }

    fn wait_terminated_blocking(&self) {
        while !*self.finished.borrow() {
            thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

struct RuntimeProcess {
    child: Child,
    _bundle: Option<PreparedBundle>,
    container_id: Option<String>,
    #[cfg(test)]
    before_terminate: Option<Box<dyn FnOnce() + Send>>,
}

impl RuntimeProcess {
    fn terminate(&mut self) {
        #[cfg(test)]
        if let Some(before_terminate) = self.before_terminate.take() {
            before_terminate();
        }
        if let Some(container_id) = self.container_id.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                // Killing the crun monitor alone leaves the OCI payload alive.
                // Retry if cancellation arrived before crun registered its state.
                let killed = std::process::Command::new("crun")
                    .args(["kill", "--all", &container_id, "KILL"])
                    .output();
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    warn!(
                        container_id,
                        ?killed,
                        "runtime monitor did not exit after OCI termination"
                    );
                    let _ = self.child.kill();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            // Let crun reap the payload before reaping crun itself. Force deletion
            // also handles state left by a failed or forcibly stopped monitor.
            let _ = self.child.wait();
            let deleted = std::process::Command::new("crun")
                .args(["delete", "--force", &container_id])
                .output();
            match deleted {
                Ok(output) if !output.status.success() => {
                    warn!(container_id, status = %output.status,
                        error = %String::from_utf8_lossy(&output.stderr), "OCI cleanup failed");
                }
                Err(error) => warn!(container_id, %error, "failed to run OCI cleanup"),
                Ok(_) => {}
            }
        } else {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Drop for RuntimeProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RuntimeSpawnAttempt {
    pub(crate) fit_profile: Option<Arc<crate::profiles::Profile>>,
    pub(crate) variant: Variant,
    image_ref: String,
    pub(crate) runtime_options: HashMap<String, String>,
}

impl RuntimeSpawnAttempt {
    pub(crate) fn options_for_startup(
        &self,
        inputs: &std::cell::OnceCell<Option<crate::llmfit_metadata::StartupFitInputs>>,
        memory_limit: &str,
    ) -> (
        HashMap<String, String>,
        Option<crate::llmfit_metadata::ArtifactFit>,
    ) {
        let mut options = self.runtime_options.clone();
        let estimate = self.fit_profile.as_ref().and_then(|profile| {
            if crate::llmfit_metadata::ArtifactFit::has_device_filter(self.variant, &options) {
                return None;
            }
            inputs
                .get_or_init(|| {
                    crate::llmfit_metadata::StartupFitInputs::from_profile(profile, memory_limit)
                })
                .as_ref()?
                .apply(&mut options, self.variant)
        });
        (options, estimate)
    }

    fn matches_options(&self, running: &HashMap<String, String>) -> bool {
        if self.runtime_options == *running {
            return true;
        }
        self.fit_profile.is_some()
            && self
                .runtime_options
                .keys()
                .chain(running.keys())
                .all(|key| match self.runtime_options.get(key) {
                    Some(value) => running.get(key) == Some(value),
                    None if key == CONTEXT => true,
                    None if key == GPU_LAYERS && self.variant == Variant::Cpu => {
                        running.get(key).is_some_and(|v| v == "0")
                    }
                    None => false,
                })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct VisionDetection {
    pub label: String,
    pub confidence: f64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct VisionPointPrompt {
    pub x: f64,
    pub y: f64,
    pub positive: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct VisionBoxPrompt {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct VisionMask {
    pub label: String,
    pub confidence: f64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub mask_base64: String,
    pub mask_width: i64,
    pub mask_height: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct VisionDepthMap {
    pub width: i64,
    pub height: i64,
    pub values: Vec<f64>,
    pub unit: String,
    pub minimum: f64,
    pub maximum: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub schema_json: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ToolResult {
    pub id: String,
    pub content: String,
    pub content_json: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GuidedToolResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioChunk {
    pub audio_base64: String,
    pub sample_rate: i64,
    pub channels: i64,
    pub sample_format: String,
}

pub(crate) fn is_runtime_ready_record(line: &str) -> bool {
    let mut words = line.split_whitespace();
    words
        .next()
        .is_some_and(|name| name.starts_with('[') && name.ends_with(']') && name.len() > 2)
        && words.next() == Some("ready")
}

impl Container {
    fn check_runtime_protocol(
        &self,
        deadline: std::time::Instant,
        mut should_continue: impl FnMut() -> Result<(), String>,
    ) -> Result<()> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use std::time::Instant;

        let probe_deadline = Instant::now() + RUNTIME_PROTOCOL_TIMEOUT;
        let mut check_deadline = || {
            let startup_remaining = startup_time_remaining(deadline, &mut should_continue)?;
            let probe_remaining = probe_deadline.saturating_duration_since(Instant::now());
            if probe_remaining.is_zero() {
                bail!(
                    "runtime did not answer the Varlink startup probe; if this is an older image, update the runtime image"
                );
            }
            Ok(startup_remaining.min(probe_remaining))
        };
        check_deadline()?;
        let mut fds = [PollFd::new(&self.socket, PollFlags::IN)];
        let result = aileron_runtime_wire::probe_runtime(&self.socket, || {
            loop {
                let wait = check_deadline()?.min(STARTUP_POLL_INTERVAL);
                match poll(&mut fds, Some(&Timespec::try_from(wait)?)) {
                    Ok(0) | Err(rustix::io::Errno::INTR) => {}
                    Ok(_) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
            }
        });
        check_deadline()?;
        if !result.context("runtime Varlink startup probe failed")? {
            bail!("runtime protocol is incompatible; update the runtime image");
        }
        Ok(())
    }

    fn call(&self, req: &ContainerRequest, media: Option<InputMedia<'_>>) -> Result<()> {
        let (frame, files) = aileron_runtime_wire::prepare_call(serde_json::to_value(req)?, media)?;
        aileron_runtime_wire::write_frame(&self.socket, &frame, &files)
            .inspect_err(|_| self.process.terminate())
    }

    fn receive(&self, id: &str) -> Result<aileron_runtime_wire::RuntimeEvent> {
        aileron_runtime_wire::read_event(&self.socket)
            .and_then(|event| {
                anyhow::ensure!(event.event["id"] == id, "runtime reply id mismatch");
                Ok(event)
            })
            .inspect_err(|_| self.process.terminate())
    }

    fn response(&self, id: &str) -> Result<ContainerResponse> {
        let event = self.receive(id)?;
        let mut response: ContainerResponse =
            serde_json::from_value(event.event).inspect_err(|_| self.process.terminate())?;
        if let Some(pcm) = event.pcm {
            response.audio = Some(SynthesisAudio::Pcm(pcm));
        }
        Ok(response)
    }

    fn unary_event(&self, id: &str) -> Result<Value> {
        let event = self.receive(id)?.event;
        if event["done"] != true {
            self.process.terminate();
            bail!("nonterminal reply to unary runtime request");
        }
        if event.get("error").is_some() {
            self.check_response_error(&ContainerResponse::deserialize(&event)?)?;
        }
        Ok(event)
    }

    fn unary_response(&self, id: &str) -> Result<ContainerResponse> {
        Ok(serde_json::from_value(self.unary_event(id)?)
            .inspect_err(|_| self.process.terminate())?)
    }

    pub(crate) fn stream_generation(
        &mut self,
        request: &ContainerRequest,
        mut on_event: impl FnMut(Value) -> Result<()>,
    ) -> Result<()> {
        self.call(request, None)?;
        self.last_used = std::time::Instant::now();
        loop {
            let value = self.receive(&request.id)?.into_json();
            let response: ContainerResponse =
                serde_json::from_value(value.clone()).inspect_err(|_| self.process.terminate())?;
            self.check_response_error(&response)?;
            if let Err(error) = on_event(value) {
                if response.done != Some(true) {
                    self.process.terminate();
                }
                return Err(error);
            }
            if response.done.unwrap_or(false) {
                return Ok(());
            }
        }
    }

    fn check_response_error(&self, response: &ContainerResponse) -> Result<()> {
        check_response_error(response, Some(&self.process))
    }

    pub fn runtime_options(&self) -> &HashMap<String, String> {
        &self.runtime_options
    }

    pub(crate) fn matches_any_runtime(
        &self,
        runtime_id: &str,
        profile_epoch: u64,
        artifact_path: &Path,
        attempts: &[RuntimeSpawnAttempt],
    ) -> bool {
        self.runtime_id == runtime_id
            && self.profile_epoch == profile_epoch
            && self.artifact_path == artifact_path
            && attempts.iter().any(|attempt| {
                attempt.image_ref == self.image_ref
                    && attempt.variant == self.variant
                    && attempt.matches_options(&self.runtime_options)
            })
    }

    /// The `on_status` callback is called with human-readable progress lines
    /// from the container's stderr while we wait (e.g. model loading messages).
    /// It may be called from a background thread.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        runtime_id: &str,
        profile_epoch: u64,
        candidate: &RuntimeCandidate,
        artifact_path: &Path,
        runtime_options: &HashMap<String, String>,
        memory_limit: &str,
        oci_store: &Path,
        system_oci_store: &Path,
        mut on_status: impl FnMut(String) + Send + 'static,
        mut should_continue: impl FnMut() -> Result<(), String>,
    ) -> Result<Self> {
        let deadline = std::time::Instant::now() + STARTUP_TIMEOUT;
        let mut should_continue = || {
            should_continue()?;
            if std::time::Instant::now() >= deadline {
                return Err("container startup timed out".to_string());
            }
            Ok(())
        };
        should_continue().map_err(anyhow::Error::msg)?;
        let image_ref = candidate.image_ref.as_str();
        let started_at = observability::log_runtime_starting(
            runtime_id,
            image_ref,
            candidate.variant.as_tag(),
            runtime_options.len(),
        );
        let bundle = OciRuntimeManager::new(oci_store, system_oci_store).prepare_bundle(
            candidate.variant,
            image_ref,
            artifact_path,
            runtime_options,
            memory_limit,
        )?;
        let container_id = format!("aileron-{}", Uuid::new_v4());
        should_continue().map_err(anyhow::Error::msg)?;
        let (socket, peer) = UnixStream::pair()?;
        let child = std::process::Command::new("crun")
            .args(["run", "--bundle"])
            .arg(&bundle.bundle_dir)
            .arg(&container_id)
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn crun for {}", image_ref))?;
        let image_identity = bundle.image_identity.clone();
        let mut process = RuntimeProcess {
            child,
            container_id: Some(container_id.clone()),
            _bundle: Some(bundle),
            #[cfg(test)]
            before_terminate: None,
        };

        let stderr = BufReader::new(process.child.stderr.take().expect("piped stderr"));
        let mut container = Self {
            #[cfg(test)]
            container_id: Some(container_id),
            runtime_metadata: None,
            image_identity,
            variant: candidate.variant,
            runtime_id: runtime_id.to_string(),
            profile_epoch,
            image_ref: image_ref.to_string(),
            artifact_path: artifact_path.to_path_buf(),
            runtime_options: runtime_options.clone(),
            process: RuntimeProcessHandle::new(process),
            socket,
            last_used: std::time::Instant::now(),
        };

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let metadata = Arc::new(Mutex::new(None));
        let status_metadata = metadata.clone();
        let status_runtime_id = runtime_id.to_string();
        let status_image_ref = image_ref.to_string();
        let status_variant = candidate.variant.as_tag().to_string();
        thread::spawn(move || {
            let mut signalled = false;
            let mut recent = std::collections::VecDeque::with_capacity(8);
            for line in stderr.lines() {
                match line {
                    Ok(l) => {
                        if let Some(value) = l.strip_prefix("[aileron-runtime-metadata] ") {
                            if value.len() <= 8192
                                && let Ok(value) = serde_json::from_str::<Value>(value)
                                && value.is_object()
                            {
                                *status_metadata.lock().unwrap() = Some(value);
                            }
                            continue;
                        }
                        observability::log_runtime_status(
                            &status_runtime_id,
                            &status_image_ref,
                            &status_variant,
                            &l,
                        );
                        if recent.len() == 8 {
                            recent.pop_front();
                        }
                        recent.push_back(l.clone());
                        if !signalled && is_runtime_ready_record(&l) {
                            let _ = ready_tx.send(Ok(()));
                            signalled = true;
                        } else if !signalled {
                            on_status(l);
                        }
                    }
                    Err(e) => {
                        if !signalled {
                            let _ = ready_tx.send(Err(e.to_string()));
                            signalled = true;
                        }
                        break;
                    }
                }
            }
            if !signalled {
                let detail = recent.into_iter().collect::<Vec<_>>().join(" | ");
                let reason = if detail.is_empty() {
                    "container exited before ready".to_string()
                } else {
                    format!("container exited before ready: {detail}")
                };
                let _ = ready_tx.send(Err(reason));
            }
        });

        let readiness = wait_for_runtime_ready(&ready_rx, &mut should_continue, deadline)
            .and_then(|()| container.check_runtime_protocol(deadline, &mut should_continue));
        if let Err(error) = readiness {
            container.process.terminate();
            container.process.wait_terminated_blocking();
            return Err(error);
        }
        container.last_used = std::time::Instant::now();
        container.runtime_metadata = metadata.lock().unwrap().clone();
        observability::log_runtime_ready(
            runtime_id,
            image_ref,
            candidate.variant.as_tag(),
            started_at,
        );
        Ok(container)
    }

    /// Send a generate request and collect streamed token responses.
    /// `on_token` is called once per token as it arrives.
    pub fn generate(
        &mut self,
        system: Option<&str>,
        prompt: &str,
        input: Option<&[InputMessage]>,
        max_tokens: u32,
        execution_mode: &str,
        on_token: impl FnMut(String),
    ) -> Result<()> {
        self.generate_with_temperature(
            system,
            prompt,
            input,
            max_tokens,
            execution_mode,
            None,
            on_token,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn generate_with_temperature(
        &mut self,
        system: Option<&str>,
        prompt: &str,
        input: Option<&[InputMessage]>,
        max_tokens: u32,
        execution_mode: &str,
        temperature: Option<f64>,
        mut on_token: impl FnMut(String),
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let mut req = ContainerRequest::new(id.clone(), "generate");
        req.temperature = temperature;
        req.system = system.map(str::to_string);
        req.prompt = Some(prompt.to_string());
        req.input = input.map(|messages| messages.to_vec());
        req.max_tokens = Some(max_tokens);
        req.execution_mode = Some(execution_mode.to_string());
        self.call(&req, None)?;
        self.last_used = std::time::Instant::now();

        loop {
            let resp = self.response(&id)?;
            self.check_response_error(&resp)?;
            if let Some(token) = resp.token {
                on_token(token);
            }
            if resp.done.unwrap_or(false) {
                break;
            }
        }
        Ok(())
    }

    /// Send a structured-output request.
    ///
    /// `schema` must be a valid JSON Schema object (as a `serde_json::Value`).
    /// The container must reply with a single `result` field containing a JSON
    /// string.  The daemon validates that string against the schema before
    /// returning it to the caller.
    ///
    /// Returns the validated JSON string.
    pub fn generate_structured(
        &mut self,
        system: Option<&str>,
        prompt: &str,
        max_tokens: u32,
        schema: &Value,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let mut req = ContainerRequest::new(id.clone(), "generate_structured");
        req.system = system.map(str::to_string);
        req.prompt = Some(prompt.to_string());
        req.max_tokens = Some(max_tokens);
        req.response_format = Some(ResponseFormat {
            schema: schema.clone(),
        });
        self.call(&req, None)?;
        self.last_used = std::time::Instant::now();

        let resp = self.unary_response(&id)?;
        structured_response_result(resp, schema)?.context("missing structured result")
    }

    #[allow(clippy::too_many_arguments)]
    pub fn generate_structured_with_tools(
        &mut self,
        system: Option<&str>,
        prompt: Option<&str>,
        max_tokens: u32,
        schema: &Value,
        execution_mode: &str,
        tools: Vec<ToolDefinition>,
        tool_results: Vec<ToolResult>,
    ) -> Result<GuidedToolResponse> {
        let id = Uuid::new_v4().to_string();
        let mut req = ContainerRequest::new(id.clone(), "generate_structured");
        req.system = system.map(str::to_string);
        req.prompt = prompt.map(str::to_string);
        req.max_tokens = Some(max_tokens);
        req.execution_mode = Some(execution_mode.to_string());
        req.response_format = Some(ResponseFormat {
            schema: schema.clone(),
        });
        req.tools = if tools.is_empty() { None } else { Some(tools) };
        req.tool_results = if tool_results.is_empty() {
            None
        } else {
            Some(tool_results)
        };
        self.call(&req, None)?;
        self.last_used = std::time::Instant::now();

        let resp = self.unary_response(&id)?;
        if let Some(tool_calls) = resp.tool_calls {
            return Ok(GuidedToolResponse {
                content: resp.result.unwrap_or_default(),
                tool_calls,
            });
        }
        let result = resp
            .result
            .context("container sent done without a result or tool_calls field")?;
        validate_json_schema(&result, schema)?;
        Ok(GuidedToolResponse {
            content: result,
            tool_calls: Vec::new(),
        })
    }

    /// Send a structured-output request and stream schema-valid snapshots.
    #[allow(clippy::too_many_arguments)]
    pub fn stream_structured(
        &mut self,
        system: Option<&str>,
        prompt: &str,
        input: Option<&[InputMessage]>,
        max_tokens: u32,
        schema: &Value,
        execution_mode: &str,
        tools: Vec<ToolDefinition>,
        tool_results: Vec<ToolResult>,
        tool_context: Option<&Value>,
        temperature: Option<f64>,
        mut on_event: impl FnMut(String, Vec<ToolCall>, bool),
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let mut req = ContainerRequest::new(id.clone(), "generate_structured_stream");
        req.system = system.map(str::to_string);
        req.prompt = Some(prompt.to_string());
        req.input = input.map(|messages| messages.to_vec());
        req.max_tokens = Some(max_tokens);
        req.tool_context = tool_context.cloned();
        req.temperature = temperature;
        req.execution_mode = Some(execution_mode.to_string());
        req.response_format = Some(ResponseFormat {
            schema: schema.clone(),
        });
        req.tools = if tools.is_empty() { None } else { Some(tools) };
        req.tool_results = if tool_results.is_empty() {
            None
        } else {
            Some(tool_results)
        };
        self.call(&req, None)?;
        self.last_used = std::time::Instant::now();

        loop {
            let resp = self.response(&id)?;
            self.check_response_error(&resp)?;
            if let Some(tool_calls) = resp.tool_calls {
                on_event(String::new(), tool_calls, resp.done.unwrap_or(true));
            }
            if let Some(snapshot) = resp.snapshot.or(resp.result) {
                validate_json_schema(&snapshot, schema).inspect_err(|_| {
                    if resp.done != Some(true) {
                        self.process.terminate();
                    }
                })?;
                on_event(snapshot, Vec::new(), resp.done.unwrap_or(false));
            }
            if resp.done.unwrap_or(false) {
                break;
            }
        }
        Ok(())
    }

    /// Send a transcribe request and return the full transcript.
    ///
    /// `task` is "transcribe" (verbatim, source language) or "translate"
    /// (translate speech to English).
    pub fn transcribe(
        &mut self,
        audio: Vec<u8>,
        language_hint: Option<&str>,
        task: &str,
    ) -> Result<String> {
        let mut result = String::new();
        self.stream_transcribe(audio, language_hint, task, "interactive", |segment| {
            result.push_str(&segment.text)
        })?;
        Ok(result)
    }

    pub fn stream_transcribe(
        &mut self,
        audio: Vec<u8>,
        language_hint: Option<&str>,
        task: &str,
        execution_mode: &str,
        on_segment: impl FnMut(TranscriptSegment),
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let req = transcribe_parameters(&id, language_hint, task, execution_mode);
        self.call(&req, Some(InputMedia::Audio(&audio)))?;
        self.last_used = std::time::Instant::now();
        read_segment_stream_response(&mut &*self, &id, on_segment, Some(&self.process))
    }

    pub fn stream_synthesize(
        &mut self,
        text: &str,
        voice_id: &str,
        language_hint: &str,
        execution_mode: &str,
        on_chunk: impl FnMut(AudioChunk) -> Result<()>,
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let mut req = ContainerRequest::new(id.clone(), "synthesize");
        req.text = Some(text.to_string());
        req.voice_id = Some(voice_id.to_string());
        req.language_hint = (!language_hint.is_empty()).then(|| language_hint.to_string());
        req.execution_mode = Some(execution_mode.to_string());
        self.call(&req, None)?;
        self.last_used = std::time::Instant::now();
        read_synthesis_stream_response(&mut &*self, &id, on_chunk, Some(&self.process))
    }

    /// Send a vision describe request and return the full description.
    pub fn describe(&mut self, image: Vec<u8>, instructions: &str) -> Result<String> {
        let mut result = String::new();
        self.stream_describe(image, instructions, "interactive", |token| {
            result.push_str(&token)
        })?;
        Ok(result)
    }

    /// Send a vision describe request and call `on_token` for each returned token.
    pub fn stream_describe(
        &mut self,
        image: Vec<u8>,
        instructions: &str,
        execution_mode: &str,
        on_token: impl FnMut(String),
    ) -> Result<()> {
        self.stream_vision_text("describe", image, instructions, execution_mode, on_token)
    }

    /// Send a vision OCR request and return the extracted text.
    pub fn ocr(&mut self, image: Vec<u8>, instructions: &str) -> Result<String> {
        let mut result = String::new();
        self.stream_ocr(image, instructions, "interactive", |token| {
            result.push_str(&token)
        })?;
        Ok(result)
    }

    /// Send a vision OCR request and call `on_token` for each returned token.
    pub fn stream_ocr(
        &mut self,
        image: Vec<u8>,
        instructions: &str,
        execution_mode: &str,
        on_token: impl FnMut(String),
    ) -> Result<()> {
        self.stream_vision_text("ocr", image, instructions, execution_mode, on_token)
    }

    fn vision_result<T: serde::de::DeserializeOwned>(
        &mut self,
        req: &ContainerRequest,
        image: &[u8],
        field: &str,
        schema: &Value,
    ) -> Result<T> {
        self.call(req, Some(InputMedia::Image(image)))?;
        self.last_used = std::time::Instant::now();
        decode_vision_result(self.unary_event(&req.id)?, field, schema)
    }

    /// Send a vision detect request and return normalized object boxes.
    pub fn detect(
        &mut self,
        image: Vec<u8>,
        instructions: &str,
        execution_mode: &str,
    ) -> Result<Vec<VisionDetection>> {
        let id = Uuid::new_v4().to_string();
        let schema = vision_detect_schema();
        let req = vision_parameters(id, "detect", instructions, execution_mode);
        self.vision_result(&req, &image, "detections", &schema)
    }

    /// Send a vision segment request and return normalized instance masks.
    pub fn segment(
        &mut self,
        image: Vec<u8>,
        instructions: &str,
        execution_mode: &str,
        points: Vec<VisionPointPrompt>,
        boxes: Vec<VisionBoxPrompt>,
    ) -> Result<Vec<VisionMask>> {
        let id = Uuid::new_v4().to_string();
        let schema = vision_segment_schema();
        let mut req = vision_parameters(id, "segment", instructions, execution_mode);
        req.points = if points.is_empty() {
            None
        } else {
            Some(points)
        };
        req.boxes = if boxes.is_empty() { None } else { Some(boxes) };
        self.vision_result(&req, &image, "masks", &schema)
    }

    /// Send a vision depth request and return estimated distances in meters.
    pub fn depth(
        &mut self,
        image: Vec<u8>,
        instructions: &str,
        execution_mode: &str,
    ) -> Result<VisionDepthMap> {
        let id = Uuid::new_v4().to_string();
        let schema = vision_depth_schema();
        let req = vision_parameters(id, "depth", instructions, execution_mode);
        let depth = self.vision_result(&req, &image, "depth", &schema)?;
        validate_depth_map(&depth)?;
        Ok(depth)
    }

    /// Send an embedding request and return the embedding vector.
    pub fn embed(&mut self, text: &str, execution_mode: &str) -> Result<Vec<f32>> {
        let id = Uuid::new_v4().to_string();
        let mut req = ContainerRequest::new(id.clone(), "embed");
        req.prompt = Some(text.to_string());
        req.execution_mode = Some(execution_mode.to_string());
        self.call(&req, None)?;
        self.last_used = std::time::Instant::now();

        self.unary_response(&id)?
            .embedding
            .context("container completed embedding request without an embedding")
    }

    pub fn classify(
        &mut self,
        text: String,
        questions: Value,
        execution_mode: &str,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let mut req = ContainerRequest::new(id.clone(), "classify");
        req.text = Some(text);
        req.questions = Some(questions);
        req.execution_mode = Some(execution_mode.to_string());
        self.call(&req, None)?;
        self.last_used = std::time::Instant::now();
        self.unary_response(&id)?
            .result
            .context("container completed classification without answers")
    }

    fn stream_vision_text(
        &mut self,
        request_type: &str,
        image: Vec<u8>,
        instructions: &str,
        execution_mode: &str,
        on_token: impl FnMut(String),
    ) -> Result<()> {
        let id = Uuid::new_v4().to_string();
        let req = vision_parameters(id.clone(), request_type, instructions, execution_mode);
        self.call(&req, Some(InputMedia::Image(&image)))?;
        self.last_used = std::time::Instant::now();
        read_text_stream_response(&mut &*self, &id, on_token, Some(&self.process))
    }
}

fn startup_time_remaining(
    deadline: std::time::Instant,
    mut should_continue: impl FnMut() -> Result<(), String>,
) -> Result<std::time::Duration> {
    should_continue().map_err(anyhow::Error::msg)?;
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    anyhow::ensure!(!remaining.is_zero(), "container startup timed out");
    Ok(remaining)
}

fn wait_for_runtime_ready(
    ready_rx: &std::sync::mpsc::Receiver<Result<(), String>>,
    mut should_continue: impl FnMut() -> Result<(), String>,
    deadline: std::time::Instant,
) -> Result<()> {
    loop {
        let remaining = startup_time_remaining(deadline, &mut should_continue)?;
        match ready_rx.recv_timeout(remaining.min(STARTUP_POLL_INTERVAL)) {
            Ok(Ok(())) => {
                startup_time_remaining(deadline, &mut should_continue)?;
                return Ok(());
            }
            Ok(Err(error)) => bail!("container failed to start: {error}"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                bail!("container stderr thread dropped before ready");
            }
        }
    }
}

fn vision_parameters(
    id: String,
    request_type: &str,
    instructions: &str,
    execution_mode: &str,
) -> ContainerRequest {
    let mut req = ContainerRequest::new(id, request_type);
    req.execution_mode = Some(execution_mode.to_string());
    if !instructions.trim().is_empty() {
        req.prompt = Some(instructions.to_string());
    }
    req
}

fn transcribe_parameters(
    id: &str,
    language_hint: Option<&str>,
    task: &str,
    execution_mode: &str,
) -> ContainerRequest {
    let mut req = ContainerRequest::new(id.to_string(), "transcribe");
    req.task = Some(task.to_string());
    req.execution_mode = Some(execution_mode.to_string());
    req.language_hint = language_hint
        .filter(|hint| !hint.is_empty())
        .map(str::to_string);
    req
}

fn check_response_error(
    response: &ContainerResponse,
    process: Option<&Arc<RuntimeProcessHandle>>,
) -> Result<()> {
    if let Some((error, reason)) = response_error(response) {
        if error == "inference_failed"
            && let Some(process) = process
        {
            process.terminate();
        }
        bail!("container returned error {error}: {reason}");
    }
    Ok(())
}

trait EventReader {
    fn matching_response(&mut self, id: &str) -> Result<ContainerResponse>;
}

impl EventReader for &Container {
    fn matching_response(&mut self, id: &str) -> Result<ContainerResponse> {
        self.response(id)
    }
}

impl<T> EventReader for BufReader<std::io::Cursor<T>>
where
    std::io::Cursor<T>: std::io::Read,
{
    fn matching_response(&mut self, id: &str) -> Result<ContainerResponse> {
        let mut line = String::new();
        loop {
            line.clear();
            anyhow::ensure!(
                self.read_line(&mut line)? > 0,
                "container stdout closed before terminal synthesis response"
            );
            let response: ContainerResponse = serde_json::from_str(&line)?;
            if response.id == id {
                return Ok(response);
            }
        }
    }
}

fn read_text_stream_response(
    reader: &mut impl EventReader,
    id: &str,
    mut on_token: impl FnMut(String),
    process: Option<&Arc<RuntimeProcessHandle>>,
) -> Result<()> {
    read_segment_stream_response(reader, id, |segment| on_token(segment.text), process)
}

#[derive(Default)]
pub struct TranscriptSegment {
    pub text: String,
    pub timing: Option<aileron_varlink::inference::SegmentTiming>,
    pub speaker_turn_next: Option<bool>,
    pub speaker_spans: Option<Vec<aileron_varlink::inference::SpeakerSpan>>,
}

fn read_segment_stream_response(
    reader: &mut impl EventReader,
    id: &str,
    mut on_segment: impl FnMut(TranscriptSegment),
    process: Option<&Arc<RuntimeProcessHandle>>,
) -> Result<()> {
    loop {
        let resp = reader.matching_response(id)?;
        check_response_error(&resp, process)?;
        if let Some(token) = resp.token
            && !token.is_empty()
        {
            on_segment(TranscriptSegment {
                text: token,
                timing: resp.timing,
                speaker_turn_next: resp.speaker_turn_next,
                speaker_spans: resp.speaker_spans,
            });
        }
        if resp.done.unwrap_or(false) {
            break;
        }
    }
    Ok(())
}

fn read_synthesis_stream_response(
    reader: &mut impl EventReader,
    id: &str,
    mut on_chunk: impl FnMut(AudioChunk) -> Result<()>,
    process: Option<&Arc<RuntimeProcessHandle>>,
) -> Result<()> {
    let mut metadata: Option<(i64, i64, String)> = None;
    loop {
        let resp = reader.matching_response(id)?;
        check_response_error(&resp, process)?;

        let done = resp.done.unwrap_or(false);
        let result = synthesis_chunk(resp, &mut metadata).and_then(|chunk| {
            if let Some(chunk) = chunk {
                on_chunk(chunk)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            if !done && let Some(process) = process {
                process.terminate();
            }
            return Err(error);
        }
        if done {
            return Ok(());
        }
    }
}

fn synthesis_chunk(
    resp: ContainerResponse,
    metadata: &mut Option<(i64, i64, String)>,
) -> Result<Option<AudioChunk>> {
    let done = resp.done.unwrap_or(false);
    let audio = resp
        .audio
        .unwrap_or_else(|| SynthesisAudio::Inline(String::new()));
    if matches!(&audio, SynthesisAudio::Inline(data) if data.is_empty()) {
        if !done {
            bail!("synthesis response contains empty audio before terminal response");
        }
        if metadata.is_none() {
            bail!("container completed synthesis without audio output");
        }
        if let Some(expected) = metadata.as_ref() {
            validate_stable_audio_metadata(
                expected,
                resp.sample_rate,
                resp.channels,
                resp.sample_format.as_deref(),
            )?;
        }
        return Ok(None);
    }
    let audio = match audio {
        SynthesisAudio::Pcm(pcm) => pcm,
        SynthesisAudio::Inline(audio_base64) => {
            if audio_base64.len() > MAX_AUDIO_CHUNK_DECODED_BYTES.div_ceil(3) * 4 {
                bail!(
                    "synthesis audio chunk exceeds maximum decoded size of {MAX_AUDIO_CHUNK_DECODED_BYTES} bytes"
                );
            }
            base64::engine::general_purpose::STANDARD
                .decode(&audio_base64)
                .context("synthesis audio is not valid base64")?
        }
    };
    if audio.is_empty() {
        bail!("synthesis response contains empty decoded audio");
    }
    if audio.len() > MAX_AUDIO_CHUNK_DECODED_BYTES {
        bail!(
            "synthesis audio chunk exceeds maximum decoded size of {MAX_AUDIO_CHUNK_DECODED_BYTES} bytes"
        );
    }

    let current = match metadata.as_ref() {
        None => validate_initial_audio_metadata(
            resp.sample_rate,
            resp.channels,
            resp.sample_format.as_deref(),
        )?,
        Some(expected) => validate_stable_audio_metadata(
            expected,
            resp.sample_rate,
            resp.channels,
            resp.sample_format.as_deref(),
        )?,
    };
    let frame_bytes = usize::try_from(current.1)? * size_of::<i16>();
    if audio.len() % frame_bytes != 0 {
        bail!(
            "synthesis audio chunk length {} is not a complete {}-byte sample frame",
            audio.len(),
            frame_bytes
        );
    }
    metadata.get_or_insert_with(|| current.clone());
    Ok(Some(AudioChunk {
        audio_base64: base64::engine::general_purpose::STANDARD.encode(audio),
        sample_rate: current.0,
        channels: current.1,
        sample_format: current.2,
    }))
}

fn validate_initial_audio_metadata(
    sample_rate: Option<i64>,
    channels: Option<i64>,
    sample_format: Option<&str>,
) -> Result<(i64, i64, String)> {
    let sample_rate = sample_rate.context("first synthesis audio chunk is missing sample_rate")?;
    let channels = channels.context("first synthesis audio chunk is missing channels")?;
    let sample_format =
        sample_format.context("first synthesis audio chunk is missing sample_format")?;
    if !(MIN_AUDIO_SAMPLE_RATE..=MAX_AUDIO_SAMPLE_RATE).contains(&sample_rate) {
        bail!(
            "synthesis sample_rate must be between {MIN_AUDIO_SAMPLE_RATE} and {MAX_AUDIO_SAMPLE_RATE}"
        );
    }
    if !(1..=MAX_AUDIO_CHANNELS).contains(&channels) {
        bail!("synthesis channels must be between 1 and {MAX_AUDIO_CHANNELS}");
    }
    if sample_format != "s16le" {
        bail!("unsupported synthesis sample_format {sample_format}");
    }
    Ok((sample_rate, channels, sample_format.to_string()))
}

fn validate_stable_audio_metadata(
    expected: &(i64, i64, String),
    sample_rate: Option<i64>,
    channels: Option<i64>,
    sample_format: Option<&str>,
) -> Result<(i64, i64, String)> {
    if sample_rate.is_some_and(|value| value != expected.0)
        || channels.is_some_and(|value| value != expected.1)
        || sample_format.is_some_and(|value| value != expected.2.as_str())
    {
        bail!("synthesis audio metadata changed between chunks");
    }
    Ok(expected.clone())
}

#[doc(hidden)]
pub fn benchmark_read_text_stream_response(input: &[u8], id: &str) -> Result<usize> {
    let mut reader = BufReader::new(std::io::Cursor::new(input));
    let mut token_count = 0;
    read_text_stream_response(&mut reader, id, |_| token_count += 1, None)?;
    Ok(token_count)
}

#[doc(hidden)]
pub fn benchmark_read_response_for_use_case(use_case: &str, input: &[u8]) -> Result<usize> {
    let mut reader = BufReader::new(std::io::Cursor::new(input));
    match use_case {
        "language.generate" | "speech.transcribe" | "vision.describe" | "vision.ocr" => {
            let mut token_count = 0;
            read_text_stream_response(&mut reader, "request-1", |_| token_count += 1, None)?;
            Ok(token_count)
        }
        "language.structured" | "language.tool" => {
            let schema = serde_json::json!({
                "type": "object",
                "required": ["answer"],
                "properties": { "answer": { "type": "string" } }
            });
            let resp = read_matching_response(&mut reader, "request-1")?;
            Ok(structured_response_result(resp, &schema)?.map_or(0, |result| result.len()))
        }
        "language.embed" => {
            let resp = read_matching_response(&mut reader, "request-1")?;
            Ok(resp.embedding.unwrap_or_default().len())
        }
        "vision.detect" => {
            let detections: Vec<VisionDetection> = decode_vision_result(
                serde_json::from_slice(input)?,
                "detections",
                &vision_detect_schema(),
            )?;
            Ok(detections.len())
        }
        "vision.segment" => {
            let masks: Vec<VisionMask> = decode_vision_result(
                serde_json::from_slice(input)?,
                "masks",
                &vision_segment_schema(),
            )?;
            Ok(masks.len())
        }
        "vision.depth" => {
            let depth = decode_vision_result(
                serde_json::from_slice(input)?,
                "depth",
                &vision_depth_schema(),
            )?;
            validate_depth_map(&depth)?;
            Ok(depth.values.len())
        }
        other => bail!("unsupported benchmark use-case: {other}"),
    }
}

fn read_matching_response(reader: &mut impl BufRead, id: &str) -> Result<ContainerResponse> {
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = reader.read_line(&mut buf)?;
        if n == 0 {
            bail!("container stdout closed unexpectedly");
        }
        let resp: ContainerResponse = serde_json::from_str(buf.trim())?;
        if resp.id == id {
            return Ok(resp);
        }
    }
}

#[doc(hidden)]
pub fn benchmark_write_request_for_use_case(
    use_case: &str,
    input: &[InputMessage],
) -> Result<usize> {
    let mut media = None;
    let req = match use_case {
        "language.generate" => {
            let mut req = ContainerRequest::new("request-1".to_string(), "generate");
            req.system = Some("system instructions".to_string());
            req.prompt = Some("summarize this".to_string());
            req.input = Some(input.to_vec());
            req.max_tokens = Some(256);
            req.execution_mode = Some("interactive".to_string());
            req
        }
        "language.structured" => {
            let mut req =
                ContainerRequest::new("request-1".to_string(), "generate_structured_stream");
            req.system = Some("system instructions".to_string());
            req.prompt = Some("extract fields".to_string());
            req.input = Some(input.to_vec());
            req.max_tokens = Some(256);
            req.execution_mode = Some("interactive".to_string());
            req.response_format = Some(ResponseFormat {
                schema: serde_json::json!({
                    "type": "object",
                    "required": ["summary"],
                    "properties": { "summary": { "type": "string" } }
                }),
            });
            req
        }
        "language.tool" => {
            let mut req = ContainerRequest::new("request-1".to_string(), "generate_structured");
            req.system = Some("system instructions".to_string());
            req.prompt = Some("call the lookup tool".to_string());
            req.max_tokens = Some(256);
            req.execution_mode = Some("interactive".to_string());
            req.response_format = Some(ResponseFormat {
                schema: serde_json::json!({
                    "type": "object",
                    "required": ["answer"],
                    "properties": { "answer": { "type": "string" } }
                }),
            });
            req.tools = Some(vec![ToolDefinition {
                name: "lookup".to_string(),
                description: "Look up a fact".to_string(),
                schema_json: r#"{"type":"object","required":["query"],"properties":{"query":{"type":"string"}}}"#.to_string(),
            }]);
            req.tool_results = Some(vec![ToolResult {
                id: "tool-1".to_string(),
                content: "result".to_string(),
                content_json: r#"{"result":"ok"}"#.to_string(),
            }]);
            req
        }
        "language.embed" => {
            let mut req = ContainerRequest::new("request-1".to_string(), "embed");
            req.prompt = Some("text to embed".to_string());
            req.execution_mode = Some("interactive".to_string());
            req
        }
        "speech.transcribe" => {
            media = Some(InputMedia::Audio(b"fake-pcm-audio".as_slice()));
            transcribe_parameters("request-1", Some("en"), "transcribe", "interactive")
        }
        "vision.describe" => {
            media = Some(InputMedia::Image(b"fake-image-bytes".as_slice()));
            vision_parameters(
                "request-1".to_string(),
                "describe",
                "describe the image",
                "interactive",
            )
        }
        "vision.ocr" => {
            media = Some(InputMedia::Image(b"fake-image-bytes".as_slice()));
            vision_parameters(
                "request-1".to_string(),
                "ocr",
                "extract text",
                "interactive",
            )
        }
        "vision.detect" => {
            media = Some(InputMedia::Image(b"fake-image-bytes".as_slice()));
            vision_parameters(
                "request-1".to_string(),
                "detect",
                "detect objects",
                "interactive",
            )
        }
        "vision.segment" => {
            media = Some(InputMedia::Image(b"fake-image-bytes".as_slice()));
            let mut req = vision_parameters(
                "request-1".to_string(),
                "segment",
                "segment selected objects",
                "interactive",
            );
            req.points = Some(vec![VisionPointPrompt {
                x: 0.5,
                y: 0.5,
                positive: true,
            }]);
            req
        }
        "vision.depth" => {
            media = Some(InputMedia::Image(b"fake-image-bytes".as_slice()));
            vision_parameters(
                "request-1".to_string(),
                "depth",
                "estimate depth",
                "interactive",
            )
        }
        other => bail!("unsupported benchmark use-case: {other}"),
    };
    let (frame, _files) = aileron_runtime_wire::prepare_call(serde_json::to_value(req)?, media)?;
    Ok(serde_json::to_vec(&frame)?.len() + 1)
}

fn structured_response_result(resp: ContainerResponse, schema: &Value) -> Result<Option<String>> {
    if let Some((error, reason)) = response_error(&resp) {
        bail!("container returned error {error}: {reason}");
    }
    if let Some(result) = resp.result {
        validate_json_schema(&result, schema)?;
        return Ok(Some(result));
    }
    if resp.done.unwrap_or(false) {
        bail!("container sent done without a result field");
    }
    Ok(None)
}

fn response_error(resp: &ContainerResponse) -> Option<(String, String)> {
    let error = resp.error.as_ref()?;
    if error == "context_window_exceeded" {
        observability::log_context_window_exceeded(
            resp.prompt_tokens,
            resp.max_tokens,
            resp.context_tokens,
            resp.operation.as_deref(),
        );
    }
    let reason = resp.reason.as_ref().unwrap_or(error).clone();
    Some((error.clone(), reason))
}

fn decode_vision_result<T: serde::de::DeserializeOwned>(
    mut event: Value,
    field: &str,
    schema: &Value,
) -> Result<T> {
    let result = event
        .get_mut(field)
        .with_context(|| format!("missing vision result: {field}"))?
        .take();
    validate_value(&result, &schema["properties"][field], field)?;
    Ok(serde_json::from_value(result)?)
}

fn vision_detect_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["detections"],
        "additionalProperties": false,
        "properties": {
            "detections": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["label", "confidence", "x", "y", "width", "height"],
                    "additionalProperties": false,
                    "properties": {
                        "label": { "type": "string" },
                        "confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "width": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "height": { "type": "number", "minimum": 0.0, "maximum": 1.0 }
                    }
                }
            }
        }
    })
}

fn vision_segment_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["masks"],
        "additionalProperties": false,
        "properties": {
            "masks": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["label", "confidence", "x", "y", "width", "height", "mask_base64", "mask_width", "mask_height"],
                    "additionalProperties": false,
                    "properties": {
                        "label": { "type": "string" },
                        "confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "x": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "y": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "width": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "height": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "mask_base64": { "type": "string" },
                        "mask_width": { "type": "integer", "minimum": 1 },
                        "mask_height": { "type": "integer", "minimum": 1 }
                    }
                }
            }
        }
    })
}

fn vision_depth_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "required": ["depth"],
        "additionalProperties": false,
        "properties": {
            "depth": {
                "type": "object",
                "required": ["width", "height", "values", "unit", "minimum", "maximum"],
                "additionalProperties": false,
                "properties": {
                    "width": { "type": "integer", "minimum": 1 },
                    "height": { "type": "integer", "minimum": 1 },
                    "values": { "type": "array", "items": { "type": "number", "minimum": 0.0 } },
                    "unit": { "type": "string", "enum": ["meter"] },
                    "minimum": { "type": "number" },
                    "maximum": { "type": "number" }
                }
            }
        }
    })
}

fn validate_depth_map(depth: &VisionDepthMap) -> Result<()> {
    if depth.width < 1 || depth.height < 1 {
        bail!("depth map dimensions must be positive");
    }
    let width = usize::try_from(depth.width).context("depth map width is too large")?;
    let height = usize::try_from(depth.height).context("depth map height is too large")?;
    let expected_len = width
        .checked_mul(height)
        .context("depth map dimensions overflow")?;
    if depth.values.len() != expected_len {
        bail!(
            "depth map values length {} does not match dimensions {}x{}",
            depth.values.len(),
            depth.width,
            depth.height
        );
    }
    if !depth.minimum.is_finite() || !depth.maximum.is_finite() || depth.minimum > depth.maximum {
        bail!("depth map minimum/maximum must be finite and ordered");
    }
    if depth.unit != "meter" {
        bail!("depth map unit must be meter");
    }
    if depth
        .values
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
    {
        bail!("depth map values must be finite and nonnegative");
    }
    let emitted_minimum = depth.values.iter().copied().fold(f64::INFINITY, f64::min);
    let emitted_maximum = depth
        .values
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    if depth.minimum != emitted_minimum || depth.maximum != emitted_maximum {
        bail!("depth map minimum/maximum must match the emitted values");
    }
    Ok(())
}

struct PreparedBundle {
    bundle_dir: PathBuf,
    image_identity: String,
}

impl Drop for PreparedBundle {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.bundle_dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "failed to remove runtime bundle {}: {error}",
                self.bundle_dir.display()
            );
        }
    }
}

fn image_identity(rootfs: &Path, image_ref: &str) -> String {
    let read_metadata = |path: PathBuf| {
        let stat = fs::symlink_metadata(&path).ok()?;
        if !stat.is_file() || stat.len() > 8192 {
            return None;
        }
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    };
    let metadata = rootfs
        .parent()
        .and_then(Path::parent)
        .map(|store| {
            store
                .join("metadata")
                .join(format!("{}.json", store_key(image_ref)))
        })
        .and_then(read_metadata);
    let digest = metadata
        .as_ref()
        .filter(|record| record["image_ref"].as_str() == Some(image_ref))
        .and_then(|record| record["digest"].as_str());
    if let Some(digest) = digest
        && digest.starts_with("sha256:")
        && digest.len() == 71
        && digest[7..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return digest.to_owned();
    }
    format!("unverified:{}", Uuid::new_v4())
}

struct OciRuntimeManager {
    store: PathBuf,
    system_store: PathBuf,
}

impl OciRuntimeManager {
    fn new(store: &Path, system_store: &Path) -> Self {
        Self {
            store: store.to_path_buf(),
            system_store: system_store.to_path_buf(),
        }
    }

    fn prepare_bundle(
        &self,
        variant: Variant,
        image_ref: &str,
        artifact_path: &Path,
        runtime_options: &HashMap<String, String>,
        memory_limit: &str,
    ) -> Result<PreparedBundle> {
        let Some(rootfs) =
            runtime_rootfs_path_from_stores(&self.store, &self.system_store, image_ref)
        else {
            bail!(
                "OCI rootfs for {image_ref} is not installed under {} or {}; image transport/unpack is not implemented yet. Install skopeo/crun and populate the Aileron OCI store before starting this runtime.",
                self.store
                    .join("rootfs")
                    .join(store_key(image_ref))
                    .display(),
                self.system_store
                    .join("rootfs")
                    .join(store_key(image_ref))
                    .display()
            );
        };

        let bundle_dir = self.store.join("bundles").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&bundle_dir)
            .with_context(|| format!("failed to create OCI bundle at {}", bundle_dir.display()))?;
        let config = runtime_config_json(
            variant,
            image_ref,
            &rootfs,
            artifact_path,
            runtime_options,
            memory_limit,
        )?;
        let config_path = bundle_dir.join("config.json");
        fs::write(&config_path, serde_json::to_vec_pretty(&config)?)
            .with_context(|| format!("failed to write {}", config_path.display()))?;

        Ok(PreparedBundle {
            bundle_dir,
            image_identity: image_identity(&rootfs, image_ref),
        })
    }
}

pub fn default_oci_store() -> PathBuf {
    let data_home = std::env::var("AILERON_DATA_HOME")
        .or_else(|_| std::env::var("XDG_DATA_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".local").join("share")
        });
    data_home.join("aileron").join("oci")
}

pub fn default_system_oci_store() -> PathBuf {
    crate::profiles::system_data_dir().join("oci")
}

pub fn runtime_rootfs_path(user_store: &Path, image_ref: &str) -> Option<PathBuf> {
    runtime_rootfs_path_in_stores(user_store, &default_system_oci_store(), image_ref)
}

pub(crate) fn installed_runtime_variant(
    candidates: &[RuntimeCandidate],
    config: &crate::Config,
) -> Option<Variant> {
    let store = config.oci_store.clone().unwrap_or_else(default_oci_store);
    first_installed_candidate(candidates, &store, &default_system_oci_store())
        .map(|candidate| candidate.variant)
}

pub(crate) fn first_installed_candidate<'a>(
    candidates: &'a [RuntimeCandidate],
    user_store: &Path,
    system_store: &Path,
) -> Option<&'a RuntimeCandidate> {
    candidates
        .iter()
        .find(|candidate| runtime_image_installed(user_store, system_store, &candidate.image_ref))
}

pub(crate) fn runtime_image_installed(
    user_store: &Path,
    system_store: &Path,
    image_ref: &str,
) -> bool {
    let key = store_key(image_ref);
    system_store.join("rootfs").join(&key).is_dir() || committed_user_rootfs(user_store, &key)
}

pub(crate) fn committed_user_rootfs(store: &Path, key: &str) -> bool {
    use std::os::unix::fs::OpenOptionsExt;

    let path = store.join("rootfs").join(key);
    let Ok(rootfs) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::PATH | rustix::fs::OFlags::DIRECTORY).bits() as i32)
        .open(&path)
    else {
        return false;
    };
    if !matches!(
        crate::handlers::models::activation_journal(store, key).try_exists(),
        Ok(false)
    ) {
        return false;
    }
    path_names_open_directory(&path, &rootfs)
}

fn path_names_open_directory(path: &Path, directory: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;

    matches!((directory.metadata(), path.metadata()), (Ok(opened), Ok(live))
        if opened.is_dir() && opened.dev() == live.dev() && opened.ino() == live.ino())
}

pub fn runtime_rootfs_path_in_stores(
    user_store: &Path,
    system_store: &Path,
    image_ref: &str,
) -> Option<PathBuf> {
    runtime_rootfs_path_from_stores(user_store, system_store, image_ref)
}

fn runtime_rootfs_path_from_stores(
    user_store: &Path,
    system_store: &Path,
    image_ref: &str,
) -> Option<PathBuf> {
    let key = store_key(image_ref);
    [user_store, system_store]
        .into_iter()
        .map(|store| store.join("rootfs").join(&key))
        .find(|path| path.is_dir())
}

fn runtime_config_json(
    variant: Variant,
    _image_ref: &str,
    rootfs: &Path,
    artifact_path: &Path,
    runtime_options: &HashMap<String, String>,
    memory_limit: &str,
) -> Result<Value> {
    let mut env = vec![
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        "XDG_CACHE_HOME=/tmp".to_string(),
    ];
    let mut env_options = runtime_options.clone();
    let mut mounts = vec![
        serde_json::json!({
            "destination": "/proc",
            "type": "proc",
            "source": "proc",
            "options": ["nosuid", "noexec", "nodev"]
        }),
        serde_json::json!({
            "destination": "/tmp",
            "type": "tmpfs",
            "source": "tmpfs",
            "options": ["rw", "nosuid", "noexec", "nodev", "size=256m", "mode=1777"]
        }),
        serde_json::json!({
            "destination": "/dev/shm",
            "type": "tmpfs",
            "source": "shm",
            "options": ["rw", "nosuid", "noexec", "nodev", "size=256m", "mode=1777"]
        }),
        serde_json::json!({
            "destination": "/model",
            "type": "bind",
            "source": artifact_path.display().to_string(),
            "options": ["rbind", "ro", "nosuid", "nodev"]
        }),
    ];

    if rootfs
        .join("usr/local/bin/aileron-runtime-llm-llama-server")
        .is_file()
    {
        mounts.push(serde_json::json!({
            "destination": "/tmp/aileron-slot-cache",
            "type": "tmpfs",
            "source": "tmpfs",
            "options": ["rw", "nosuid", "noexec", "nodev", "size=64m", "mode=0700"]
        }));
    }

    if variant == Variant::Cuda {
        add_cuda_mounts(&mut mounts, &mut env_options);
        add_readonly_mount(&mut mounts, "/sys");
        push_default_env(&mut env, &env_options, GPU_LAYERS, "-1");
        push_default_env(&mut env, &env_options, "AILERON_DEVICE", "cuda");
    } else if variant == Variant::Rocm {
        add_device_mount(&mut mounts, "/dev/kfd");
        add_device_mount(&mut mounts, "/dev/dri");
        add_readonly_mount(&mut mounts, "/sys");
        push_default_env(&mut env, &env_options, GPU_LAYERS, "-1");
        push_default_env(&mut env, &env_options, "AILERON_DEVICE", "rocm");
    } else if variant == Variant::Vulkan {
        add_device_mount(&mut mounts, "/dev/dri");
        add_host_vulkan_mounts(&mut mounts, &mut env_options);
        add_readonly_mount(&mut mounts, "/sys");
        push_default_env(&mut env, &env_options, GPU_LAYERS, "-1");
        push_default_env(&mut env, &env_options, "AILERON_DEVICE", "vulkan");
    }

    let mut runtime_options: Vec<_> = env_options.iter().collect();
    runtime_options.sort_by(|a, b| a.0.cmp(b.0));
    for (key, value) in runtime_options {
        env.push(format!("{key}={value}"));
    }

    let mut config = serde_json::json!({
        "ociVersion": "1.0.2",
        "process": {
            "terminal": false,
            "user": { "uid": 0, "gid": 0 },
            "args": ["/entrypoint"],
            "env": env,
            "cwd": "/",
            "noNewPrivileges": true,
            "capabilities": {
                "bounding": [],
                "effective": [],
                "inheritable": [],
                "permitted": [],
                "ambient": []
            }
        },
        "root": {
            "path": rootfs.display().to_string(),
            "readonly": true
        },
        "hostname": "aileron-runtime",
        "mounts": mounts,
        "linux": {
            "namespaces": [
                { "type": "pid" },
                { "type": "ipc" },
                { "type": "uts" },
                { "type": "mount" },
                { "type": "network" },
                { "type": "cgroup" }
            ],
            "maskedPaths": [
                "/proc/acpi",
                "/proc/asound",
                "/proc/kcore",
                "/proc/keys",
                "/proc/latency_stats",
                "/proc/timer_list",
                "/proc/timer_stats",
                "/proc/sched_debug",
                "/sys/firmware"
            ],
            "readonlyPaths": [
                "/proc/bus",
                "/proc/fs",
                "/proc/irq",
                "/proc/sys",
                "/proc/sysrq-trigger"
            ],
            "devices": [],
            "resources": {
                "pids": { "limit": 256 },
                "memory": { "limit": parse_memory_limit(memory_limit)? }
            }
        }
    });

    if is_gpu_variant(variant) {
        config["annotations"] = serde_json::json!({
            "run.oci.keep_original_groups": "1"
        });
    }

    Ok(config)
}

fn push_default_env(
    env: &mut Vec<String>,
    runtime_options: &HashMap<String, String>,
    key: &str,
    value: &str,
) {
    if !runtime_options.contains_key(key) {
        env.push(format!("{key}={value}"));
    }
}

fn add_device_mount(mounts: &mut Vec<Value>, path: &str) {
    mounts.push(serde_json::json!({
        "destination": path,
        "type": "bind",
        "source": path,
        "options": ["rbind", "rw", "nosuid"]
    }));
}

fn add_cuda_mounts(mounts: &mut Vec<Value>, runtime_options: &mut HashMap<String, String>) {
    add_nvidia_device_mounts(mounts);
    add_nvidia_driver_library_mounts(mounts, runtime_options);
}

fn add_nvidia_vulkan_mounts(
    mounts: &mut Vec<Value>,
    runtime_options: &mut HashMap<String, String>,
) -> Vec<String> {
    if !has_nvidia_devices() {
        return Vec::new();
    }

    add_nvidia_device_mounts(mounts);
    add_nvidia_driver_library_mounts(mounts, runtime_options);
    add_nvidia_vulkan_icd_mounts(mounts)
}

fn add_host_vulkan_mounts(mounts: &mut Vec<Value>, runtime_options: &mut HashMap<String, String>) {
    let driver_files = add_nvidia_vulkan_mounts(mounts, runtime_options);
    // Mesa userspace drivers must match the container libc/LLVM stack. Use the
    // runtime image's Mesa drivers for AMD/Intel instead of host bind mounts.
    set_default_vulkan_driver_files(runtime_options, driver_files);
}

fn add_nvidia_device_mounts(mounts: &mut Vec<Value>) {
    add_existing_device_mounts(mounts, NVIDIA_DEVICE_PATHS);
    if Path::new("/proc/driver/nvidia").exists() {
        add_readonly_mount(mounts, "/proc/driver/nvidia");
    }
}

fn has_nvidia_devices() -> bool {
    NVIDIA_DEVICE_PATHS
        .iter()
        .any(|path| Path::new(path).exists())
}

fn add_existing_device_mounts(mounts: &mut Vec<Value>, paths: &[&str]) {
    for path in paths {
        if Path::new(path).exists() {
            add_device_mount(mounts, path);
        }
    }
}

fn add_readonly_mount(mounts: &mut Vec<Value>, path: &str) {
    mounts.push(serde_json::json!({
        "destination": path,
        "type": "bind",
        "source": path,
        "options": ["rbind", "ro", "nosuid", "nodev", "noexec"]
    }));
}

fn add_nvidia_driver_library_mounts(
    mounts: &mut Vec<Value>,
    runtime_options: &mut HashMap<String, String>,
) {
    add_nvidia_driver_library_mounts_from(mounts, runtime_options, nvidia_driver_library_mounts());
}

fn add_nvidia_driver_library_mounts_from(
    mounts: &mut Vec<Value>,
    runtime_options: &mut HashMap<String, String>,
    library_mounts: Vec<(PathBuf, String)>,
) {
    if library_mounts.is_empty() {
        return;
    }

    for (source, library_name) in library_mounts {
        add_readonly_file_mount(
            mounts,
            &source,
            &Path::new(NVIDIA_LIBRARY_DIR).join(library_name),
        );
    }
    prepend_ld_library_path(runtime_options, NVIDIA_LIBRARY_DIR);
}

fn add_nvidia_vulkan_icd_mounts(mounts: &mut Vec<Value>) -> Vec<String> {
    add_nvidia_vulkan_icd_mounts_from(mounts, nvidia_vulkan_icd_files())
}

fn add_nvidia_vulkan_icd_mounts_from(
    mounts: &mut Vec<Value>,
    icd_files: Vec<PathBuf>,
) -> Vec<String> {
    let mut driver_files = Vec::new();
    for source in icd_files {
        let Some(file_name) = source.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_nvidia_vulkan_icd_file_name(file_name) {
            continue;
        }

        let destination = Path::new(VULKAN_ICD_DIR).join(file_name);
        let destination_string = destination.display().to_string();
        if driver_files.contains(&destination_string) {
            continue;
        }

        add_readonly_file_mount(mounts, &source, &destination);
        driver_files.push(destination_string);
    }

    driver_files
}

fn set_default_vulkan_driver_files(
    runtime_options: &mut HashMap<String, String>,
    driver_files: Vec<String>,
) {
    if driver_files.is_empty()
        || runtime_options.contains_key("VK_DRIVER_FILES")
        || runtime_options.contains_key("VK_ICD_FILENAMES")
    {
        return;
    }

    let driver_files = driver_files.join(":");
    runtime_options.insert("VK_DRIVER_FILES".to_string(), driver_files.clone());
    runtime_options.insert("VK_ICD_FILENAMES".to_string(), driver_files);
}

fn prepend_ld_library_path(runtime_options: &mut HashMap<String, String>, path: &str) {
    runtime_options
        .entry("LD_LIBRARY_PATH".to_string())
        .and_modify(|existing| {
            if !existing.split(':').any(|part| part == path) {
                *existing = if existing.is_empty() {
                    path.to_string()
                } else {
                    format!("{path}:{existing}")
                };
            }
        })
        .or_insert_with(|| path.to_string());
}

fn add_readonly_file_mount(mounts: &mut Vec<Value>, source: &Path, destination: &Path) {
    if mounts.iter().any(|mount| {
        mount["source"] == source.display().to_string()
            && mount["destination"] == destination.display().to_string()
    }) {
        return;
    }

    mounts.push(serde_json::json!({
        "destination": destination.display().to_string(),
        "type": "bind",
        "source": source.display().to_string(),
        "options": ["bind", "ro", "nosuid", "nodev"]
    }));
}

fn nvidia_driver_library_mounts() -> Vec<(PathBuf, String)> {
    let ldconfig = ldconfig_library_cache();
    let mut mounts = Vec::new();
    for library_name in NVIDIA_DRIVER_LIBRARIES {
        let Some(path) = find_host_library(library_name, &ldconfig) else {
            continue;
        };
        push_unique_library_mount(&mut mounts, path, library_name);
    }

    let mut ldconfig_entries = ldconfig.iter().collect::<Vec<_>>();
    ldconfig_entries.sort_by(|a, b| a.0.cmp(b.0));
    for (library_name, path) in ldconfig_entries {
        push_unique_library_mount(&mut mounts, path.clone(), library_name);
    }

    for dir in COMMON_LIBRARY_DIRS {
        for (path, library_name) in nvidia_driver_library_files_in_dir(Path::new(dir)) {
            push_unique_library_mount(&mut mounts, path, &library_name);
        }
    }
    mounts
}

fn push_unique_library_mount(
    mounts: &mut Vec<(PathBuf, String)>,
    path: PathBuf,
    library_name: &str,
) {
    if path.exists() && !mounts.iter().any(|(_, name)| name == library_name) {
        mounts.push((path, library_name.to_string()));
    }
}

fn nvidia_driver_library_files_in_dir(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut files = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flat_map(|entries| entries.filter_map(|entry| entry.ok()))
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_file() && !file_type.is_symlink() {
                return None;
            }
            let library_name = entry.file_name().to_str()?.to_string();
            if is_nvidia_driver_library_name(&library_name) {
                Some((entry.path(), library_name))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    files.sort_by(|a, b| a.1.cmp(&b.1));
    files
}

fn nvidia_vulkan_icd_files() -> Vec<PathBuf> {
    vulkan_icd_files_matching(is_nvidia_vulkan_icd_file_name)
}

fn vulkan_icd_files_matching(matches: fn(&str) -> bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in VULKAN_ICD_DIRS {
        let mut dir_files = fs::read_dir(dir)
            .ok()
            .into_iter()
            .flat_map(|entries| entries.filter_map(|entry| entry.ok()))
            .filter_map(|entry| {
                let file_type = entry.file_type().ok()?;
                if !file_type.is_file() && !file_type.is_symlink() {
                    return None;
                }
                let file_name = entry.file_name().to_str()?.to_string();
                if matches(&file_name) {
                    Some(entry.path())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        dir_files.sort();
        for file in dir_files {
            let Some(file_name) = file.file_name() else {
                continue;
            };
            if !files.iter().any(|existing: &PathBuf| {
                existing
                    .file_name()
                    .is_some_and(|existing| existing == file_name)
            }) {
                files.push(file);
            }
        }
    }
    files
}

fn is_nvidia_driver_library_name(name: &str) -> bool {
    NVIDIA_DRIVER_LIBRARIES.contains(&name)
        || (name.starts_with("libnvidia-") && name.contains(".so"))
        || name.starts_with("libGLX_nvidia.so")
        || name.starts_with("libEGL_nvidia.so")
}

fn is_nvidia_vulkan_icd_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".json") && lower.contains("nvidia")
}

fn find_host_library(library_name: &str, ldconfig: &HashMap<String, PathBuf>) -> Option<PathBuf> {
    ldconfig
        .get(library_name)
        .filter(|path| path.exists())
        .cloned()
        .or_else(|| {
            COMMON_LIBRARY_DIRS
                .iter()
                .map(|dir| Path::new(dir).join(library_name))
                .find(|path| path.exists())
        })
}

fn ldconfig_library_cache() -> HashMap<String, PathBuf> {
    std::process::Command::new("ldconfig")
        .arg("-p")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .map(|output| parse_ldconfig_cache(&output))
        .unwrap_or_default()
}

fn parse_ldconfig_cache(output: &str) -> HashMap<String, PathBuf> {
    let mut libraries = HashMap::new();
    for line in output.lines() {
        let Some((name_and_abi, path)) = line.split_once("=>") else {
            continue;
        };
        let Some(name) = name_and_abi.split_whitespace().next() else {
            continue;
        };
        if is_nvidia_driver_library_name(name) {
            libraries
                .entry(name.to_string())
                .or_insert_with(|| PathBuf::from(path.trim()));
        }
    }
    libraries
}

pub(crate) fn parse_memory_limit(limit: &str) -> Result<i64> {
    let limit = limit.trim();
    let split = limit
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(limit.len());
    let (digits, suffix) = limit.split_at(split);
    let value: i64 = digits
        .parse()
        .with_context(|| format!("invalid memory limit '{limit}'"))?;
    let multiplier = match suffix.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1024,
        "m" | "mb" => 1024 * 1024,
        "g" | "gb" => 1024 * 1024 * 1024,
        other => bail!("unsupported memory limit suffix '{other}' in '{limit}'"),
    };
    value
        .checked_mul(multiplier)
        .context("memory limit is too large")
}

pub(crate) fn store_key(image_ref: &str) -> String {
    image_ref
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
fn image_ref_uses_tag(image_ref: &str, tag: &str) -> bool {
    let tagged_ref = image_ref
        .split_once('@')
        .map_or(image_ref, |(tagged_ref, _)| tagged_ref);
    tagged_ref
        .rsplit_once('/')
        .map_or(tagged_ref, |(_, after_slash)| after_slash)
        .rsplit_once(':')
        .is_some_and(|(_, image_tag)| image_tag == tag)
}

pub(crate) fn validate_json_schema(json_str: &str, schema: &Value) -> Result<()> {
    let value: Value = serde_json::from_str(json_str).context("model output is not valid JSON")?;
    validate_value(&value, schema, "$")
}

fn validate_value(value: &Value, schema: &Value, path: &str) -> Result<()> {
    if schema.get("$ref").is_some() {
        bail!("{path}: $ref is not supported in structured output schemas");
    }

    let schema_type = schema.get("type").and_then(|v| v.as_str());

    match schema_type {
        Some("object") => {
            let obj = value.as_object().with_context(|| {
                format!("{path}: expected object, got {}", value_type_name(value))
            })?;

            if let Some(required) = schema.get("required").and_then(|v| v.as_array()) {
                for req in required {
                    let key = req.as_str().unwrap_or("");
                    if !obj.contains_key(key) {
                        bail!("{path}: missing required field '{key}'");
                    }
                }
            }

            if let Some(props) = schema.get("properties").and_then(|v| v.as_object()) {
                for (key, prop_schema) in props {
                    if let Some(field_val) = obj.get(key) {
                        validate_value(field_val, prop_schema, &format!("{path}.{key}"))?;
                    }
                }
            }

            if schema.get("additionalProperties").and_then(|v| v.as_bool()) == Some(false)
                && let Some(props) = schema.get("properties").and_then(|v| v.as_object())
            {
                for key in obj.keys() {
                    if !props.contains_key(key) {
                        bail!("{path}: unexpected additional property '{key}'");
                    }
                }
            }
        }
        Some("array") => {
            let arr = value.as_array().with_context(|| {
                format!("{path}: expected array, got {}", value_type_name(value))
            })?;
            if let Some(items_schema) = schema.get("items") {
                for (i, item) in arr.iter().enumerate() {
                    validate_value(item, items_schema, &format!("{path}[{i}]"))?;
                }
            }
            if let Some(min) = schema.get("minItems").and_then(|v| v.as_u64())
                && arr.len() < min as usize
            {
                bail!("{path}: array length {} < minItems {min}", arr.len());
            }
            if let Some(max) = schema.get("maxItems").and_then(|v| v.as_u64())
                && arr.len() > max as usize
            {
                bail!("{path}: array length {} > maxItems {max}", arr.len());
            }
        }
        Some("string") => {
            let s = value.as_str().with_context(|| {
                format!("{path}: expected string, got {}", value_type_name(value))
            })?;
            if let Some(min) = schema.get("minLength").and_then(|v| v.as_u64())
                && s.chars().count() < min as usize
            {
                bail!("{path}: string length {} < minLength {min}", s.len());
            }
            if let Some(max) = schema.get("maxLength").and_then(|v| v.as_u64())
                && s.chars().count() > max as usize
            {
                bail!("{path}: string length {} > maxLength {max}", s.len());
            }
        }
        Some("number") | Some("integer") => {
            let n = value.as_number().with_context(|| {
                format!("{path}: expected number, got {}", value_type_name(value))
            })?;
            if schema_type == Some("integer") && n.as_i128().is_none() {
                bail!("{path}: expected integer, got non-integer number {n}");
            }
            if let Some(min) = schema.get("minimum").and_then(Value::as_number)
                && compare_numbers(n, min).is_lt()
            {
                bail!("{path}: {n} < minimum {min}");
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_number)
                && compare_numbers(n, max).is_gt()
            {
                bail!("{path}: {n} > maximum {max}");
            }
        }
        Some("boolean") => {
            if !value.is_boolean() {
                bail!("{path}: expected boolean, got {}", value_type_name(value));
            }
        }
        Some("null") => {
            if !value.is_null() {
                bail!("{path}: expected null, got {}", value_type_name(value));
            }
        }
        Some(other) => bail!("{path}: unsupported schema type '{other}'"),
        None => {}
    }

    check_enum(value, schema, path)
}

pub(crate) fn compare_numbers(
    a: &serde_json::Number,
    b: &serde_json::Number,
) -> std::cmp::Ordering {
    fn compare_integer_to_float(integer: i128, float: f64) -> std::cmp::Ordering {
        integer.cmp(&(float.floor() as i128)).then_with(|| {
            if float.fract() == 0.0 {
                std::cmp::Ordering::Equal
            } else {
                std::cmp::Ordering::Less
            }
        })
    }

    match (a.as_i128(), b.as_i128()) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(a), None) => compare_integer_to_float(a, b.as_f64().unwrap()),
        (None, Some(b)) => compare_integer_to_float(b, a.as_f64().unwrap()).reverse(),
        (None, None) => a
            .as_f64()
            .unwrap()
            .partial_cmp(&b.as_f64().unwrap())
            .unwrap(),
    }
}

fn check_enum(value: &Value, schema: &Value, path: &str) -> Result<()> {
    if let Some(variants) = schema.get("enum").and_then(|v| v.as_array())
        && !variants
            .iter()
            .any(|variant| match (value.as_number(), variant.as_number()) {
                (Some(value), Some(variant)) => compare_numbers(value, variant).is_eq(),
                _ => variant == value,
            })
    {
        bail!("{path}: value {:?} is not in enum {:?}", value, variants);
    }
    Ok(())
}

fn value_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[derive(Clone)]
pub struct ContainerHandle {
    loaded_fit: Option<LoadedFit>,
    inner: Arc<Mutex<Container>>,
    process: Arc<RuntimeProcessHandle>,
    published: Arc<AtomicBool>,
}

#[derive(Clone)]
pub(crate) struct LoadedFit {
    pub variant: Variant,
    pub context: Option<i64>,
    pub estimate: Option<crate::llmfit_metadata::ArtifactFit>,
}

impl ContainerHandle {
    #[cfg(test)]
    pub(crate) fn for_lifecycle_test() -> Self {
        Self::new(tests::test_container(
            Variant::Cpu,
            "lifecycle-test",
            Path::new("/unused-lifecycle-test-artifact"),
        ))
    }

    fn new(container: Container) -> Self {
        Self::new_with_published(container, true)
    }

    fn new_pending(container: Container) -> Self {
        Self::new_with_published(container, false)
    }

    fn new_with_published(container: Container, published: bool) -> Self {
        let process = container.process.clone();
        Self {
            loaded_fit: None,
            inner: Arc::new(Mutex::new(container)),
            process,
            published: Arc::new(AtomicBool::new(published)),
        }
    }

    pub fn lock(&self) -> LockResult<MutexGuard<'_, Container>> {
        self.inner.lock()
    }

    pub(crate) fn try_lock(&self) -> TryLockResult<MutexGuard<'_, Container>> {
        self.inner.try_lock()
    }

    fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    pub(crate) fn publish(&self) {
        self.published.store(true, Ordering::SeqCst);
    }

    fn is_published(&self) -> bool {
        self.published.load(Ordering::SeqCst)
    }

    pub(crate) fn terminate(&self) {
        self.process.terminate();
    }

    pub(crate) async fn wait_terminated(&self) {
        self.process.wait_terminated().await;
    }

    pub(crate) fn is_terminating(&self) -> bool {
        if self.process.terminating.load(Ordering::SeqCst) {
            return true;
        }

        match self.process.process.try_lock() {
            Ok(mut process) => match process.as_mut().map(|process| process.child.try_wait()) {
                None => true,
                Some(Ok(Some(_))) => true,
                Some(Ok(None)) => false,
                Some(Err(e)) => {
                    warn!("failed to inspect container child status: {e}");
                    true
                }
            },
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Poisoned(_)) => true,
        }
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

struct StartupReservation {
    cancelled: AtomicBool,
    image_refs: Vec<String>,
}

struct ProcessImage {
    profile: String,
    image: String,
    process: std::sync::Weak<RuntimeProcessHandle>,
}

impl ProcessImage {
    fn is_live(&self) -> bool {
        self.process
            .upgrade()
            .is_some_and(|p| !*p.finished.borrow())
    }
}

#[derive(Clone, Default)]
struct ProcessImages(Arc<Mutex<Vec<ProcessImage>>>);

impl ProcessImages {
    fn visit_live(&self, mut visit: impl FnMut(&str, &str)) {
        for image in self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|image| image.is_live())
        {
            visit(&image.profile, &image.image);
        }
    }

    fn track(&self, profile: &str, container: &Container) {
        let mut images = self.0.lock().unwrap();
        images.retain(ProcessImage::is_live);
        images.push(ProcessImage {
            profile: profile.to_owned(),
            image: container.image_ref.clone(),
            process: Arc::downgrade(&container.process),
        });
    }
}

pub struct ContainerPool {
    process_images: ProcessImages,
    containers: HashMap<String, ContainerHandle>,
    startups: HashMap<String, std::sync::Weak<StartupReservation>>,
    /// Idle timeout in seconds (default 300 = 5 min).
    pub idle_timeout_secs: u64,
    /// OCI memory limit applied to each model runtime.
    pub memory_limit: String,
    /// Local Aileron-owned OCI runtime store.
    pub oci_store: PathBuf,
    /// Read-only distro-managed OCI runtime store.
    pub system_oci_store: PathBuf,
}

impl Default for ContainerPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ContainerPool {
    pub(crate) fn visit_reserved_images(&self, mut visit: impl FnMut(&str, &str)) {
        self.process_images.visit_live(&mut visit);
        for (profile, reservation) in &self.startups {
            if let Some(reservation) = reservation.upgrade() {
                for image in &reservation.image_refs {
                    visit(profile, image);
                }
            }
        }
    }

    pub(crate) fn loaded_fits(&self) -> HashMap<String, LoadedFit> {
        self.containers
            .iter()
            .filter(|(_, handle)| handle.is_published() && !handle.is_terminating())
            .filter_map(|(id, handle)| Some((id.clone(), handle.loaded_fit.clone()?)))
            .collect()
    }

    pub fn new() -> Self {
        Self {
            containers: HashMap::new(),
            process_images: ProcessImages::default(),
            startups: HashMap::new(),
            idle_timeout_secs: 300,
            memory_limit: "8g".to_string(),
            oci_store: default_oci_store(),
            system_oci_store: default_system_oci_store(),
        }
    }

    /// Get or spawn a container for a profile + runtime image + artifact path.
    /// `on_status` receives human-readable loading messages while the container
    /// starts up (only called on a cold start, not for warm containers).
    pub fn get_or_spawn(
        &mut self,
        profile_id: &str,
        variant: Variant,
        image_ref: &str,
        artifact_path: &Path,
        runtime_options: &HashMap<String, String>,
        on_status: impl FnMut(String) + Send + 'static,
    ) -> Result<ContainerHandle> {
        if self
            .startups
            .get(profile_id)
            .and_then(|entry| entry.upgrade())
            .is_some()
            || self
                .containers
                .get(profile_id)
                .is_some_and(|handle| !handle.is_published())
        {
            bail!("container startup is being finalized for profile {profile_id}; retry request");
        }
        let should_replace = self.containers.get(profile_id).is_some_and(|container| {
            if container.is_terminating() {
                return true;
            }
            let Ok(container) = container.try_lock() else {
                return false;
            };
            container.variant != variant
                || container.image_ref != image_ref
                || container.artifact_path != artifact_path
                || container.runtime_options != *runtime_options
        });
        if should_replace {
            observability::log_runtime_replacing_image(profile_id, image_ref, variant.as_tag());
            if let Some(container) = self.containers.remove(profile_id) {
                container.terminate();
            }
        }

        if !self.containers.contains_key(profile_id) {
            let candidate = RuntimeCandidate {
                variant,
                image_ref: image_ref.to_string(),
            };
            let c = Container::spawn(
                "",
                0,
                &candidate,
                artifact_path,
                runtime_options,
                &self.memory_limit,
                &self.oci_store,
                &self.system_oci_store,
                on_status,
                || Ok(()),
            )?;
            self.process_images.track(profile_id, &c);
            self.containers
                .insert(profile_id.to_string(), ContainerHandle::new(c));
        } else if let Some(container) = self.containers.get(profile_id)
            && let Ok(mut container) = container.try_lock()
        {
            container.last_used = std::time::Instant::now();
        }
        Ok(self.containers.get(profile_id).unwrap().clone())
    }

    /// Get or spawn a container using the first runtime image that starts.
    /// Existing containers are reused when their image is still in the candidate
    /// set, so a working fallback is not churned on every request.
    pub fn get_or_spawn_any(
        &mut self,
        profile_id: &str,
        runtime_id: &str,
        candidates: &[RuntimeCandidate],
        artifact_path: &Path,
        runtime_options: &HashMap<String, String>,
        on_status: impl FnMut(String) + Send + 'static,
    ) -> Result<ContainerHandle> {
        self.get_or_spawn_any_checked(
            profile_id,
            0,
            runtime_id,
            candidates,
            artifact_path,
            runtime_options,
            on_status,
            || Ok(()),
        )
        .map(|(handle, _)| {
            handle.publish();
            handle
        })
    }

    /// Like `get_or_spawn_any`, but checks cancellation before cold starts.
    #[allow(clippy::too_many_arguments)]
    pub fn get_or_spawn_any_checked(
        &mut self,
        profile_id: &str,
        profile_epoch: u64,
        runtime_id: &str,
        candidates: &[RuntimeCandidate],
        artifact_path: &Path,
        runtime_options: &HashMap<String, String>,
        on_status: impl FnMut(String) + Send + 'static,
        mut should_continue: impl FnMut() -> Result<(), String>,
    ) -> Result<(ContainerHandle, bool)> {
        let deadline = std::time::Instant::now() + STARTUP_TIMEOUT;
        should_continue().map_err(anyhow::Error::msg)?;
        match self.prepare_startup(
            profile_id,
            profile_epoch,
            runtime_id,
            candidates,
            artifact_path,
            &runtime_spawn_attempts(runtime_id, candidates, runtime_options),
        )? {
            PreparedStartup::Warm(handle) => {
                should_continue().map_err(anyhow::Error::msg)?;
                Ok((handle, false))
            }
            PreparedStartup::Cold(plan) => {
                let handle = plan.spawn(on_status, &mut should_continue, deadline)?;
                should_continue().map_err(anyhow::Error::msg)?;
                self.publish_startup(&plan, &handle)?;
                Ok((handle, true))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_startup(
        &mut self,
        profile_id: &str,
        profile_epoch: u64,
        runtime_id: &str,
        candidates: &[RuntimeCandidate],
        artifact_path: &Path,
        attempts: &[RuntimeSpawnAttempt],
    ) -> Result<PreparedStartup> {
        if candidates.is_empty() {
            bail!("no runtime images resolved for profile {profile_id}");
        }
        if self
            .startups
            .get(profile_id)
            .and_then(|entry| entry.upgrade())
            .is_some()
        {
            bail!("container startup is being finalized for profile {profile_id}; retry request");
        }

        let mut replace_existing = false;
        if let Some(handle) = self.containers.get(profile_id) {
            if handle.is_terminating() {
                replace_existing = true;
            } else if !handle.is_published() {
                bail!(
                    "container startup is being finalized for profile {profile_id}; retry request"
                );
            } else {
                match handle.try_lock() {
                    Ok(mut container) => {
                        let matches = container.matches_any_runtime(
                            runtime_id,
                            profile_epoch,
                            artifact_path,
                            attempts,
                        );
                        if matches {
                            container.last_used = std::time::Instant::now();
                            return Ok(PreparedStartup::Warm(handle.clone()));
                        }
                        replace_existing = true;
                    }
                    Err(TryLockError::WouldBlock) => {
                        return Ok(PreparedStartup::Warm(handle.clone()));
                    }
                    Err(TryLockError::Poisoned(_)) => bail!("container mutex poisoned"),
                }
            }
        }

        let previous = if replace_existing {
            observability::log_runtime_replacing_candidates(
                profile_id,
                runtime_id,
                candidates.len(),
            );
            self.containers.remove(profile_id)
        } else {
            None
        };
        let reservation = Arc::new(StartupReservation {
            cancelled: AtomicBool::new(false),
            image_refs: candidates
                .iter()
                .map(|candidate| candidate.image_ref.clone())
                .collect(),
        });
        self.startups.retain(|_, entry| entry.strong_count() > 0);
        self.startups
            .insert(profile_id.to_string(), Arc::downgrade(&reservation));
        Ok(PreparedStartup::Cold(Box::new(ContainerStartup {
            process_images: self.process_images.clone(),
            profile_id: profile_id.to_string(),
            profile_epoch,
            runtime_id: runtime_id.to_string(),
            candidates: candidates.to_vec(),
            attempts: attempts.to_vec(),
            artifact_path: artifact_path.to_path_buf(),
            memory_limit: self.memory_limit.clone(),
            oci_store: self.oci_store.clone(),
            system_oci_store: self.system_oci_store.clone(),
            reservation,
            previous,
        })))
    }

    pub(crate) fn publish_startup(
        &mut self,
        plan: &ContainerStartup,
        handle: &ContainerHandle,
    ) -> Result<()> {
        if plan.reservation.cancelled.load(Ordering::SeqCst) {
            bail!("container startup cancelled; retry request");
        }
        self.containers
            .insert(plan.profile_id.clone(), handle.clone());
        Ok(())
    }

    /// Remove and queue termination. Await the returned handle outside the pool lock
    /// when the caller needs cleanup to complete before returning.
    pub fn kill(&mut self, profile_id: &str) -> Option<ContainerHandle> {
        if let Some(startup) = self
            .startups
            .get(profile_id)
            .and_then(|entry| entry.upgrade())
        {
            startup.cancelled.store(true, Ordering::SeqCst);
        }
        let container = self.containers.remove(profile_id);
        if let Some(container) = &container {
            container.terminate();
            info!("queued container termination for profile {}", profile_id);
        }
        container
    }
}

pub(crate) enum PreparedStartup {
    Warm(ContainerHandle),
    Cold(Box<ContainerStartup>),
}

pub(crate) struct ContainerStartup {
    process_images: ProcessImages,
    profile_id: String,
    profile_epoch: u64,
    runtime_id: String,
    candidates: Vec<RuntimeCandidate>,
    attempts: Vec<RuntimeSpawnAttempt>,
    artifact_path: PathBuf,
    memory_limit: String,
    oci_store: PathBuf,
    system_oci_store: PathBuf,
    reservation: Arc<StartupReservation>,
    previous: Option<ContainerHandle>,
}

impl ContainerStartup {
    pub(crate) fn spawn(
        &self,
        on_status: impl FnMut(String) + Send + 'static,
        mut should_continue: impl FnMut() -> Result<(), String>,
        deadline: std::time::Instant,
    ) -> Result<ContainerHandle> {
        let mut should_continue = || {
            should_continue()?;
            if self.reservation.cancelled.load(Ordering::SeqCst) {
                return Err("container startup cancelled; retry request".to_string());
            }
            if std::time::Instant::now() >= deadline {
                return Err("container startup timed out".to_string());
            }
            Ok(())
        };
        should_continue().map_err(anyhow::Error::msg)?;
        if let Some(previous) = &self.previous {
            previous.terminate();
            previous.process.wait_terminated_blocking();
        }
        let profile_id = &self.profile_id;
        let runtime_id = &self.runtime_id;
        let candidates = &self.candidates;
        let on_status = std::sync::Arc::new(std::sync::Mutex::new(on_status));
        let mut errors = Vec::new();
        let mut missing = Vec::new();
        let mut attempted = false;
        let fit_inputs = std::cell::OnceCell::new();
        for attempt in &self.attempts {
            should_continue().map_err(anyhow::Error::msg)?;
            if runtime_rootfs_path_in_stores(
                &self.oci_store,
                &self.system_oci_store,
                &attempt.image_ref,
            )
            .is_none()
            {
                if missing.contains(&attempt.image_ref) {
                    continue;
                }
                missing.push(attempt.image_ref.clone());
                let role = if attempt.image_ref == candidates[0].image_ref {
                    "preferred"
                } else {
                    "fallback"
                };
                errors.push(format!(
                    "{role} runtime image {} ({}) is not installed in the user or system OCI store",
                    attempt.image_ref,
                    attempt.variant.as_tag()
                ));
                continue;
            }
            attempted = true;
            if let Err(reason) = should_continue() {
                bail!(reason);
            }
            let status_callback = on_status.clone();
            let candidate = RuntimeCandidate {
                variant: attempt.variant,
                image_ref: attempt.image_ref.clone(),
            };
            let (options, estimate) = attempt.options_for_startup(&fit_inputs, &self.memory_limit);
            match Container::spawn(
                runtime_id,
                self.profile_epoch,
                &candidate,
                &self.artifact_path,
                &options,
                &self.memory_limit,
                &self.oci_store,
                &self.system_oci_store,
                move |line| {
                    if let Ok(mut callback) = status_callback.lock() {
                        (*callback)(line);
                    }
                },
                &mut should_continue,
            ) {
                Ok(container) => {
                    self.process_images.track(profile_id, &container);
                    if let Err(reason) = should_continue() {
                        container.process.terminate();
                        container.process.wait_terminated_blocking();
                        bail!(reason);
                    }
                    let mut handle = ContainerHandle::new_pending(container);
                    if runtime_supports_llama_runtime_options(runtime_id) {
                        handle.loaded_fit = Some(LoadedFit {
                            variant: attempt.variant,
                            context: options.get(CONTEXT).and_then(|s| s.parse().ok()),
                            estimate,
                        });
                    }
                    return Ok(handle);
                }
                Err(error) => {
                    should_continue().map_err(anyhow::Error::msg)?;
                    let error_text = error.to_string();
                    if error_text.starts_with("container returned error request_cancelled:")
                        || error_text.ends_with("; retry request")
                    {
                        return Err(error);
                    }
                    observability::log_runtime_start_failed(
                        profile_id,
                        runtime_id,
                        &attempt.image_ref,
                        attempt.variant.as_tag(),
                        options.get(GPU_LAYERS).map(String::as_str),
                        &error_text,
                    );
                    let role = if attempt.image_ref == candidates[0].image_ref {
                        "preferred"
                    } else {
                        "fallback"
                    };
                    errors.push(format!(
                        "{role} runtime image {} failed to start: {error:#}",
                        describe_spawn_attempt(attempt)
                    ));
                }
            }
        }

        if attempted {
            bail!(
                "failed to start any installed runtime image for profile {profile_id}: {}",
                errors.join(" | ")
            )
        } else {
            bail!(
                "no installed runtime fallback was available for profile {profile_id}: {}",
                errors.join(" | ")
            )
        }
    }
}

impl ContainerPool {
    pub fn kill_handle(&mut self, profile_id: &str, handle: &ContainerHandle) {
        let should_remove = self
            .containers
            .get(profile_id)
            .is_some_and(|current| current.ptr_eq(handle));
        if should_remove {
            let _ = self.kill(profile_id);
        } else {
            handle.terminate();
        }
    }

    pub fn kill_all(&mut self) {
        for startup in self.startups.values().filter_map(|entry| entry.upgrade()) {
            startup.cancelled.store(true, Ordering::SeqCst);
        }
        let keys: Vec<_> = self.containers.keys().cloned().collect();
        for k in keys {
            let _ = self.kill(&k);
        }
    }

    /// Evict containers that have been idle longer than `idle_timeout_secs`.
    pub fn evict_idle(&mut self) {
        let timeout = std::time::Duration::from_secs(self.idle_timeout_secs);
        let now = std::time::Instant::now();
        let idle: Vec<_> = self
            .containers
            .iter()
            .filter(|(_, c)| {
                if c.strong_count() > 1 {
                    return false;
                }
                let Ok(c) = c.try_lock() else {
                    return false;
                };
                now.duration_since(c.last_used) > timeout
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in idle {
            observability::log_runtime_evicted_idle(&k, self.idle_timeout_secs);
            self.containers.remove(&k);
        }
    }
}

pub(crate) fn runtime_spawn_attempts(
    runtime_id: &str,
    candidates: &[RuntimeCandidate],
    runtime_options: &HashMap<String, String>,
) -> Vec<RuntimeSpawnAttempt> {
    let mut attempts = Vec::new();
    for candidate in candidates {
        attempts.push(RuntimeSpawnAttempt {
            fit_profile: None,
            variant: candidate.variant,
            image_ref: candidate.image_ref.clone(),
            runtime_options: runtime_options.clone(),
        });

        if !is_gpu_variant(candidate.variant)
            || !runtime_supports_llama_runtime_options(runtime_id)
            || runtime_options.contains_key(GPU_LAYERS)
        {
            continue;
        }

        for layers in ["64", "32", "16", "8", "4", "0"] {
            let mut fallback_options = runtime_options.clone();
            fallback_options.insert(GPU_LAYERS.to_string(), layers.to_string());
            attempts.push(RuntimeSpawnAttempt {
                fit_profile: None,
                variant: candidate.variant,
                image_ref: candidate.image_ref.clone(),
                runtime_options: fallback_options,
            });
        }
    }
    attempts
}

fn is_gpu_variant(variant: Variant) -> bool {
    matches!(variant, Variant::Cuda | Variant::Rocm | Variant::Vulkan)
}

pub(crate) fn runtime_supports_llama_runtime_options(runtime_id: &str) -> bool {
    matches!(
        runtime_id,
        crate::manifests::LLAMA_RUNTIME_ID
            | crate::manifests::COMBINED_RUNTIME_ID
            | crate::manifests::SYSTEMONE_RUNTIME_ID
    )
}

fn describe_spawn_attempt(attempt: &RuntimeSpawnAttempt) -> String {
    match attempt.runtime_options.get(GPU_LAYERS) {
        Some(layers) if is_gpu_variant(attempt.variant) => {
            format!("{} (N_GPU_LAYERS={layers})", attempt.image_ref)
        }
        _ => attempt.image_ref.clone(),
    }
}

#[derive(Serialize)]
pub(crate) struct ContainerRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_cache_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool_context: Option<Value>,
    pub(crate) id: String,
    r#type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    questions: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<Vec<InputMessage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) include_reasoning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    points: Option<Vec<VisionPointPrompt>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    boxes: Option<Vec<VisionBoxPrompt>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    voice_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) execution_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tools: Option<Vec<ToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tool_results: Option<Vec<ToolResult>>,
}

impl ContainerRequest {
    pub(crate) fn new(id: String, request_type: &str) -> Self {
        Self {
            prompt_cache_session: None,
            tool_context: None,
            thinking: None,
            reasoning_effort: None,
            include_reasoning: None,
            id,
            r#type: request_type.to_string(),
            system: None,
            prompt: None,
            text: None,
            questions: None,
            input: None,
            max_tokens: None,
            temperature: None,
            task: None,
            points: None,
            boxes: None,
            language_hint: None,
            voice_id: None,
            execution_mode: None,
            response_format: None,
            tools: None,
            tool_results: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct InputMessage {
    pub role: String,
    pub content: Vec<InputPart>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(tag = "type")]
pub enum InputPart {
    #[serde(rename = "input_text")]
    InputText { text: String },
    #[serde(rename = "output_text")]
    OutputText { text: String },
    #[serde(rename = "input_image")]
    InputImage { image: String, mime_type: String },
    #[serde(rename = "input_audio")]
    InputAudio { audio: String, mime_type: String },
}

#[derive(Serialize)]
#[serde(tag = "type", rename = "json_schema")]
pub(crate) struct ResponseFormat {
    pub(crate) schema: Value,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SynthesisAudio {
    Inline(String),
    #[serde(skip)]
    Pcm(Vec<u8>),
}

#[derive(Deserialize)]
struct ContainerResponse {
    id: String,
    token: Option<String>,
    timing: Option<aileron_varlink::inference::SegmentTiming>,
    speaker_turn_next: Option<bool>,
    speaker_spans: Option<Vec<aileron_varlink::inference::SpeakerSpan>>,
    result: Option<String>,
    snapshot: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
    embedding: Option<Vec<f32>>,
    audio: Option<SynthesisAudio>,
    sample_rate: Option<i64>,
    channels: Option<i64>,
    sample_format: Option<String>,
    error: Option<String>,
    reason: Option<String>,
    prompt_tokens: Option<u64>,
    max_tokens: Option<u64>,
    context_tokens: Option<u64>,
    operation: Option<String>,
    done: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn readiness_ignores_progress_logs() {
        assert!(!is_runtime_ready_record(
            "[llama-server] child: already loaded"
        ));
        assert!(!is_runtime_ready_record("[model] weights not ready yet"));
        assert!(!is_runtime_ready_record("[] ready"));
        assert!(is_runtime_ready_record("[adapter] ready model=test"));
    }

    #[test]
    fn response_format_serializes_the_json_schema_discriminator() {
        let schema = serde_json::json!({"type": "object"});
        let format = ResponseFormat {
            schema: schema.clone(),
        };
        assert_eq!(
            serde_json::to_value(format).unwrap(),
            serde_json::json!({"type":"json_schema","schema":schema})
        );
    }

    #[test]
    fn metric_depth_schema_accepts_values_above_one_and_requires_meter_unit() {
        let schema = vision_depth_schema();
        let valid = r#"{"depth":{"width":2,"height":1,"values":[0.5,12.0],"unit":"meter","minimum":0.5,"maximum":12.0}}"#;
        assert!(validate_json_schema(valid, &schema).is_ok());

        let normalized_unit = r#"{"depth":{"width":1,"height":1,"values":[0.5],"unit":"normalized","minimum":0.5,"maximum":0.5}}"#;
        assert!(validate_json_schema(normalized_unit, &schema).is_err());
        let negative = r#"{"depth":{"width":1,"height":1,"values":[-0.5],"unit":"meter","minimum":-0.5,"maximum":-0.5}}"#;
        assert!(validate_json_schema(negative, &schema).is_err());
    }

    #[test]
    fn metric_depth_validation_rejects_nonfinite_and_inaccurate_extrema() {
        let mut depth = VisionDepthMap {
            width: 2,
            height: 1,
            values: vec![0.5, 12.0],
            unit: "meter".to_string(),
            minimum: 0.5,
            maximum: 12.0,
        };
        assert!(validate_depth_map(&depth).is_ok());

        depth.maximum = 10.0;
        assert!(validate_depth_map(&depth).is_err());
        depth.maximum = 12.0;
        depth.values[1] = f64::NAN;
        assert!(validate_depth_map(&depth).is_err());
    }

    fn synthesis_response(lines: &[&str]) -> Result<Vec<AudioChunk>> {
        let input = lines.join("\n") + "\n";
        let mut reader = BufReader::new(std::io::Cursor::new(input));
        let mut chunks = Vec::new();
        read_synthesis_stream_response(
            &mut reader,
            "request-1",
            |chunk| {
                chunks.push(chunk);
                Ok(())
            },
            None,
        )?;
        Ok(chunks)
    }

    #[test]
    fn synthesis_parser_accepts_ordered_multichunk_pcm_and_terminal_response() {
        let chunks = synthesis_response(&[
            r#"{"id":"request-1","audio":"AQACAAMABAA=","sample_rate":24000,"channels":1,"sample_format":"s16le"}"#,
            r#"{"id":"request-1","audio":"BQAGAA=="}"#,
            r#"{"id":"request-1","audio":"","done":true}"#,
        ])
        .unwrap();

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].audio_base64, "AQACAAMABAA=");
        assert_eq!(chunks[1].audio_base64, "BQAGAA==");
        assert!(chunks.iter().all(|chunk| chunk.sample_rate == 24_000));
    }

    #[test]
    fn synthesis_parser_delivers_the_final_pcm_chunk() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut container = test_container(Variant::Cpu, "test:cpu", Path::new("/model"));
        container.socket = socket;
        aileron_runtime_wire::reply_with_audio(&peer,
            serde_json::json!({"id":"request-1","sample_rate":24000,"channels":1,"sample_format":"s16le","done":true}),
            Some(&[1, 0, 2, 0])).unwrap();
        drop(peer);
        let mut chunks = Vec::new();
        read_synthesis_stream_response(
            &mut &container,
            "request-1",
            |chunk| {
                chunks.push(chunk.audio_base64);
                Ok(())
            },
            None,
        )
        .unwrap();
        assert_eq!(chunks, ["AQACAA=="]);
    }

    #[test]
    fn synthesis_parser_rejects_malformed_base64() {
        let error = synthesis_response(&[
            r#"{"id":"request-1","audio":"%%%","sample_rate":24000,"channels":1,"sample_format":"s16le"}"#,
            r#"{"id":"request-1","audio":"","done":true}"#,
        ])
        .unwrap_err();

        assert!(error.to_string().contains("valid base64"));
    }

    #[test]
    fn synthesis_parser_rejects_partial_sample_frames() {
        let error = synthesis_response(&[
            r#"{"id":"request-1","audio":"AQID","sample_rate":24000,"channels":1,"sample_format":"s16le"}"#,
            r#"{"id":"request-1","audio":"","done":true}"#,
        ])
        .unwrap_err();

        assert!(error.to_string().contains("complete 2-byte sample frame"));
    }

    #[test]
    fn synthesis_parser_rejects_metadata_changes() {
        let error = synthesis_response(&[
            r#"{"id":"request-1","audio":"AQACAA==","sample_rate":24000,"channels":1,"sample_format":"s16le"}"#,
            r#"{"id":"request-1","audio":"AwAEAA==","sample_rate":48000}"#,
            r#"{"id":"request-1","audio":"","done":true}"#,
        ])
        .unwrap_err();

        assert!(error.to_string().contains("metadata changed"));
    }

    #[test]
    fn synthesis_parser_rejects_invalid_initial_metadata() {
        for (sample_rate, channels, sample_format, expected) in [
            (7_999, 1, "s16le", "sample_rate"),
            (24_000, 3, "s16le", "channels"),
            (24_000, 1, "f32le", "sample_format"),
        ] {
            let line = serde_json::json!({
                "id": "request-1",
                "audio": "AQACAA==",
                "sample_rate": sample_rate,
                "channels": channels,
                "sample_format": sample_format
            })
            .to_string();

            let error = synthesis_response(&[&line]).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn synthesis_parser_rejects_metadata_changes_on_terminal_response() {
        let error = synthesis_response(&[
            r#"{"id":"request-1","audio":"AQACAA==","sample_rate":24000,"channels":1,"sample_format":"s16le"}"#,
            r#"{"id":"request-1","audio":"","sample_rate":48000,"done":true}"#,
        ])
        .unwrap_err();

        assert!(error.to_string().contains("metadata changed"));
    }

    #[test]
    fn synthesis_parser_rejects_empty_output_and_missing_terminal_response() {
        let empty =
            synthesis_response(&[r#"{"id":"request-1","audio":"","done":true}"#]).unwrap_err();
        let unterminated = synthesis_response(&[r#"{"id":"request-1","audio":"AQACAA==","sample_rate":24000,"channels":1,"sample_format":"s16le"}"#])
            .unwrap_err();

        assert!(empty.to_string().contains("without audio output"));
        assert!(unterminated.to_string().contains("before terminal"));
    }

    #[test]
    fn synthesis_parser_rejects_oversized_decoded_chunks_before_forwarding() {
        let audio =
            base64::engine::general_purpose::STANDARD
                .encode(vec![0_u8; MAX_AUDIO_CHUNK_DECODED_BYTES + 2]);
        let line = serde_json::json!({
            "id": "request-1",
            "audio": audio,
            "sample_rate": 24_000,
            "channels": 1,
            "sample_format": "s16le"
        })
        .to_string();
        let error = synthesis_response(&[&line]).unwrap_err();

        assert!(error.to_string().contains("maximum decoded size"));
    }

    #[test]
    fn oci_config_preserves_core_sandbox_settings() {
        let config = runtime_config_json(
            Variant::Cpu,
            "localhost/aileron/summarize:cpu",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &HashMap::new(),
            "8g",
        )
        .expect("build OCI config");

        assert_eq!(config["root"]["readonly"], true);
        assert_eq!(config["root"]["path"], "/store/rootfs/runtime");
        assert_eq!(config["process"]["noNewPrivileges"], true);
        assert_eq!(
            config["process"]["args"],
            serde_json::json!(["/entrypoint"])
        );
        assert!(env(&config).contains(&"XDG_CACHE_HOME=/tmp"));
        assert_eq!(
            config["process"]["capabilities"]["bounding"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(config["linux"]["resources"]["pids"]["limit"], 256);
        assert_eq!(
            config["linux"]["resources"]["memory"]["limit"],
            8 * 1024 * 1024 * 1024i64
        );
        assert!(mounts(&config).iter().any(|mount| {
            mount["destination"] == "/tmp"
                && mount["type"] == "tmpfs"
                && array_contains(&mount["options"], "noexec")
                && array_contains(&mount["options"], "size=256m")
                && array_contains(&mount["options"], "mode=1777")
        }));
        assert!(mounts(&config).iter().any(|mount| {
            mount["destination"] == "/dev/shm"
                && mount["type"] == "tmpfs"
                && array_contains(&mount["options"], "mode=1777")
        }));
        assert!(mounts(&config).iter().any(|mount| {
            mount["destination"] == "/model"
                && mount["source"] == "/models/foo"
                && array_contains(&mount["options"], "ro")
        }));
        assert!(namespaces(&config).contains(&"network"));
    }

    #[test]
    fn only_llama_server_images_get_a_bounded_slot_cache() {
        let rootfs = tempfile::tempdir().unwrap();
        let config = || {
            runtime_config_json(
                Variant::Cpu,
                "local:cpu",
                rootfs.path(),
                Path::new("/models/foo"),
                &HashMap::new(),
                "8g",
            )
            .unwrap()
        };
        assert!(
            !mounts(&config())
                .iter()
                .any(|m| m["destination"] == "/tmp/aileron-slot-cache")
        );
        let bin = rootfs.path().join("usr/local/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("aileron-runtime-llm-llama-server"), []).unwrap();
        assert!(mounts(&config()).iter().any(|m| {
            m["destination"] == "/tmp/aileron-slot-cache"
                && m["type"] == "tmpfs"
                && array_contains(&m["options"], "size=64m")
                && array_contains(&m["options"], "mode=0700")
        }));
    }

    #[test]
    fn oci_config_exposes_rocm_devices_for_rocm_tag() {
        let config = runtime_config_json(
            Variant::Rocm,
            "localhost/aileron/summarize:rocm",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &HashMap::new(),
            "8g",
        )
        .expect("build OCI config");

        assert!(device_mounts(&config).contains(&"/dev/kfd"));
        assert!(device_mounts(&config).contains(&"/dev/dri"));
        assert_device_mount_has_no_nodev(&config, "/dev/kfd");
        assert_device_mount_has_no_nodev(&config, "/dev/dri");
        assert!(mount_destinations(&config).contains(&"/sys"));
        assert!(
            !env(&config)
                .iter()
                .any(|item| item.starts_with("HSA_OVERRIDE_GFX_VERSION="))
        );
        assert!(env(&config).contains(&"N_GPU_LAYERS=-1"));
        assert!(env(&config).contains(&"AILERON_DEVICE=rocm"));
    }

    #[test]
    fn oci_config_exposes_cuda_env_for_cuda_tag() {
        let config = runtime_config_json(
            Variant::Cuda,
            "localhost/aileron/summarize:cuda",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &HashMap::new(),
            "8g",
        )
        .expect("build OCI config");

        assert!(!device_mounts(&config).contains(&"/dev/kfd"));
        assert!(!device_mounts(&config).contains(&"/dev/dri"));
        assert!(mount_destinations(&config).contains(&"/sys"));
        assert!(!env(&config).contains(&"HSA_OVERRIDE_GFX_VERSION=10.3.0"));
        assert!(env(&config).contains(&"N_GPU_LAYERS=-1"));
        assert!(env(&config).contains(&"AILERON_DEVICE=cuda"));
    }

    #[test]
    fn oci_config_exposes_vulkan_device_for_vulkan_tag() {
        let config = runtime_config_json(
            Variant::Vulkan,
            "localhost/aileron/summarize:vulkan",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &HashMap::new(),
            "8g",
        )
        .expect("build OCI config");

        assert!(device_mounts(&config).contains(&"/dev/dri"));
        assert!(!device_mounts(&config).contains(&"/dev/kfd"));
        assert!(mount_destinations(&config).contains(&"/sys"));
        assert!(!env(&config).contains(&"HSA_OVERRIDE_GFX_VERSION=10.3.0"));
        assert!(env(&config).contains(&"N_GPU_LAYERS=-1"));
        assert!(env(&config).contains(&"AILERON_DEVICE=vulkan"));
    }

    #[test]
    fn oci_config_does_not_expose_gpu_devices_for_cpu_tag() {
        let config = runtime_config_json(
            Variant::Cpu,
            "localhost/aileron/summarize:cpu",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &HashMap::new(),
            "8g",
        )
        .expect("build OCI config");

        assert!(!device_mounts(&config).contains(&"/dev/kfd"));
        assert!(!device_mounts(&config).contains(&"/dev/dri"));
        assert!(!mount_destinations(&config).contains(&"/sys"));
        assert!(!env(&config).contains(&"N_GPU_LAYERS=-1"));
        assert!(
            !env(&config)
                .iter()
                .any(|entry| entry.starts_with("AILERON_DEVICE="))
        );
    }

    #[test]
    fn explicit_variant_controls_accelerator_mounts_for_untagged_digest_ref() {
        let config = runtime_config_json(
            Variant::Vulkan,
            "ghcr.io/example/aileron-runtime@sha256:abcdef",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &HashMap::new(),
            "8g",
        )
        .expect("build OCI config");

        assert!(device_mounts(&config).contains(&"/dev/dri"));
        assert!(env(&config).contains(&"AILERON_DEVICE=vulkan"));
        assert!(env(&config).contains(&"N_GPU_LAYERS=-1"));
    }

    #[test]
    fn explicit_cpu_variant_does_not_expose_gpu_for_gpu_tagged_ref() {
        let config = runtime_config_json(
            Variant::Cpu,
            "ghcr.io/example/aileron-runtime:vulkan",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &HashMap::new(),
            "8g",
        )
        .expect("build OCI config");

        assert!(!device_mounts(&config).contains(&"/dev/dri"));
        assert!(!mount_destinations(&config).contains(&"/sys"));
        assert!(
            !env(&config)
                .iter()
                .any(|entry| entry.starts_with("AILERON_DEVICE="))
        );
    }

    #[test]
    fn all_declared_runtime_refs_get_expected_accelerator_mounts() {
        let refs = [
            "ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:cpu",
            "ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:cuda",
            "ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:rocm",
            "ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:vulkan",
        ];

        for image_ref in refs {
            let config = runtime_config_json(
                Variant::from_tag(if image_ref_uses_tag(image_ref, "cuda") {
                    "cuda"
                } else if image_ref_uses_tag(image_ref, "rocm") {
                    "rocm"
                } else if image_ref_uses_tag(image_ref, "vulkan") {
                    "vulkan"
                } else {
                    "cpu"
                })
                .expect("declared variant tag"),
                image_ref,
                Path::new("/store/rootfs/runtime"),
                Path::new("/models/foo"),
                &HashMap::new(),
                "8g",
            )
            .unwrap_or_else(|error| panic!("build OCI config for {image_ref}: {error}"));

            assert!(
                mount_destinations(&config).contains(&"/dev/shm"),
                "{image_ref} should mount /dev/shm"
            );
            if image_ref_uses_tag(image_ref, "cpu") {
                assert_cpu_runtime_mounts(image_ref, &config);
            } else if image_ref_uses_tag(image_ref, "cuda") {
                assert_accelerator_common_mounts(image_ref, &config);
                assert!(env(&config).contains(&"AILERON_DEVICE=cuda"));
                assert_optional_device_mounts_have_no_nodev(&config, "/dev/nvidia");
            } else if image_ref_uses_tag(image_ref, "rocm") {
                assert_accelerator_common_mounts(image_ref, &config);
                assert!(env(&config).contains(&"AILERON_DEVICE=rocm"));
                assert_device_mount_has_no_nodev(&config, "/dev/kfd");
                assert_device_mount_has_no_nodev(&config, "/dev/dri");
            } else if image_ref_uses_tag(image_ref, "vulkan") {
                assert_accelerator_common_mounts(image_ref, &config);
                assert!(env(&config).contains(&"AILERON_DEVICE=vulkan"));
                assert_device_mount_has_no_nodev(&config, "/dev/dri");
            } else {
                panic!("unhandled runtime variant in {image_ref}");
            }
        }
    }

    #[test]
    fn oci_config_includes_runtime_options_as_env() {
        let mut runtime_options = HashMap::new();
        runtime_options.insert("VISION_HANDLER".to_string(), "gemma4".to_string());

        let config = runtime_config_json(
            Variant::Cpu,
            "localhost/aileron/vision:cpu",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &runtime_options,
            "8g",
        )
        .expect("build OCI config");

        assert!(env(&config).contains(&"VISION_HANDLER=gemma4"));
    }

    #[test]
    fn runtime_options_can_override_accelerator_defaults() {
        let mut runtime_options = HashMap::new();
        runtime_options.insert("N_GPU_LAYERS".to_string(), "16".to_string());
        runtime_options.insert("AILERON_DEVICE".to_string(), "cpu".to_string());

        let config = runtime_config_json(
            Variant::Cuda,
            "localhost/aileron/llm:cuda",
            Path::new("/store/rootfs/runtime"),
            Path::new("/models/foo"),
            &runtime_options,
            "8g",
        )
        .expect("build OCI config");

        let values = env(&config);
        let n_gpu_layers: Vec<_> = values
            .iter()
            .copied()
            .filter(|arg| arg.starts_with("N_GPU_LAYERS="))
            .collect();
        let devices: Vec<_> = values
            .iter()
            .copied()
            .filter(|arg| arg.starts_with("AILERON_DEVICE="))
            .collect();

        assert_eq!(n_gpu_layers, ["N_GPU_LAYERS=16"]);
        assert_eq!(devices, ["AILERON_DEVICE=cpu"]);
    }

    #[test]
    fn warm_context_is_reused_only_for_automatic_sizing() {
        let manifest = crate::manifests::read_model_manifest_path(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../manifests/models/codegemma-2b-q4-k-m.json"),
        )
        .unwrap();
        let mut attempt = RuntimeSpawnAttempt {
            fit_profile: Some(Arc::new(manifest.into_profile("/model".into()))),
            variant: Variant::Cpu,
            image_ref: String::new(),
            runtime_options: HashMap::new(),
        };
        let running = HashMap::from([
            ("N_CTX".into(), "2048".into()),
            ("N_GPU_LAYERS".into(), "0".into()),
        ]);
        assert!(attempt.matches_options(&running));
        attempt
            .runtime_options
            .insert("N_CTX".into(), "1024".into());
        assert!(!attempt.matches_options(&running));
    }

    #[test]
    fn filtered_gpu_leaves_startup_probe_for_fallback() {
        let manifest = crate::manifests::read_model_manifest_path(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../manifests/models/codegemma-2b-q4-k-m.json"),
        )
        .unwrap();
        let weights = tempfile::tempdir().unwrap();
        std::fs::write(weights.path().join("model.gguf"), b"model").unwrap();
        let attempt = RuntimeSpawnAttempt {
            fit_profile: Some(Arc::new(manifest.into_profile(weights.path().to_owned()))),
            variant: Variant::Cuda,
            image_ref: String::new(),
            runtime_options: HashMap::from([
                (CONTEXT.into(), "4096".into()),
                (GPU_LAYERS.into(), "32".into()),
                ("CUDA_VISIBLE_DEVICES".into(), "0".into()),
            ]),
        };
        let inputs = std::cell::OnceCell::new();
        let (options, fit) = attempt.options_for_startup(&inputs, "8g");
        assert_eq!(options, attempt.runtime_options);
        assert!(fit.is_none());
        assert!(inputs.get().is_none());
        let cpu = RuntimeSpawnAttempt {
            variant: Variant::Cpu,
            ..attempt
        };
        assert!(cpu.options_for_startup(&inputs, "8g").1.is_some());
    }

    #[test]
    fn runtime_spawn_attempts_retry_gpu_images_with_reduced_offload() {
        let candidates = vec![
            RuntimeCandidate {
                variant: Variant::Cuda,
                image_ref: "registry.example/ai/summarizer:cuda".to_string(),
            },
            RuntimeCandidate {
                variant: Variant::Cpu,
                image_ref: "registry.example/ai/summarizer:cpu".to_string(),
            },
        ];

        for runtime_id in [
            LLAMA_RUNTIME_ID,
            crate::manifests::COMBINED_RUNTIME_ID,
            crate::manifests::SYSTEMONE_RUNTIME_ID,
        ] {
            let attempts = runtime_spawn_attempts(runtime_id, &candidates, &HashMap::new());
            let attempt_summary = attempts
                .iter()
                .map(|attempt| {
                    (
                        attempt.image_ref.as_str(),
                        attempt
                            .runtime_options
                            .get("N_GPU_LAYERS")
                            .map(String::as_str),
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(
                attempt_summary,
                vec![
                    ("registry.example/ai/summarizer:cuda", None),
                    ("registry.example/ai/summarizer:cuda", Some("64")),
                    ("registry.example/ai/summarizer:cuda", Some("32")),
                    ("registry.example/ai/summarizer:cuda", Some("16")),
                    ("registry.example/ai/summarizer:cuda", Some("8")),
                    ("registry.example/ai/summarizer:cuda", Some("4")),
                    ("registry.example/ai/summarizer:cuda", Some("0")),
                    ("registry.example/ai/summarizer:cpu", None),
                ]
            );
        }
    }

    #[test]
    fn runtime_spawn_attempts_do_not_retry_non_layered_gpu_images() {
        let candidates = vec![
            RuntimeCandidate {
                variant: Variant::Cuda,
                image_ref: "localhost/aileron/aileron-runtime-stub:cuda".to_string(),
            },
            RuntimeCandidate {
                variant: Variant::Cpu,
                image_ref: "localhost/aileron/aileron-runtime-stub:cpu".to_string(),
            },
        ];

        let attempts = runtime_spawn_attempts("stub", &candidates, &HashMap::new());

        assert_eq!(
            attempts
                .iter()
                .map(|attempt| attempt.image_ref.as_str())
                .collect::<Vec<_>>(),
            vec![
                "localhost/aileron/aileron-runtime-stub:cuda",
                "localhost/aileron/aileron-runtime-stub:cpu",
            ]
        );
    }

    #[test]
    fn runtime_spawn_attempts_preserve_explicit_gpu_layer_override() {
        let candidates = vec![
            RuntimeCandidate {
                variant: Variant::Cuda,
                image_ref: "localhost/aileron/aileron-runtime-llm-vision-whisper:cuda".to_string(),
            },
            RuntimeCandidate {
                variant: Variant::Vulkan,
                image_ref: "localhost/aileron/aileron-runtime-llm-vision-whisper:vulkan"
                    .to_string(),
            },
        ];
        let mut runtime_options = HashMap::new();
        runtime_options.insert("N_GPU_LAYERS".to_string(), "12".to_string());

        let attempts = runtime_spawn_attempts(LLAMA_RUNTIME_ID, &candidates, &runtime_options);

        assert_eq!(attempts.len(), 2);
        assert!(attempts.iter().all(|attempt| {
            attempt
                .runtime_options
                .get("N_GPU_LAYERS")
                .map(String::as_str)
                == Some("12")
        }));
    }

    #[test]
    fn runtime_spawn_attempts_use_variant_for_untagged_gpu_ref() {
        let candidates = vec![RuntimeCandidate {
            variant: Variant::Vulkan,
            image_ref: "registry.example/ai/summarizer@sha256:abcdef".to_string(),
        }];

        let attempts = runtime_spawn_attempts(LLAMA_RUNTIME_ID, &candidates, &HashMap::new());

        assert_eq!(attempts.len(), 7);
        assert_eq!(attempts[0].runtime_options.get("N_GPU_LAYERS"), None);
        assert_eq!(
            attempts[1]
                .runtime_options
                .get("N_GPU_LAYERS")
                .map(String::as_str),
            Some("64")
        );
    }

    #[test]
    fn preferred_candidate_requires_a_committed_install() {
        let store = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        let candidates = [
            RuntimeCandidate {
                variant: Variant::Vulkan,
                image_ref: "engine:vulkan".into(),
            },
            RuntimeCandidate {
                variant: Variant::Cpu,
                image_ref: "engine:cpu".into(),
            },
        ];
        let preferred = || {
            first_installed_candidate(&candidates, store.path(), system.path())
                .unwrap()
                .variant
        };
        for candidate in &candidates {
            std::fs::create_dir_all(
                store
                    .path()
                    .join("rootfs")
                    .join(store_key(&candidate.image_ref)),
            )
            .unwrap();
        }
        std::fs::create_dir(store.path().join("activations")).unwrap();
        let journal = store
            .path()
            .join("activations")
            .join(store_key("engine:vulkan"));
        std::fs::write(&journal, "{}").unwrap();
        assert_eq!(preferred(), Variant::Cpu);
        std::fs::remove_file(journal).unwrap();
        assert_eq!(preferred(), Variant::Vulkan);
    }

    #[test]
    fn image_reservations_follow_live_handles_and_cold_startups_without_profiles() {
        let mut pool = ContainerPool::new();
        let path = Path::new("/model");
        let old = test_container(Variant::Cpu, "old:cpu", path);
        pool.process_images.track("deleted", &old);
        let old = ContainerHandle::new(old);
        let process = old.process.clone();
        let (finish_cleanup, wait) = std::sync::mpsc::channel();
        process
            .process
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .before_terminate = Some(Box::new(move || {
            let _ = wait.recv();
        }));
        pool.containers.insert("deleted".into(), old);
        let reserved = |pool: &ContainerPool| {
            let mut images = Vec::new();
            pool.visit_reserved_images(|_, image| images.push(image.to_owned()));
            images.sort();
            images
        };
        assert_eq!(reserved(&pool), ["old:cpu"]);
        let candidates = [RuntimeCandidate {
            variant: Variant::Cpu,
            image_ref: "new:cpu".into(),
        }];
        let plan = pool
            .prepare_startup(
                "deleted",
                1,
                LLAMA_RUNTIME_ID,
                &candidates,
                path,
                &runtime_spawn_attempts(LLAMA_RUNTIME_ID, &candidates, &HashMap::new()),
            )
            .unwrap();
        assert_eq!(reserved(&pool), ["new:cpu", "old:cpu"]);
        drop(plan);
        assert_eq!(reserved(&pool), ["old:cpu"]);
        finish_cleanup.send(()).unwrap();
        process.wait_terminated_blocking();
        assert!(reserved(&pool).is_empty());
    }

    #[test]
    fn container_reuse_requires_matching_variant() {
        let artifact_path = test_dir("variant-reuse-artifacts");
        let _ = std::fs::remove_dir_all(&artifact_path);
        std::fs::create_dir_all(&artifact_path).expect("create artifact path");
        let mut pool = ContainerPool {
            process_images: ProcessImages::default(),
            containers: HashMap::from([(
                "profile".to_string(),
                ContainerHandle::new(test_container(
                    Variant::Cpu,
                    "registry.example/runtime@sha256:abcdef",
                    &artifact_path,
                )),
            )]),
            startups: HashMap::new(),
            idle_timeout_secs: 300,
            memory_limit: "512m".to_string(),
            oci_store: test_dir("variant-reuse-user-store"),
            system_oci_store: test_dir("variant-reuse-system-store"),
        };
        let candidates = vec![RuntimeCandidate {
            variant: Variant::Vulkan,
            image_ref: "registry.example/runtime@sha256:abcdef".to_string(),
        }];

        let err = match pool.get_or_spawn_any(
            "profile",
            LLAMA_RUNTIME_ID,
            &candidates,
            &artifact_path,
            &HashMap::new(),
            |_| {},
        ) {
            Ok(_) => panic!("different variant must not reuse existing container"),
            Err(err) => err,
        };

        assert!(err.to_string().contains("no installed runtime fallback"));
        assert!(!pool.containers.contains_key("profile"));

        let _ = std::fs::remove_dir_all(artifact_path);
        let _ = std::fs::remove_dir_all(pool.oci_store);
        let _ = std::fs::remove_dir_all(pool.system_oci_store);
    }

    #[test]
    fn get_or_spawn_any_reports_when_no_candidate_rootfs_is_installed() {
        let user_store = test_dir("missing-user-rootfs");
        let system_store = test_dir("missing-system-rootfs");
        let artifact_path = test_dir("missing-rootfs-artifacts");
        let _ = std::fs::remove_dir_all(&user_store);
        let _ = std::fs::remove_dir_all(&system_store);
        let _ = std::fs::remove_dir_all(&artifact_path);
        std::fs::create_dir_all(&artifact_path).expect("create artifact path");
        let mut pool = ContainerPool {
            containers: HashMap::new(),
            process_images: ProcessImages::default(),
            startups: HashMap::new(),
            idle_timeout_secs: 300,
            memory_limit: "512m".to_string(),
            oci_store: user_store.clone(),
            system_oci_store: system_store.clone(),
        };
        let candidates = vec![
            RuntimeCandidate {
                variant: Variant::Cuda,
                image_ref: "localhost/aileron/runtime:cuda".to_string(),
            },
            RuntimeCandidate {
                variant: Variant::Cpu,
                image_ref: "localhost/aileron/runtime:cpu".to_string(),
            },
        ];

        let err = match pool.get_or_spawn_any(
            "profile",
            LLAMA_RUNTIME_ID,
            &candidates,
            &artifact_path,
            &HashMap::new(),
            |_| {},
        ) {
            Ok(_) => panic!("missing rootfs candidates should fail before spawn"),
            Err(err) => err,
        };

        let reason = err.to_string();
        assert!(reason.contains("no installed runtime fallback was available"));
        assert!(reason.contains("preferred runtime image"));
        assert!(reason.contains("fallback runtime image"));

        let _ = std::fs::remove_dir_all(user_store);
        let _ = std::fs::remove_dir_all(system_store);
        let _ = std::fs::remove_dir_all(artifact_path);
    }

    #[test]
    fn existing_device_mounts_only_include_present_paths() {
        let root = std::env::temp_dir().join(format!("aileron-device-test-{}", Uuid::new_v4()));
        let present = root.join("present");
        let missing = root.join("missing");
        std::fs::create_dir_all(&root).expect("create temp dir");
        std::fs::write(&present, "device placeholder").expect("write present path");

        let mut mounts = Vec::new();
        add_existing_device_mounts(
            &mut mounts,
            &[present.to_str().unwrap(), missing.to_str().unwrap()],
        );

        let destinations = mounts
            .iter()
            .filter_map(|mount| mount["destination"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(destinations, vec![present.to_str().unwrap()]);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn parses_ldconfig_nvidia_driver_library_entries() {
        let cache = parse_ldconfig_cache(
            r#"
            123 libs found in cache `/etc/ld.so.cache'
            libcuda.so.1 (libc6,x86-64) => /usr/lib64/libcuda.so.550.54
            libnvidia-ml.so.1 (libc6,x86-64) => /usr/lib64/libnvidia-ml.so.550.54
            libGLX_nvidia.so.0 (libc6,x86-64) => /usr/lib64/libGLX_nvidia.so.550.54
            libnvidia-glcore.so.550.54 (libc6,x86-64) => /usr/lib64/libnvidia-glcore.so.550.54
            libc.so.6 (libc6,x86-64) => /usr/lib64/libc.so.6
            "#,
        );

        assert_eq!(
            cache.get("libcuda.so.1"),
            Some(&PathBuf::from("/usr/lib64/libcuda.so.550.54"))
        );
        assert_eq!(
            cache.get("libnvidia-ml.so.1"),
            Some(&PathBuf::from("/usr/lib64/libnvidia-ml.so.550.54"))
        );
        assert_eq!(
            cache.get("libGLX_nvidia.so.0"),
            Some(&PathBuf::from("/usr/lib64/libGLX_nvidia.so.550.54"))
        );
        assert_eq!(
            cache.get("libnvidia-glcore.so.550.54"),
            Some(&PathBuf::from("/usr/lib64/libnvidia-glcore.so.550.54"))
        );
        assert!(!cache.contains_key("libc.so.6"));
    }

    #[test]
    fn nvidia_driver_library_mounts_are_readonly_and_searchable() {
        let root = std::env::temp_dir().join(format!("aileron-nvidia-lib-test-{}", Uuid::new_v4()));
        let libcuda = root.join("libcuda.so.1");
        let libnvml = root.join("libnvidia-ml.so.1");
        std::fs::create_dir_all(&root).expect("create temp dir");
        std::fs::write(&libcuda, "cuda driver placeholder").expect("write libcuda");
        std::fs::write(&libnvml, "nvml placeholder").expect("write nvml");

        let mut mounts = Vec::new();
        let mut runtime_options = HashMap::new();
        add_nvidia_driver_library_mounts_from(
            &mut mounts,
            &mut runtime_options,
            vec![
                (libcuda.clone(), "libcuda.so.1".to_string()),
                (libnvml.clone(), "libnvidia-ml.so.1".to_string()),
            ],
        );

        assert_eq!(
            runtime_options.get("LD_LIBRARY_PATH").map(String::as_str),
            Some("/usr/local/nvidia/lib64")
        );
        assert!(mounts.iter().any(|mount| {
            mount["source"] == libcuda.display().to_string()
                && mount["destination"] == "/usr/local/nvidia/lib64/libcuda.so.1"
                && array_contains(&mount["options"], "ro")
                && !array_contains(&mount["options"], "noexec")
        }));
        assert!(mounts.iter().any(|mount| {
            mount["source"] == libnvml.display().to_string()
                && mount["destination"] == "/usr/local/nvidia/lib64/libnvidia-ml.so.1"
                && array_contains(&mount["options"], "ro")
                && !array_contains(&mount["options"], "noexec")
        }));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn nvidia_vulkan_icd_mounts_force_host_nvidia_driver_files() {
        let root = std::env::temp_dir().join(format!("aileron-vulkan-icd-test-{}", Uuid::new_v4()));
        let icd = root.join("nvidia_icd.json");
        std::fs::create_dir_all(&root).expect("create temp dir");
        std::fs::write(&icd, "{}").expect("write icd");

        let mut mounts = Vec::new();
        let mut runtime_options = HashMap::new();
        let driver_files = add_nvidia_vulkan_icd_mounts_from(&mut mounts, vec![icd.clone()]);
        set_default_vulkan_driver_files(&mut runtime_options, driver_files);

        let driver_files = "/usr/share/vulkan/icd.d/nvidia_icd.json";
        assert_eq!(
            runtime_options.get("VK_DRIVER_FILES").map(String::as_str),
            Some(driver_files)
        );
        assert_eq!(
            runtime_options.get("VK_ICD_FILENAMES").map(String::as_str),
            Some(driver_files)
        );
        assert!(mounts.iter().any(|mount| {
            mount["source"] == icd.display().to_string()
                && mount["destination"] == driver_files
                && array_contains(&mount["options"], "ro")
        }));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn nvidia_vulkan_icd_mounts_preserve_explicit_driver_files() {
        let mut mounts = Vec::new();
        let mut runtime_options = HashMap::new();
        runtime_options.insert(
            "VK_DRIVER_FILES".to_string(),
            "/custom/nvidia_icd.json".to_string(),
        );

        let driver_files = add_nvidia_vulkan_icd_mounts_from(
            &mut mounts,
            vec![PathBuf::from("/host/nvidia_icd.json")],
        );
        set_default_vulkan_driver_files(&mut runtime_options, driver_files);

        assert_eq!(
            runtime_options.get("VK_DRIVER_FILES").map(String::as_str),
            Some("/custom/nvidia_icd.json")
        );
        assert!(!runtime_options.contains_key("VK_ICD_FILENAMES"));
    }

    #[test]
    fn host_vulkan_mounts_include_only_nvidia_driver_files() {
        let root = std::env::temp_dir().join(format!("aileron-mixed-icd-test-{}", Uuid::new_v4()));
        let nvidia_icd = root.join("nvidia_icd.json");
        std::fs::create_dir_all(&root).expect("create temp dir");
        std::fs::write(&nvidia_icd, "{}").expect("write nvidia icd");

        let mut mounts = Vec::new();
        let mut runtime_options = HashMap::new();
        let driver_files = add_nvidia_vulkan_icd_mounts_from(&mut mounts, vec![nvidia_icd]);
        set_default_vulkan_driver_files(&mut runtime_options, driver_files);

        assert_eq!(
            runtime_options.get("VK_DRIVER_FILES").map(String::as_str),
            Some("/usr/share/vulkan/icd.d/nvidia_icd.json")
        );
        assert_eq!(
            runtime_options.get("VK_ICD_FILENAMES").map(String::as_str),
            runtime_options.get("VK_DRIVER_FILES").map(String::as_str)
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn nvidia_driver_library_path_merges_with_profile_library_path() {
        let mut mounts = Vec::new();
        let mut runtime_options = HashMap::new();
        runtime_options.insert(
            "LD_LIBRARY_PATH".to_string(),
            "/runtime/lib:/usr/local/nvidia/lib64-extra".to_string(),
        );

        add_nvidia_driver_library_mounts_from(
            &mut mounts,
            &mut runtime_options,
            vec![(
                PathBuf::from("/host/libcuda.so.1"),
                "libcuda.so.1".to_string(),
            )],
        );

        assert_eq!(
            runtime_options.get("LD_LIBRARY_PATH").map(String::as_str),
            Some("/usr/local/nvidia/lib64:/runtime/lib:/usr/local/nvidia/lib64-extra")
        );
    }

    #[hegel::test]
    fn store_key_outputs_safe_path_component_for_generated_refs(tc: TestCase) {
        let chars = tc.draw(
            gs::vecs(gs::sampled_from(vec![
                'a', 'Z', '0', '.', '-', '_', '/', ':', '@', '+', '=', '#', ' ',
            ]))
            .max_size(64),
        );
        let image_ref = chars.into_iter().collect::<String>();
        let key = store_key(&image_ref);

        assert_eq!(key.len(), image_ref.len());
        assert!(
            key.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_')
        );
    }

    #[hegel::test]
    fn parse_memory_limit_accepts_generated_supported_units(tc: TestCase) {
        let value = tc.draw(gs::integers::<i64>().min_value(0).max_value(1024));
        let (suffix, multiplier) = tc.draw(gs::sampled_from(vec![
            ("", 1_i64),
            ("b", 1_i64),
            ("k", 1024_i64),
            ("kb", 1024_i64),
            ("m", 1024_i64 * 1024),
            ("mb", 1024_i64 * 1024),
            ("g", 1024_i64 * 1024 * 1024),
            ("gb", 1024_i64 * 1024 * 1024),
        ]));
        let limit = format!("{value}{suffix}");

        assert_eq!(parse_memory_limit(&limit).unwrap(), value * multiplier);
    }

    #[hegel::test]
    fn image_ref_uses_tag_matches_generated_last_path_tag(tc: TestCase) {
        let tag = tc.draw(gs::sampled_from(vec![
            "cpu".to_string(),
            "cuda".to_string(),
            "rocm".to_string(),
            "vulkan".to_string(),
        ]));
        let other_tag = tc.draw(gs::sampled_from(vec![
            "debug".to_string(),
            "latest".to_string(),
            "test".to_string(),
        ]));
        let image_ref = format!("registry.example:5000/ns/runtime:{tag}");

        assert!(image_ref_uses_tag(&image_ref, &tag));
        assert!(!image_ref_uses_tag(&image_ref, &other_tag));
    }

    #[test]
    fn image_ref_uses_tag_accepts_tagged_digest_refs() {
        assert!(image_ref_uses_tag(
            "ghcr.io/example/aileron-runtime:vulkan@sha256:abcdef",
            "vulkan"
        ));
        assert!(!image_ref_uses_tag(
            "ghcr.io/example/aileron-runtime:cpu@sha256:abcdef",
            "vulkan"
        ));
    }

    #[hegel::test]
    fn vision_request_transfers_the_original_bytes(tc: TestCase) {
        let data = tc.draw(gs::binary().max_size(128));
        let request = vision_parameters("test".into(), "describe", "", "interactive");
        let (client, server) = UnixStream::pair().unwrap();
        aileron_runtime_wire::call(
            &client,
            serde_json::to_value(request).unwrap(),
            Some(InputMedia::Image(&data)),
        )
        .unwrap();
        let (request, files) = aileron_runtime_wire::next_request(&server)
            .unwrap()
            .unwrap();
        assert_eq!(files.read(&request["image"], 128).unwrap(), data);
    }

    #[test]
    fn vision_request_includes_nonempty_instructions_as_prompt() {
        let request = vision_parameters(
            "request-id".to_string(),
            "describe",
            "focus on text labels",
            "interactive",
        );
        let value = serde_json::to_value(request).expect("request should serialize");

        assert_eq!(value["type"], "describe");
        assert_eq!(value["prompt"], "focus on text labels");
    }

    #[test]
    fn vision_request_omits_empty_instructions_prompt() {
        let request = vision_parameters("request-id".to_string(), "ocr", "  ", "interactive");
        let value = serde_json::to_value(request).expect("request should serialize");

        assert_eq!(value["type"], "ocr");
        assert!(value.get("prompt").is_none());
    }

    fn env(config: &Value) -> Vec<&str> {
        config["process"]["env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect()
    }

    fn mounts(config: &Value) -> Vec<&Value> {
        config["mounts"].as_array().unwrap().iter().collect()
    }

    fn device_mounts(config: &Value) -> Vec<&str> {
        mounts(config)
            .into_iter()
            .filter(|mount| {
                mount["destination"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("/dev/")
            })
            .filter_map(|mount| mount["destination"].as_str())
            .collect()
    }

    fn mount_destinations(config: &Value) -> Vec<&str> {
        mounts(config)
            .into_iter()
            .filter_map(|mount| mount["destination"].as_str())
            .collect()
    }

    fn assert_device_mount_has_no_nodev(config: &Value, path: &str) {
        assert!(mounts(config).iter().any(|mount| {
            mount["destination"] == path && !array_contains(&mount["options"], "nodev")
        }));
    }

    fn assert_optional_device_mounts_have_no_nodev(config: &Value, prefix: &str) {
        for mount in mounts(config) {
            if mount["destination"]
                .as_str()
                .map(|destination| destination.starts_with(prefix))
                .unwrap_or(false)
            {
                assert!(!array_contains(&mount["options"], "nodev"));
            }
        }
    }

    fn assert_accelerator_common_mounts(image_ref: &str, config: &Value) {
        assert!(
            mount_destinations(config).contains(&"/sys"),
            "{image_ref} should mount /sys"
        );
        assert!(
            mount_destinations(config).contains(&"/dev/shm"),
            "{image_ref} should mount /dev/shm"
        );
        assert!(
            env(config).contains(&"N_GPU_LAYERS=-1"),
            "{image_ref} should enable GPU offload"
        );
        assert_eq!(
            config["annotations"]["run.oci.keep_original_groups"].as_str(),
            Some("1"),
            "{image_ref} should preserve render-device group access"
        );
    }

    fn assert_cpu_runtime_mounts(image_ref: &str, config: &Value) {
        assert!(
            !mount_destinations(config).contains(&"/sys"),
            "{image_ref} should not mount accelerator topology"
        );
        assert!(
            !env(config)
                .iter()
                .any(|entry| entry.starts_with("AILERON_DEVICE=")),
            "{image_ref} should not set accelerator device env"
        );
        assert!(
            !env(config).contains(&"N_GPU_LAYERS=-1"),
            "{image_ref} should not enable GPU offload"
        );
        assert!(
            config["annotations"].is_null(),
            "{image_ref} should not preserve accelerator groups"
        );
    }

    fn namespaces(config: &Value) -> Vec<&str> {
        config["linux"]["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|namespace| namespace["type"].as_str())
            .collect()
    }

    fn array_contains(value: &Value, expected: &str) -> bool {
        value
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value.as_str() == Some(expected))
    }

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "aileron-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }

    pub(super) fn test_container(
        variant: Variant,
        image_ref: &str,
        artifact_path: &Path,
    ) -> Container {
        let (socket, peer) = UnixStream::pair().unwrap();
        let child = std::process::Command::new("sleep")
            .arg("60")
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn inert test process");
        test_container_with_child(variant, image_ref, artifact_path, child, socket)
    }

    fn test_container_with_child(
        variant: Variant,
        image_ref: &str,
        artifact_path: &Path,
        child: Child,
        socket: UnixStream,
    ) -> Container {
        Container {
            container_id: None,
            runtime_metadata: None,
            image_identity: "test-image".to_owned(),
            variant,
            runtime_id: LLAMA_RUNTIME_ID.to_string(),
            profile_epoch: 0,
            image_ref: image_ref.to_string(),
            artifact_path: artifact_path.to_path_buf(),
            runtime_options: HashMap::new(),
            process: RuntimeProcessHandle::new(RuntimeProcess {
                child,
                _bundle: None,
                container_id: None,
                before_terminate: None,
            }),
            socket,
            last_used: std::time::Instant::now(),
        }
    }

    #[test]
    fn runtime_protocol_probe_times_out_on_an_incomplete_reply() {
        use std::io::Write;
        use std::time::{Duration, Instant};

        let mut container = test_container(Variant::Cpu, "test:cpu", Path::new("/model"));
        let (socket, mut peer) = UnixStream::pair().unwrap();
        container.socket = socket;
        peer.write_all(b"{").unwrap();
        let deadline = Instant::now() + Duration::from_millis(300);
        let (finished, watchdog) = std::sync::mpsc::channel();
        let reply = thread::spawn(move || {
            let completed_before_close = watchdog.recv_timeout(Duration::from_secs(2)).is_ok();
            drop(peer);
            completed_before_close
        });
        let result = container.check_runtime_protocol(deadline, || Ok(()));
        let _ = finished.send(());
        assert!(reply.join().unwrap(), "probe blocked until the peer closed");
        assert_eq!(
            result.unwrap_err().to_string(),
            "container startup timed out"
        );
    }

    #[test]
    fn runtime_protocol_probe_does_not_label_a_closed_socket_incompatible() {
        let mut container = test_container(Variant::Cpu, "test:cpu", Path::new("/model"));
        let (socket, peer) = UnixStream::pair().unwrap();
        container.socket = socket;
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        let deadline = std::time::Instant::now() + STARTUP_TIMEOUT;
        let error = container
            .check_runtime_protocol(deadline, || Ok(()))
            .unwrap_err();
        assert_eq!(error.to_string(), "runtime Varlink startup probe failed");
        assert_eq!(
            error.root_cause().to_string(),
            "runtime closed the protocol socket"
        );
    }

    #[test]
    fn runtime_protocol_probe_observes_cancellation_while_waiting() {
        let container = test_container(Variant::Cpu, "test:cpu", Path::new("/model"));
        let deadline = std::time::Instant::now() + STARTUP_TIMEOUT;
        let mut checks = 0;
        let error = container
            .check_runtime_protocol(deadline, || {
                checks += 1;
                if checks < 3 {
                    Ok(())
                } else {
                    Err("startup cancelled".into())
                }
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "startup cancelled");
    }

    #[test]
    fn nonterminal_embedding_retires_the_runtime() {
        let (socket, peer) = UnixStream::pair().unwrap();
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut container =
            test_container_with_child(Variant::Cpu, "test:cpu", Path::new("/model"), child, socket);
        let runtime = std::thread::spawn(move || {
            let (request, _) = aileron_runtime_wire::next_request(&peer).unwrap().unwrap();
            aileron_runtime_wire::reply(
                &peer,
                serde_json::json!({"id":request["id"], "embedding":[1.0]}),
            )
            .unwrap();
        });
        assert!(
            container
                .embed("text", "interactive")
                .unwrap_err()
                .to_string()
                .contains("nonterminal")
        );
        runtime.join().unwrap();
        let handle = ContainerHandle::new(container);
        assert!(handle.is_terminating());
        handle.process.wait_terminated_blocking();
    }

    #[test]
    fn shared_readers_retire_fatal_responses_before_child_exit() {
        for operation in ["describe", "ocr", "detect", "transcribe", "synthesize"] {
            for (code, fatal) in [("inference_failed", true), ("invalid_input", false)] {
                let (socket, peer) = UnixStream::pair().unwrap();
                let child = std::process::Command::new("python3")
                    .args([
                        "-u",
                        "-c",
                        r#"
import json, socket, sys
s = socket.socket(fileno=0)
while True:
    data = b""
    while not data.endswith(b"\0"):
        part = s.recv(8192)
        if not part: sys.exit()
        data += part
    request = json.loads(data[:-1])["parameters"]
    event = {"id":request["id"], "error":sys.argv[1], "reason":"fixture", "done":True}
    s.sendall(json.dumps({"error":"aileron.Runtime.Failed","parameters":event}).encode() + b"\0")
"#,
                        code,
                    ])
                    .stdin(Stdio::from(OwnedFd::from(peer)))
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut container = test_container_with_child(
                    Variant::Cpu,
                    "test:cpu",
                    Path::new("/model"),
                    child,
                    socket,
                );
                let result = match operation {
                    "describe" => container.describe(Vec::new(), "").map(|_| ()),
                    "ocr" => container.ocr(Vec::new(), "").map(|_| ()),
                    "detect" => container.detect(Vec::new(), "", "interactive").map(|_| ()),
                    "transcribe" => container.stream_transcribe(
                        Vec::new(),
                        None,
                        "transcribe",
                        "interactive",
                        |_| {},
                    ),
                    "synthesize" => {
                        container.stream_synthesize("hello", "", "", "interactive", |_| Ok(()))
                    }
                    _ => unreachable!(),
                };
                assert!(result.unwrap_err().to_string().contains(code));
                let handle = ContainerHandle::new(container);
                assert_eq!(handle.is_terminating(), fatal, "{operation}: {code}");
                handle.terminate();
                handle.process.wait_terminated_blocking();
            }
        }
    }

    #[test]
    fn startup_reservation_allows_other_warm_profile_and_coalesces_same_profile() {
        let pool = Arc::new(Mutex::new(ContainerPool::new()));
        let warm = ContainerHandle::new(test_container(
            Variant::Cpu,
            "test-image",
            Path::new("/model"),
        ));
        pool.lock()
            .unwrap()
            .containers
            .insert("warm".to_string(), warm.clone());
        let prepare = |pool: &mut ContainerPool, profile| {
            pool.prepare_startup(
                profile,
                0,
                LLAMA_RUNTIME_ID,
                &[RuntimeCandidate {
                    variant: Variant::Cpu,
                    image_ref: "test-image".to_string(),
                }],
                Path::new("/model"),
                &[RuntimeSpawnAttempt {
                    fit_profile: None,
                    variant: Variant::Cpu,
                    image_ref: "test-image".into(),
                    runtime_options: HashMap::new(),
                }],
            )
        };
        let PreparedStartup::Cold(plan) = prepare(&mut pool.lock().unwrap(), "cold").unwrap()
        else {
            panic!("expected cold startup");
        };
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker_pool = pool.clone();
        let worker = thread::spawn(move || {
            let container = test_container(Variant::Cpu, "test-image", Path::new("/model"));
            started_tx.send(()).unwrap();
            wait_for_runtime_ready(
                &ready_rx,
                || Ok(()),
                std::time::Instant::now() + STARTUP_TIMEOUT,
            )
            .unwrap();
            let handle = ContainerHandle::new(container);
            worker_pool
                .lock()
                .unwrap()
                .publish_startup(&plan, &handle)
                .unwrap();
            handle
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let mut guard = pool
            .try_lock()
            .expect("startup must not hold the pool lock");
        let PreparedStartup::Warm(reused) = prepare(&mut guard, "warm").unwrap() else {
            panic!("expected warm container");
        };
        assert!(warm.ptr_eq(&reused));
        assert!(prepare(&mut guard, "cold").is_err());
        drop(guard);
        ready_tx.send(Ok(())).unwrap();
        let started = worker.join().unwrap();
        let PreparedStartup::Warm(reused) = prepare(&mut pool.lock().unwrap(), "cold").unwrap()
        else {
            panic!("same profile should reuse completed startup");
        };
        assert!(started.ptr_eq(&reused));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_termination_does_not_block_executor_or_pool() {
        for evict in [false, true] {
            let container = test_container(Variant::Cpu, "test-image", Path::new("/model"));
            let process = container.process.clone();
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            container
                .process
                .process
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .before_terminate = Some(Box::new(move || {
                started_tx.send(()).unwrap();
                thread::sleep(std::time::Duration::from_millis(500));
            }));
            let mut pool = ContainerPool::new();
            pool.idle_timeout_secs = 0;
            pool.containers
                .insert("slow".to_string(), ContainerHandle::new(container));
            let pool = Arc::new(tokio::sync::Mutex::new(pool));
            let probe_pool = pool.clone();
            let probe = thread::spawn(move || {
                started_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
                loop {
                    if probe_pool.try_lock().is_ok() {
                        break true;
                    }
                    if std::time::Instant::now() >= deadline {
                        break false;
                    }
                    thread::sleep(std::time::Duration::from_millis(1));
                }
            });
            let started = std::time::Instant::now();
            let cleanup = tokio::spawn(async move {
                let mut pool = pool.lock().await;
                if evict {
                    pool.evict_idle();
                } else {
                    let handle = pool.containers["slow"].clone();
                    pool.kill_handle("slow", &handle);
                    handle.terminate();
                }
            });
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let responsive = started.elapsed() < std::time::Duration::from_millis(250);
            cleanup.await.unwrap();
            let pool_available = probe.join().unwrap();
            process.wait_terminated().await;
            assert!(responsive, "termination blocked the single-thread executor");
            assert!(pool_available, "termination held the global pool mutex");
        }
    }

    #[test]
    fn direct_subprocess_termination_is_repeatable_while_container_is_locked() {
        let handle = ContainerHandle::new(test_container(
            Variant::Cpu,
            "test-image",
            Path::new("/model"),
        ));
        let container = handle.lock().unwrap();
        let pid = container
            .process
            .process
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .child
            .id();
        handle.terminate();
        handle.terminate();
        assert!(handle.is_terminating());
        handle.process.wait_terminated_blocking();
        assert!(container.process.process.lock().unwrap().is_none());
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "child must be reaped"
        );
    }

    #[test]
    fn only_fatal_generation_errors_retire_the_handle() {
        for (code, fatal) in [
            ("context_window_exceeded", false),
            ("inference_failed", true),
        ] {
            let container = test_container(Variant::Cpu, "test:cpu", Path::new("/model"));
            let response: ContainerResponse = serde_json::from_value(serde_json::json!({
                "id":"request", "error":code, "reason":"test failure", "done":true
            }))
            .unwrap();
            assert!(container.check_response_error(&response).is_err());
            let handle = ContainerHandle::new(container);
            assert_eq!(handle.is_terminating(), fatal);
        }
    }

    #[test]
    fn image_identity_does_not_trust_a_digest_reference_for_manual_rootfs() {
        let store = tempfile::tempdir().unwrap();
        let image_ref = format!("example/runtime@sha256:{}", "a".repeat(64));
        let rootfs = store.path().join("rootfs").join(store_key(&image_ref));
        fs::create_dir_all(&rootfs).unwrap();
        fs::write(rootfs.join("runtime"), "original runtime").unwrap();
        let original = image_identity(&rootfs, &image_ref);
        assert!(original.starts_with("unverified:"));

        fs::write(rootfs.join("runtime"), "replacement runtime").unwrap();
        let replacement = image_identity(&rootfs, &image_ref);
        assert!(replacement.starts_with("unverified:"));
        assert_ne!(original, replacement);
    }

    #[test]
    fn image_identity_requires_a_matching_external_installation_record() {
        let store = tempfile::tempdir().unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let image_ref = format!("example/runtime@{digest}");
        let rootfs = store.path().join("rootfs").join(store_key(&image_ref));
        fs::create_dir_all(&rootfs).unwrap();
        let record = serde_json::json!({"image_ref":image_ref,"digest":digest});
        fs::write(
            rootfs.join("metadata.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        assert!(image_identity(&rootfs, &image_ref).starts_with("unverified:"));

        let metadata = store.path().join("metadata");
        fs::create_dir_all(&metadata).unwrap();
        let path = metadata.join(format!("{}.json", store_key(&image_ref)));
        for invalid in [
            serde_json::json!({"image_ref":"other/runtime:cpu","digest":digest}),
            serde_json::json!({"digest":digest}),
            serde_json::json!({"image_ref":image_ref,"digest":"sha256:invalid"}),
        ] {
            fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(image_identity(&rootfs, &image_ref).starts_with("unverified:"));
        }
        fs::write(&path, b"invalid JSON").unwrap();
        assert!(image_identity(&rootfs, &image_ref).starts_with("unverified:"));
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(image_identity(&rootfs, &image_ref), digest);
        assert_eq!(image_identity(&rootfs, &image_ref), digest);
    }

    #[test]
    fn image_identity_tracks_digest_changes_behind_a_mutable_tag() {
        let store = test_dir("image-identity");
        let metadata = store.join("metadata");
        fs::create_dir_all(&metadata).unwrap();
        let image_ref = "example/runtime:cpu";
        let path = metadata.join(format!("{}.json", store_key(image_ref)));
        let rootfs = store.join("rootfs").join(store_key(image_ref));
        for byte in ['a', 'b'] {
            let digest = format!("sha256:{}", byte.to_string().repeat(64));
            fs::write(
                &path,
                serde_json::to_vec(&serde_json::json!({"image_ref":image_ref,"digest":digest}))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(image_identity(&rootfs, image_ref), digest);
        }
        fs::remove_dir_all(store).unwrap();
        assert_ne!(
            image_identity(&rootfs, image_ref),
            image_identity(&rootfs, image_ref)
        );
    }

    #[test]
    fn startup_timeout_and_cancellation_reap_child() {
        for cancel in [false, true] {
            let container = test_container(Variant::Cpu, "test-image", Path::new("/model"));
            let process = container.process.clone();
            let pid = process.process.lock().unwrap().as_ref().unwrap().child.id();
            let (_tx, rx) = std::sync::mpsc::channel();
            let started = std::time::Instant::now();
            let result = wait_for_runtime_ready(
                &rx,
                || {
                    if cancel {
                        Err("request cancelled".to_string())
                    } else {
                        Ok(())
                    }
                },
                started + std::time::Duration::from_millis(30),
            );
            assert!(result.unwrap_err().to_string().contains(if cancel {
                "cancelled"
            } else {
                "timed out"
            }));
            drop(container);
            process.wait_terminated_blocking();
            assert!(process.process.lock().unwrap().is_none());
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "child must be reaped"
            );
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
        }
    }

    #[test]
    fn abandoned_or_killed_startup_releases_reservation_without_publishing() {
        let mut pool = ContainerPool::new();
        let prepare = |pool: &mut ContainerPool| {
            pool.prepare_startup(
                "cold",
                0,
                LLAMA_RUNTIME_ID,
                &[RuntimeCandidate {
                    variant: Variant::Cpu,
                    image_ref: "test-image".to_string(),
                }],
                Path::new("/model"),
                &[RuntimeSpawnAttempt {
                    fit_profile: None,
                    variant: Variant::Cpu,
                    image_ref: "test-image".into(),
                    runtime_options: HashMap::new(),
                }],
            )
        };
        let PreparedStartup::Cold(plan) = prepare(&mut pool).unwrap() else {
            panic!("cold");
        };
        assert!(
            plan.spawn(|_| {}, || Ok(()), std::time::Instant::now())
                .err()
                .unwrap()
                .to_string()
                .contains("timed out")
        );
        drop(plan);
        let PreparedStartup::Cold(plan) = prepare(&mut pool).unwrap() else {
            panic!("cold");
        };
        let _ = pool.kill("cold");
        let handle = ContainerHandle::new_pending(test_container(
            Variant::Cpu,
            "test-image",
            Path::new("/model"),
        ));
        assert!(pool.publish_startup(&plan, &handle).is_err());
        assert!(
            plan.spawn(
                |_| {},
                || Ok(()),
                std::time::Instant::now() + STARTUP_TIMEOUT
            )
            .is_err()
        );
        drop(plan);
        assert!(prepare(&mut pool).is_ok());
        assert!(pool.containers.is_empty());
    }

    #[test]
    fn structured_response_error_returns_immediately() {
        let resp = ContainerResponse {
            id: "request-1".to_string(),
            token: None,
            timing: None,
            speaker_turn_next: None,
            speaker_spans: None,
            result: None,
            snapshot: None,
            tool_calls: None,
            embedding: None,
            audio: None,
            sample_rate: None,
            channels: None,
            sample_format: None,
            error: Some("schema_validation_failed".to_string()),
            reason: Some("expected object".to_string()),
            prompt_tokens: None,
            max_tokens: None,
            context_tokens: None,
            operation: None,
            done: None,
        };

        let err = structured_response_result(resp, &serde_json::json!({}))
            .expect_err("structured error response should fail");

        assert!(err.to_string().contains("expected object"));
    }

    #[test]
    fn structured_response_validates_result() {
        let resp = ContainerResponse {
            id: "request-1".to_string(),
            token: None,
            timing: None,
            speaker_turn_next: None,
            speaker_spans: None,
            result: Some(r#"{"name":"Ada"}"#.to_string()),
            snapshot: None,
            tool_calls: None,
            embedding: None,
            audio: None,
            sample_rate: None,
            channels: None,
            sample_format: None,
            error: None,
            reason: None,
            prompt_tokens: None,
            max_tokens: None,
            context_tokens: None,
            operation: None,
            done: Some(true),
        };
        let schema = serde_json::json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" }
            }
        });

        let result = structured_response_result(resp, &schema)
            .expect("valid structured response should succeed");

        assert_eq!(result.as_deref(), Some(r#"{"name":"Ada"}"#));
    }

    #[test]
    fn container_response_deserializes_context_telemetry() {
        let resp: ContainerResponse = serde_json::from_str(
            r#"{
                "id":"request-1",
                "error":"context_window_exceeded",
                "reason":"prompt plus requested output exceeds context: 4200 + 512 > 4096",
                "prompt_tokens":4200,
                "max_tokens":512,
                "context_tokens":4096,
                "operation":"generate",
                "done":true
            }"#,
        )
        .expect("deserialize context telemetry response");

        assert_eq!(resp.error.as_deref(), Some("context_window_exceeded"));
        assert_eq!(resp.prompt_tokens, Some(4200));
        assert_eq!(resp.max_tokens, Some(512));
        assert_eq!(resp.context_tokens, Some(4096));
        assert_eq!(resp.operation.as_deref(), Some("generate"));
    }

    #[test]
    fn text_stream_response_forwards_multiple_transcription_tokens() {
        let input = concat!(
            r#"{"id":"other","token":"skip","done":true}"#,
            "\n",
            r#"{"id":"request-1","token":"Hello ","timing":{"start_ms":0,"end_ms":310},"speaker_turn_next":true,"speaker_spans":[{"speaker_id":2,"start_ms":15,"end_ms":290}]}"#,
            "\n",
            r#"{"id":"request-1","token":"world","done":true}"#,
            "\n"
        );
        let mut reader = BufReader::new(std::io::Cursor::new(input.as_bytes()));
        let mut tokens = Vec::new();

        read_segment_stream_response(
            &mut reader,
            "request-1",
            |segment| {
                tokens.push((
                    segment.text,
                    segment.timing.map(|t| (t.start_ms, t.end_ms)),
                    segment.speaker_turn_next,
                    segment.speaker_spans.map(|spans| {
                        spans
                            .into_iter()
                            .map(|s| (s.speaker_id, s.start_ms, s.end_ms))
                            .collect::<Vec<_>>()
                    }),
                ));
            },
            None,
        )
        .expect("streamed segments should be read");

        assert_eq!(
            tokens,
            vec![
                (
                    "Hello ".into(),
                    Some((0, 310)),
                    Some(true),
                    Some(vec![(2, 15, 290)])
                ),
                ("world".into(), None, None, None)
            ]
        );
    }

    #[test]
    fn text_stream_response_preserves_transcribe_aggregate_result() {
        let input = concat!(
            r#"{"id":"request-1","token":"Segment one. "}"#,
            "\n",
            r#"{"id":"request-1","token":"Segment two.","done":true}"#,
            "\n"
        );
        let mut reader = BufReader::new(std::io::Cursor::new(input.as_bytes()));
        let mut transcript = String::new();

        read_text_stream_response(
            &mut reader,
            "request-1",
            |token| transcript.push_str(&token),
            None,
        )
        .expect("streamed tokens should aggregate");

        assert_eq!(transcript, "Segment one. Segment two.");
    }

    #[test]
    fn transcribe_request_includes_language_and_task() {
        let req = transcribe_parameters("request-1", Some("en"), "translate", "interactive");
        let (frame, files) = aileron_runtime_wire::prepare_call(
            serde_json::to_value(req).unwrap(),
            Some(InputMedia::Audio(b"pcm")),
        )
        .unwrap();
        let value = &frame["parameters"];
        assert_eq!(value["id"], "request-1");
        assert_eq!(frame["method"], "aileron.Runtime.Transcribe");
        assert!(value.get("type").is_none());
        assert_eq!(files.read(&value["audio"], 3).unwrap(), b"pcm");
        assert_eq!(value["task"], "translate");
        assert_eq!(value["language_hint"], "en");
    }

    #[test]
    fn schema_validation_rejects_missing_and_additional_object_fields() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" }
            },
            "additionalProperties": false
        });

        let missing =
            validate_json_schema(r#"{}"#, &schema).expect_err("missing required field should fail");
        let additional = validate_json_schema(r#"{"name":"Ada","extra":true}"#, &schema)
            .expect_err("additional property should fail");

        assert!(missing.to_string().contains("missing required field"));
        assert!(
            additional
                .to_string()
                .contains("unexpected additional property")
        );
    }

    #[test]
    fn schema_validation_checks_array_item_types_and_bounds() {
        let schema = serde_json::json!({
            "type": "array",
            "items": { "type": "integer" },
            "minItems": 1,
            "maxItems": 2
        });

        validate_json_schema("[1, 2]", &schema).expect("valid bounded array");

        assert!(
            validate_json_schema("[]", &schema)
                .expect_err("too few items should fail")
                .to_string()
                .contains("minItems")
        );
        assert!(
            validate_json_schema("[1, 2, 3]", &schema)
                .expect_err("too many items should fail")
                .to_string()
                .contains("maxItems")
        );
        assert!(
            validate_json_schema("[1.5]", &schema)
                .expect_err("non-integer item should fail")
                .to_string()
                .contains("expected integer")
        );
    }

    #[hegel::test]
    fn schema_validation_accepts_generated_values_inside_string_and_number_bounds(tc: TestCase) {
        let count = tc.draw(gs::integers::<u64>().min_value(1).max_value(10));
        let name = "x".repeat(count as usize);
        let score = tc.draw(gs::integers::<i64>().min_value(0).max_value(100));
        let data = serde_json::json!({ "name": name, "score": score }).to_string();
        let schema = serde_json::json!({
            "type": "object",
            "required": ["name", "score"],
            "properties": {
                "name": { "type": "string", "minLength": 1, "maxLength": 10 },
                "score": { "type": "integer", "minimum": 0, "maximum": 100 }
            }
        });

        validate_json_schema(&data, &schema).expect("generated data should satisfy schema");
    }

    #[test]
    fn schema_validation_checks_enum_and_unsupported_schema_keywords() {
        let enum_schema = serde_json::json!({ "enum": ["red", "blue"] });
        let ref_schema = serde_json::json!({ "$ref": "#/defs/name" });
        let unsupported_schema = serde_json::json!({ "type": "date" });

        validate_json_schema(r#""red""#, &enum_schema).expect("enum member should pass");
        assert!(
            validate_json_schema(r#""green""#, &enum_schema)
                .expect_err("non-member should fail")
                .to_string()
                .contains("not in enum")
        );
        assert!(
            validate_json_schema(r#""red""#, &ref_schema)
                .expect_err("$ref should fail explicitly")
                .to_string()
                .contains("$ref is not supported")
        );
        assert!(
            validate_json_schema(r#""2026-06-20""#, &unsupported_schema)
                .expect_err("unsupported type should fail")
                .to_string()
                .contains("unsupported schema type")
        );
    }

    #[test]
    fn rocm_tag_detection_ignores_registry_port() {
        assert!(image_ref_uses_tag(
            "localhost:5000/aileron/summarize:rocm",
            "rocm"
        ));
        assert!(!image_ref_uses_tag(
            "localhost:5000/aileron/summarize",
            "rocm"
        ));
    }

    fn running_llama_server_pid(container: &Container) -> u32 {
        fn descendants(pid: u32, output: &mut Vec<u32>) {
            let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                .unwrap_or_default();
            for child in children
                .split_whitespace()
                .filter_map(|s| s.parse::<u32>().ok())
            {
                output.push(child);
                descendants(child, output);
            }
        }
        let mut children = Vec::new();
        descendants(
            container
                .process
                .process
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .child
                .id(),
            &mut children,
        );
        *children
            .iter()
            .find(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmd| {
                    cmd.split(|b| *b == 0).next() == Some(b"/usr/local/bin/llama-server".as_slice())
                })
            })
            .expect("server is a descendant of the container process")
    }

    #[test]
    #[ignore = "requires exported llama-server rootfs, a local instruct model, and crun"]
    fn llama_server_roundtrip_and_cancellation_through_container_wrapper() {
        use std::time::Duration;
        let image_ref = std::env::var("AILERON_LLAMA_SERVER_IMAGE")
            .expect("set AILERON_LLAMA_SERVER_IMAGE to the exported image reference");
        let artifact_path = PathBuf::from(
            std::env::var("AILERON_LLAMA_SERVER_MODEL_DIR")
                .expect("set AILERON_LLAMA_SERVER_MODEL_DIR to a directory containing model.gguf"),
        );
        let store =
            PathBuf::from(std::env::var("AILERON_OCI_STORE").expect("set AILERON_OCI_STORE"));
        let options = HashMap::from([
            ("N_CTX".into(), "4096".into()),
            ("N_THREADS".into(), "2".into()),
        ]);
        let mut container = Container::spawn(
            LLAMA_RUNTIME_ID,
            0,
            &RuntimeCandidate {
                variant: Variant::Cpu,
                image_ref,
            },
            &artifact_path,
            &options,
            "8g",
            &store,
            &default_system_oci_store(),
            |status| eprintln!("{status}"),
            || Ok(()),
        )
        .expect("spawn private server runtime");

        let server_pid = running_llama_server_pid(&container);
        for network_file in ["tcp", "tcp6"] {
            let sockets =
                std::fs::read_to_string(format!("/proc/{server_pid}/net/{network_file}")).unwrap();
            assert!(
                !sockets
                    .lines()
                    .skip(1)
                    .any(|line| line.split_whitespace().nth(3) == Some("0A")),
                "unexpected TCP listener"
            );
        }
        assert_ne!(
            std::fs::read_link(format!("/proc/{server_pid}/ns/mnt")).unwrap(),
            std::fs::read_link("/proc/self/ns/mnt").unwrap()
        );
        let sockets = std::fs::read_to_string(format!("/proc/{server_pid}/net/unix")).unwrap();
        let socket = sockets
            .lines()
            .filter_map(|line| line.split_whitespace().last())
            .find(|path| path.starts_with("/tmp/aileron-llama-") && path.ends_with("/server.sock"))
            .expect("private Unix listener exists");
        assert!(
            !Path::new(socket).exists(),
            "socket must not be exposed on host /tmp"
        );

        let mut answer = String::new();
        container
            .generate(
                None,
                "Say hello briefly.",
                None,
                32,
                "interactive",
                |text| answer.push_str(&text),
            )
            .unwrap();
        assert!(!answer.trim().is_empty());
        let schema = serde_json::json!({"type":"object","required":["name"],"properties":{"name":{"type":"string"}},"additionalProperties":false});
        let result = container
            .generate_structured(None, "Return a JSON object with name Ada.", 128, &schema)
            .unwrap();
        validate_json_schema(&result, &schema).unwrap();

        let mut snapshots = Vec::new();
        container
            .stream_structured(
                None,
                "Return a JSON object with name Ada.",
                None,
                128,
                &schema,
                "interactive",
                Vec::new(),
                Vec::new(),
                None,
                None,
                |snapshot, tools, done| {
                    assert!(tools.is_empty());
                    snapshots.push((snapshot, done));
                },
            )
            .unwrap();
        assert_eq!(snapshots.len(), 2);
        assert!(!snapshots[0].1);
        assert!(snapshots[1].1);
        assert_eq!(snapshots[0].0, snapshots[1].0);

        let mut reuses_prefix = |session: Option<&str>| {
            let mut request = ContainerRequest::new(Uuid::new_v4().to_string(), "generate");
            request.prompt_cache_session = session.map(String::from);
            request.prompt = Some("Answer briefly: what color is the sky?".into());
            request.max_tokens = Some(1);
            let mut cached_tokens = None;
            container
                .stream_generation(&request, |event| {
                    if event["done"] == true {
                        cached_tokens =
                            event["timing_passes"][0]["engine"]["cached_tokens"].as_u64();
                    }
                    Ok(())
                })
                .unwrap();
            cached_tokens.expect("server cache telemetry") > 0
        };
        for (session, expect_reuse) in [
            (Some("one"), false),
            (Some("one"), true),
            (Some("two"), false),
            (Some("one"), true),
            (Some("three"), false),
            (Some("two"), false),
            (None, false),
            (Some("three"), false),
        ] {
            assert_eq!(reuses_prefix(session), expect_reuse, "{session:?}");
        }

        fn only_entry(directory: &Path) -> PathBuf {
            let mut entries = fs::read_dir(directory).unwrap();
            let path = entries.next().expect("expected one entry").unwrap().path();
            assert!(entries.next().is_none(), "extra entry in {directory:?}");
            path
        }
        let cache_mount = PathBuf::from(format!("/proc/{server_pid}/root/tmp/aileron-slot-cache"));
        let snapshots = only_entry(&cache_mount);
        for remove in [false, true] {
            assert!(!reuses_prefix(None));
            assert!(!reuses_prefix(Some("one")));
            assert!(!reuses_prefix(Some("two")));
            let snapshot = only_entry(&snapshots);
            if remove {
                fs::remove_file(snapshot).unwrap();
            } else {
                let mut bytes = fs::read(&snapshot).unwrap();
                *bytes.last_mut().unwrap() ^= 1;
                fs::write(snapshot, bytes).unwrap();
            }
            assert!(!reuses_prefix(Some("one")));
            assert!(reuses_prefix(Some("one")));
        }
        assert!(!reuses_prefix(None));
        let filler = tempfile::tempfile_in(cache_mount).unwrap();
        rustix::fs::fallocate(
            &filler,
            rustix::fs::FallocateFlags::empty(),
            0,
            64 * 1024 * 1024,
        )
        .unwrap();
        assert!(!reuses_prefix(Some("one")));
        assert!(!reuses_prefix(Some("two")));
        drop(filler);
        assert!(!reuses_prefix(Some("one")));
        assert!(reuses_prefix(Some("one")));

        let oversized = "word ".repeat(5000);
        let error = container
            .generate(None, &oversized, None, 16, "interactive", |_| {})
            .expect_err("prompt must exceed the configured context window");
        assert!(
            error.to_string().contains("context_window_exceeded"),
            "{error}"
        );

        let mut limited = ContainerRequest::new("one-token".into(), "generate");
        limited.prompt = Some("Write a very long story about a journey.".into());
        limited.max_tokens = Some(1);
        container.call(&limited, None).unwrap();
        loop {
            let response = aileron_runtime_wire::next_event(&container.socket).unwrap();
            assert!(response.get("error").is_none(), "{response}");
            if response["done"] == true {
                assert_eq!(response["finish_reason"], "length");
                assert_eq!(response["usage"]["completion_tokens"], 1);
                break;
            }
        }

        let handle = ContainerHandle::new(container);
        let worker_handle = handle.clone();
        let (token_tx, token_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let result = worker_handle.lock().unwrap().generate(
                None,
                "Write a very long story about a journey.",
                None,
                2048,
                "interactive",
                |_| {
                    let _ = token_tx.send(());
                },
            );
            let _ = result_tx.send(result);
        });
        token_rx
            .recv_timeout(Duration::from_secs(120))
            .expect("generation started");
        handle.terminate();
        let _ = result_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("cancelled read unblocks");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Path::new(&format!("/proc/{server_pid}")).exists()
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !Path::new(&format!("/proc/{server_pid}")).exists(),
            "cancelled server process remains"
        );
    }

    #[test]
    #[ignore = "requires exported llama-server rootfs, a local instruct model, and crun"]
    fn llama_server_fatal_error_retires_container() {
        let image_ref = std::env::var("AILERON_LLAMA_SERVER_IMAGE").unwrap();
        let artifact_path = PathBuf::from(std::env::var("AILERON_LLAMA_SERVER_MODEL_DIR").unwrap());
        let store = PathBuf::from(std::env::var("AILERON_OCI_STORE").unwrap());
        let mut container = Container::spawn(
            LLAMA_RUNTIME_ID,
            0,
            &RuntimeCandidate {
                variant: Variant::Cpu,
                image_ref,
            },
            &artifact_path,
            &HashMap::from([("N_THREADS".into(), "2".into())]),
            "8g",
            &store,
            &default_system_oci_store(),
            |_| {},
            || Ok(()),
        )
        .unwrap();
        let error = container.generate_structured(None, "Return name Ada in a JSON object.", 1,
            &serde_json::json!({"type":"object","required":["name"],"properties":{"name":{"type":"string"}}}))
            .expect_err("one output token cannot complete the required JSON object");
        assert!(
            error.to_string().contains("schema_validation_failed"),
            "{error}"
        );
        container
            .generate(None, "Say hello.", None, 16, "interactive", |_| {})
            .expect("request errors preserve the loaded server");
        let pid = running_llama_server_pid(&container);
        assert!(
            std::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
        let error = container
            .generate(None, "Say hello.", None, 16, "interactive", |_| {})
            .expect_err("server crash must fail the request");
        assert!(error.to_string().contains("inference_failed"), "{error}");
        let handle = ContainerHandle::new(container);
        assert!(
            handle.is_terminating(),
            "a fatal runtime error must retire the pooled handle before another request"
        );
    }

    #[test]
    #[ignore = "requires a prebuilt stub runtime rootfs and crun"]
    fn stub_runtime_roundtrip_through_container_wrapper() {
        let image_ref = std::env::var("AILERON_STUB_IMAGE")
            .unwrap_or_else(|_| "localhost/aileron/stub:ci".to_string());
        let oci_store = std::env::var("AILERON_OCI_STORE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| default_oci_store());
        let artifact_path =
            std::env::temp_dir().join(format!("aileron-stub-artifacts-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&artifact_path).expect("create temporary artifact directory");
        let candidate = RuntimeCandidate {
            variant: Variant::Cpu,
            image_ref: image_ref.clone(),
        };

        let mut container = Container::spawn(
            LLAMA_RUNTIME_ID,
            0,
            &candidate,
            &artifact_path,
            &HashMap::new(),
            "512m",
            &oci_store,
            &default_system_oci_store(),
            |_| {},
            || Ok(()),
        )
        .expect("spawn stub runtime");

        let mut generated = String::new();
        container
            .generate(None, "hello world", None, 16, "interactive", |token| {
                generated.push_str(&token)
            })
            .expect("generate through container wrapper");
        assert!(!generated.is_empty());

        let schema = serde_json::json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" }
            }
        });
        let structured = container
            .generate_structured(None, "extract", 64, &schema)
            .expect("generate structured through container wrapper");
        let structured_json: serde_json::Value =
            serde_json::from_str(&structured).expect("structured result is JSON");
        assert!(structured_json.get("name").is_some());

        let transcript = container
            .transcribe(Vec::new(), None, "transcribe")
            .expect("transcribe through container wrapper");
        assert!(!transcript.is_empty());

        let mut streamed_transcript = String::new();
        container
            .stream_transcribe(Vec::new(), None, "transcribe", "interactive", |segment| {
                streamed_transcript.push_str(&segment.text)
            })
            .expect("stream transcribe through container wrapper");
        assert!(!streamed_transcript.is_empty());

        let mut synthesis_chunks = Vec::new();
        container
            .stream_synthesize("Hello from the stub.", "", "en", "interactive", |chunk| {
                synthesis_chunks.push(chunk);
                Ok(())
            })
            .expect("synthesize through container wrapper");
        assert!(synthesis_chunks.len() >= 2);
        assert!(
            synthesis_chunks
                .iter()
                .all(|chunk| !chunk.audio_base64.is_empty())
        );
        assert!(
            synthesis_chunks
                .iter()
                .all(|chunk| chunk.sample_rate == 24_000
                    && chunk.channels == 1
                    && chunk.sample_format == "s16le")
        );

        let translation = container
            .transcribe(Vec::new(), None, "translate")
            .expect("translate through container wrapper");
        assert!(!translation.is_empty());

        let embedding = container
            .embed("hello world", "interactive")
            .expect("embed through container wrapper");
        assert!(!embedding.is_empty());

        let description = container
            .describe(Vec::new(), "")
            .expect("describe through container wrapper");
        assert!(!description.is_empty());

        let extracted = container
            .ocr(Vec::new(), "")
            .expect("ocr through container wrapper");
        assert!(!extracted.is_empty());

        let detections = container
            .detect(Vec::new(), "", "interactive")
            .expect("detect through container wrapper");
        assert!(!detections.is_empty());

        let masks = container
            .segment(Vec::new(), "", "interactive", Vec::new(), Vec::new())
            .expect("segment through container wrapper");
        assert!(!masks.is_empty());

        let depth = container
            .depth(Vec::new(), "", "interactive")
            .expect("depth through container wrapper");
        assert!(!depth.values.is_empty());

        let mut pool = ContainerPool::new();
        pool.oci_store = oci_store.clone();
        let acquire = |pool: &mut ContainerPool| {
            pool.get_or_spawn(
                "speech",
                Variant::Cpu,
                &image_ref,
                &artifact_path,
                &HashMap::new(),
                |_| {},
            )
            .unwrap()
        };
        let speech = acquire(&mut pool);
        let error = speech
            .lock()
            .unwrap()
            .stream_synthesize("Hello from the stub.", "", "en", "interactive", |_| {
                bail!("consumer closed")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "consumer closed");
        assert!(speech.is_terminating());
        let replacement = acquire(&mut pool);
        assert!(!Arc::ptr_eq(&speech.inner, &replacement.inner));
        assert!(
            !replacement
                .lock()
                .unwrap()
                .embed("next request", "interactive")
                .unwrap()
                .is_empty()
        );
        replacement.terminate();
        replacement.process.wait_terminated_blocking();

        // Killing only the crun monitor leaves the payload's socket open.
        let container_id = container.container_id.clone().unwrap();
        let bundle_dir = container
            .process
            .process
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            ._bundle
            .as_ref()
            .unwrap()
            .bundle_dir
            .clone();
        let handle = ContainerHandle::new(container);
        let reader = handle.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader_thread = thread::spawn(move || {
            let result = aileron_runtime_wire::read_frame(&reader.lock().unwrap().socket)
                .map(|frame| usize::from(frame.is_some()));
            let _ = done_tx.send(result);
        });
        handle.terminate();
        assert_eq!(
            done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("termination must close the runtime socket")
                .unwrap(),
            0
        );
        handle.process.wait_terminated_blocking();
        assert!(
            !std::process::Command::new("crun")
                .args(["state", &container_id])
                .output()
                .unwrap()
                .status
                .success(),
            "termination must remove OCI state"
        );
        handle.terminate();
        reader_thread.join().unwrap();
        drop(handle);
        assert!(
            !bundle_dir.exists(),
            "retired launch bundle must be removed"
        );

        let mut checks = 0;
        let cancelled = Container::spawn(
            LLAMA_RUNTIME_ID,
            0,
            &candidate,
            &artifact_path,
            &HashMap::new(),
            "512m",
            &oci_store,
            &default_system_oci_store(),
            |_| {},
            || {
                checks += 1;
                if checks > 1 {
                    Err("cancelled in startup test".into())
                } else {
                    Ok(())
                }
            },
        )
        .err()
        .expect("cancel before publishing the ready container");
        assert!(cancelled.to_string().contains("cancelled in startup test"));
        let listed = std::process::Command::new("crun")
            .args(["list", "--format", "json"])
            .output()
            .unwrap();
        assert!(listed.status.success());
        let records: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap();
        for record in records {
            let Some(bundle) = record["bundle"].as_str() else {
                continue;
            };
            let Ok(config) = std::fs::read(Path::new(bundle).join("config.json")) else {
                continue;
            };
            let config: Value = serde_json::from_slice(&config).unwrap();
            assert!(
                !config["mounts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|mount| { mount["source"].as_str() == artifact_path.to_str() }),
                "startup cancellation left a container record: {record}"
            );
        }

        let _ = std::fs::remove_dir_all(&artifact_path);
    }
}
