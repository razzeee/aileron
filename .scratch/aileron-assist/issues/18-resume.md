# 18: Save and resume an investigation

**What to build:** Save approved evidence and pending checks before rebooting, then use `history` and `resume` to choose an investigation and continue.

**Blocked by:** 05: Guide an investigation in plain text

**Status:** ready-for-agent

- [ ] Persist only on explicit request. Show what will be saved and protect private records. Omit credentials, raw journals and authorization grants.
- [ ] Preserve the target, earlier boot identity, findings, approved excerpts and pending checks. Let users choose when several investigations exist.
- [ ] Require new approval before fresh sensitive reads. Keep earlier observations distinct from new evidence.
- [ ] Test restarting the process, multiple records, declined saves, corrupt records and an unwritable home directory. Continue in memory when saving fails.
