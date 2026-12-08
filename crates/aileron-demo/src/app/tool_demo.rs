use super::{ModelPortal, create_session, generation_options, stream_guided};
use aileron_portal_client::{GuidedInput, ToolCall, ToolDefinition, ToolResult};
use serde::Deserialize;
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zbus::block_on;

const STORAGE_SCAN_BUDGET: Duration = Duration::from_secs(5);
const STORAGE_SCAN_ENTRY_LIMIT: usize = 50_000;
const STORAGE_SCAN_MAX_DEPTH: usize = 8;
const STORAGE_SCAN_RESULT_LIMIT: usize = 20;
const STORAGE_SCAN_HUMAN_UNIT: u64 = 1024;

pub(crate) enum ToolEvent {
    Trace(String),
    ConfirmationRequested {
        tool_name: String,
        arguments_json: String,
        response_tx: std::sync::mpsc::Sender<bool>,
    },
    Final(String),
    Cancelled(String),
    Error(String),
    Done,
}

#[derive(Clone, Copy)]
pub(crate) enum ToolDemoCase {
    CharacterCounter,
    LinuxDiagnostics,
    StorageCleanupAdvisor,
}

impl ToolDemoCase {
    pub(crate) fn labels() -> [&'static str; 3] {
        [
            ToolDemoCase::CharacterCounter.label(),
            ToolDemoCase::LinuxDiagnostics.label(),
            ToolDemoCase::StorageCleanupAdvisor.label(),
        ]
    }

    pub(crate) fn index(&self) -> u32 {
        match self {
            ToolDemoCase::CharacterCounter => 0,
            ToolDemoCase::LinuxDiagnostics => 1,
            ToolDemoCase::StorageCleanupAdvisor => 2,
        }
    }

    pub(crate) fn from_index(index: u32) -> Option<Self> {
        match index {
            0 => Some(ToolDemoCase::CharacterCounter),
            1 => Some(ToolDemoCase::LinuxDiagnostics),
            2 => Some(ToolDemoCase::StorageCleanupAdvisor),
            _ => None,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            ToolDemoCase::CharacterCounter => "Character counter",
            ToolDemoCase::LinuxDiagnostics => "Linux PC diagnostics",
            ToolDemoCase::StorageCleanupAdvisor => "Storage cleanup advisor",
        }
    }

