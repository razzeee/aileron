# 01: Find failed services from a text console

**What to build:** Install Aileron Assist separately and run it without arguments to see a quick health assessment. Start with failed services and their dependencies. Offer the same evidence through `check services`.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] An ordinary user can run both commands offline without GTK, a session bus, a GPU or a model. Neither command starts inference.
- [ ] Show the target, boot identity where available, failed units and relevant dependencies. Distinguish an observed failure from a suspected cause.
- [ ] Bound check time and output. Explain missing tools, inaccessible services and timeouts. Escape control sequences before display.
- [ ] Exercise both commands with healthy, failed display manager and inaccessible service manager fixtures. Verify the last case never reports a healthy system.
