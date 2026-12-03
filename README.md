# Aileron

Aileron lets Linux apps use local models through the desktop portal. A sandboxed
app can ask to summarize text, transcribe speech or describe an image. The user
chooses which model handles each task and which apps can use it.

Inference runs in a container without network access. The daemon downloads model
files and runtime images when the user installs a profile.

Aileron is an early prototype. It requires the patched `xdg-desktop-portal` in
this repository and is not ready for production use.

## Try it

Follow the [development setup](docs/development.md) to build Aileron and enable
the portal. Open `aileron` to install a profile and assign it to
`language.summarize`. [Install and open Aileron Demo](docs/development.md#run-the-demo),
enter an article and select **Summarize**.

To try the portal without downloading a model, run the
[integration tests with the stub runtime](tests/portal/README.md).

## Documentation

- [App developer guide](docs/app-developer-guide.md): request a task, handle permissions and read results.
- [Runtime protocol](docs/runtime-protocol.md): implement the container interface.
- [Distribution packaging guide](docs/distro-packaging.md): package the service, runtimes and model catalog.

## License

GPL-3.0-or-later