    pub(crate) fn default_prompt(&self) -> &'static str {
        match self {
            ToolDemoCase::CharacterCounter => {
                "How many times does the letter r occur in strawrberrry?"
            }
            ToolDemoCase::LinuxDiagnostics => {
                "Analyze this Linux PC for recent failures or resource problems and recommend safe bugfix steps."
            }
            ToolDemoCase::StorageCleanupAdvisor => {
                "Inspect this Linux PC's storage usage and recommend safe commands to reclaim space."
            }
        }
    }

    pub(crate) fn ready_detail(&self) -> &'static str {
        match self {
            ToolDemoCase::CharacterCounter => {
                "Run the deterministic character-counter tool through the Language portal."
            }
            ToolDemoCase::LinuxDiagnostics => {
                "Collect read-only Linux PC diagnostics locally, then ask the model for fix guidance."
            }
            ToolDemoCase::StorageCleanupAdvisor => {
                "Inspect readable directories on local mounted filesystems within strict time and entry limits, then ask the model for cleanup guidance."
            }
        }
    }

    pub(crate) fn running_detail(&self) -> &'static str {
        match self {
            ToolDemoCase::CharacterCounter => "The app owns the loop and executes tools locally.",
            ToolDemoCase::LinuxDiagnostics => {
                "The app is waiting for approval before collecting bounded, read-only PC diagnostics."
            }
            ToolDemoCase::StorageCleanupAdvisor => {
                "The app is waiting for approval before reading filesystem usage and largest directories without elevated privileges."
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct GuidedToolLoopResponse {
    action: String,
    tool_name: String,
    word: String,
    character: String,
    #[serde(default)]
    answer: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuidedDiagnosticsLoopResponse {
    #[serde(default)]
    action: String,
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    lines: Option<serde_json::Number>,
    #[serde(default)]
    tool_input: String,
    #[serde(default)]
    answer: String,
}

#[derive(Clone)]
struct DiagnosticCommand {
    label: String,
    program: String,
    args: Vec<String>,
}

#[derive(Clone)]
struct StorageMount {
    path: PathBuf,
    file_system: String,
    device: u64,
}

struct StorageDirectorySize {
    path: PathBuf,
    bytes: u64,
    complete: bool,
}

struct StorageScanState {
    deadline: Instant,
    entries_scanned: usize,
    limit_reached: bool,
    depth_limit_reached: bool,
    unreadable_directories: usize,
    seen_files: HashSet<(u64, u64)>,
    mount_paths: HashSet<PathBuf>,
}

struct DirectoryScan {
    bytes: u64,
    complete: bool,
}

pub(crate) fn run_tool_demo(
    case: ToolDemoCase,
    prompt: &str,
    tx: std::sync::mpsc::Sender<ToolEvent>,
) -> anyhow::Result<()> {
    let (instructions, fields, tools, budget, loop_prompt) = match case {
        ToolDemoCase::CharacterCounter => (
            "You are a small local agent. Return guided JSON. Use action=call_tool when exact character counting is needed. Use action=final only after tool_result is provided.",
            guided_tool_loop_fields(),
            count_tool_definitions()?,
            // Reasoning models need room to finish thinking before emitting guided JSON.
            1024,
            format!(
                "Available app tool:\n- count_character_occurrences(word: string, character: string): exact deterministic count.\n\nUser request: {prompt}\n\nReturn action=call_tool with tool_name=count_character_occurrences, word, and character if this needs exact counting. Return action=final only if no tool is needed."
            ),
        ),
        ToolDemoCase::LinuxDiagnostics => (
            "You are a local Linux PC diagnostics assistant. Choose only the app-provided read-only diagnostics tools needed for the user's question before answering. Recommend safe bugfix steps, but do not claim that you changed the machine.",
            guided_linux_pc_diagnostics_loop_fields(),
            linux_pc_diagnostics_tool_definitions()?,
            384,
            format!(
                "Available read-only app tools:\n- get_kernel_os_version(): uname -a.\n- get_uptime_load(): uptime.\n- get_disk_usage(): df excluding tmpfs/devtmpfs.\n- get_memory_summary(): free -h.\n- get_swap_devices(): swapon --show.\n- get_failed_system_units(): systemctl --failed.\n- get_system_unit_status(unit): systemctl status for a safe unit name.\n- get_system_unit_journal(unit, lines): recent journal for a safe system unit.\n- get_recent_system_warnings(lines): recent system warning journal.\n- get_recent_kernel_warnings(lines): recent kernel warning journal.\n- get_failed_user_units(): systemctl --user --failed.\n- get_user_unit_status(unit): user systemctl status for a safe unit name.\n- get_user_unit_journal(unit, lines): recent user journal for a safe unit.\n- get_recent_user_warnings(lines): recent user warning journal.\n\nPolicy:\n- The app may read local status and logs only.\n- Choose only the specific tools needed for the user's question; do not run every tool by default.\n- Do not run repair commands automatically.\n- Final answers should include likely cause, evidence from logs/status, and safe commands the user can review.\n\nUser request: {prompt}\n\nPrefer native tool calls and call one or more concrete tools. If native tool calls are unavailable, return JSON with action=call_tool, one tool_name, and optional unit/lines."
            ),
        ),
        ToolDemoCase::StorageCleanupAdvisor => (
            "You are a local Linux storage advisor. Request the app-provided storage usage tool before making recommendations. Never ask the app to run a cleanup command. After receiving evidence, recommend specific safe commands for the user to review, explain what each command removes, and warn about commands that need extra care.",
            guided_linux_pc_diagnostics_loop_fields(),
            storage_usage_tool_definitions()?,
            512,
            format!(
                "Available read-only app tool:\n- get_storage_usage(): report mounted filesystem usage and largest readable directories from a globally bounded scan.\n\nPolicy:\n- The app owns tool execution and validates the tool name.\n- Collection is read-only, runs without elevated privileges, and never deletes or modifies files.\n- Use measured paths and sizes to recommend specific cleanup commands for the user to review.\n- Prefer known cache, package-cache, and journal cleanup commands. For unknown paths, suggest inspection before deletion. Explain what each command removes and any risk or privilege requirement.\n- Do not recommend deleting personal files, and do not claim that cleanup happened.\n\nUser request: {prompt}\n\nCall get_storage_usage now, then return an evidence-based cleanup plan."
            ),
        ),
    };
    let session = create_session(ModelPortal::Language, "language.analyze", instructions)?;
    let options = generation_options(budget, "", "");
    let input = GuidedInput {
        prompt: &loop_prompt,
        fields: &fields,
        tools: &tools,
        ..Default::default()
    };
    let outcome = run_tool_round(case, prompt, &tx, &input, |request| {
        stream_guided(&session, request, options.clone(), |_| Ok(()))
    });
    let closed = block_on(session.close());
    let event = outcome?;
    closed?;
    let completed = matches!(event, ToolEvent::Final(_));
    tx.send(event)?;
    if completed {
        tx.send(ToolEvent::Done)?;
    }
    Ok(())
}

fn run_tool_round(
    case: ToolDemoCase,
    prompt: &str,
    tx: &std::sync::mpsc::Sender<ToolEvent>,
    input: &GuidedInput<'_>,
    mut ask: impl FnMut(GuidedInput<'_>) -> anyhow::Result<(String, Vec<ToolCall>)>,
) -> anyhow::Result<ToolEvent> {
    const MAX_TOOL_ROUNDS: usize = 3;
    tx.send(ToolEvent::Trace("Requesting a guided tool decision".into()))?;
    let (mut content, mut calls) = ask(GuidedInput { ..*input })?;
    let mut summaries = Vec::new();
    let mut history = Vec::new();
    let mut has_evidence = false;
    let guidance = match case {
        ToolDemoCase::CharacterCounter => "Report the character count from the tool result.",
        ToolDemoCase::LinuxDiagnostics => {
            "Give a concise diagnosis with evidence and safe commands to review. Do not claim to have changed the machine."
        }
        ToolDemoCase::StorageCleanupAdvisor => {
            "Name the largest measured paths and sizes. Distinguish partial scans from complete totals. Do not add parent-directory sizes to their descendants. Only suggest cleanup supported by the evidence: apt clean for /var/cache/apt/archives, dnf clean packages for /var/cache/dnf, or journalctl --vacuum-size for /var/log/journal. Explain the effect, privilege requirements and data-loss risk. Treat ~/.var/app as personal data. Never suggest deleting personal files or whole system directories. For unknown paths recommend inspection."
        }
    };
    for round in 1..=MAX_TOOL_ROUNDS {
        let mut round_evidence = String::new();
        let mut results = Vec::new();
        let mut declined = None;
        let mut next_prompt = guidance.to_owned();
        let native = !calls.is_empty();
        if native {
            for call in calls {
                let outcome = if declined.is_some() {
                    serde_json::json!({"error":"Skipped after user cancellation"})
                } else {
                    match run_approved_tool(case, tx, input.tools, &call.name, &call.arguments_json)
                    {
                        Ok(Some(result)) => {
                            has_evidence |= result.has_evidence;
                            summaries.push(result.summary);
                            result.evidence
                        }
                        Ok(None) => {
                            let message = format!("User declined {}; it did not run.", call.name);
                            declined = Some(message.clone());
                            serde_json::json!({"error":message})
                        }
                        Err(error) => {
                            summaries.push(error.to_string());
                            serde_json::json!({"error":error.to_string()})
                        }
                    }
                };
                let content = outcome.to_string();
                if round_evidence.len() < 4096 {
                    use std::fmt::Write;
                    let _ = writeln!(
                        round_evidence,
                        "{}: {}",
                        truncate_text(&call.name, 128),
                        truncate_text(&content, 2048)
                    );
                }
                tx.send(ToolEvent::Trace(format!(
                    "Returning result for {} ({})",
                    call.name, call.id
                )))?;
                results.push(ToolResult {
                    id: call.id,
                    content_json: content.clone(),
                    content,
                });
            }
        } else {
            match fallback_decision(case, &content, prompt)? {
                Decision::Final(answer) => return Ok(final_event(case, answer, has_evidence)),
                Decision::Call(name, arguments) => {
                    let Some(result) = run_approved_tool(case, tx, input.tools, &name, &arguments)?
                    else {
                        return Ok(ToolEvent::Cancelled(format!(
                            "User declined {name}; it did not run."
                        )));
                    };
                    has_evidence |= result.has_evidence;
                    summaries.push(result.summary);
                    round_evidence = format!(
                        "{name}: {}",
                        truncate_text(&result.evidence.to_string(), 4096)
                    );
                }
            }
        }
        history.push(round_evidence);
        if !native {
            next_prompt = format!(
                "User request: {prompt}\nTool results:\n{}\n{guidance}",
                history.join("\n")
            );
        }
        let allow_more = round < MAX_TOOL_ROUNDS && declined.is_none();
        if allow_more {
            next_prompt.push_str(" Return action=final with the answer if you have enough evidence; otherwise request only the next tool you need.");
        } else {
            next_prompt.push_str(
                " Return action=final with the user-facing answer. No more tools are available.",
            );
        }
        (content, calls) = ask(GuidedInput {
            prompt: &next_prompt,
            tools: if allow_more { input.tools } else { &[] },
            tool_results: native.then_some(&results),
            ..*input
        })?;
        if let Some(message) = declined {
            return Ok(ToolEvent::Cancelled(message));
        }
        if calls.is_empty() {
            let reply: serde_json::Value = serde_json::from_str(&content)?;
            if reply["action"] == "call_tool" {
                anyhow::ensure!(
                    allow_more,
                    "model requested a tool after tools were disabled"
                );
                continue;
            }
            if matches!(case, ToolDemoCase::CharacterCounter) {
                return Ok(ToolEvent::Final(summaries.join("\n")));
            }
            let answer = reply["answer"]
                .as_str()
                .filter(|s| reply["action"] == "final" && is_non_stub(s))
                .map(str::to_owned)
                .unwrap_or_else(|| summaries.join("\n"));
            return Ok(final_event(case, answer, has_evidence));
        }
        anyhow::ensure!(
            allow_more,
            "model requested a tool after tools were disabled"
        );
    }
    anyhow::bail!("tool round limit exceeded")
}

fn final_event(case: ToolDemoCase, answer: String, has_evidence: bool) -> ToolEvent {
    if !has_evidence && matches!(case, ToolDemoCase::StorageCleanupAdvisor) {
        return ToolEvent::Final("No local measurements were collected. Run a storage scan before choosing what to clean up.".into());
    }
    if !has_evidence && !matches!(case, ToolDemoCase::CharacterCounter) {
        ToolEvent::Final(format!("No local measurements were collected.\n\n{answer}"))
    } else {
        ToolEvent::Final(answer)
    }
}

struct ToolOutcome {
    evidence: serde_json::Value,
    summary: String,
    has_evidence: bool,
}

fn run_approved_tool(
    case: ToolDemoCase,
    tx: &std::sync::mpsc::Sender<ToolEvent>,
    tools: &[ToolDefinition],
    name: &str,
    arguments: &str,
) -> anyhow::Result<Option<ToolOutcome>> {
    let parsed = validate_arguments(tools, name, arguments)?;
    let command = if matches!(case, ToolDemoCase::LinuxDiagnostics) {
        Some(diagnostic_command_for_tool(name, &parsed)?)
    } else {
        None
    };
    tx.send(ToolEvent::Trace(format!(
        "Requesting approval: {name} {arguments}"
    )))?;
    if !request_tool_confirmation(tx, name, arguments)? {
        return Ok(None);
    }
    let (evidence, fallback, raw) = match case {
        ToolDemoCase::CharacterCounter => {
            let result = execute_count_tool(&parsed);
            (result.clone(), format_tool_result_answer(&result), result)
        }
        ToolDemoCase::LinuxDiagnostics => {
            let output = run_diagnostic_command(command.as_ref().unwrap());
            let result = linux_pc_diagnostics_result(
                name,
                parsed["unit"].as_str(),
                diagnostics_lines_arg(&parsed),
                vec![output],
            );
            (
                compact_diagnostics_result_for_model(&result),
                format_linux_pc_diagnostics_answer(&result),
                result,
            )
        }
        ToolDemoCase::StorageCleanupAdvisor => {
            let result = execute_storage_usage_tool()?;
            (
                compact_storage_result_for_model(&result),
                format_storage_cleanup_answer(&result),
                result,
            )
        }
    };
    tx.send(ToolEvent::Trace(format!(
        "{name}: {}",
        format_diagnostics_tool_result_for_trace(&raw)
    )))?;
    Ok(Some(ToolOutcome {
        has_evidence: !matches!(case, ToolDemoCase::StorageCleanupAdvisor)
            || storage_has_measurements(&raw),
        evidence,
        summary: fallback,
    }))
}

enum Decision {
    Final(String),
    Call(String, String),
}

fn fallback_decision(case: ToolDemoCase, content: &str, prompt: &str) -> anyhow::Result<Decision> {
    if matches!(case, ToolDemoCase::CharacterCounter) {
        let response = parse_guided_tool_loop_response(content, prompt, false)?;
        return if response.action == "final" {
            Ok(Decision::Final(initial_final_answer(response)?))
        } else {
            Ok(Decision::Call(
                response.tool_name,
                serde_json::json!({"word":response.word,"character":response.character})
                    .to_string(),
            ))
        };
    }
    let response: GuidedDiagnosticsLoopResponse = serde_json::from_str(content)?;
    match response.action.as_str() {
        "final" => {
            anyhow::ensure!(
                is_non_stub(&response.answer),
                "guided response selected final without an answer"
            );
            Ok(Decision::Final(response.answer))
        }
        "call_tool" => Ok(Decision::Call(
            response.tool_name.clone(),
            diagnostics_arguments_from_response(&response)?,
        )),
        action => anyhow::bail!("unexpected guided action: {action}"),
    }
}

fn validate_arguments(
    tools: &[ToolDefinition],
    name: &str,
    arguments: &str,
) -> anyhow::Result<serde_json::Value> {
    let tool = tools
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown tool: {name}"))?;
    let schema: serde_json::Value = serde_json::from_str(&tool.schema_json)?;
    let args: serde_json::Map<String, serde_json::Value> = serde_json::from_str(arguments)?;
    if let Some(required) = schema["required"].as_array() {
        for key in required {
            anyhow::ensure!(
                args.contains_key(key.as_str().unwrap()),
                "missing {key} for {name}"
            );
        }
    }
    for (key, value) in &args {
        let valid = match schema["properties"][key]["type"].as_str() {
            Some("string") => value.as_str().is_some_and(|s| {
                let property = &schema["properties"][key];
                let len = s.chars().count() as u64;
                property["minLength"].as_u64().is_none_or(|min| len >= min)
                    && property["maxLength"].as_u64().is_none_or(|max| len <= max)
            }),
            Some("integer") => value.is_i64() || value.is_u64(),
            _ => false,
        };
        anyhow::ensure!(valid, "unexpected or invalid argument {key} for {name}");
    }
    Ok(args.into())
}

fn request_tool_confirmation(
    tx: &std::sync::mpsc::Sender<ToolEvent>,
    tool_name: &str,
    arguments_json: &str,
) -> anyhow::Result<bool> {
    let (response_tx, response_rx) = std::sync::mpsc::channel();
    tx.send(ToolEvent::ConfirmationRequested {
        tool_name: tool_name.to_string(),
        arguments_json: arguments_json.to_string(),
        response_tx,
    })?;
    response_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("tool confirmation dialog closed unexpectedly"))
}

fn storage_usage_tool_definitions() -> anyhow::Result<Vec<ToolDefinition>> {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    Ok(vec![ToolDefinition {
        name: "get_storage_usage".to_string(),
        description: "Read mounted filesystem usage and largest readable directories with strict time and entry limits. This tool never deletes or changes files and does not use elevated privileges.".to_string(),
        schema_json: serde_json::to_string(&schema)?,
    }])
}

fn storage_usage_commands() -> Vec<DiagnosticCommand> {
    vec![diagnostic_command(
        "mounted filesystem usage",
        "df",
        vec!["-h", "-x", "tmpfs", "-x", "devtmpfs"],
    )]
}

fn execute_storage_usage_tool() -> anyhow::Result<serde_json::Value> {
    let commands = storage_usage_commands()
        .iter()
        .map(run_diagnostic_command)
        .collect::<Vec<_>>();
    let scan = scan_storage_directories();
    Ok(serde_json::json!({
        "tool": "get_storage_usage",
        "read_only": true,
        "scope": "readable local mounted filesystems",
        "fix_policy": "No changes were applied.",
        "commands": commands,
        "mounted_filesystems": scan
            .mounts
            .iter()
            .map(|mount| serde_json::json!({
                "path": mount.path,
                "file_system": mount.file_system,
            }))
            .collect::<Vec<_>>(),
        "largest_directories": scan
            .directories
            .iter()
            .map(|directory| serde_json::json!({
                "path": directory.path,
                "size_bytes": directory.bytes,
                "size_human": format_storage_bytes(directory.bytes),
                "complete": directory.complete,
            }))
            .collect::<Vec<_>>(),
        "entries_scanned": scan.entries_scanned,
        "scan_complete": !scan.limit_reached
            && !scan.depth_limit_reached
            && scan.unreadable_directories == 0,
        "scan_limit_reached": scan.limit_reached,
        "depth_limit_reached": scan.depth_limit_reached,
        "unreadable_directories": scan.unreadable_directories,
    }))
}

struct StorageScanResult {
    mounts: Vec<StorageMount>,
    directories: Vec<StorageDirectorySize>,
    entries_scanned: usize,
    limit_reached: bool,
    depth_limit_reached: bool,
    unreadable_directories: usize,
}

fn scan_storage_directories() -> StorageScanResult {
    let deadline = Instant::now() + STORAGE_SCAN_BUDGET;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")
        .map(|contents| storage_mounts_from_mountinfo(&contents))
        .unwrap_or_default();
    let mount_scan_available = !mounts.is_empty();
    let mut state = StorageScanState {
        deadline,
        entries_scanned: 0,
        limit_reached: false,
        depth_limit_reached: false,
        unreadable_directories: 0,
        seen_files: HashSet::new(),
        mount_paths: mounts.iter().map(|mount| mount.path.clone()).collect(),
    };
    let mut directories = Vec::new();

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut mounts = mounts;
    mounts.sort_by(|left, right| {
        storage_mount_priority(&left.path, home.as_deref())
            .cmp(&storage_mount_priority(&right.path, home.as_deref()))
            .then_with(|| left.path.cmp(&right.path))
    });

    let mut any_mount_timed_out = false;
    let mount_count = mounts.len();
    for (index, mount) in mounts.iter().enumerate() {
        let now = Instant::now();
        if now >= deadline || state.entries_scanned >= STORAGE_SCAN_ENTRY_LIMIT {
            state.limit_reached = true;
            break;
        }
        let time_left = deadline.saturating_duration_since(now);
        let mounts_left = mount_count.saturating_sub(index).max(1) as u32;
        state.deadline = now + time_left / mounts_left;
        if storage_scan_limit_reached(&mut state) {
            break;
        }
        let _ = scan_storage_directory(&mount.path, mount.device, 0, &mut state, &mut directories);
        any_mount_timed_out |= state.limit_reached;
        if Instant::now() >= deadline || state.entries_scanned >= STORAGE_SCAN_ENTRY_LIMIT {
            state.limit_reached = true;
            break;
        }
        state.limit_reached = false;
    }

    directories.sort_by_key(|directory| std::cmp::Reverse(directory.bytes));
    directories.truncate(STORAGE_SCAN_RESULT_LIMIT);

    StorageScanResult {
        mounts,
        directories,
        entries_scanned: state.entries_scanned,
        limit_reached: any_mount_timed_out || state.limit_reached || !mount_scan_available,
        depth_limit_reached: state.depth_limit_reached,
        unreadable_directories: state.unreadable_directories,
    }
}

fn storage_mount_priority(path: &Path, home: Option<&Path>) -> u8 {
    let same_device_as_home =
        home.is_some_and(
            |home| match (std::fs::metadata(path), std::fs::metadata(home)) {
                (Ok(mount), Ok(home)) => mount.dev() == home.dev(),
                _ => false,
            },
        );
    if home.is_some_and(|home| {
        path.starts_with(home) || (home.starts_with(path) && same_device_as_home)
    }) {
        0
    } else if path.starts_with("/var") {
        1
    } else if path.starts_with("/mnt")
        || path.starts_with("/media")
        || path.starts_with("/run/media")
    {
        2
    } else if path == Path::new("/") {
        3
    } else {
        4
    }
}

fn storage_mounts_from_mountinfo(contents: &str) -> Vec<StorageMount> {
    let mut mounts = Vec::new();
    let mut seen_paths = HashSet::new();
    for line in contents.lines() {
        let Some((mount_fields, filesystem_fields)) = line.split_once(" - ") else {
            continue;
        };
        let mount_fields = mount_fields.split_whitespace().collect::<Vec<_>>();
        let filesystem_fields = filesystem_fields.split_whitespace().collect::<Vec<_>>();
        let (Some(encoded_path), Some(file_system)) =
            (mount_fields.get(4), filesystem_fields.first())
        else {
            continue;
        };
        if is_virtual_or_remote_filesystem(file_system) {
            continue;
        }

        let path = PathBuf::from(unescape_mountinfo_path(encoded_path));
        if !path.is_absolute() || !seen_paths.insert(path.clone()) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        mounts.push(StorageMount {
            path,
            file_system: (*file_system).to_string(),
            device: metadata.dev(),
        });
    }

    mounts.sort_by(|left, right| {
        left.path
            .components()
            .count()
            .cmp(&right.path.components().count())
            .then_with(|| left.path.cmp(&right.path))
    });
    mounts
}

fn is_virtual_or_remote_filesystem(file_system: &str) -> bool {
    matches!(
        file_system,
        "autofs"
            | "bpf"
            | "cifs"
            | "cgroup"
            | "cgroup2"
            | "configfs"
            | "debugfs"
            | "devpts"
            | "devtmpfs"
            | "efivarfs"
            | "fusectl"
            | "hugetlbfs"
            | "mqueue"
            | "nfs"
            | "nfs4"
            | "proc"
            | "pstore"
            | "rpc_pipefs"
            | "securityfs"
            | "selinuxfs"
            | "squashfs"
            | "sysfs"
            | "tmpfs"
            | "tracefs"
    ) || file_system.starts_with("fuse.")
}

fn unescape_mountinfo_path(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 3 < bytes.len() {
            let digits = &bytes[index + 1..index + 4];
            if digits.iter().all(|digit| (b'0'..=b'7').contains(digit)) {
                let value = (digits[0] - b'0') * 64 + (digits[1] - b'0') * 8 + (digits[2] - b'0');
                decoded.push(value);
                index += 4;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn storage_scan_limit_reached(state: &mut StorageScanState) -> bool {
    if state.entries_scanned >= STORAGE_SCAN_ENTRY_LIMIT || Instant::now() >= state.deadline {
        state.limit_reached = true;
    }
    state.limit_reached
}

fn scan_storage_directory(
    path: &Path,
    root_device: u64,
    depth: usize,
    state: &mut StorageScanState,
    directories: &mut Vec<StorageDirectorySize>,
) -> DirectoryScan {
    if storage_scan_limit_reached(state) {
        return DirectoryScan {
            bytes: 0,
            complete: false,
        };
    }

    let Ok(entries) = std::fs::read_dir(path) else {
        state.unreadable_directories += 1;
        return DirectoryScan {
            bytes: 0,
            complete: false,
        };
    };
    let mut bytes = 0_u64;
    let mut complete = true;

    for entry in entries {
        if storage_scan_limit_reached(state) {
            complete = false;
            break;
        }
        state.entries_scanned += 1;
        let Ok(entry) = entry else {
            state.unreadable_directories += 1;
            complete = false;
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            state.unreadable_directories += 1;
            complete = false;
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }

        if file_type.is_dir() {
            let Ok(metadata) = entry.metadata() else {
                state.unreadable_directories += 1;
                complete = false;
                continue;
            };
            if metadata.dev() != root_device || state.mount_paths.contains(&entry.path()) {
                continue;
            }
            if depth >= STORAGE_SCAN_MAX_DEPTH {
                complete = false;
                state.depth_limit_reached = true;
                continue;
            }
            let child =
                scan_storage_directory(&entry.path(), root_device, depth + 1, state, directories);
            bytes = bytes.saturating_add(child.bytes);
            complete &= child.complete;
        } else if file_type.is_file() {
            let Ok(metadata) = entry.metadata() else {
                state.unreadable_directories += 1;
                complete = false;
                continue;
            };
            if state.seen_files.insert((metadata.dev(), metadata.ino())) {
                bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
            }
        }
    }

    if state.limit_reached {
        complete = false;
    }
    if bytes > 0 {
        directories.push(StorageDirectorySize {
            path: path.to_path_buf(),
            bytes,
            complete,
        });
    }
    DirectoryScan { bytes, complete }
}

fn format_storage_bytes(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit_index = 0;
    while value >= STORAGE_SCAN_HUMAN_UNIT as f64 && unit_index < units.len() - 1 {
        value /= STORAGE_SCAN_HUMAN_UNIT as f64;
        unit_index += 1;
    }
    format!("{value:.1} {}", units[unit_index])
}

fn compact_storage_result_for_model(result: &serde_json::Value) -> serde_json::Value {
    let disk_usage = result
        .get("commands")
        .and_then(serde_json::Value::as_array)
        .and_then(|commands| commands.first())
        .map(compact_diagnostic_command_for_model)
        .unwrap_or(serde_json::Value::Null);
    serde_json::json!({
        "mounted_filesystems": result.get("mounted_filesystems"),
        "disk_usage": disk_usage,
        "largest_directories": result.get("largest_directories"),
        "entries_scanned": result.get("entries_scanned"),
        "scan_complete": result.get("scan_complete"),
        "scan_limit_reached": result.get("scan_limit_reached"),
        "depth_limit_reached": result.get("depth_limit_reached"),
        "unreadable_directories": result.get("unreadable_directories"),
    })
}

fn storage_has_measurements(result: &serde_json::Value) -> bool {
    ["mounted_filesystems", "largest_directories"]
        .iter()
        .any(|key| {
            result[key]
                .as_array()
                .is_some_and(|values| !values.is_empty())
        })
        || result["commands"].as_array().is_some_and(|commands| {
            commands.iter().any(|command| {
                command["success"] == true
                    && command["stdout"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
            })
        })
}

fn format_storage_cleanup_answer(result: &serde_json::Value) -> String {
    if !storage_has_measurements(result) {
        return "No local measurements were collected.".into();
    }
    "Collected read-only storage measurements. Review the trace before choosing what to clean up. No files were changed.".into()
}

fn execute_count_tool(parsed: &serde_json::Value) -> serde_json::Value {
    let word = parsed["word"].as_str().unwrap();
    let character = parsed["character"].as_str().unwrap();
    let count = word.matches(character).count();
    serde_json::json!({
        "word": word,
        "character": character.to_string(),
        "count": count
    })
}

fn linux_pc_diagnostics_result(
    scope: &str,
    unit: Option<&str>,
    lines: u64,
    command_results: Vec<serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "tool": scope,
        "read_only": true,
        "scope": scope,
        "unit": unit,
        "lines": lines,
        "fix_policy": "No changes were applied. Recommend commands only after reviewing evidence.",
        "commands": command_results,
    })
}

fn compact_diagnostics_result_for_model(result: &serde_json::Value) -> serde_json::Value {
    let commands = result
        .get("commands")
        .and_then(|value| value.as_array())
        .map(|commands| {
            commands
                .iter()
                .map(compact_diagnostic_command_for_model)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    serde_json::json!({
        "tool": result.get("tool").cloned().unwrap_or(serde_json::Value::Null),
        "read_only": result.get("read_only").cloned().unwrap_or(serde_json::Value::Bool(true)),
        "scope": result.get("scope").cloned().unwrap_or(serde_json::Value::Null),
        "unit": result.get("unit").cloned().unwrap_or(serde_json::Value::Null),
        "lines": result.get("lines").cloned().unwrap_or(serde_json::Value::Null),
        "fix_policy": result.get("fix_policy").cloned().unwrap_or(serde_json::Value::Null),
        "commands": commands,
    })
}

fn compact_diagnostic_command_for_model(command: &serde_json::Value) -> serde_json::Value {
    let mut compact = serde_json::Map::new();
    for key in ["label", "command", "success", "status_code", "error"] {
        if let Some(value) = command.get(key) {
            compact.insert(key.to_string(), value.clone());
        }
    }
    if let Some(stdout) = command.get("stdout").and_then(|value| value.as_str())
        && !stdout.trim().is_empty()
    {
        compact.insert(
            "stdout_excerpt".to_string(),
            serde_json::Value::String(truncate_text(stdout, 600)),
        );
    }
    if let Some(stderr) = command.get("stderr").and_then(|value| value.as_str())
        && !stderr.trim().is_empty()
    {
        compact.insert(
            "stderr_excerpt".to_string(),
            serde_json::Value::String(truncate_text(stderr, 300)),
        );
    }

    serde_json::Value::Object(compact)
}

fn diagnostics_arguments_from_response(
    response: &GuidedDiagnosticsLoopResponse,
) -> anyhow::Result<String> {
    let mut args: serde_json::Map<String, serde_json::Value> = if is_non_stub(&response.tool_input)
    {
        serde_json::from_str(&response.tool_input)?
    } else {
        serde_json::Map::new()
    };
    if is_non_stub(&response.unit) {
        anyhow::ensure!(
            !args.contains_key("unit") || args["unit"] == response.unit,
            "conflicting unit arguments"
        );
        args.insert("unit".into(), response.unit.as_str().into());
    }
    if let Some(lines) = &response.lines {
        let value = serde_json::Value::Number(lines.clone());
        anyhow::ensure!(
            !args.contains_key("lines") || args["lines"] == value,
            "conflicting lines arguments"
        );
        args.insert("lines".into(), value);
    }
    Ok(serde_json::Value::Object(args).to_string())
}

fn is_non_stub(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed != "stub"
}

fn diagnostic_command_for_tool(
    tool_name: &str,
    parsed: &serde_json::Value,
) -> anyhow::Result<DiagnosticCommand> {
    let lines = diagnostics_lines_arg(parsed);
    let unit = parsed
        .get("unit")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| is_safe_systemd_unit(value));

    Ok(match tool_name {
        "get_kernel_os_version" => diagnostic_command("kernel and OS version", "uname", vec!["-a"]),
        "get_uptime_load" => diagnostic_command("uptime and load", "uptime", vec![]),
        "get_disk_usage" => diagnostic_command(
            "disk usage",
            "df",
            vec!["-h", "-x", "tmpfs", "-x", "devtmpfs"],
        ),
        "get_memory_summary" => diagnostic_command("memory and swap summary", "free", vec!["-h"]),
        "get_swap_devices" => diagnostic_command("swap devices", "swapon", vec!["--show"]),
        "get_failed_system_units" => diagnostic_command(
            "failed system units",
            "systemctl",
            vec!["--no-pager", "--failed"],
        ),
        "get_system_unit_status" => {
            let unit = unit.ok_or_else(|| anyhow::anyhow!("missing or unsafe system unit"))?;
            diagnostic_command(
                "selected system unit status",
                "systemctl",
                vec!["--no-pager", "status", unit],
            )
        }
        "get_system_unit_journal" => {
            let unit = unit.ok_or_else(|| anyhow::anyhow!("missing or unsafe system unit"))?;
            diagnostic_command(
                "selected system unit journal",
                "journalctl",
                vec![
                    "--no-pager",
                    "--since",
                    "2 hours ago",
                    "-n",
                    &lines.to_string(),
                    "-u",
                    unit,
                ],
            )
        }
        "get_recent_system_warnings" => diagnostic_command(
            "recent system journal warnings",
            "journalctl",
            vec![
                "--no-pager",
                "--since",
                "2 hours ago",
                "-n",
                &lines.to_string(),
                "-p",
                "warning",
            ],
        ),
        "get_recent_kernel_warnings" => diagnostic_command(
            "recent kernel warnings",
            "journalctl",
            vec![
                "--no-pager",
                "--since",
                "2 hours ago",
                "-n",
                &lines.to_string(),
                "-k",
                "-p",
                "warning",
            ],
        ),
        "get_failed_user_units" => diagnostic_command(
            "failed user units",
            "systemctl",
            vec!["--user", "--no-pager", "--failed"],
        ),
        "get_user_unit_status" => {
            let unit = unit.ok_or_else(|| anyhow::anyhow!("missing or unsafe user unit"))?;
            diagnostic_command(
                "selected user unit status",
                "systemctl",
                vec!["--user", "--no-pager", "status", unit],
            )
        }
        "get_user_unit_journal" => {
            let unit = unit.ok_or_else(|| anyhow::anyhow!("missing or unsafe user unit"))?;
            diagnostic_command(
                "selected user unit journal",
                "journalctl",
                vec![
                    "--user",
                    "--no-pager",
                    "--since",
                    "2 hours ago",
                    "-n",
                    &lines.to_string(),
                    "-u",
                    unit,
                ],
            )
        }
        "get_recent_user_warnings" => diagnostic_command(
            "recent user journal warnings",
            "journalctl",
            vec![
                "--user",
                "--no-pager",
                "--since",
                "2 hours ago",
                "-n",
                &lines.to_string(),
                "-p",
                "warning",
            ],
        ),
        _ => anyhow::bail!("unexpected diagnostics tool call: {tool_name}"),
    })
}

fn diagnostics_lines_arg(parsed: &serde_json::Value) -> u64 {
    parsed
        .get("lines")
        .and_then(serde_json::Value::as_number)
        .and_then(serde_json::Number::as_i128)
        .unwrap_or(120)
        .clamp(20, 300) as u64
}

fn diagnostic_command(label: &str, program: &str, args: Vec<&str>) -> DiagnosticCommand {
    DiagnosticCommand {
        label: label.to_string(),
        program: program.to_string(),
        args: args.into_iter().map(str::to_string).collect(),
    }
}

fn run_diagnostic_command(command: &DiagnosticCommand) -> serde_json::Value {
    match std::process::Command::new(&command.program)
        .args(&command.args)
        .output()
    {
        Ok(output) => serde_json::json!({
            "label": command.label,
            "command": display_diagnostic_command(command),
            "success": output.status.success(),
            "status_code": output.status.code(),
            "stdout": truncate_text(String::from_utf8_lossy(&output.stdout).as_ref(), 8_000),
            "stderr": truncate_text(String::from_utf8_lossy(&output.stderr).as_ref(), 4_000),
        }),
        Err(error) => serde_json::json!({
            "label": command.label,
            "command": display_diagnostic_command(command),
            "success": false,
            "error": error.to_string(),
        }),
    }
}

fn display_diagnostic_command(command: &DiagnosticCommand) -> String {
    let mut parts = Vec::with_capacity(command.args.len() + 1);
    parts.push(command.program.clone());
    parts.extend(command.args.clone());
    parts.join(" ")
}

fn is_safe_systemd_unit(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 128
        && !unit.starts_with('-')
        && unit.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '@' | ':' | '\\')
        })
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max_chars {
            out.push_str("\n...[truncated]");
            return out;
        }
        out.push(ch);
    }
    out
}

fn guided_tool_loop_fields() -> Vec<(String, String, String, bool)> {
    vec![
        (
            "action".to_string(),
            "string".to_string(),
            "Either call_tool or final".to_string(),
            true,
        ),
        (
            "tool_name".to_string(),
            "string".to_string(),
            "Tool to execute, usually count_character_occurrences, or empty for final".to_string(),
            true,
        ),
        (
            "word".to_string(),
            "string".to_string(),
            "Word or text to pass to the tool".to_string(),
            true,
        ),
        (
            "character".to_string(),
            "string".to_string(),
            "Single character to pass to the tool".to_string(),
            true,
        ),
        (
            "answer".to_string(),
            "string".to_string(),
            "Final user-facing answer when action is final, otherwise empty".to_string(),
            false,
        ),
    ]
}

fn count_tool_definitions() -> anyhow::Result<Vec<ToolDefinition>> {
    let schema = serde_json::json!({
        "type": "object",
        "required": ["word", "character"],
        "properties": {
            "word": {"type": "string", "minLength": 1, "description": "The word or short text to inspect"},
            "character": {"type": "string", "minLength": 1, "maxLength": 1, "description": "The single character to count"}
        },
        "additionalProperties": false
    });

    Ok(vec![ToolDefinition {
        name: "count_character_occurrences".to_string(),
        description: "Count how many times one character appears in a word or short text."
            .to_string(),
        schema_json: serde_json::to_string(&schema)?,
    }])
}

fn guided_linux_pc_diagnostics_loop_fields() -> Vec<(String, String, String, bool)> {
    vec![
        (
            "action".to_string(),
            "string".to_string(),
            "Either call_tool or final".to_string(),
            true,
        ),
        (
            "tool_name".to_string(),
            "string".to_string(),
            "One of the registered tool names, or empty for final".to_string(),
            true,
        ),
        (
            "unit".to_string(),
            "string".to_string(),
            "Optional systemd unit to inspect".to_string(),
            false,
        ),
        (
            "lines".to_string(),
            "integer".to_string(),
            "Optional journal line limit".to_string(),
            false,
        ),
        (
            "tool_input".to_string(),
            "string".to_string(),
            "Optional JSON string containing tool arguments for compatibility with tool-call-shaped model output".to_string(),
            false,
        ),
        (
            "answer".to_string(),
            "string".to_string(),
            "Final user-facing diagnosis and safe bugfix guidance when action is final".to_string(),
            false,
        ),
    ]
}

fn linux_pc_diagnostics_tool_definitions() -> anyhow::Result<Vec<ToolDefinition>> {
    let empty_schema = serde_json::json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    });
    let unit_schema = serde_json::json!({
        "type": "object",
        "required": ["unit"],
        "properties": {
            "unit": {
                "type": "string",
                "description": "Systemd unit name to inspect. The app rejects unsafe names."
            }
        },
        "additionalProperties": false
    });
    let lines_schema = serde_json::json!({
        "type": "object",
        "properties": {
            "lines": {
                "type": "integer",
                "description": "Maximum recent journal lines to collect, clamped to 20..300"
            }
        },
        "additionalProperties": false
    });
    let unit_lines_schema = serde_json::json!({
        "type": "object",
        "required": ["unit"],
        "properties": {
            "unit": {
                "type": "string",
                "description": "Systemd unit name to inspect. The app rejects unsafe names."
            },
            "lines": {
                "type": "integer",
                "description": "Maximum recent journal lines to collect, clamped to 20..300"
            }
        },
        "additionalProperties": false
    });

    let specs = [
        (
            "get_kernel_os_version",
            "Run uname -a to read kernel and OS version information.",
            &empty_schema,
        ),
        (
            "get_uptime_load",
            "Run uptime to read uptime and load averages.",
            &empty_schema,
        ),
        (
            "get_disk_usage",
            "Run df for mounted disk usage, excluding tmpfs and devtmpfs.",
            &empty_schema,
        ),
        (
            "get_memory_summary",
            "Run free -h to read memory and swap summary.",
            &empty_schema,
        ),
        (
            "get_swap_devices",
            "Run swapon --show to read configured swap devices.",
            &empty_schema,
        ),
        (
            "get_failed_system_units",
            "Run systemctl --failed to read failed system units.",
            &empty_schema,
        ),
        (
            "get_system_unit_status",
            "Run systemctl status for one safe system unit name.",
            &unit_schema,
        ),
        (
            "get_system_unit_journal",
            "Run journalctl for one safe system unit name.",
            &unit_lines_schema,
        ),
        (
            "get_recent_system_warnings",
            "Run journalctl for recent system warning messages.",
            &lines_schema,
        ),
        (
            "get_recent_kernel_warnings",
            "Run journalctl -k for recent kernel warning messages.",
            &lines_schema,
        ),
        (
            "get_failed_user_units",
            "Run systemctl --user --failed to read failed user units.",
            &empty_schema,
        ),
        (
            "get_user_unit_status",
            "Run systemctl --user status for one safe user unit name.",
            &unit_schema,
        ),
        (
            "get_user_unit_journal",
            "Run user journalctl for one safe user unit name.",
            &unit_lines_schema,
        ),
        (
            "get_recent_user_warnings",
            "Run journalctl --user for recent user-session warning messages.",
            &lines_schema,
        ),
    ];

    specs
        .into_iter()
        .map(|(name, description, schema)| {
            Ok(ToolDefinition {
                name: name.to_string(),
                description: description.to_string(),
                schema_json: serde_json::to_string(schema)?,
            })
        })
        .collect()
}

