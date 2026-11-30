# Runtime Stdio Protocol

Aileron runtimes are OCI containers that speak newline-delimited JSON over stdin and stdout. The daemon owns container lifecycle, model artifact mounting, permissions, and app-facing IPC. Runtime containers only implement inference for the mounted model.

The daemon starts containers with stdin, stdout, and stderr attached. A runtime must write a line containing `ready` to stderr after it has loaded enough state to accept requests. Other stderr lines are treated as human-readable loading status.

## Container Contract

- Read exactly one JSON request per stdin line.
- Write exactly one JSON response object per stdout line.
- Preserve the request `id` in every response.
- Send `done: true` on the final response for every request.
- Send errors as `{"id":"...","error":"code","reason":"human-readable detail","done":true}`.
- Do not write protocol messages to stderr.
- Do not require network access. The daemon runs runtimes in an isolated OCI network namespace.
- Read model artifacts from `/model`, mounted read-only by the daemon.

### Generation latency

Use `journalctl --user -u aileron-daemon -o cat -g 'inference_resolved|inference_dispatched|generation_pass|generation_finished'` to inspect generation latency. Match all four events by `request_id`, even when requests overlap in the same session.

- `resolve_ms` covers session and profile resolution. After resolution, `before_execution_ms` includes `prepare_ms` (getting or starting the runtime) and `lock_wait_ms` (waiting to use it). The existing `runtime_ready` event times cold starts.
- `generation_pass` reports llama-server's prompt evaluation and token decoding times and token counts. `first_reasoning_ms`, `last_reasoning_ms`, and `first_content_ms` are offsets from the start of that server call. A tool request can have separate selection and answer passes. Missing fields mean the runtime didn't report the measurement or that kind of output wasn't produced.
- `generation_finished` reports execution time. For streaming calls, `first_visible_ms` measures time until the daemon first sends answer text, requested reasoning text, a validated snapshot, or tool calls. For non-streaming calls, it measures time until the daemon sends the aggregate reply containing that output. It does not measure UI rendering. Timings contain no prompt, reply, or reasoning text.

The daemon can include `prompt_cache_session` on a generation request. The llama-server adapter may reuse an already evaluated text prefix from the last successful generation in the same session. It uses the existing single model slot without a separate prompt archive. Applications still submit the full input each time. Missing session IDs, a switch of session, image inputs, and intervening embedding requests do not reuse the prefix. Older runtimes can ignore the field.

## Common Fields

Every request contains:

```json
{"id":"request-id","type":"request_type"}
```

Every response contains:

```json
{"id":"request-id"}
```

The daemon may pipeline unrelated requests in future versions. Runtimes should not assume request IDs are sequential UUIDs or meaningful beyond correlation.

## Text Generation

Request:

```json
{
  "id": "request-id",
  "type": "generate",
  "system": "Stable system instructions",
  "prompt": "User prompt",
  "input": [
    {
      "role": "user",
      "content": [
        {"type": "input_text", "text": "Describe this image."},
        {"type": "input_image", "image": "base64-encoded-png", "mime_type": "image/png"}
      ]
    }
  ],
  "max_tokens": 512,
  "execution_mode": "interactive"
}
```

The `system` field is optional. `input` is the canonical multimodal message array for `generate` requests. The daemon also sends `prompt` as the text-only rendering of `input` for runtimes that implement text generation. `max_tokens` is a positive integer selected by the caller or daemon defaults. `execution_mode` is `interactive` by default or `background` for work that may be delayed, deprioritized, preempted, or cancelled to protect interactive requests and reduce system pressure.

Streaming response:

```json
{"id":"request-id","token":"Hello"}
{"id":"request-id","token":" world","done":true}
```

The final response may include a token and `done: true`, or may be an empty final marker:

```json
{"id":"request-id","done":true}
```

### Private-server terminal metadata

