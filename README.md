# Aileron

Aileron lets Linux apps use local models through the desktop portal. A sandboxed
app can ask to summarize text, transcribe speech or describe an image. The user
chooses which model handles each task and which apps can use it.

Inference runs in a container without network access. The daemon downloads model
files and runtime images when the user installs a profile.

Aileron is an early prototype. It requires the patched `xdg-desktop-portal` in
this repository and is not ready for production use.

## Try it

For Fedora Workstation 45 on x86_64, see the
[binary preview testing instructions](docs/testing-preview.md) when a
[prerelease](https://github.com/razzeee/aileron/releases) is available.

Follow the [development setup](docs/development.md) to build Aileron and enable
the portal. Open `aileron` to install a profile and assign it to
`language.summarize`. [Install and open Aileron Demo](docs/development.md#run-the-demo),
enter an article and select **Summarize**.

To try the portal without downloading a model, run the
[integration tests with the stub runtime](tests/portal/README.md).

## Documentation

The [documentation website](https://razzeee.github.io/aileron/) includes
setup, API and packaging guides and the illustrated repair café example.
You can also [read the guides in this repository](docs/index.md). To build the
Astro Starlight site locally, initialize the portal submodule, install Node.js
24 and run `npm ci --prefix website` followed by `npm run build --prefix
website`. Use `npm run preview --prefix website` to serve the build at
`/aileron/`, or `npm run dev --prefix website` while editing the guides.

- [App developer guide](docs/app-developer-guide.md): request a task, handle permissions and read results.
- [Rust client](docs/rust-client.md): add `aileron-portal-client` to a Tokio app and stream a summary.
- [Runtime protocol](docs/runtime-protocol.md): implement the container interface.
- [Distribution packaging guide](docs/distro-packaging.md): package the service, runtimes and model catalog.

## License

GPL-3.0-or-later