fn parse_guided_tool_loop_response(
    content: &str,
    prompt: &str,
    expect_final: bool,
) -> anyhow::Result<GuidedToolLoopResponse> {
    let mut response = serde_json::from_str::<GuidedToolLoopResponse>(content)?;
    if expect_final {
        response.action = "final".to_string();
    }
    if response.action != "call_tool" && response.action != "final" {
        response.action = if content.contains("tool_result") {
            "final".to_string()
        } else {
            "call_tool".to_string()
        };
    }
    if response.tool_name.trim().is_empty() || response.tool_name == "stub" {
        response.tool_name = "count_character_occurrences".to_string();
    }
    if response.word.trim().is_empty() || response.word == "stub" {
        response.word = infer_word_from_prompt(prompt).unwrap_or_default();
    }
    if response.character.trim().is_empty() || response.character == "stub" {
        response.character = infer_character_from_prompt(prompt)
            .unwrap_or('r')
            .to_string();
    }
    Ok(response)
}

fn format_tool_result_answer(result: &serde_json::Value) -> String {
    let word = result["word"].as_str().unwrap_or("the input");
    let character = result["character"].as_str().unwrap_or("?");
    let count = result["count"].as_u64().unwrap_or_default();
    format!("The character '{character}' occurs {count} times in {word}.")
}

