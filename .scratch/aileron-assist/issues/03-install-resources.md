# 03: Inspect and install profiles and runtimes from a terminal

**What to build:** Use `aileronctl` to inspect installed resources and explicitly install the profile and runtime needed for offline use, without a graphical login.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] List available local resources and distinguish distribution packages from user installations. Identify missing runtime components and CPU or GPU requirements.
- [ ] Reuse existing resources in the documented lookup order. Keep distribution files read-only and restrict downloads to an explicit online installation request.
- [ ] Show installation progress, failure and retry guidance. An interrupted install must not appear ready.
- [ ] Test offline inventory, existing and missing resources, interrupted installation and retry with isolated stores. Cover CPU and GPU variants.