The llama-server adapter includes `finish_reason` (`stop`, `length`, or
`tool_calls`) and upstream `usage`, when supplied, on its terminal response:

```json
{"id":"request-id","done":true,"finish_reason":"length","usage":{"prompt_tokens":24,"completion_tokens":512,"total_tokens":536}}
```

The daemon's `StreamResponse`, `StreamRespondGuided`, and
`StreamSubmitToolResultsGuided` methods return `GenerationEvent` replies with
answer, reasoning, snapshot, tool-call, and completed event kinds. Generation
options are optional fields shared by all three methods.
The daemon API forwards these fields in its completed event. The version 1
Language portal includes them in successful Request.Response results. The
output token limit includes both reasoning and the answer, so a `length`
completion can contain no answer tokens.

Generation requests accept optional `thinking` (`auto`, `on`, or `off`),
`reasoning_effort` (a model-supported string), and `include_reasoning` (boolean,
default false). Unsupported settings are rejected. Only answer content enters
`token` and structured snapshots; opted-in reasoning uses separate events:

```json
{"id":"request-id","reasoning":"First, check the assumptions."}
{"id":"request-id","token":"The result is 12."}
```

Discover verified model/template controls with a capabilities request:

```json
{"id":"capabilities-id","type":"capabilities"}
{"id":"capabilities-id","capabilities":{"thinking_modes":["auto","on","off"],"reasoning_efforts":[],"reasoning_output":true},"done":true}
```

Empty control arrays mean unsupported or unverified capabilities. Explicit
effort with thinking off is invalid. Internal reasoning needed for a tool
continuation stays in daemon-owned history and is not exposed in public tool
calls.

The adapter rejects unsupported operations with `unsupported_request` and
invalid reasoning options with `invalid_input`; malformed request JSON receives `invalid_request`
with an `unknown` ID. A server rejection for an oversized prompt preserves
`context_window_exceeded` and its prompt/context token counts; the loaded
server stays available for a shorter request. Server failures or
malformed/truncated streams produce `inference_failed`. This code is fatal
for generation runtimes: the daemon retires the container before returning
the error, and the adapter terminates its server and exits. A later request
can load a fresh runtime; partially streamed responses are never replayed.
The server does not reserve `max_tokens` worth of context upfront. A fitting
prompt can generate until its output limit or remaining context is exhausted,
reported as `finish_reason: "length"`. Background execution retains daemon
scheduling/preemption but has no fixed per-token delay in the server.
An incomplete or invalid structured answer instead returns
`schema_validation_failed` and leaves the runtime available for another request.

## Request Measurement

The optional `measure_request` operation takes the same `system`, `prompt`,
`input`, `max_tokens`, reasoning options, `tools`, and `response_format` as an
initial generation request. Presence of `response_format` selects structured
generation semantics. It must not generate tokens or mutate conversation state.

```json
{"id":"measure-id","type":"measure_request","system":"Be concise","prompt":"Summarize this document","max_tokens":512}
{"id":"measure-id","measurement":{"input_tokens":24,"context_window_tokens":4096,"requested_output_tokens":512,"measurement_kind":"exact"},"done":true}
```

Counts are nonnegative input tokens, positive context capacity, and the positive
requested output budget, all representable as signed 64-bit integers.
`measurement_kind` is `exact` or `estimate`. Include template formatting, system
instructions, tool definitions, and any response-constraint text actually added
to the initial prompt. Count oversized prompts without evaluating them. Do not
claim an exact count when modality preprocessing or tokenization is unavailable;
return a terminal error instead. This operation measures initial requests, not
tool-result continuations or future generation passes, and is not a reservation.

