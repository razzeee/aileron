# Aileron Assist: diagnose a failed Linux desktop from a text console

**Status:** ready-for-agent

## Problem Statement

After an update, a user reboots into a black screen. They can log in on a text
console but have no browser, graphical permission dialogs or network access.
They need to find out what changed, which failure came first and whether it is
safe to try an older kernel or deployment. They may have only a partial journal.
The same graphics failure that stopped the desktop can prevent GPU inference.

Today, `aileronctl doctor` checks the local AI setup. It cannot explain a Linux
boot failure. A user who knows which logs to collect still has to connect the
evidence across boots and verify whether a recovery step helped.

## Solution

Run `aileron-assist` from a text console or SSH session. It checks system health,
shows what it could verify and offers to investigate a finding. The user can also
start with a question, run one diagnostic check or supply text for analysis.

The assistant guides the user through read-only checks even without a model.
When available, a local model can explain evidence and suggest further checks.
The user decides what the assistant may inspect and performs any repair.
They can save the investigation, reboot and verify the outcome.

The first release targets a failed desktop after an update on a system that
still accepts a text login. It includes general Linux checks and update history
for traditional and atomic Fedora installations.

## User Stories

### Start an investigation

1. As a user facing a black screen, I want to run one command without arguments, so that I can get help without knowing which component failed.
2. As a user unfamiliar with Linux, I want to choose a symptom or describe it in my own words, so that I can start without knowing service names.
3. As a remote administrator, I want the same investigation over SSH, so that I can help without access to the display.
4. As a screen reader user, I want a complete plain-text conversation, so that I can inspect findings without navigating a full-screen interface.
5. As a console user, I want keyboard controls and readable monochrome output on an 80 by 24 display, so that I can use a Linux virtual console.
6. As an experienced user, I want to run one check and inspect its evidence, so that I can test a specific explanation quickly.
7. As a user with a saved log, I want to send text through stdin, so that I can investigate a machine that no longer boots.
8. As a script author, I want a predictable JSON report and exit status, so that a script can distinguish failure from missing evidence.

### Understand a failure

9. As a user who rebooted several times, I want to select the affected boot and the last working boot, so that the comparison reflects my experience.
10. As a user who just updated, I want package or deployment changes alongside boot events, so that I can see what changed before the failure.
11. As a user with a broken desktop, I want to compare the kernel, graphics driver and display manager across boots, so that I can narrow down where startup stopped.
12. As a user with many failed services, I want to see shared dependencies and earlier failures, so that I can investigate a possible common cause first.
13. As a user with a full partition, I want to see which mount lacks space, so that I can tell which failures it might explain.
14. As a user without a persistent journal, I want to know which evidence is missing, so that I can choose another check.
15. As a user evaluating a diagnosis, I want to inspect the supporting observations and competing explanations, so that I can judge the advice.
16. As a novice, I want explanations in everyday language with technical details available on demand, so that I can understand what the next check establishes.
17. As a user with inconclusive results, I want the assistant to say what remains unknown, so that I avoid acting on a guess.

### Control access and work offline

18. As a user, I want to approve categories of sensitive checks for one investigation, so that I can limit access without repeated prompts for the same scope.
19. As a user, I want to decline a check and continue, so that I can still benefit from the evidence I chose to share.
20. As an administrator, I want to authorize a specific privileged read, so that the assistant and model can stay unprivileged.
21. As a user with private logs, I want to review redacted model input, so that I can withhold sensitive details.
22. As a user without a model or session bus, I want guided follow-up checks, so that an AI outage does not end my investigation.
23. As a user with a small text model, I want to ask follow-up questions even if the model never calls a tool, so that I can continue the conversation.
24. As a user with a failed GPU driver, I want inference to work with a prepared CPU runtime offline, so that I can still get an explanation.
25. As a user without a graphical login, I want to configure model access and revoke it from a terminal, so that I control which applications can use my model.
26. As a user preparing for a failure, I want to verify offline readiness in advance, so that I know what will work after a reboot.
27. As a user waiting for a slow response, I want to cancel it and continue, so that I keep the evidence already collected.

### Recover and verify

28. As a user with a working desktop, I want to save a small baseline, so that I can later identify changes even when earlier logs have expired.
29. As a user considering a workaround, I want to know its effects, risks and verification steps, so that I can decide whether to try it.
30. As a user about to reboot, I want to save the evidence and pending checks, so that I can resume without repeating the investigation.
31. As a returning user, I want to select a saved investigation and renew permissions, so that past consent does not authorize new reads.
32. As a user who booted an older kernel, I want to compare the new results and confirm whether the desktop works, so that I can distinguish a workaround from a lasting fix.
33. As a user seeking help, I want to preview a sanitized report with evidence and open questions, so that I can share it myself.
34. As a user on a machine with no writable home directory, I want to continue in memory, so that a failed save does not prevent diagnosis.

