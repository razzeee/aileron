# Platform API and prior art

Aileron proposes a Linux desktop platform API for on-device inference.
For example, a feed reader asks the desktop portal for `language.summarize`
when the user selects "Summarize article". The user can grant the feed reader
permission to generate text. They choose the model for summaries separately.

The consent dialog shows "Summarize text" as the requested task. It asks for
the `language.generate` permission because the feed reader can include other
instructions in the article text. Give a new task its own permission only if
the portal can enforce the restriction that permission promises.

## What the app can rely on

The feed reader can check whether summarization is available before opening a
session. It sends the article and can display the summary as it arrives. It
doesn't specify a model path or choose an inference engine.

A Flatpak using version-1 entitlements must declare the portal interface it
wants to use. The declaration lets the app ask for access. The user can still
deny the request. The [app developer guide](app-developer-guide.md) lists the
interfaces for language, speech and vision.

Inference runs on the user's computer in a container without network access.
If no suitable local profile is ready, the app can report that the task is
unavailable. The portal never falls back to a server on the LAN or in the cloud.
Installing or updating an online profile is a separate user action that can
download missing model files and runtime images.

The user can close the manager after installing a profile or changing an app's
permissions. Apps continue to use the portal. [Runtime adapters](runtime-protocol.md)
let the user switch inference engines without changing the app.

An agent such as [Hermes Agent](https://github.com/NousResearch/hermes-agent)
could use the same portal as the feed reader. If an
agent offers a tool, [the agent decides whether to run it](tool-calling.md)
when the model asks. Apps that only need a summary don't have to offer tools.

## Where the design comes from

[XDG Desktop Portal](https://flatpak.github.io/xdg-desktop-portal/docs/)
gives sandboxed apps D-Bus interfaces for desktop operations such as choosing
a file or printing. Aileron extends this mechanism. Its model interfaces are
experimental and require [Aileron's patched portal](build-from-source.md#enable-the-experimental-portal).

- In [AI portal and ramalama](https://github.com/flatpak/xdg-desktop-portal/discussions/1743),
  swick proposed that apps request tasks over D-Bus while users control access
  and model selection. The discussion evaluated RamaLama for managing shared
  models and runtimes. Aileron explores that proposal with its own daemon.
- Apple's Foundation Models framework gives apps access to an
  [on-device system language model](https://developer.apple.com/documentation/foundationmodels/systemlanguagemodel).
  An app can use that model without shipping one of its own.

Chrome's [Summarizer API](https://developer.chrome.com/docs/ai/summarizer-api)
is another example of a task-based API. A web page can check
`Summarizer.availability()` and stream a summary without naming a model.