The llama-server adapter reads context capacity from `/props` at startup and
posts the initial generation body to `/v1/chat/completions/input_tokens` on its
container-private Unix socket. The pinned server counts the templated input,
including image tokens when a compatible projector is loaded, without generating
a completion. Audio counting is unsupported. For tool selection, the adapter
removes the final-answer grammar just as it does during generation. The later
answer pass cannot be measured before the model produces its first response.
An image request without a projector returns `unsupported_modality`. Request
validation and server errors are reported without a partial count; an invalid
count or missing capacity returns `measurement_failed`. Other runtimes may
reject this optional operation.

## Structured Generation

Request:

```json
{
  "id": "request-id",
  "type": "generate_structured",
  "system": "Stable system instructions",
  "prompt": "Extract a contact record",
  "max_tokens": 1024,
  "execution_mode": "interactive",
  "response_format": {
    "type": "json_schema",
    "schema": {
      "type": "object",
      "required": ["name"],
      "properties": {
        "name": {"type": "string"}
      }
    }
  }
}
```

Response:

```json
{"id":"request-id","result":"{\"name\":\"Ada\"}","done":true}
```

`result` is a string containing JSON. The daemon validates that JSON against the requested schema before returning it to the app.

The daemon-side validator supports the schema subset used by guided generation: `type`, `required`, `properties`, `items`, `minItems`, `maxItems`, `minLength`, `maxLength`, `minimum`, `maximum`, `enum`, and `additionalProperties: false`. `$ref`, `allOf`, `anyOf`, and `oneOf` are intentionally unsupported.

## Structured Snapshot Streaming

Request:

```json
{
  "id": "request-id",
  "type": "generate_structured_stream",
  "system": "Stable system instructions",
  "prompt": "Extract a contact record",
  "max_tokens": 1024,
  "execution_mode": "interactive",
  "response_format": {
    "type": "json_schema",
    "schema": {
      "type": "object",
      "required": ["name"],
      "properties": {
        "name": {"type": "string"}
      }
    }
  }
}
```

Response:

```json
{"id":"request-id","snapshot":"{\"name\":\"Ada\"}"}
{"id":"request-id","snapshot":"{\"name\":\"Ada Lovelace\"}","done":true}
```

`snapshot` is a string containing JSON. Every snapshot must satisfy the requested schema because the daemon validates each one before forwarding it. Runtimes that cannot produce true partial structured output may emit the same valid object once as an initial snapshot and once as the final snapshot.

## Tool Calling

Tool execution is app-mediated. Runtimes may request tool calls, but the daemon never executes them; it forwards calls to the app-facing API and later forwards app-supplied results back to the runtime.

Initial guided request with tools:

```json
{
  "id": "request-id",
  "type": "generate_structured",
  "system": "Stable system instructions",
  "prompt": "What is on my calendar?",
  "max_tokens": 512,
  "response_format": {
    "type": "json_schema",
    "schema": {"type":"object","properties":{"answer":{"type":"string"}}}
  },
  "tools": [
    {
      "name": "calendar_lookup",
      "description": "Look up calendar events",
      "schema_json": "{\"type\":\"object\",\"required\":[\"date\"],\"properties\":{\"date\":{\"type\":\"string\"}}}"
    }
  ]
}
```

`schema_json` is a JSON Schema object serialized as a string. It describes the expected JSON object for `arguments_json`; runtimes use it to choose and shape tool calls, and apps must still validate the returned arguments before execution.

Response requesting app tool execution:

```json
{"id":"request-id","tool_calls":[{"id":"call-1","name":"calendar_lookup","arguments_json":"{\"date\":\"today\"}"}],"done":true}
```

Continuation request with app-provided results:

```json
{
  "id": "request-id",
  "type": "generate_structured",
  "prompt": "What is on my calendar? Use the tool result to answer.",
  "max_tokens": 512,
  "response_format": {
    "type": "json_schema",
    "schema": {"type":"object","properties":{"answer":{"type":"string"}}}
  },
  "tool_results": [
    {"id":"call-1","content":"Team sync at 10:00","content_json":""}
  ]
}
```

Final response:

```json
{"id":"request-id","result":"{\"answer\":\"You have team sync at 10:00.\"}","done":true}
```

`arguments_json` and `content_json` are JSON strings. Tool calling is attached to guided structured generation so the final answer can still be constrained by the requested schema. Runtimes should preserve tool call IDs so apps can correlate results.

## Embeddings

Request:

```json
{
  "id": "request-id",
  "type": "embed",
  "prompt": "text to embed",
  "execution_mode": "interactive"
}
```

Response (single event):

```json
{"id":"request-id","embedding":[0.012,-0.044,0.031],"embedding_pipeline_id":"profile-id","done":true}
```

`embedding` is a flat array of floats. `embedding_pipeline_id` is the compatibility boundary for vector search; apps that persist vectors should store it and only compare vectors whose pipeline ids match. The pipeline id is derived from the assigned profile's model, runtime, artifact, runtime image, and runtime option metadata.

## Audio Transcription And Translation

Request:

```json
{
  "id": "request-id",
  "type": "transcribe",
  "audio": "base64-encoded-audio",
  "task": "transcribe",
  "language_hint": "en",
  "execution_mode": "interactive"
}
```

Audio is raw PCM bytes encoded as base64. The current portal-facing API documents 16 kHz mono `f32le` input. `language_hint` is an optional source-language hint and is omitted when the caller leaves the hint unspecified. `task` is `transcribe` for a verbatim transcript in the source language (the default when omitted) or `translate` to translate the speech to English.

Response uses the same token stream shape as text generation. ASR runtimes may emit one `token` per recognized segment; the daemon forwards those tokens progressively through `StreamTranscribe` without changing this container protocol.

```json
{"id":"request-id","token":"Hello "}
{"id":"request-id","token":"world","done":true}
```

## Speech Synthesis

Request:

```json
{
  "id": "request-id",
  "type": "synthesize",
  "text": "Hello there,",
  "voice_id": "",
  "language_hint": "en",
  "execution_mode": "interactive"
}
```

`text` must be non-empty and is limited to 16 KiB of UTF-8. `voice_id` and `language_hint` may be empty to select the profile defaults. The initial protocol supports `interactive` and `background` execution modes.

Response is base64-encoded interleaved PCM. The first non-empty event declares the format; later events may omit unchanged metadata. A successful request emits at least one non-empty chunk and a terminal `done=true` event.

```json
{"id":"request-id","audio":"<base64 PCM>","sample_rate":24000,"channels":1,"sample_format":"s16le"}
{"id":"request-id","audio":"<base64 PCM>"}
{"id":"request-id","audio":"","done":true}
```

The first version accepts `s16le`, one or two channels, sample rates from 8 kHz through 192 kHz, and at most 256 KiB of decoded PCM per event. Every chunk must end on a complete interleaved sample frame. Metadata changes, malformed base64, oversized chunks, empty successful output, and EOF before the terminal event are runtime failures and are not forwarded to applications.

## Image Description

Request:

```json
{
  "id": "request-id",
  "type": "describe",
  "image": "base64-encoded-png-or-jpeg",
  "prompt": "optional per-image instructions"
}
```

`prompt` is omitted when the caller leaves per-image instructions empty.

Response uses the same token stream shape as text generation:

```json
{"id":"request-id","token":"A cat sitting on a windowsill.","done":true}
```

## Image OCR

Request:

```json
{
  "id": "request-id",
  "type": "ocr",
  "image": "base64-encoded-png-or-jpeg",
  "prompt": "optional per-image instructions"
}
```

`prompt` is omitted when the caller leaves per-image instructions empty.

Response uses the same token stream shape as text generation:

```json
{"id":"request-id","token":"Invoice #4815 - Total: $42.00","done":true}
```

## Image Detection

Request:

```json
{
  "id": "request-id",
  "type": "detect",
  "image": "base64-encoded-png-or-jpeg",
  "prompt": "optional per-image instructions"
}
```