## Implementation Decisions

### Commands and terminal behavior

| Invocation | Observable behavior |
|---|---|
| `aileron-assist` | Run fast, non-sensitive checks without starting a model. Offer findings, symptom selection and a free-form question. |
| `aileron-assist "QUESTION"` | Start a focused investigation. Exact command names take precedence. Accept `--` before an ambiguous question. |
| `check` | Run a named check such as `graphics`, `boot` or `storage`, or select `all`. Support `check boot --previous` and explicit boot selection. |
| `analyze` | Read a finite UTF-8 input from stdin with an optional question. Analyze only the supplied text unless the user separately requests local checks. |
| `prepare` | Assess the ability to investigate offline. Identify missing prerequisites and offer a real CPU inference test. |
| `baseline save`, `baseline compare`, `baseline remove` | Record selected healthy system facts, show changes or delete the snapshot. |
| `history`, `resume` | List saved investigations and resume a selected one. Offer a choice when several exist. |
| `export` | Preview a sanitized report and save it to a user-selected destination after confirmation. |

Keep `aileronctl doctor` for AI infrastructure. The default assessment and direct
question replace separate `doctor` and `investigate` subcommands in Assist.

Support `--full` for deeper assessment and `--no-ai` to avoid inference.
For assessment and checks, `--json` produces one machine-readable report on stdout,
never prompts and sends operational errors to stderr. Include the target, boot
identity where available, check outcomes, evidence references, coverage gaps and
AI availability. Omit sensitive reads that lack authorization. Report why.

For assessment and check commands, return 0 for completed checks with no failures,
1 for detected failures, 2 for invalid usage and 3 for incomplete assessment
without a detected failure. Report missing coverage even when a failure takes
precedence. Warnings alone succeed. Optional AI availability is independent of
system health. A noninteractive invocation must never wait for terminal input.

Provide a keyboard-driven full-screen view and a plain-text mode with equivalent
actions. Keep prompts separate from piped evidence. Reject empty, malformed or
oversized input with a useful message. Enforce bounded reads and disclose any
excerpt selection. Never silently truncate a log or interpret terminal control
sequences from logs or model output.

### Diagnostics and evidence

Build a separately installable terminal application in the existing Rust
workspace. Keep diagnostic checks reusable independently of the investigation
logic and terminal presentation. Neither interface requires GTK. Keep the system
being diagnosed distinct from the host running Assist. Never attribute local
observations to another machine based on a supplied log.

Each built-in diagnostic check declares what it reads, its permission category
and its scope. Record the source, target, time and boot identity where available.
Distinguish a successful check, warning, failure, unavailable evidence and a
declined check. A missing command, timeout or inaccessible journal cannot
establish that a system is healthy. Bound runtime and output per check.

Start with boot records, failed services and dependencies, display manager
events, kernel and graphics driver availability, filesystems, mounts and space.
Correlate these with package transactions or deployments on supported Fedora
systems. Use historical evidence for earlier boots. Never infer earlier service
state from a live query. Do not equate the previous boot with a working desktop.

Ship tested local rules and versioned recovery guidance. Show observed facts
separately from hypotheses, secondary symptoms and proposed checks. Reference
specific evidence for each diagnosis. Timing alone cannot establish causation.
When evidence conflicts, explain the uncertainty and propose a discriminating
check. Avoid numerical confidence scores. Users can inspect the underlying
evidence locally within the approved scope.

### Headless Aileron and interactive assistance

Develop terminal management and read-only diagnostics independently. Use
`aileronctl` and the existing management interfaces to inspect and manage access,
profiles, runtimes and task assignments. Reuse the shared Aileron diagnostic
report. Keep management available while the graphical manager is closed.

Give Assist its own stable host identity and install its desktop entry with
the terminal package. Use the public portal client and `language.analyze` for
inference. The user selects a compatible profile through Aileron. Assist never
selects model files or invokes an inference runtime directly.

The assistant owns conversation history, diagnostic choices and follow-ups.
With no inference, offer guided checks and local rules. With text generation,
let the user ask about the available evidence. With guided tool calls, validate
each proposed name and argument against the same built-in checks. Handle a
normal response with no tool call as an answer. The current public interface
provides no tool capability query. Preserve the investigation on errors, explain
any loss of functionality and keep manual checks available. Never retry a
permission denial through a different interface.

