# Direct portal Varlink implementation plan

**Goal:** Retire `aileron-portal` while keeping Language, SpokenLanguage, and Vision usable by existing sandboxed clients.

**Architecture:** The frontend owns D-Bus requests, sessions, and signals. A shared GIO client connects directly to the daemon, using a separate Unix connection per active call. Runtime containers keep their stdio contract.

**Tech stack:** C, GIO, libdex, JSON-GLib; Rust daemon; Python portal integration tests.

**Spec:** [Direct portal Varlink design](../specs/2026-11-29-direct-portal-varlink-design.md)

## Constraints and review focus

Keep the public D-Bus signatures, caller-derived identity, directed signals, sealed media descriptors, and existing daemon protocol. Preserve unrelated backend selection and the management UI. Exercise partial Varlink frames, a missing daemon at startup, cancellation under load, client disconnect during session creation, and caller closure of a media descriptor.

## 1. Transport and discovery

- [ ] In `xdg-desktop-portal/tests/test_model_portals.py`, provide a fake Varlink Unix listener under `AILERON_RUNTIME_DIR` for the model interfaces. Split one reply across writes; close another connection mid-frame. Assert success for the first call and an error for the second.
- [ ] Add `model-varlink.c` and `.h` to the frontend Meson target. Provide unary and streaming calls taking a method name, JSON parameters, and a cancellable. Read NUL-delimited JSON incrementally; check errors, continued replies, and unexpected EOF. Bound concurrency and queued data. Use separate control capacity.
- [ ] Route `model_get_use_case_availability` to `aileron.Inference.GetUseCaseAvailability`. Preserve `(bss)` replies and unsupported-use-case handling. Exercise frontend startup without the socket, then start the listener and retry.

## 2. Sessions, permissions, and request lifetime

- [ ] Extend `xdp-request-dex.c` and `xdp-session-dex.c` to support local request/session objects without backend proxies. Keep ownership, export and close behavior for both local and existing proxy-backed objects.
- [ ] In `model-session.c`, associate each local session with its private daemon ID. On close/disconnect, issue `EndSession` exactly once. If `CreateSession` succeeds after the owner disconnects, release the new daemon session.
- [ ] Move the adapter's permission dialog flow into session creation: record explicit decisions with `SetAppPermission`, retry after allow, and stop without a write on dismissal or helper failure.
- [ ] Port cancellation and saturation regression cases: closing a request during a blocked read issues `CancelActiveRequest`, suppresses late signals, and leaves unrelated streams usable. Test owner mismatch and both forms of disconnect.

## 3. Switch all model methods

- [ ] In `language.c`, route prewarm, capabilities, generation, guided tool continuations and embeddings through the new session and transport code. Assert public signal order, metadata and terminal response against the existing frontend tests.
- [ ] In `spoken-language.c` and `vision.c`, translate the remaining methods and stream events. Validate media handles and audio framing; retain frontend-owned descriptors behind `/proc/<frontend-pid>/fd/<fd>` through consumption. Test media input after the caller closes its copy.
- [ ] Remove model-specific backend lookup, XML/code generation and private signal forwarding from the frontend. Run `python3 tests/portal/run_frontend.py <build-dir>` with no model backend descriptor, and verify unrelated portal initialization.

## 4. Retire the adapter and verify the installed path

- [ ] Remove the adapter crate, workspace/lockfile references, model backend descriptor, activation and systemd files. Update the submodule pin, installation docs, CI, and `tests/portal/stack.py` together.
- [ ] Build with `cargo build --locked -p aileron-daemon -p aileron-runtime`. Run `python3 tests/portal/stack.py <build-dir> --check-cancellation` against the frontend, daemon and stdio stub without launching an adapter. Cover all three public interfaces, including denied and revoked permissions, stream failure and session cleanup.