`prompt` is omitted when the caller leaves per-image instructions empty.

Response is a single line containing a JSON string of normalized object boxes:

```json
{"id":"request-id","result":"{\"detections\":[{\"label\":\"cat\",\"confidence\":0.9,\"x\":0.1,\"y\":0.1,\"width\":0.5,\"height\":0.6}]}","done":true}
```

`result` is a string containing JSON. Coordinates are normalized to `0.0..1.0` relative to the image dimensions, where `x` and `y` are the top-left corner.

## Image Segmentation

Request:

```json
{
  "id": "request-id",
  "type": "segment",
  "image": "base64-encoded-png-or-jpeg",
  "prompt": "optional per-image instructions",
  "points": [{"x": 0.5, "y": 0.5, "positive": true}],
  "boxes": [{"x": 0.1, "y": 0.1, "width": 0.8, "height": 0.8}]
}
```

Response is a single line containing a JSON string of promptable masks:

```json
{"id":"request-id","result":"{\"masks\":[{\"label\":\"cat\",\"confidence\":0.9,\"x\":0.1,\"y\":0.1,\"width\":0.5,\"height\":0.6,\"mask_base64\":\"/w==\",\"mask_width\":1,\"mask_height\":1}]}","done":true}
```

## Image Depth

Request:

```json
{
  "id": "request-id",
  "type": "depth",
  "image": "base64-encoded-png-or-jpeg",
  "prompt": "optional per-image instructions"
}
```

Response is a single line containing a JSON string of row-major, nonnegative estimated distances. `unit` is currently always `"meter"`; `minimum` and `maximum` are the extrema of the emitted values, including after any runtime downsampling. Smaller values are nearer and larger values are farther.

```json
{"id":"request-id","result":"{\"depth\":{\"width\":2,\"height\":2,\"values\":[0.5,1.5,3.0,7.0],\"unit\":\"meter\",\"minimum\":0.5,\"maximum\":7.0}}","done":true}
```

## Error Responses

Runtimes should use stable, machine-readable `error` codes and put details in `reason`:

```json
{
  "id": "request-id",
  "error": "unsupported_request",
  "reason": "request type classify is not supported by this runtime",
  "done": true
}
```

The daemon maps these runtime error codes to specific app-facing inference errors when possible: `context_window_exceeded`, `unsupported_language`, `safety_refusal`, `request_cancelled`, and `invalid_input`. Unknown runtime codes are surfaced as generic inference failures. A runtime should prefer a clear error over malformed JSON, closed stdout, or hanging forever.

For `context_window_exceeded`, runtimes should include count-only context telemetry when available:

```json
{
  "id": "request-id",
  "error": "context_window_exceeded",
  "reason": "prompt plus requested output exceeds context: 4200 + 512 > 4096",
  "prompt_tokens": 4200,
  "max_tokens": 512,
  "context_tokens": 4096,
  "operation": "generate",
  "done": true
}
```

`prompt_tokens` is the token count for the evaluated prompt or embedding input. `max_tokens` is the requested output budget and may be omitted for non-generating requests such as `embed`. `context_tokens` is the active model context size. `operation` is a short runtime-defined label such as `generate`, `generate_continuation`, or `embed`. Do not include prompt text or user content in these fields.

## Security Assumptions

The daemon runs runtimes with a hardened generated OCI runtime configuration:

- no network
- read-only root filesystem
- writable per-container tmpfs at `/tmp` (`1777`, `noexec`, `nodev`)
- all Linux capabilities dropped
- no new privileges
- PID and memory limits
- model artifacts mounted read-only at `/model`

`/tmp` is not a host bind mount and is not shared between separate containers. Warm runtime containers are reused for multiple requests to the same profile, so runtimes must create per-request temporary paths and remove request-specific data before replying.

Runtime images should not require mutable state outside `/tmp`, package downloads at startup, background daemons, or external services.
