# Aileron

Aileron's goal is a Linux desktop platform API for on-device inference. A
sandboxed app asks the desktop portal for a task, such as `language.summarize`.
You choose which model handles that task and which apps may use it. Apps can
use the API while the manager is closed. They don't have to choose an inference
engine. Read about the [platform API and its prior art](docs/platform-api.md).

Inference runs in a container without network access. When you install or
update an online profile, the daemon downloads any missing model files and
runtime images.

Aileron is an early prototype. It requires the patched `xdg-desktop-portal` in
this repository and is not ready for production use.

## Try it

- On Fedora Workstation 45 for x86_64, [try the packaged demo](docs/testing-preview.md)
  when a [prerelease](https://github.com/razzeee/aileron/releases) is available.
- To summarize an article from a source build, [build Aileron](docs/build-from-source.md)
  in a disposable graphical login, then [run the demo](docs/development.md#run-the-demo).
- To test the portal without downloading a model or replacing your desktop
  portal, run the [integration tests with the stub runtime](tests/portal/README.md).

## Documentation

Read the [guides online](https://razzeee.github.io/aileron/) or start with the
[repair café example](docs/field-notes.md) to see how several apps could use the portal.

- [App developer guide](docs/app-developer-guide.md): request a task, handle permissions and read results.
- [Rust client](docs/rust-client.md): add `aileron-portal-client` to a Tokio app and stream a summary.
- [Runtime protocol](docs/runtime-protocol.md): implement the container interface.
- [Distribution packaging guide](docs/distro-packaging.md): package the service, runtimes and model catalog.

### Build the documentation locally

With Node.js 24 installed, run these commands from the repository root:

```sh
git submodule update --init xdg-desktop-portal
npm ci --prefix website
npm run build --prefix website
```

Run `npm run preview --prefix website` to serve the build at `/aileron/`.
Use `npm run dev --prefix website` while editing the guides.

## License

GPL-3.0-or-later
