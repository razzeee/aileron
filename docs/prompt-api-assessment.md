# What Aileron can use from the Prompt API

This assessment compares the 16 October 2026 [Prompt API draft] with Aileron's
20 October working tree at `7b03b0877e7c656e40a5b364e3243d2e62611280`,
including uncommitted changes. It compares API behavior. It includes no
browser or model benchmarks.

## Check whether the requested task can run

The draft lets callers pass the same expected inputs, outputs and languages
to `availability()` and `create()`. In Aileron, `GetUseCaseAvailability`
checks permissions, the assigned profile, its artifacts and its runtime. An
available language profile does not mean a language request can accept audio.
Speech transcription uses a separate interface.

Let apps declare required modalities, languages, tools and structured output
when checking availability and creating a session. Report requirements as
unverified when the runtime lacks reliable metadata. A translation hint is
not evidence that a profile supports a language. Catalog labels alone cannot
establish support. The [reasoning capability check] is one example of checking
the template before reporting support.

## Measure requests and constrain output

The draft's `measureContextUsage()` accounts for the response constraint.
Chrome's [Prompt API guide] shows how a JSON Schema can restrict a classifier
to a boolean answer. Two recommendations from the assessment now have
counterparts in Aileron's experimental Language interface:

- [`MeasureRequest`](app-developer-guide.md#measuring-request-size) reports
  input tokens, requested output tokens and context capacity before generation.
  Apps can trim history without shipping a tokenizer. Measurement can require
  model startup. It does not reserve context or guarantee an answer length.
  The llama-server runtime counts text and compatible image inputs. The method
  does not measure tool-result continuations.
- [`response_schema`](app-developer-guide.md#guided-output) accepts an object
  schema with nested fields, enum values and bounds. A classifier can return
  a known category ID, for example. Reject unsupported schema keywords before
  generation and validate each snapshot. A valid category ID can still be the
  wrong answer.

## Other proposals

**Report setup progress.** The draft distinguishes a downloadable model from
one that is downloading or ready. Aileron's [management interface] already
reports install progress. Apps could display that progress alongside the
availability code. Keep installation under user or system control and leave
the total unknown when the daemon cannot measure it.

**Measure the cost of repeated prompts.** Chrome's [session management guide]
describes `append()` for processing context and `clone()` for branching from
it. Aileron's `Prewarm` starts a runtime without preparing a prompt. The
llama-server adapter can [reuse a text prefix](runtime-protocol.md#generation-latency)
within one session. Benchmark repeated questions about one document before
adding explicit prompt preparation. A stored prompt would need memory limits,
isolation between apps, eviction rules and cleanup on cancellation or session
close. Cloning alone promises no speedup.

**Distinguish tool outcomes.** The draft distinguishes tool success from
failure. Aileron's `ToolResult` has `content` and `content_json`, but no
standard outcome field. A shared representation for success, failure and
rejection would let apps report each outcome without defining their own
format. [Apps would still execute tools](tool-calling.md).

## Limits of the comparison

The draft is a Community Group report. It is not a W3C standard. [MDN] records
limited browser availability. Chrome's guides describe one implementation.
For example, Chrome describes dropping old turns on overflow, while the
draft's prefill algorithm rejects input that exceeds capacity. Keep ordinary
conversation history and trimming in the app.

Aileron uses desktop portal permissions rather than browser origins and
iframe permissions. Chrome's experimental `samplingMode` presets would also
need testing on each backend before Aileron could promise comparable output.

[Prompt API draft]: https://webmachinelearning.github.io/prompt-api/
[Prompt API guide]: https://developer.chrome.com/docs/ai/prompt-api
[session management guide]: https://developer.chrome.com/docs/ai/session-management
[MDN]: https://developer.mozilla.org/en-US/docs/Web/API/Prompt_API
[reasoning capability check]: ../crates/aileron-runtime/src/llama_server/reasoning.rs
[management interface]: ../crates/aileron-varlink/varlink/aileron.Models.varlink
