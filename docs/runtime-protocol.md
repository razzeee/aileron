# Connect an inference engine

A runtime adapter is the program inside a model's container that answers
requests from the Aileron daemon. The engine runs the model. The adapter
turns a daemon request into an operation the engine understands and sends
the result back. You write an adapter when adding support for a new engine.
Apps use the [desktop portal](app-developer-guide.md) instead.

## Who handles a recording?

<figure class="request-map">
  <svg viewBox="0 0 450 344" role="img" aria-labelledby="recording-title recording-desc">
    <title id="recording-title">A recording goes in, a transcript comes back</title>
    <desc id="recording-desc">The notes app sends audio through the desktop portal to the daemon. Inside the model container, the Whisper adapter calls whisper.cpp. Transcript text returns by the same route.</desc>
    <defs>
      <marker id="recording-arrow" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="5" markerHeight="5" orient="auto-start-reverse"><path d="M1 1L7 4L1 7" fill="none" stroke="currentColor" stroke-width="1.5"/></marker>
    </defs>
    <rect class="container-boundary" x="30" y="185" width="390" height="149" rx="8"/>
    <text class="container-name" x="225" y="211" text-anchor="middle">Model container</text>
    <g class="map-lines" marker-end="url(#recording-arrow)">
      <path d="M142 27v45"/><path d="M142 96v45"/><path d="M142 165v65"/><path d="M142 254v44"/>
      <path d="M308 298v-44"/><path d="M308 230v-65"/><path d="M308 141V96"/><path d="M308 72V27"/>
    </g>
    <g class="map-stations" text-anchor="middle">
      <text x="225" y="26">Notes app</text>
      <text x="225" y="95">Desktop portal</text>
      <text x="225" y="164">Aileron daemon</text>
      <text x="225" y="253">Whisper adapter</text>
      <text x="225" y="322">whisper.cpp</text>
    </g>
    <text class="traffic-label" x="132" y="57" text-anchor="end">Audio</text>
    <text class="traffic-label" x="318" y="57">Transcript</text>
  </svg>
  <figcaption>The adapter speaks Aileron's protocol. The engine, whisper.cpp, recognizes the words.</figcaption>
</figure>

1. The app requests `speech.transcribe` through the portal. The daemon looks
   up the profile assigned to that task. The [Whisper Medium profile](../manifests/models/whisper-medium-q5-0.json)
   specifies the model weights and the `whisper-cpp` runtime.