fn format_linux_pc_diagnostics_answer(result: &serde_json::Value) -> String {
    let failed_commands = result
        .get("commands")
        .and_then(|value| value.as_array())
        .map(|commands| {
            commands
                .iter()
                .filter(|command| {
                    !command
                        .get("success")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false)
                })
                .count()
        })
        .unwrap_or_default();

    if failed_commands == 0 {
        "Collected read-only Linux PC diagnostics from the local machine. No collection command reported failure. Review the status, resource, kernel, and journal evidence in the trace, then apply only the specific fix that matches the evidence; no changes were applied by this demo."
            .to_string()
    } else {
        format!(
            "Collected read-only Linux PC diagnostics from the local machine, but {failed_commands} collection command(s) returned an error. Check the trace for permission or missing-command details, then rerun the relevant command manually before applying a fix. No changes were applied by this demo."
        )
    }
}

fn format_diagnostics_tool_result_for_trace(result: &serde_json::Value) -> String {
    let pretty = serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string());
    truncate_text(&pretty, 20_000)
}

fn initial_final_answer(response: GuidedToolLoopResponse) -> anyhow::Result<String> {
    let answer = response.answer.trim().to_string();
    if answer.is_empty() || answer == "stub" {
        anyhow::bail!("guided response selected final without an answer");
    }
    Ok(answer)
}

