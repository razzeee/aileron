# 22: Prove desktop recovery on both Fedora variants

**What to build:** Demonstrate the complete offline recovery workflow on disposable traditional and atomic Fedora installations after a reproducible graphical startup failure.

**Blocked by:** 02: Terminal consent; 03: Resource installation; 04: Task assignment; 10: Graphics startup; 11: Fedora packages; 12: Atomic deployments; 14: Offline readiness; 15: Model follow-ups; 19: Recovery verification

**Status:** verification-pending

- [x] Run the 16 synthetic verifier cases and dry-run capture for both Fedora variants.
- [ ] Complete the recovery checks below in a Fedora Workstation VM.
- [ ] Complete the recovery checks below in a Fedora Silverblue VM.

- [ ] Prepare a known working boot and a real CPU-capable model through terminal management. Verify first use and saved authorization in fresh text logins without an active desktop.
- [ ] Disable internet access and usable GPU acceleration. Reproduce the failure, inspect changes, ask a follow-up and identify the evidence for the suggested recovery step.
- [ ] Save the investigation, manually select a working kernel or deployment, resume and verify the desktop. Record what changed and what remains uncertain.
- [ ] Repeat over SSH on an isolated network and without the portal or daemon. Verify guided checks remain available. Include inconclusive evidence and verify the cause remains unresolved.
- [ ] Record reproducible setup, results and any skipped checks. Keep destructive fixtures and service changes confined to disposable installations.
