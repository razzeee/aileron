# 02: Manage model consent in a terminal

**What to build:** Let a user inspect, grant and revoke an application's model permissions with `aileronctl` through the existing management interfaces, without opening the graphical manager.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] Identify the application and capability before an explicit user decision. Never let a model request grant its own access.
- [ ] Verify first use, denial, grant and saved access from a fresh text login with a registered test application. Bound waits for an unavailable graphical prompt and explain the terminal authorization path.
- [ ] On the private portal stack, revoke access with one request running and one queued. Verify both stop or cannot start, respectively. Regrant and verify only a new session works.
- [ ] Test entitlement rejection separately from user consent. Verify the permission state survives closing the manager.
