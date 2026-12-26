# 07: Identify storage and mount failures

**What to build:** Show space and mount problems in the default assessment and `check storage`, with evidence that helps users interpret related service failures.

**Blocked by:** 01: Find failed services from a text console

**Status:** ready-for-agent

- [ ] Identify the affected mount, available space and observed mount failures. Distinguish a missing mount from a full filesystem.
- [ ] Explain which dependent services might be affected and show a read-only next check. Avoid attributing unrelated failures to disk space.
- [ ] Test a full separate partition, a failed required mount, healthy storage and unreadable information. Do not scan private file contents.
