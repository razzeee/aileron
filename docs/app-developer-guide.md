# App Developer Guide

Aileron gives Linux apps access to local model capabilities through the desktop portal model. Apps do not connect to a localhost REST server, do not discover model files, and do not run inference engines themselves. They request a task-oriented capability from the portal, and the portal/daemon enforce the local policy boundary.

## Mental Model

Traditional local AI stacks often look like this:

```text
app -> http://127.0.0.1:PORT -> shared model server
```

Aileron intentionally does not. Localhost services are visible inside many Flatpak sandboxes when network access is granted, which makes them a poor permission boundary.

Aileron uses this shape instead:

```text
app sandbox -> xdg-desktop-portal D-Bus API -> Varlink -> aileron-daemon -> isolated runtime container
```

The app asks for a use case such as summarization or transcription. The user or system policy decides which installed profile satisfies that use case.

Call `org.freedesktop.portal.Desktop` at `/org/freedesktop/portal/desktop` on the session bus. The [patched frontend must enable the model interfaces](../README.md#public-portal-frontend-prototype) before an app can use them. Each interface's full D-Bus name is also its version-1 sandbox entitlement:

| Use cases | D-Bus interface and entitlement grant |
|---|---|
| `language.*` | `org.freedesktop.portal.experimental.Language1` |
| `speech.*` | `org.freedesktop.portal.experimental.SpokenLanguage1` |
| `vision.*` | `org.freedesktop.portal.experimental.Vision1` |

For example, a text-only Flatpak can declare the following `finish-args`:

```yaml
finish-args:
  - "--metadata=Policy entitlement=version=1\x20"
  - --add-policy=entitlement.grant=org.freedesktop.portal.experimental.Language1
```

The `\x20` in the double-quoted YAML string is a space. Flatpak 1.18 writes policy values as lists in `/.flatpak-info`. Without the space the frontend reads `1;` instead of an integer and falls back to entitlement version 0.

Include grants for each portal your app uses, including non-model portals such as the file chooser. With version-1 entitlements, a missing interface grant causes `org.freedesktop.portal.Error.NotAllowed` before the request reaches Aileron. A grant still leaves the user's per-app, per-use-case permission decision to Aileron.

## Use Cases

Use cases are stable task tokens. Apps should request the narrowest token that matches the user-visible feature.

Current tokens:

- `language.summarize`
- `language.translate`
- `language.rephrase`
- `language.classify`
- `language.extract`
- `language.analyze`
- `language.embed`
- `speech.transcribe`
- `speech.translate`
- `speech.synthesize`
- `vision.describe`
- `vision.ocr`
- `vision.detect`
- `vision.segment`
- `vision.depth`

Avoid treating model names as application requirements. A user may satisfy `language.summarize` with a small CPU model, a GPU model, or a future system model without changing the app.

## Recommended Flow

1. Check availability for all use cases.
2. Create a session with stable instructions and read `session_handle` from the returned request's `Response` signal.
3. Optionally prewarm the session before the first visible operation to move model startup latency earlier.
4. Send task input through the appropriate method and correlate stream signals by `request_handle`.
5. Close the returned `org.freedesktop.portal.Session` handle when the user-visible task is complete.

Operations that may prompt, load a model, or stream output return `org.freedesktop.portal.Request` handles. Use `handle_token` when you need to predict the returned request object path and subscribe to `Response` before the call; this avoids missing fast responses or early stream signals. If you do not need to pre-subscribe, omit `handle_token` and use the returned request handle. Use `session_handle_token` only with `CreateSession` when you also need to predict the returned `org.freedesktop.portal.Session` path; the actual session path is delivered as `session_handle` in the request response. These tokens are caller-chosen object-path suffixes, not authorization tokens or model/session IDs. Use unique, hard-to-guess strings and still verify the handles returned by the portal because the frontend may append a suffix if a predicted path is already in use. `Prewarm` is optional; if skipped, the first inference request starts the runtime on demand and may take longer. It warms the container for the profile assigned to the session's use case, not a specific stream method or payload; later sessions and use cases assigned to that same profile may also benefit while the container remains pooled. Closing a request asks the portal to stop waiting and unexports that request handle, so do not wait for a later `Response` after closing it yourself. Any already-started runtime preparation may finish in the background. Closing the session releases the model session.

For conversational features, keep stable instructions in the session and send the relevant local history as part of the prompt with `StreamResponse` or `StreamRespondGuided`. The app owns conversation history and can trim it to fit its UI or context policy. For one-shot features such as "summarize this article", a short-lived session with `StreamResponse` is usually enough.

Generation methods accept an `execution_mode` option. Use `interactive` for user-visible work that should start promptly. Use `background` for work that may be delayed, deprioritized, preempted, or cancelled so interactive requests stay responsive and the system can reduce CPU/GPU pressure. Treat `RequestCancelled` for background work as a normal retry-later result.

## Text Generation

Use task-specific language generation use cases with `StreamResponse`.

Good prompt shape:

```text
Summarize the article below in three bullet points. Preserve important names and numbers.

<article text>
```

Prefer explicit output constraints over relying on a specific model's behavior.

`StreamResponse.input_json` is a JSON string, not raw prompt text. For one-shot prompts, pass a content-part shorthand array; the portal treats it as one user message:

```json
[{"type":"input_text","text":"Summarize this article in three bullets."}]
```

For chat or tool-mediated flows, pass a role-message array. Each message has a `role` of `system`, `user`, `assistant`, or `tool`, and a non-empty `content` array:

```json
[
  {"role":"user","content":[{"type":"input_text","text":"Hello"}]},
  {"role":"assistant","content":[{"type":"output_text","text":"Hi. How can I help?"}]},
  {"role":"user","content":[{"type":"input_text","text":"Summarize this."}]}
]
```

Supported content part types are `input_text`, `output_text`, `input_image`, and `input_audio`. Media parts reference the method's media fd array by `fd_index` and include a matching `mime_type`, such as `image/png` or `audio/wav`. Do not mix top-level shorthand parts and role-message objects in the same array.

For `language.translate`, `ResponseOptions` includes optional `source_language_hint` and `target_language_hint` strings. Pass empty strings when the app does not know one side. These are hints, not strict locale settings; apps should still make the requested translation clear in the prompt.

## Guided Output

Use guided generation when the app needs structured data. The portal API accepts field guides and the daemon converts them to a JSON Schema used by the runtime protocol.

This is appropriate for extraction, classification, and form-filling workflows. It is not a replacement for validating untrusted data in the app; keep normal app-side validation.

Use `StreamRespondGuided` for structured updates. It accepts guided fields and tool definitions, then emits JSON snapshots or tool-call requests instead of token deltas; each snapshot is validated against the same guided schema before the daemon forwards it.

The Language interface accepts a `response_schema` string in the
options of `StreamRespondGuided` and `StreamSubmitToolResultsGuided`. Pass an empty
`fields` array when using it. For example, serialize this schema as the option:

```json
{
  "type": "object",
  "properties": {
    "category": {"type": "string", "enum": ["work", "personal", "other"]},
    "urgency": {"type": "integer", "minimum": 0, "maximum": 5},
    "contacts": {
      "type": "array",
      "maxItems": 10,
      "items": {
        "type": "object",
        "properties": {"name": {"type": "string", "maxLength": 100}},
        "required": ["name"],
        "additionalProperties": false
      }
    }
  },
  "required": ["category", "urgency"],
  "additionalProperties": false
}
```

Every schema node requires one scalar `type` name. The root must be an object;
objects require `properties`, arrays require `items`. Supported constraints are
`required`, boolean `additionalProperties`, scalar `enum`, `minimum`/`maximum`,
`minLength`/`maxLength` (Unicode code points), and `minItems`/`maxItems`.
`description` is optional. Unsupported keywords (including `$ref`, composition,
and `pattern`), invalid bounds, schemas over 64 KiB, and nesting deeper than 16
are rejected before generation. Schema validity does not guarantee factual
accuracy. Send the same schema again when submitting tool results.

## Measuring Request Size

The Language interface provides:

```text
MeasureRequest(session_handle, input_json, media_fds, guided, fields, tools, options)
    -> Request handle
```

Use `guided=false` with the same input and options as `StreamResponse`, and empty
fields/tools. Use `guided=true` with the same prompt, fields, tools, and options
as an initial `StreamRespondGuided` call, including `response_schema` if used.
The `input_json` argument follows the selected method's input conventions:
ordinary generation requires message/content-part JSON; guided generation also
accepts plain text. Stable session instructions are included automatically.

The successful `Request.Response` results contain `input_tokens`,
`context_window_tokens`, and `requested_output_tokens` as int64 values, plus
`measurement_kind` (`exact` or `estimate`). Compare input plus requested output
with the context window to decide whether to trim or split the document. An
oversized input can still be measured successfully. Counts are specific to the
session's runtime/model and are not a reservation or a generation guarantee.

The llama-server runtime measures text and, with a compatible projector,
image inputs exactly without generating tokens. It
includes tool definitions and any schema text inserted by the template. Tool
selection omits the final-answer grammar, just as generation does; subsequent
tool/answer passes depend on future output and are not measured. Unsupported
modalities and runtimes fail rather than returning a partial count.
Tool-result continuations are not supported by this measurement method.

Measurement may load the runtime. Use the normal Request lifecycle and
cancellation; successful measurement does not retain the input or replace a
pending tool conversation. Applications still own document chunking and history
trimming.

## Tool Calling

Use guided tool calls when the model should ask the app for app-local data or actions. Pass tool definitions to `StreamRespondGuided`, execute or reject any streamed `ToolCall` objects in the app, then send results back with `StreamSubmitToolResultsGuided` using the same guided fields.

In each tool definition, `schema_json` is a JSON Schema object serialized as a string. It describes the expected JSON object in `ToolCall.arguments_json`; keep it narrow and validate model-supplied arguments against the app's registered schema before executing the tool.

The daemon and runtime never execute tools. Tool execution stays app-mediated so sandbox policy, user confirmation, and app-specific authorization remain under the app's control.

See `docs/tool-calling.md` for the approval boundary and the demo confirmation pattern.

## Conversation History

Aileron sessions do not retain conversation transcripts. Apps own chat history, trim it according to their UI and privacy policy, and include relevant context explicitly in prompts or tool results.

## Embeddings

Use `language.embed` with `StreamEmbed` to turn text into a fixed-length vector for semantic search, clustering, deduplication, or retrieval-augmented generation. `StreamEmbed` emits one embedding event with the vector and `embedding_pipeline_id`. Store `embedding_pipeline_id` with every persisted vector, and only compare documents and queries whose pipeline ids match. The pipeline id is derived from the assigned profile's model, runtime, artifact, runtime image, and runtime option metadata.

## Speech And Vision

Use `speech.transcribe` for verbatim speech-to-text and `speech.translate` to translate spoken audio into English text. Both use `StreamTranscribe`; the daemon selects the whisper transcribe or translate task from the session use-case. Audio is passed to the portal as a readable, sealable memfd containing raw PCM bytes. `SpeechOptions` accepts an optional `source_language_hint` string; pass an empty string to let the runtime auto-detect or use its default behavior. This hint describes the spoken input language only; it does not select translation or the output language.

Live microphone chunking is app behavior in the current API. Apps that want interim text can keep recording locally, periodically send sufficiently large aligned PCM chunks through `StreamTranscribe`, and run one final `StreamTranscribe` pass over the complete recording when capture stops.

Use `speech.synthesize` with `StreamSynthesize` for speech output. Submit one stable, non-empty phrase per request and serialize requests on a speech session to preserve phrase order. For generated text, buffer token fragments until punctuation, a safe word boundary after a short timeout, a size limit, or the language stream's terminal event; never split a UTF-8 code point. `voice_id` and `language_hint` are optional strings, and the empty voice selects the profile default.

Read the optional `voices` entry (`a(ss)`, SpokenLanguage1 version 2) from the successful `CreateSession` response. Each pair is an opaque `voice_id` and a display name, in the order declared by the session's assigned profile. Show a default choice alongside named voices and pass the selected ID on each phrase. If the list is absent (older portal or daemon) or empty (such as a VITS profile), use the default. If the profile is reinstalled, open a new session to select a named voice from the replacement profile. Requests for the default voice do not need to reopen the session.

`AudioReceived` carries the request handle, session handle, PCM bytes, sample rate, channel count, `s16le` format, and terminal flag. Subscribe before invoking `StreamSynthesize`, correlate both handles, and wait for both the terminal audio signal and the Request response. The final signal may have no audio bytes. Play and record the same immutable PCM chunks rather than synthesizing twice. A WAV recorder can write a placeholder 44-byte header, append PCM in order, and patch RIFF/data lengths after the last phrase drains.

Keep playback and phrase queues bounded. Closing the active request cancels that phrase; closing the speech session cancels active work. On language cancellation, stop accepting tokens, close active speech requests, clear queued phrases, stop playback, and delete incomplete recordings unless the user explicitly requested partial output.

Use `vision.describe` with `StreamDescribe`, `vision.ocr` with `StreamOcr`, `vision.detect` with `StreamDetect`, mask-capable `vision.segment` with `StreamSegment`, and `vision.depth` with `StreamDepth`. Description and OCR stream text; detection emits normalized rectangular boxes; segmentation emits masks selected by point/box prompts; depth emits dense nonnegative estimated distances with `unit: "meter"`. Depth values are not normalized: smaller values are nearer, and `minimum`/`maximum` describe the emitted row-major array. Images are passed to the portal as readable, sealable memfds containing PNG or JPEG bytes. Each Vision stream method also accepts an `instructions` string for per-image guidance; pass an empty string when unspecified.

Large media inputs can be expensive even when transported by fd. Prefer user-initiated actions, visible progress, resized images, app-side audio chunking, and cancellation-friendly UI.

## Privacy And Permissions

Design UI as if local model access is a user-controlled capability, not a hidden implementation detail.

- Explain why the feature needs a local model capability.
- Request the narrowest use case.
- Do not send data to network services as a fallback without explicit user consent.
- Do not ask users to start or configure a localhost server.
- Handle unavailable models gracefully.

## Handling Unavailable Models

An unavailable use case is normal. The user may not have installed a matching profile, the runtime image may be unavailable for the hardware, or policy may deny the app.

Availability responses include a stable availability status `code` and a human-readable `reason`. `code` is not localized, not a Varlink error name, and not the numeric xdg-desktop-portal request response code; apps should branch on `code`, not parse `reason`. Common codes are `available`, `unsupported_use_case`, `permission_denied`, `no_profile_assigned`, `profile_not_installed`, `artifact_missing`, `runtime_unsupported`, and `runtime_missing`.

Recommended behavior:

- Disable or soften the model-backed feature entry point.
- Explain that a local model profile is required.
- Offer a non-AI fallback when possible.
- Avoid model-specific instructions in the app UI.

Handle specific inference errors when useful. In the current prototype, portal/backend cancellations are returned through the request `Response` signal with response code `1`; stream failures use response code `2`, an `error` string, and when available an `error_name` string. `ContextWindowExceeded` can prompt the user to shorten input, `UnsupportedLanguage` can ask for another language, `SafetyRefusal` should be shown as a refusal rather than a crash, `RequestCancelled` should leave UI state clean, and `InvalidInput` means the app should fix or reject the submitted payload.

## Development And Testing

Use the stub runtime for end-to-end development when model quality is irrelevant. It returns deterministic fake responses for text generation, structured generation, transcription, multi-chunk `s16le` synthesis, and image description.

The stub path exercises the same daemon, manifest, container, and IPC layers without requiring a model download.

See the root `README.md` for the current stub runtime test flow and `docs/runtime-protocol.md` for runtime implementer details.