fn infer_word_from_prompt(prompt: &str) -> Option<String> {
    let parts = prompt
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| part.len() > 1)
        .collect::<Vec<_>>();

    parts
        .iter()
        .enumerate()
        .rev()
        .find(|(_, part)| part.eq_ignore_ascii_case("in") || part.eq_ignore_ascii_case("within"))
        .and_then(|(index, _)| {
            parts[index + 1..]
                .iter()
                .rev()
                .find(|part| is_count_target_candidate(part))
        })
        .or_else(|| {
            parts
                .iter()
                .rev()
                .find(|part| is_count_target_candidate(part))
        })
        .map(|part| (*part).to_string())
}

fn is_count_target_candidate(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "a" | "an"
            | "are"
            | "character"
            | "count"
            | "does"
            | "how"
            | "in"
            | "input"
            | "is"
            | "letter"
            | "many"
            | "occur"
            | "occurs"
            | "of"
            | "string"
            | "text"
            | "the"
            | "times"
            | "to"
            | "within"
            | "word"
    )
}

fn infer_character_from_prompt(prompt: &str) -> Option<char> {
    let lower = prompt.to_ascii_lowercase();
    lower
        .split("letter")
        .nth(1)
        .and_then(|rest| rest.chars().find(|ch| ch.is_ascii_alphabetic()))
        .or_else(|| {
            lower
                .split("character")
                .nth(1)
                .and_then(|rest| rest.chars().find(|ch| ch.is_ascii_alphabetic()))
        })
        .or_else(|| {
            lower
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .find_map(|part| {
                    let mut chars = part.chars();
                    let ch = chars.next()?;
                    (chars.next().is_none() && ch.is_ascii_alphabetic()).then_some(ch)
                })
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn journal_line_limit_clamps_native_and_guided_integer_arguments() {
        use super::*;
        use serde_json::json;
        let tool = "get_recent_system_warnings";
        for (lines, expected) in [
            (json!(-1), 20),
            (json!(i64::MIN), 20),
            (json!(0), 20),
            (json!(20), 20),
            (json!(77), 77),
            (json!(300), 300),
            (json!(301), 300),
            (json!(u64::MAX), 300),
        ] {
            let native = json!({"lines":lines});
            let response = json!({"action":"call_tool","tool_name":tool,"lines":lines});
            let Decision::Call(_, args) =
                fallback_decision(ToolDemoCase::LinuxDiagnostics, &response.to_string(), "")
                    .unwrap()
            else {
                panic!("expected tool call")
            };
            let guided = serde_json::from_str(&args).unwrap();
            for args in [native, guided] {
                let command = diagnostic_command_for_tool(tool, &args).unwrap();
                assert!(
                    command
                        .args
                        .windows(2)
                        .any(|pair| pair[0] == "-n" && pair[1] == expected.to_string()),
                    "{lines}"
                );
            }
        }
        assert_eq!(diagnostics_lines_arg(&json!({})), 120);
    }
    #[test]
    fn storage_recommendations_require_a_measurement() {
        use super::*;
        let ToolEvent::Final(answer) = final_event(
            ToolDemoCase::StorageCleanupAdvisor,
            "Remove the largest cache".into(),
            false,
        ) else {
            panic!("expected an explanation");
        };
        assert!(answer.contains("No local measurements"));
        assert!(!answer.contains("Remove"));
    }

    #[test]
    fn guided_diagnostics_requests_only_the_selected_command_or_returns_the_answer() {
        use super::*;
        let tools = linux_pc_diagnostics_tool_definitions().unwrap();
        let input = GuidedInput {
            tools: &tools,
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let approval = std::thread::spawn(move || {
            let mut approvals = Vec::new();
            for event in rx {
                if let ToolEvent::ConfirmationRequested {
                    tool_name,
                    arguments_json,
                    response_tx,
                } = event
                {
                    response_tx.send(true).unwrap();
                    approvals.push((tool_name, arguments_json));
                }
            }
            approvals
        });
        for action in ["final", "call_tool"] {
            let mut turns = 0;
            let outcome = run_tool_round(ToolDemoCase::LinuxDiagnostics, "uptime?", &tx, &input, |request| {
                turns += 1;
                let answer = if turns == 1 {
                    serde_json::json!({"action":action, "tool_name":"get_uptime_load","answer":"Known answer"})
                } else {
                    assert!(request.prompt.contains("\"command\":\"uptime\""));
                    assert!(!request.prompt.contains("journalctl"));
                    serde_json::json!({"action":"final","answer":"Measured uptime"})
                };
                Ok((answer.to_string(), vec![]))
            }).unwrap();
            let ToolEvent::Final(answer) = outcome else {
                panic!("expected a final answer")
            };
            assert_eq!(answer.contains("No local measurements"), action == "final");
            assert_eq!(turns, if action == "final" { 1 } else { 2 });
        }
        drop(tx);
        assert_eq!(
            approval.join().unwrap(),
            [("get_uptime_load".into(), "{}".into())]
        );
    }

    #[test]
    fn guided_follow_up_after_native_call_requires_approval() {
        use super::*;
        let tools = count_tool_definitions().unwrap();
        let input = GuidedInput {
            tools: &tools,
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let approvals = std::thread::spawn(move || {
            let mut count = 0;
            for event in rx {
                if let ToolEvent::ConfirmationRequested { response_tx, .. } = event {
                    count += 1;
                    response_tx.send(true).unwrap();
                }
            }
            count
        });
        let mut turns = 0;
        let outcome = run_tool_round(ToolDemoCase::CharacterCounter, "", &tx, &input, |request| {
            turns += 1;
            match turns {
                1 => Ok((String::new(), vec![ToolCall {
                    id: "one".into(), name: "count_character_occurrences".into(),
                    arguments_json: r#"{"word":"strawrberrry","character":"r"}"#.into(),
                }])),
                2 => {
                    assert_eq!(request.tool_results.unwrap()[0].id, "one");
                    Ok((r#"{"action":"call_tool","tool_name":"count_character_occurrences","word":"banana","character":"n","answer":""}"#.into(), vec![]))
                }
                3 => {
                    assert!(request.prompt.contains("\"count\":5"));
                    assert!(request.prompt.contains("\"count\":2"));
                    Ok((r#"{"action":"final","answer":"There are three r's."}"#.into(), vec![]))
                }
                _ => panic!("unexpected fourth request"),
            }
        }).unwrap();
        assert!(
            matches!(outcome, ToolEvent::Final(answer) if answer == "The character 'r' occurs 5 times in strawrberrry.\nThe character 'n' occurs 2 times in banana.")
        );
        drop(tx);
        assert_eq!(approvals.join().unwrap(), 2);
    }

    #[test]
    fn native_batch_submits_every_call_id_including_denials_and_failures() {
        use super::*;
        let tools = count_tool_definitions().unwrap();
        let fields = guided_tool_loop_fields();
        let input = GuidedInput {
            fields: &fields,
            tools: &tools,
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let approvals = std::thread::spawn(move || {
            let mut count = 0;
            for event in rx {
                if let ToolEvent::ConfirmationRequested { response_tx, .. } = event {
                    count += 1;
                    response_tx.send(count == 1).unwrap();
                }
            }
            count
        });
        let mut submitted = false;
        let event = run_tool_round(ToolDemoCase::CharacterCounter, "", &tx, &input, |request| {
            if let Some(results) = request.tool_results {
                assert_eq!(request.fields, fields);
                assert!(
                    request.tools.is_empty(),
                    "cancellation closes tool selection"
                );
                assert_eq!(
                    results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
                    ["one", "bad", "declined", "remaining"]
                );
                let values: Vec<serde_json::Value> = results
                    .iter()
                    .map(|r| serde_json::from_str(&r.content_json).unwrap())
                    .collect();
                assert_eq!(values[0]["count"], 2);
                assert!(
                    values[1]["error"]
                        .as_str()
                        .unwrap()
                        .contains("unknown tool")
                );
                assert!(values[2]["error"].as_str().unwrap().contains("declined"));
                assert!(values[3]["error"].as_str().unwrap().contains("Skipped"));
                submitted = true;
                return Ok((r#"{"answer":"finished"}"#.into(), vec![]));
            }
            let calls = ["one", "bad", "declined", "remaining"].map(|id| ToolCall {
                id: id.into(),
                name: if id == "bad" {
                    "unknown"
                } else {
                    "count_character_occurrences"
                }
                .into(),
                arguments_json: r#"{"word":"bob","character":"b"}"#.into(),
            });
            Ok((String::new(), calls.into()))
        })
        .unwrap();
        drop(tx);
        assert!(submitted);
        assert!(matches!(event, ToolEvent::Cancelled(_)));
        assert_eq!(approvals.join().unwrap(), 2);
    }

    #[test]
    fn followup_calls_require_approval_and_stop_at_the_round_limit() {
        use super::*;
        let fields = guided_linux_pc_diagnostics_loop_fields();
        let tools = linux_pc_diagnostics_tool_definitions().unwrap();
        let input = GuidedInput {
            fields: &fields,
            tools: &tools,
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let approvals = std::thread::spawn(move || {
            let mut count = 0;
            for event in rx {
                if let ToolEvent::ConfirmationRequested {
                    tool_name,
                    response_tx,
                    ..
                } = event
                {
                    assert_eq!(tool_name, "get_uptime_load");
                    count += 1;
                    response_tx.send(true).unwrap();
                }
            }
            count
        });
        let mut round = 0;
        let event = run_tool_round(
            ToolDemoCase::LinuxDiagnostics,
            "uptime?",
            &tx,
            &input,
            |request| {
                assert_eq!(request.fields, fields);
                if round > 0 {
                    let results = request.tool_results.unwrap();
                    assert_eq!(results.len(), 1);
                    assert_eq!(results[0].id, format!("uptime-{round}"));
                    assert!(results[0].content_json.contains("\"command\":\"uptime\""));
                }
                if request.tools.is_empty() {
                    assert_eq!(round, 3);
                    return Ok((
                        r#"{"action":"final","answer":"Measured uptime"}"#.into(),
                        vec![],
                    ));
                }
                round += 1;
                assert!(round <= 3);
                Ok((
                    String::new(),
                    vec![ToolCall {
                        id: format!("uptime-{round}"),
                        name: "get_uptime_load".into(),
                        arguments_json: "{}".into(),
                    }],
                ))
            },
        )
        .unwrap();
        drop(tx);
        assert_eq!(approvals.join().unwrap(), 3);
        assert!(matches!(event, ToolEvent::Final(answer) if answer == "Measured uptime"));
    }

    #[test]
    fn storage_rejects_nonempty_arguments_before_approval_or_scan() {
        use super::*;
        let tools = storage_usage_tool_definitions().unwrap();
        let input = GuidedInput {
            tools: &tools,
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let approvals = std::thread::spawn(move || {
            for event in rx {
                assert!(!matches!(event, ToolEvent::ConfirmationRequested { .. }));
            }
        });
        let mut submitted = false;
        run_tool_round(
            ToolDemoCase::StorageCleanupAdvisor,
            "",
            &tx,
            &input,
            |request| {
                if let Some(results) = request.tool_results {
                    assert_eq!(results[0].id, "storage");
                    assert!(results[0].content_json.contains("invalid argument path"));
                    submitted = true;
                    return Ok((r#"{"answer":"Invalid path"}"#.into(), vec![]));
                }
                Ok((
                    String::new(),
                    vec![ToolCall {
                        id: "storage".into(),
                        name: "get_storage_usage".into(),
                        arguments_json: r#"{"path":"/tmp"}"#.into(),
                    }],
                ))
            },
        )
        .unwrap();
        drop(tx);
        approvals.join().unwrap();
        assert!(submitted);
        assert!(validate_arguments(&tools, "get_storage_usage", "{}").is_ok());
    }

    #[test]
    #[ignore = "requires running model portals and an authorized language.analyze model"]
    fn character_counter_with_real_portal_and_model() {
        use super::*;
        use std::time::Duration;

        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = run_tool_demo(
                ToolDemoCase::CharacterCounter,
                ToolDemoCase::CharacterCounter.default_prompt(),
                tx.clone(),
            );
            if let Err(error) = &result {
                let _ = tx.send(ToolEvent::Error(error.to_string()));
            }
            result
        });
        let mut approved = false;
        let mut final_answer = None;
        loop {
            match rx
                .recv_timeout(Duration::from_secs(240))
                .expect("tool demo timed out or exited before completion")
            {
                ToolEvent::ConfirmationRequested {
                    tool_name,
                    arguments_json,
                    response_tx,
                } => {
                    assert_eq!(tool_name, "count_character_occurrences");
                    let args: serde_json::Value = serde_json::from_str(&arguments_json).unwrap();
                    assert_eq!(args["word"], "strawrberrry");
                    assert_eq!(args["character"], "r");
                    response_tx.send(true).unwrap();
                    approved = true;
                }
                ToolEvent::Final(answer) => final_answer = Some(answer),
                ToolEvent::Done => break,
                ToolEvent::Trace(trace) => eprintln!("{trace}"),
                ToolEvent::Cancelled(reason) | ToolEvent::Error(reason) => panic!("{reason}"),
            }
        }
        worker.join().unwrap().unwrap();
        assert!(approved, "the counter tool must actually execute");
        let answer = final_answer.expect("missing final answer");
        assert!(
            answer.contains('5') || answer.to_lowercase().contains("five"),
            "{answer}"
        );
    }

    use super::{
        STORAGE_SCAN_BUDGET, STORAGE_SCAN_ENTRY_LIMIT, STORAGE_SCAN_MAX_DEPTH, StorageScanState,
        compact_diagnostics_result_for_model, compact_storage_result_for_model, execute_count_tool,
        guided_linux_pc_diagnostics_loop_fields, guided_tool_loop_fields, initial_final_answer,
        is_safe_systemd_unit, is_virtual_or_remote_filesystem,
        linux_pc_diagnostics_tool_definitions, parse_guided_tool_loop_response,
        scan_storage_directory, storage_mounts_from_mountinfo, storage_usage_commands,
        storage_usage_tool_definitions, unescape_mountinfo_path,
    };
    use hegel::TestCase;
    use hegel::generators as gs;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn count_tool_uses_structured_arguments() {
        let result =
            execute_count_tool(&serde_json::json!({"word":"strawrberrry","character":"r"}));

        assert_eq!(result["count"], 5);
    }

    #[hegel::test]
    fn count_tool_counts_generated_structured_arguments(tc: TestCase) {
        let mut chars =
            tc.draw(gs::vecs(gs::sampled_from(vec!['a', 'b', 'e', 'r', 'z'])).max_size(32));
        if chars.is_empty() {
            chars.push('r');
        }
        let word = chars.iter().collect::<String>();
        let character = tc.draw(gs::sampled_from(vec!['a', 'b', 'e', 'r', 'z']));
        let arguments = serde_json::json!({
            "word": word,
            "character": character.to_string(),
        });

        let result = execute_count_tool(&arguments);
        let expected = word.chars().filter(|ch| *ch == character).count() as u64;

        assert_eq!(result["word"], word);
        assert_eq!(result["character"], character.to_string());
        assert_eq!(result["count"].as_u64(), Some(expected));
    }

    #[test]
    fn counter_requires_one_unicode_scalar_before_approval() {
        let tools = super::count_tool_definitions().unwrap();
        for character in ["", "an", "É"] {
            let args = serde_json::json!({"word":"Été","character":character}).to_string();
            let parsed = super::validate_arguments(&tools, "count_character_occurrences", &args);
            if character == "É" {
                assert_eq!(execute_count_tool(&parsed.unwrap())["count"], 1);
            } else {
                assert!(parsed.is_err());
            }
        }
    }

    #[test]
    fn storage_scan_needs_at_least_one_measurement() {
        let mut result = serde_json::json!({"commands":[{"success":false,"error":"df failed"}]});
        assert!(!super::storage_has_measurements(&result));
        assert!(super::format_storage_cleanup_answer(&result).contains("No local measurements"));
        result["commands"][0] = serde_json::json!({"success":true,"stdout":"disk usage"});
        assert!(super::storage_has_measurements(&result));
        for key in ["mounted_filesystems", "largest_directories"] {
            let partial = serde_json::json!({key:[{"path":"/","complete":false}]});
            assert!(super::storage_has_measurements(&partial));
        }
    }

    #[hegel::test]
    fn guided_tool_loop_stub_fields_are_inferred_from_prompt(tc: TestCase) {
        let word = tc.draw(gs::sampled_from(vec![
            "strawberry".to_string(),
            "raspberry".to_string(),
            "cranberry".to_string(),
        ]));
        let character = tc.draw(gs::sampled_from(vec!['r', 'e', 'a']));
        let prompt = format!("How many times does the letter {character} occur in {word}?");
        let response = parse_guided_tool_loop_response(
            r#"{"action":"call_tool","tool_name":"stub","word":"stub","character":"stub","answer":""}"#,
            &prompt,
            false,
        )
        .expect("stub response should be repaired");

        assert_eq!(response.action, "call_tool");
        assert_eq!(response.tool_name, "count_character_occurrences");
        assert_eq!(response.word, word);
        assert_eq!(response.character, character.to_string());
    }

    #[test]
    fn guided_tool_loop_rejects_missing_text_tool_arguments() {
        let error = parse_guided_tool_loop_response(
            r#"{"action":"call_tool","tool_name":"count_character_occurrences","answer":""}"#,
            "How many times does the letter s occur in Mississippi?",
            false,
        )
        .expect_err("text tool calls should include structured arguments");

        assert!(error.to_string().contains("missing field"));
    }

    #[test]
    fn guided_tool_loop_schema_requires_tool_args_but_not_answer() {
        let required_fields = guided_tool_loop_fields()
            .into_iter()
            .filter_map(|(name, _, _, required)| required.then_some(name))
            .collect::<Vec<_>>();

        assert_eq!(
            required_fields,
            vec!["action", "tool_name", "word", "character"]
        );
    }

    #[test]
    fn diagnostics_schema_requires_action_and_tool_name_only() {
        let required_fields = guided_linux_pc_diagnostics_loop_fields()
            .into_iter()
            .filter_map(|(name, _, _, required)| required.then_some(name))
            .collect::<Vec<_>>();

        assert_eq!(required_fields, vec!["action", "tool_name"]);
    }

    #[test]
    fn diagnostics_schema_allows_tool_input_compatibility_field() {
        let tool_input_kind = guided_linux_pc_diagnostics_loop_fields()
            .into_iter()
            .find_map(|(name, kind, _, _)| (name == "tool_input").then_some(kind));

        assert_eq!(tool_input_kind.as_deref(), Some("string"));
    }

    #[test]
    fn diagnostics_tools_are_split_by_command_family() {
        let names = linux_pc_diagnostics_tool_definitions()
            .expect("diagnostics tools should serialize")
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();

        assert!(names.contains(&"get_kernel_os_version".to_string()));
        assert!(names.contains(&"get_disk_usage".to_string()));
        assert!(names.contains(&"get_recent_kernel_warnings".to_string()));
        assert!(!names.contains(&"collect_linux_pc_diagnostics".to_string()));
    }

    #[test]
    fn storage_tool_is_narrow_and_read_only() {
        let tools = storage_usage_tool_definitions().expect("storage tool should serialize");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "get_storage_usage");
        assert!(tools[0].description.contains("never deletes"));
        assert!(
            tools[0]
                .description
                .contains("does not use elevated privileges")
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&tools[0].schema_json)
                .expect("storage schema should be JSON")["additionalProperties"],
            false
        );
    }

    #[test]
    fn storage_commands_have_no_mutating_programs() {
        let commands = storage_usage_commands();

        assert!(commands.iter().any(|command| command.program == "df"));
        assert!(commands.iter().all(|command| {
            !matches!(command.program.as_str(), "rm" | "rmdir" | "find")
                && command.args.iter().all(|arg| {
                    !matches!(arg.as_str(), "-delete" | "--delete")
                        && !arg.contains(";")
                        && !arg.contains("&&")
                })
        }));
    }

    #[test]
    fn storage_mountinfo_decodes_paths_and_skips_virtual_filesystems() {
        assert_eq!(
            unescape_mountinfo_path("/mnt/data\\040disk"),
            "/mnt/data disk"
        );
        assert!(is_virtual_or_remote_filesystem("tmpfs"));
        assert!(is_virtual_or_remote_filesystem("nfs4"));
        assert!(!is_virtual_or_remote_filesystem("btrfs"));
        assert!(!is_virtual_or_remote_filesystem("overlay"));

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("aileron-mount test-{unique}"));
        std::fs::create_dir_all(&root).expect("test mount path should be created");
        let encoded_path = root.display().to_string().replace(' ', "\\040");
        let mountinfo = format!("30 1 8:1 / {encoded_path} rw - ext4 /dev/test rw");
        let mounts = storage_mounts_from_mountinfo(&mountinfo);

        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].path, root);
        assert_eq!(mounts[0].file_system, "ext4");
        std::fs::remove_dir_all(root).expect("test mount path should be removed");
    }

    #[test]
    fn storage_scan_reports_nested_sizes_and_skips_symlinks() {
        use std::os::unix::fs::symlink;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("aileron-storage-test-{unique}"));
        let nested = root.join("cache").join("browser");
        let mounted = root.join("cache").join("mounted");
        std::fs::create_dir_all(&nested).expect("test directory tree should be created");
        std::fs::create_dir_all(&mounted).expect("mounted test directory should be created");
        std::fs::write(nested.join("cache.bin"), vec![0_u8; 64 * 1024])
            .expect("test file should be written");
        symlink(root.join("cache"), root.join("cache-link"))
            .expect("test symlink should be created");

        let device = std::fs::metadata(&root)
            .expect("test root should exist")
            .dev();
        let mut state = StorageScanState {
            deadline: std::time::Instant::now() + STORAGE_SCAN_BUDGET,
            entries_scanned: 0,
            limit_reached: false,
            depth_limit_reached: false,
            unreadable_directories: 0,
            seen_files: std::collections::HashSet::new(),
            mount_paths: [mounted.clone()].into_iter().collect(),
        };
        let mut directories = Vec::new();
        let result = scan_storage_directory(&root, device, 0, &mut state, &mut directories);

        assert!(result.complete);
        assert!(
            directories
                .iter()
                .any(|directory| { directory.path == nested && directory.bytes >= 64 * 1024 })
        );
        assert!(!directories.iter().any(
            |directory| directory.path == root.join("cache-link") || directory.path == mounted
        ));
        std::fs::remove_dir_all(root).expect("test directory tree should be removed");
    }

    #[test]
    fn storage_scan_marks_max_depth_results_as_partial() {
        use std::os::unix::fs::MetadataExt;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("aileron-storage-depth-test-{unique}"));
        let mut deep = root.clone();
        for level in 0..=STORAGE_SCAN_MAX_DEPTH {
            deep.push(format!("level-{level}"));
        }
        std::fs::create_dir_all(&deep).expect("deep test tree should be created");
        std::fs::write(
            deep.parent()
                .expect("deep path should have a parent")
                .join("partial.bin"),
            vec![0_u8; 64 * 1024],
        )
        .expect("partial-level test file should be written");
        std::fs::write(deep.join("data.bin"), vec![0_u8; 64 * 1024])
            .expect("deep test file should be written");
        let device = std::fs::metadata(&root)
            .expect("test root should exist")
            .dev();
        let mut state = StorageScanState {
            deadline: std::time::Instant::now() + STORAGE_SCAN_BUDGET,
            entries_scanned: 0,
            limit_reached: false,
            depth_limit_reached: false,
            unreadable_directories: 0,
            seen_files: std::collections::HashSet::new(),
            mount_paths: std::collections::HashSet::new(),
        };
        let mut directories = Vec::new();

        let result = scan_storage_directory(&root, device, 0, &mut state, &mut directories);

        assert!(!result.complete);
        assert!(state.depth_limit_reached);
        assert!(directories.iter().any(|directory| !directory.complete));
        std::fs::remove_dir_all(root).expect("deep test tree should be removed");
    }

    #[test]
    fn storage_scan_stops_at_the_global_entry_limit() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("aileron-storage-budget-test-{unique}"));
        std::fs::create_dir_all(&root).expect("test directory should be created");
        let device = std::fs::metadata(&root)
            .expect("test root should exist")
            .dev();
        let mut state = StorageScanState {
            deadline: std::time::Instant::now() + STORAGE_SCAN_BUDGET,
            entries_scanned: STORAGE_SCAN_ENTRY_LIMIT,
            limit_reached: false,
            depth_limit_reached: false,
            unreadable_directories: 0,
            seen_files: std::collections::HashSet::new(),
            mount_paths: std::collections::HashSet::new(),
        };
        let mut directories = Vec::new();

        let result = scan_storage_directory(&root, device, 0, &mut state, &mut directories);

        assert!(!result.complete);
        assert!(state.limit_reached);
        assert!(directories.is_empty());
        std::fs::remove_dir_all(root).expect("test directory should be removed");
    }

    #[test]
    fn storage_compaction_preserves_largest_paths_and_partial_status() {
        let result = serde_json::json!({
            "commands": [],
            "largest_directories": [{
                "path": "/var/cache/apt/archives",
                "size_human": "1.2 GiB",
                "size_bytes": 1_288_490_189_u64,
                "complete": false,
            }],
            "entries_scanned": 50000,
            "scan_complete": false,
            "scan_limit_reached": true,
            "unreadable_directories": 3,
        });

        let compact = compact_storage_result_for_model(&result);
        assert_eq!(
            compact["largest_directories"][0]["path"],
            "/var/cache/apt/archives"
        );
        assert_eq!(compact["largest_directories"][0]["size_human"], "1.2 GiB");
        assert_eq!(compact["scan_complete"], false);
        assert_eq!(compact["scan_limit_reached"], true);
    }

    #[test]
    fn diagnostics_model_payload_compacts_long_command_output() {
        let result = serde_json::json!({
            "tool": "collect_linux_pc_diagnostics",
            "read_only": true,
            "scope": "all",
            "unit": null,
            "lines": 120,
            "fix_policy": "No changes were applied.",
            "commands": [{
                "label": "recent system journal warnings",
                "command": "journalctl --no-pager -p warning",
                "success": true,
                "status_code": 0,
                "stdout": "x".repeat(5_000),
                "stderr": "y".repeat(1_000),
            }],
        });

        let compact = compact_diagnostics_result_for_model(&result);
        let command = &compact["commands"][0];

        assert!(command.get("stdout").is_none());
        assert!(command["stdout_excerpt"].as_str().unwrap().len() < 700);
        assert!(command["stderr_excerpt"].as_str().unwrap().len() < 400);
    }

    #[test]
    fn diagnostics_unit_validation_allows_normal_systemd_units() {
        assert!(is_safe_systemd_unit("aileron-daemon.service"));
        assert!(is_safe_systemd_unit("app@example.service"));
        assert!(!is_safe_systemd_unit("--help"));
        assert!(!is_safe_systemd_unit("bad;unit.service"));
    }

    #[test]
    fn initial_final_answer_rejects_empty_answer() {
        let response = parse_guided_tool_loop_response(
            r#"{"action":"final","tool_name":"","word":"","character":""}"#,
            "What time is it?",
            false,
        )
        .expect("answer is optional in the schema");

        let error = initial_final_answer(response).expect_err("empty final answer should fail");

        assert!(error.to_string().contains("without an answer"));
    }
}
