# 14: Verify offline recovery readiness

**What to build:** Run `prepare` to see which recovery options will be available without a desktop, network or usable GPU.

**Blocked by:** 13: Analyze a supplied log through the public portal

**Status:** verification-pending

- [x] Check journal retention, recovery tools, disk space and earlier kernels or deployments. Explain what could not be verified and how to address missing prerequisites.
- [x] Reuse shared Aileron diagnostics. Distinguish assigned resources, permission state and a successful inference request. Never assume that installed files prove the CPU runtime works.
- [x] Offer an explicit offline CPU test through the portal with preconfigured resources. Report a GPU-only configuration accurately. Never download or modify configuration automatically.
- [x] Test user and distribution installations and missing services. Compare shared diagnostics with the manager in the same login if the shared report changes.
- [ ] Verify portal inference with a real CPU profile in a disposable offline login.