Stream answers, identify incomplete responses and support cancellation. Bound
the wait for consent when a graphical prompt is unavailable. Explain how to
authorize the app from a terminal. Test first use, saved consent and revocation
in a fresh login. An application cannot grant itself access.

`prepare` distinguishes installed prerequisites from a successful offline
inference test. Check CPU-compatible resources, model permission, task assignment,
journal retention, recovery tools, disk space and earlier kernels or deployments.
Support both user-installed and distribution-packaged resources. Offer setup
instructions and require explicit authorization for any installation or change.
No inference or diagnostic check requires a network connection. Never download
resources during an investigation.

### Permissions and recovery state

Show the scope of sensitive reads before requesting category approval. Bind
approval to the investigation and target. Request new approval for expanded
scope. Model permission never authorizes log access. For privileged evidence,
use a narrowly scoped helper with separate authorization for a specific read.
Keep the assistant and model unprivileged. Reject arbitrary commands, paths
outside the permitted scope and attempts to turn log content into instructions.

Redact recognizable secrets before inference and offer a preview. Let users
exclude evidence. Apply stronger redaction for export and disclose that automatic
redaction can miss sensitive data. Never upload reports. Limit persistent data
to explicitly requested, user-private saves. Exclude raw journals and credentials
by default. A baseline contains selected facts, not a continuous activity log.

Save findings, supporting excerpts the user approves, boot identities and pending
verification steps. Resume with fresh permissions. Preserve the earlier evidence
and label new observations separately. Ask whether the original symptom is gone.
A successful boot under an older kernel demonstrates a workaround; it does not
by itself prove the cause. The first release explains repairs and leaves their
execution to the user.

## Testing Decisions

Test what a user can observe through the commands and the public portal.
Assert the evidence behind a conclusion, the checks that ran and the access
the user granted. Avoid assertions about private call sequences or the exact
wording of generated prose.

1. **Diagnostic fixtures and terminal behavior.** Drive the terminal application
   with recorded, sanitized system observations. Use one replaceable source of
   system observations for scenarios that would otherwise require a broken host.
   Cover a missing driver, a full partition, failed mounts, dependent services,
   an unrelated update, multiple failed boots and incomplete history. Check
   exit status, JSON, consent, redaction, invalid stdin, hostile control
   sequences, cancellation, save failures and resumed investigations. Verify
   that a declined check performs no read.
2. **Private portal integration.** Extend the existing isolated session bus,
   pinned portal frontend, temporary daemon and stub runtime tests. Exercise
   the real CLI identity, missing profile, first use, denial, saved access and
   unavailable services. Verify text-only follow-ups, valid and rejected tool
   calls, and continued diagnosis with no model. Cancel during streaming and
   verify output stops and another request succeeds. Revoke with one request
   running and another queued. After regrant, require a new session and reject
   the old handle. Compare shared diagnostics with the manager in the same login
   when that report changes.
3. **Disposable Linux installations.** Test traditional and atomic Fedora with a
   known working boot and a deliberately failed graphical login. Start offline
   without a graphical session, log in on a text console and repeat over SSH.
   Verify CPU inference with a real prepared model and no usable GPU. Repeat
   with no portal or daemon and complete the guided investigation. Verify
   keyboard-only use, plain text, screen reader access and an 80 by 24 console.
   Test actual authorization prompts in an appropriate disposable login. A stub
   alone cannot establish that real consent or recovery works.

The release test ends after the user saves the investigation, boots a known
working kernel or deployment, resumes, checks the desktop and compares results.
The report must identify what improved and what remains uncertain. Repeat with
insufficient evidence and verify that the assistant leaves the cause unresolved.

## Out of Scope

- Automatic repairs, model-generated command execution and unattended changes.
- A graphical client, external executable plugins and continuous monitoring.
- Online diagnosis, automatic uploads and bundled copies of inference runtimes.
- A separate inference protocol or a bypass for portal permissions.
- Guaranteed operation in rescue mode, emergency mode or an initramfs shell.
- Live USB diagnosis of mounted installations, wider distribution-specific
  recovery procedures and comprehensive application, network or performance checks.

## Further Notes

Verify fresh terminal consent and offline CPU inference early. These remain
unproven on a real headless installation. Record any missing service or
authorization dependency before proposing a new interface. Keep the diagnostic
work usable while resolving those dependencies.

Future repair support would require separately reviewed, explicitly authorized
operations with documented effects, rollback options and verification. Read-only
checks do not confer permission to repair a system.
