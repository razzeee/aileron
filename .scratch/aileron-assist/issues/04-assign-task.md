# 04: Assign a local profile to an inference task

**What to build:** Use `aileronctl` to inspect and change the profile assigned to `language.analyze` when the graphical manager is unavailable.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] Show the active assignment and let the user select a compatible installed profile through the daemon. Do not trigger installation or change application consent.
- [ ] Reject unknown or incompatible selections without losing the previous assignment. Support restoring the previous state, including an unassigned task.
- [ ] Test with preinstalled user and distribution profiles, with the manager closed and network disabled. Verify the selection from another invocation and check public task availability.
