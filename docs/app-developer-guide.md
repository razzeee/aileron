# App developer guide

To summarize an article, ask the portal for `language.summarize`. The user or system policy chooses the installed profile for that task. Your app sends neither a model name nor a file path for the model.

## Connect to the portal

Call `org.freedesktop.portal.Desktop` at `/org/freedesktop/portal/desktop` on the session bus. The [patched frontend must enable the model interfaces](build-from-source.md#enable-the-experimental-portal). Each interface's full D-Bus name is also its version-1 sandbox entitlement:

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

Include grants for each portal your app uses, including non-model portals such as the file chooser. Sending images through `Language1` requires both the `Language1` and `Vision1` entitlements. With version-1 entitlements, a missing grant causes `org.freedesktop.portal.Error.NotAllowed` before inference. Aileron separately records the user's decision for each app and capability.

### Can this app transcribe audio?

<figure class="access-map">
  <ol>
    <li><div><strong>Does the Flatpak declare SpokenLanguage1?</strong><span>No: the portal rejects the request.</span></div></li>
    <li><div><strong>Does the user allow this app to transcribe?</strong> If there is no saved decision, the portal can ask the user.<span>If the user declines, the app cannot start transcription.</span></div></li>
    <li><div><strong>Both checks pass.</strong> The app can use transcription if a compatible profile and runtime are ready.</div></li>
  </ol>
  <figcaption>For a Flatpak using version-1 entitlements, declaring the interface lets the app ask. It does not grant consent.</figcaption>
</figure>

## Choose a use case

Use cases are stable task tokens. Apps should request the narrowest token that matches the user-visible feature.

| Interface | Use cases |
|---|---|
| [Language1](../xdg-desktop-portal/data/org.freedesktop.portal.experimental.Language1.xml) | `language.summarize`, `language.translate`, `language.rephrase`, `language.classify`, `language.extract`, `language.analyze`, `language.embed` |
| [SpokenLanguage1](../xdg-desktop-portal/data/org.freedesktop.portal.experimental.SpokenLanguage1.xml) | `speech.transcribe`, `speech.translate`, `speech.synthesize` |
| [Vision1](../xdg-desktop-portal/data/org.freedesktop.portal.experimental.Vision1.xml) | `vision.describe`, `vision.ocr`, `vision.detect`, `vision.segment`, `vision.depth` |

## Run a request

If you're writing a Rust app, follow the [Rust client guide](rust-client.md)
to stream your first summary. If you call D-Bus directly, use the following
request sequence:

1. Call `GetUseCaseAvailability` for each use case your app needs.
2. Create a session with stable instructions and read `session_handle` from the returned request's `Response` signal.
3. To start the container before the first inference request, call `Prewarm`.
4. Send task input through the appropriate method and correlate stream signals by `request_handle`.
5. Close the returned `org.freedesktop.portal.Session` handle when the user-visible task is complete.

Use `handle_token` to predict the request path and subscribe before the call. A fast request can emit its first signal before the method returns. If you also need to predict the session path, pass `session_handle_token` to `CreateSession`. Both tokens are caller-chosen path suffixes. Choose unique, hard-to-guess strings and check the returned paths. The portal may append a suffix if a path is in use.

`Prewarm` starts the container for the assigned profile. Other sessions that use that profile can reuse the container. If you skip `Prewarm`, the first inference request starts it.
The runtime decides when to load the model. For example, the vision foundation runtime loads it on the first valid inference request.

To cancel, close the request. The portal removes its handle, so do not wait for a later `Response`. Runtime preparation already in progress may finish in the background.

For conversational features, keep stable instructions in the session and send the relevant local history as part of the prompt with `StreamResponse` or `StreamRespondGuided`. The app owns conversation history and can trim it to fit its UI or context policy. For one-shot features such as "summarize this article", a short-lived session with `StreamResponse` is usually enough.

Generation methods accept an `execution_mode` option. Use `interactive` for user-visible work that should start promptly. Use `background` for work that may be delayed, deprioritized, preempted, or cancelled so interactive requests stay responsive and the system can reduce CPU/GPU pressure. Treat `RequestCancelled` for background work as a normal retry-later result.

## Classification

For `language.classify`, use version 2 or later of the `Language1` interface and call `Language1.StreamClassify(session, text, questions_json, options)`.
Supply an empty session instruction string and put the decision instructions in each question:

```json
{
  "route": {"type": "choice", "instructions": "Which team should handle this?", "criteria": {"billing": "Charges and refunds", "support": "Technical help"}},
  "urgent": {"type": "noul", "instructions": "Does the sender ask for immediate action?"},
  "priority": {"type": "score", "instructions": "How urgent is it?", "criteria": ["Can wait", "Today", "Immediately"]}
}
```

Read `answers_json` from the successful request `Response`. It maps each question name
to its answer: `choice` plus per-label probabilities, `noul` (probability of true),
or `score` (expected zero-based level) plus per-level probabilities. Text is evaluated
locally by the assigned System One profile. Classification sessions do not accept
generation prompts or return free-form labels or explanations.

## Text generation

Use task-specific language generation use cases with `StreamResponse`.

Include the output requirements in the prompt:

```text
Summarize the article below in three bullet points. Preserve important names and numbers.

<article text>
```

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

The five generation tasks share the `language.generate` permission with classification. Generation supports `input_text`, `output_text`, `input_image` and, since Language1 version 3, `input_audio`. Media parts reference sealable memfds by zero-based `fd_index`. Part order determines prompt order, regardless of descriptor order. Do not mix top-level shorthand parts and role-message objects in one array.

Images accept `image/png` or `image/jpeg`. Use `{"type":"input_audio","fd_index":0,"mime_type":"audio/wav"}` for mono 16 kHz PCM16 WAV. Interleave up to eight audio parts with images or text, with at most 30 seconds of audio combined (repeated references count each time). Images require Vision1 access and image-to-text consent. Audio requires separate audio-prompt consent. Both grants apply to mixed prompts, including measurement and guided tool continuations. If the assigned profile cannot process audio, the request fails with `org.freedesktop.portal.Error.UnsupportedInput`.

For `language.translate`, `ResponseOptions` includes optional `source_language_hint` and `target_language_hint` strings. Pass empty strings when the app does not know one side. These are hints, not strict locale settings; apps should still make the requested translation clear in the prompt.

### Return an annotated screenshot

On Language1 version 4 or newer, call `StreamAnnotate` with the same arguments
as `StreamResponse`. Pass one PNG screenshot as `input_image` and set `fd_index`
to its position in `media_fds`.
The PNG must fit both limits: 7 MiB and 33,554,432 pixels. Use text or audio
to ask what to highlight. For example, "Which button opens preferences?
Highlight it." The same image and audio grants apply as for `StreamResponse`.

In Rust, `Session::annotate` returns the answer and an open image file together.
On D-Bus, subscribe before calling and match both the request and session
handles. `ImageReceived` delivers a self-contained `image/svg+xml` document
in a sealed file descriptor.
The final `TokenReceived` contains the text answer. Wait for a successful
`Request::Response` before using the pair. The image contains the original PNG.
The model selects the rectangles and can leave the screenshot unmarked.

### Return a spoken answer

On Language1 version 5 or newer, `StreamSpokenResponse` takes the same arguments
as `StreamResponse`. The caller also needs SpokenLanguage1 access and the user's
`speech.synthesize` grant. The portal checks speech access before generating
the answer, then uses the assigned speech profile's default voice to read it.
The voice reads only the answer text. The answer must fit within 16 KiB of UTF-8.

Rust apps can call `Session::respond_spoken` and handle text and audio events.
On D-Bus, listen for `TokenReceived` and `AudioReceived` on **Language1** for
the same request and language session. The last text event ends the text stream.
Audio chunks are interleaved signed 16-bit little-endian PCM with a sample rate
and channel count. An empty final chunk ends the audio stream. Check
`Request::Response` for success. Synthesis can fail after the text arrives.
Closing the request cancels whichever phase is running.

## Guided output

Use guided generation when the app needs structured data. The portal API accepts field guides and the daemon converts them to a JSON Schema used by the runtime protocol.

Validate the returned values before using them in the app. A schema can check the type of an extracted date without checking whether the date is correct.

Use `StreamRespondGuided` for structured updates. Pass guided fields and tool
definitions. The daemon checks each JSON snapshot against the schema before
sending it to your app. The model can also request a tool call.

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
`integer` accepts signed and unsigned 64-bit integers. Write integer zero as
`0`. The JSON decoder treats `-0`, decimals and numbers in exponential
notation as double-precision floating-point values. Use `number` for those
forms.

`description` is optional. The daemon rejects unsupported keywords such as
`$ref`, composition keywords and `pattern`. It also rejects invalid bounds,
schemas over 64 KiB and nesting deeper than 16 before generation. A response
can match the schema and still contain incorrect facts. Send the same schema
again when submitting tool results.

## Measuring request size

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

An `exact` result counts all submitted parts without generating tokens.
An `estimate` approximates that count. The count includes tool definitions
and any schema text included in the prompt. Tool
selection omits the final-answer grammar, just as generation does; subsequent
tool/answer passes depend on future output and are not measured. Unsupported
modalities and runtimes fail rather than returning a partial count.
Tool-result continuations are not supported by this measurement method.

Measurement may load the runtime. Use the normal Request lifecycle and
cancellation; successful measurement does not retain the input or replace a
pending tool conversation. Applications still own document chunking and history
trimming.

## Tool calls

Pass tool definitions to `StreamRespondGuided` when the model needs data or
actions that your app provides. Each definition has a `schema_json` string
with the JSON Schema for its arguments.

Your app decides whether to execute each `ToolCall`. Check
`ToolCall.arguments_json` against the registered schema, enforce the app's
permissions and ask for confirmation before running the tool. Submit all
pending results together in one `StreamSubmitToolResultsGuided` request.
Include a result with the original call ID for every call, even if the user
declined it or the tool failed. Pass the same guided
fields as in the original request. The daemon and runtime never execute tools.

See [Tool calls and approval](tool-calling.md) for argument checks and the demo's confirmation dialog.

## Conversation history

Aileron sessions do not keep a transcript. Your app decides how much chat history to keep and what to show the user. Apply your privacy policy when trimming history. Include any earlier messages the model needs in the next prompt or tool result.

## Embeddings

Use `language.embed` with `StreamEmbed` to turn text into a fixed-length vector for semantic search, clustering, deduplication, or retrieval-augmented generation. `StreamEmbed` emits one embedding event with the vector and `embedding_pipeline_id`. Store `embedding_pipeline_id` with every persisted vector, and only compare documents and queries whose pipeline ids match. The pipeline id is derived from the assigned profile's model, runtime, artifact, runtime image, and runtime option metadata.

## Speech and vision

Use `StreamTranscribe` with `speech.transcribe` for a transcript in the spoken language. Use the same method with `speech.translate` for an English translation. Pass a readable, sealable memfd containing 16 kHz mono `f32le` PCM. Set `source_language_hint` to the spoken language if known. An empty string lets the runtime choose.

Your app controls when to send microphone audio. For an interim transcript, keep recording locally and send aligned PCM chunks large enough for transcription through `StreamTranscribe`. When recording stops, call `StreamTranscribe` once more with the whole recording.

For independent recordings, SpokenLanguage1 version 2 adds `StreamTranscribeClips(session_handle, audio_fds, options)`. Pass one to eight nonempty raw 16 kHz mono f32le memfds, at most 64 MiB combined. The session task and source-language hint apply to every recording. Append each `ClipTranscriptionReceived(request, session, clip_index, text, clip_done)` segment to the transcript for that zero-based index. Clips arrive in order; an empty final segment can complete a silent clip. The request response terminates the batch. Invalid input fails before any output; on a later failure or cancellation, keep completed clips and discard the unfinished clip. Closing the request cancels the batch. The single-recording method and signal are unchanged.

Use `speech.synthesize` with `StreamSynthesize` for speech output. Submit one stable, non-empty phrase per request and serialize requests on a speech session to preserve phrase order. For generated text, buffer token fragments until punctuation, a safe word boundary after a short timeout, a size limit, or the language stream's terminal event; never split a UTF-8 code point. `voice_id` and `language_hint` are optional strings, and the empty voice selects the profile default.

`AudioReceived` carries the request handle, session handle, PCM bytes, sample rate, channel count, `s16le` format, and terminal flag. Subscribe before invoking `StreamSynthesize`, correlate both handles, and wait for both the terminal audio signal and the Request response. The final signal may have no audio bytes. Play and record the same immutable PCM chunks rather than synthesizing twice. A WAV recorder can write a placeholder 44-byte header, append PCM in order, and patch RIFF/data lengths after the last phrase drains.

Keep playback and phrase queues bounded. Closing the active request cancels that phrase; closing the speech session cancels active work. On language cancellation, stop accepting tokens, close active speech requests, clear queued phrases, stop playback, and delete incomplete recordings unless the user explicitly requested partial output.

Pass PNG or JPEG bytes in a readable, sealable memfd. Each vision method
accepts an `instructions` string for the image. Pass an empty string if you
have no instructions.

| Task | Method | Result |
|---|---|---|
| `vision.describe` | `StreamDescribe` | A description streamed as text. |
| `vision.ocr` | `StreamOcr` | Recognized text as it becomes available. |
| `vision.detect` | `StreamDetect` | Rectangular boxes with normalized coordinates. |
| `vision.segment` | `StreamSegment` | Masks selected by point or box prompts. Requires a mask-capable profile. |
| `vision.depth` | `StreamDepth` | A row-major array of nonnegative distance estimates with `unit: "meter"`. Smaller values are nearer. `minimum` and `maximum` are the smallest and largest values in the array. |

Passing a file descriptor avoids copying media into a message, but the runtime still has to process the file. Resize large images or split long recordings before submitting them. Let the user start the request, see its progress and cancel it.

## Privacy and permissions

- Explain why the feature needs a local model capability.
- Request the narrowest use case.
- Do not send data to network services as a fallback without explicit user consent.

## Handling unavailable models

An unavailable use case is normal. The user may not have installed a matching profile, the runtime image may be unavailable for the hardware, or policy may deny the app.

Branch on the stable string `code`. Use `reason` for diagnostic messages. Availability codes include `available`, `unsupported_use_case`, `permission_denied`, `no_profile_assigned`, `profile_not_installed`, `artifact_missing`, `runtime_unsupported`, and `runtime_missing`.

Recommended behavior:

- Disable the action if the required use case is unavailable.
- If no profile is assigned, tell the user which task needs a profile.
- Offer a non-AI fallback when possible.
- Avoid model-specific instructions in the app UI.

When the portal or backend cancels a request, the request's `Response` signal carries code `1`. A stream failure returns code `2`, an `error` string and, when available, an `error_name` string.

| Error | What your app should do |
| --- | --- |
| `ContextWindowExceeded` | Ask the user to shorten the input. |
| `UnsupportedLanguage` | Ask the user to choose another language. |
| `SafetyRefusal` | Tell the user the model declined the request. |
| `RequestCancelled` | Clear the progress indicator and let the user start another request. |
| `InvalidInput` | Fix or reject the submitted input. |

## Test with the stub runtime

Use the stub runtime for end-to-end development when model quality is irrelevant. It returns deterministic fake responses for text generation, structured generation, transcription, multi-chunk `s16le` synthesis, and image description.

Run the [portal integration tests](../tests/portal/README.md) to exercise the frontend, daemon and stub together without a model download.