2. The daemon starts or reuses the profile's container and sends the audio
   to its adapter in an [`aileron.Runtime.Transcribe` request](#audio-transcription-and-translation).
3. The [Whisper adapter](../crates/aileron-runtime/src/bin/asr_whisper_cpp.rs)
   runs whisper.cpp and returns transcript text. The app receives the text
   through the portal without knowing which engine produced it.

If you're adding model weights that an existing runtime already supports,
you only need a [model manifest](distro-packaging.md), not another adapter.

## Start an adapter

Implement the private [aileron.Runtime Varlink interface](../crates/aileron-runtime-wire/aileron.Runtime.varlink) on file descriptor 0. The daemon passes a connected Unix stream socket through `crun`. Read requests and write replies on that socket. After loading the model, write `[runtime-name] ready` to stderr. Use stderr for logs and startup status.

The daemon and all shipped runtimes use the same Rust implementation in
`aileron-runtime-wire`. The vision and VITS images include its CPython
extension. To run their adapters or benchmark clients from a source checkout,
add `$(sh runtimes/build-python-wire.sh)` to `PYTHONPATH`.

After the readiness marker, the daemon sends the standard Varlink call
`{"method":"org.varlink.service.GetInfo"}`. Respond within two seconds with
`"aileron.Runtime"` in the reply's `parameters.interfaces` array. The daemon
checks this reply before admitting inference requests and still applies the
overall startup deadline.

```json
{"parameters":{"vendor":"Aileron","product":"Aileron Runtime","version":"0.1.0","url":"https://github.com/razzeee/aileron","interfaces":["org.varlink.service","aileron.Runtime"]}}
```

## Frames and file descriptors

- Each frame is one UTF-8 JSON object terminated by a NUL byte. Set `more: true` when calling a streaming method. Unary methods such as `Embed` and `Detect` return one reply. The examples show complete calls and reply parameters.
- Send `continues: true` on intermediate replies. Omit it on the final reply, which can include data.
- Send media bytes using `SCM_RIGHTS` with the frame. Replace `audio` and `image` inputs, including multimodal parts, with `{"fd":0,"size":12345}` (zero-based fd index, exact byte length). Nonempty PCM replies also use this shape. A large structured-generation `result` can instead be carried in `result_fd` as a UTF-8 attachment; the decoded result retains its operation-specific schema.
- A file must be sealed against writes, growth and shrinkage. Read from offset zero without changing the sender's offset. Limit each attachment to 64 MiB (256 KiB for synthesized PCM), total attachments to 512 MiB and 253 fds per frame, and the control frame to 128 MiB. Close received descriptors including on errors. No path supplied by a runtime is opened on the host.
- Requests with more than 253 media parts may pack several parts into one sealed file. A reference with `offset` names the byte range `[offset, offset + size)` within that file. Validate the range before reading; references without `offset` must match the entire file.
- For `aileron.Runtime` calls, preserve the request `id` in every response,
  send `done: true` on the final response, and return errors using
  `aileron.Runtime.Failed` with
  `{"id":"...","error":"code","reason":"human-readable detail","done":true}`
  as the error parameters.
- Do not write protocol messages to stderr.
- Do not require network access. The daemon runs runtimes in an isolated OCI network namespace.
- Read model artifacts from `/model`, mounted read-only by the daemon.

### Generation latency

Use `journalctl --user -u aileron-daemon -o cat -g 'inference_resolved|inference_dispatched|generation_pass|generation_finished'` to inspect generation latency. Match all four events by `request_id`, even when requests overlap in the same session.

- `resolve_ms` covers session and profile resolution. After resolution, `before_execution_ms` includes `prepare_ms` (getting or starting the runtime) and `lock_wait_ms` (waiting to use it). The existing `runtime_ready` event times cold starts.
- `generation_pass` reports llama-server's prompt evaluation and token decoding times and token counts. `first_reasoning_ms`, `last_reasoning_ms`, and `first_content_ms` are offsets from the start of that server call. A tool request can have separate selection and answer passes. Missing fields mean the runtime didn't report the measurement or that kind of output wasn't produced.
- `generation_finished` reports execution time. For streaming calls, `first_visible_ms` measures time until the daemon first sends answer text, requested reasoning text, a validated snapshot, or tool calls. For non-streaming calls, it measures time until the daemon sends the aggregate reply containing that output. It does not measure UI rendering. Timings contain no prompt, reply, or reasoning text.

The daemon can include `prompt_cache_session` on a generation request. The llama-server adapter may reuse an already evaluated text prefix from the last successful generation in the same session. It uses the existing single model slot without a separate prompt archive. Applications still submit the full input each time. Missing session IDs, a switch of session, image inputs, and intervening embedding requests do not reuse the prefix.

## Request IDs

Every `aileron.Runtime` call includes an `id` in its parameters. Standard
`org.varlink.service` calls such as `GetInfo` do not carry a request ID.

```json
{"method":"aileron.Runtime.Capabilities","parameters":{"id":"request-id"}}
```

Every `aileron.Runtime` response contains:

```json
{"id":"request-id"}
```

Treat `id` as an opaque string. Echo it in every reply to the request.

### Cancellation

Cancellation is cooperative and has no termination deadline. Stopping a
shared container can interrupt other sessions. Do not reopen a session ID
while the daemon is closing it. For app-side cancellation, see
[how to close a portal request](app-developer-guide.md#run-a-request).

<details>
<summary>How the daemon keeps a late cancellation from stopping a newer request</summary>

The daemon tracks each session's requests with an epoch. Closing the session
advances the epoch. Reopening the same session ID preserves it, so an old
request token cannot become valid again. The daemon keeps one map entry per
cancelled or closed session until it exits. At `u64::MAX`, it rejects new
work for that session.

The cancellation handler holds the epoch mutex while it advances the epoch,
records the active handles and marks them for termination. It retires and
waits for those handles without looking them up again. A second lookup could
include a newer request. When both locks are needed, acquire the epoch lock
before the closed-session lock.

A request that registers after the snapshot relies on its guard or polling
watcher to detect cancellation. Each registration gets a unique ID from an
atomic counter. Dropping its guard removes only that ID, even if a newer
registration uses the same handle. If the counter runs out of IDs, the
allocator panics before insertion.

The daemon tests cover guard cleanup across threads, snapshot ordering, late
registration, reopening a session and counter exhaustion:

```sh
cargo test --locked -p aileron-daemon --all-targets
cargo clippy --locked -p aileron-daemon --all-targets -- -D warnings
```

</details>

## Classification

The separate `systemone` image handles `language.classify` with a single
request and terminal reply. For example:

```json
{"method":"aileron.Runtime.Classify","parameters":{"id":"1","text":"Please refund the duplicate charge","questions":{"refund":{"type":"noul","instructions":"Is the customer asking for a refund?"}},"execution_mode":"interactive"}}
```

The adapter posts `{"state": text, "questions": questions}` to the private
server's `/v1/systemone` endpoint. The terminal `result` string encodes the
named answers as JSON, e.g. `{"refund":{"type":"noul","noul":0.97}}`.

## Text generation

Request:

```json
{
  "method": "aileron.Runtime.Generate",
  "more": true,
  "parameters": {
    "id": "request-id",
    "system": "Stable system instructions",
    "prompt": "User prompt",
    "input": [
      {
        "role": "user",
        "content": [
          {
            "type": "input_text",
            "text": "Describe this image."
          },
          {
            "type": "input_image",
            "image": {
              "fd": 0,
              "size": 12345
            },
            "mime_type": "image/png"
          }
        ]
      }
    ],
    "max_tokens": 512,
    "execution_mode": "interactive"
  }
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
{"method":"aileron.Runtime.Capabilities","parameters":{"id":"capabilities-id"}}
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

## Request measurement

The optional `measure_request` operation takes the same `system`, `prompt`,
`input`, `max_tokens`, reasoning options, `tools`, and `response_format` as an
initial generation request. Presence of `response_format` selects structured
generation semantics. It must not generate tokens or mutate conversation state.

```json
{"method":"aileron.Runtime.MeasureRequest","parameters":{"id":"measure-id","system":"Be concise","prompt":"Summarize this document","max_tokens":512}}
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
including image and audio tokens for supported modalities, without generating
a completion. The adapter reports `audio_prompts` and `image_prompts` in
runtime metadata from the loaded server's `/props` modality flags. A missing
audio flag means unsupported; if the vision flag is absent, the adapter uses
the presence of its projector. For older runtimes without image metadata, the
daemon uses the profile's image use cases or projector. For tool selection, the adapter
removes the final-answer grammar just as it does during generation. The later
answer pass cannot be measured before the model produces its first response.
An unsupported image or audio request returns `unsupported_modality`. Request
validation and server errors are reported without a partial count; an invalid
count or missing capacity returns `measurement_failed`. Other runtimes may
reject this optional operation.

## Structured generation

Request:

```json
{
  "method": "aileron.Runtime.GenerateStructured",
  "more": true,
  "parameters": {
    "id": "request-id",
    "system": "Stable system instructions",
    "prompt": "Extract a contact record",
    "max_tokens": 1024,
    "execution_mode": "interactive",
    "response_format": {
      "type": "json_schema",
      "schema": {
        "type": "object",
        "required": [
          "name"
        ],
        "properties": {
          "name": {
            "type": "string"
          }
        }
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

## Structured snapshot streaming

Request:

```json
{
  "method": "aileron.Runtime.GenerateStructuredStream",
  "more": true,
  "parameters": {
    "id": "request-id",
    "system": "Stable system instructions",
    "prompt": "Extract a contact record",
    "max_tokens": 1024,
    "execution_mode": "interactive",
    "response_format": {
      "type": "json_schema",
      "schema": {
        "type": "object",
        "required": [
          "name"
        ],
        "properties": {
          "name": {
            "type": "string"
          }
        }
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

## Tool calls

Tool execution is app-mediated. Runtimes may request tool calls, but the daemon never executes them; it forwards calls to the app-facing API and later forwards app-supplied results back to the runtime.

Initial guided request with tools:

```json
{
  "method": "aileron.Runtime.GenerateStructured",
  "more": true,
  "parameters": {
    "id": "request-id",
    "system": "Stable system instructions",
    "prompt": "What is on my calendar?",
    "max_tokens": 512,
    "response_format": {
      "type": "json_schema",
      "schema": {
        "type": "object",
        "properties": {
          "answer": {
            "type": "string"
          }
        }
      }
    },
    "tools": [
      {
        "name": "calendar_lookup",
        "description": "Look up calendar events",
        "schema_json": "{\"type\":\"object\",\"required\":[\"date\"],\"properties\":{\"date\":{\"type\":\"string\"}}}"
      }
    ]
  }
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
  "method": "aileron.Runtime.GenerateStructured",
  "more": true,
  "parameters": {
    "id": "request-id",
    "prompt": "What is on my calendar? Use the tool result to answer.",
    "max_tokens": 512,
    "response_format": {
      "type": "json_schema",
      "schema": {
        "type": "object",
        "properties": {
          "answer": {
            "type": "string"
          }
        }
      }
    },
    "tool_results": [
      {
        "id": "call-1",
        "content": "Team sync at 10:00",
        "content_json": ""
      }
    ]
  }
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
  "method": "aileron.Runtime.Embed",
  "parameters": {
    "id": "request-id",
    "prompt": "text to embed",
    "execution_mode": "interactive"
  }
}
```

Response (single event):

```json
{"id":"request-id","embedding":[0.012,-0.044,0.031],"done":true}
```

`embedding` is a flat array of floats. Store the daemon's `embedding_pipeline_id` with each vector. Compare two vectors only when their IDs match. The ID depends on the assigned profile's model, runtime, artifact, runtime image and runtime options.

## Audio transcription and translation

Request:

```json
{
  "method": "aileron.Runtime.Transcribe",
  "more": true,
  "parameters": {
    "id": "request-id",
    "audio": {
      "fd": 0,
      "size": 64000
    },
    "task": "transcribe",
    "language_hint": "en",
    "execution_mode": "interactive"
  }
}
```

The audio descriptor contains raw PCM bytes. The current portal-facing API documents 16 kHz mono `f32le` input. `language_hint` is an optional source-language hint and is omitted when the caller leaves the hint unspecified. `task` is `transcribe` for a verbatim transcript in the source language (the default when omitted) or `translate` to translate the speech to English.

Response uses the same token stream shape as text generation. ASR runtimes may emit one `token` per recognized segment; the daemon forwards those tokens progressively through `StreamTranscribe` without changing this container protocol.

```json
{"id":"request-id","token":"Hello "}
{"id":"request-id","token":"world","done":true}
```

## Speech synthesis

Request:

```json
{
  "method": "aileron.Runtime.Synthesize",
  "more": true,
  "parameters": {
    "id": "request-id",
    "text": "Hello there,",
    "voice_id": "",
    "language_hint": "en",
    "execution_mode": "interactive"
  }
}
```

`text` must be non-empty and is limited to 16 KiB of UTF-8. `voice_id` and `language_hint` may be empty to select the profile defaults. The initial protocol supports `interactive` and `background` execution modes.

The response descriptor contains interleaved PCM. The first non-empty event declares the format; later events may omit unchanged metadata. A successful request emits at least one non-empty chunk. The last chunk may include `done=true`, or the runtime may send a separate empty terminal event.

```json
{"id":"request-id","audio":{"fd":0,"size":2400},"sample_rate":24000,"channels":1,"sample_format":"s16le"}
{"id":"request-id","audio":{"fd":0,"size":2400}}
{"id":"request-id","done":true}
```

The first version accepts `s16le`, one or two channels, sample rates from 8 kHz through 192 kHz, and at most 256 KiB of PCM per event. Every chunk must end on a complete interleaved sample frame. Metadata changes, inline PCM, oversized chunks, empty successful output, and EOF before the terminal event are runtime failures and are not forwarded to applications.

## Image description

Request:

```json
{
  "method": "aileron.Runtime.Describe",
  "more": true,
  "parameters": {
    "id": "request-id",
    "image": {
      "fd": 0,
      "size": 12345
    },
    "prompt": "optional per-image instructions"
  }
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
  "method": "aileron.Runtime.Ocr",
  "more": true,
  "parameters": {
    "id": "request-id",
    "image": {
      "fd": 0,
      "size": 12345
    },
    "prompt": "optional per-image instructions"
  }
}
```

`prompt` is omitted when the caller leaves per-image instructions empty.

Response uses the same token stream shape as text generation:

```json
{"id":"request-id","token":"Invoice #4815 - Total: $42.00","done":true}
```

## Image detection

Request:

```json
{
  "method": "aileron.Runtime.Detect",
  "parameters": {
    "id": "request-id",
    "image": {
      "fd": 0,
      "size": 12345
    },
    "prompt": "optional per-image instructions"
  }
}
```

`prompt` is omitted when the caller leaves per-image instructions empty.

Response parameters contain normalized object boxes:

```json
{"id":"request-id","done":true,"detections":[{"label":"cat","confidence":0.9,"x":0.1,"y":0.1,"width":0.5,"height":0.6}]}
```

Coordinates are normalized to `0.0..1.0` relative to the image dimensions, where `x` and `y` are the top-left corner.

## Image segmentation

Request:

```json
{
  "method": "aileron.Runtime.Segment",
  "parameters": {
    "id": "request-id",
    "image": {
      "fd": 0,
      "size": 12345
    },
    "prompt": "optional per-image instructions",
    "points": [
      {
        "x": 0.5,
        "y": 0.5,
        "positive": true
      }
    ],
    "boxes": [
      {
        "x": 0.1,
        "y": 0.1,
        "width": 0.8,
        "height": 0.8
      }
    ]
  }
}
```

Response parameters contain promptable masks. Each `mask` references a sealed attachment containing the cropped PNG:

```json
{"id":"request-id","done":true,"masks":[{"label":"cat","confidence":0.9,"x":0.1,"y":0.1,"width":0.5,"height":0.6,"mask":{"fd":0,"size":68},"mask_width":1,"mask_height":1}]}
```

## Image depth

Request:

```json
{
  "method": "aileron.Runtime.Depth",
  "parameters": {
    "id": "request-id",
    "image": {
      "fd": 0,
      "size": 12345
    },
    "prompt": "optional per-image instructions"
  }
}
```

The response lists estimated distances in row-major order. All values are nonnegative, and `unit` is `"meter"`. Smaller values mean the object is closer to the camera. `minimum` and `maximum` describe the values the runtime sends after any downsampling.

```json
{"id":"request-id","done":true,"depth":{"width":2,"height":2,"values":[0.5,1.5,3.0,7.0],"unit":"meter","minimum":0.5,"maximum":7.0}}
```

## Error responses

Runtimes should use stable, machine-readable `error` codes and put details in `reason`:

```json
{
  "id": "request-id",
  "error": "unsupported_request",
  "reason": "request type classify is not supported by this runtime",
  "done": true
}
```

The daemon recognizes these runtime errors: `context_window_exceeded`, `unsupported_language`, `safety_refusal`, `request_cancelled`, and `invalid_input`. When possible, it reports the specific error to the app. For an unknown code, it reports a generic inference failure. If the runtime cannot complete a request, return an error message. Do not send malformed JSON, close the socket without a reply or leave the request waiting.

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

## Security assumptions

The daemon applies these restrictions to each runtime:

- no network
- read-only root filesystem
- writable per-container tmpfs at `/tmp` (`1777`, `noexec`, `nodev`)
- all Linux capabilities dropped
- no new privileges
- PID and memory limits
- model artifacts mounted read-only at `/model`

`/tmp` is not a host bind mount and is not shared between separate containers. Warm runtime containers are reused for multiple requests to the same profile, so runtimes must create per-request temporary paths and remove request-specific data before replying.

Runtime images should not require mutable state outside `/tmp`, package downloads at startup, background daemons, or external services.
