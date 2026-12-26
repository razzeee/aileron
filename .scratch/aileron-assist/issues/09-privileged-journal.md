# 09: Authorize a restricted journal read

**What to build:** When ordinary access is insufficient, let the user authorize a specific read of protected journal evidence and continue the investigation.

**Blocked by:** 08: Compare two boots

**Status:** verification-pending

- [x] Explain the target, boot, scope and reason. Require separate authorization even when the user has approved the journal category.
- [x] Restrict the privileged helper to validated, bounded reads. Never elevate the assistant or model. Reject arbitrary commands, paths and unauthorized scope changes.
- [x] Preserve the investigation on refusal, failed authentication or unavailable authorization services. Never collect credentials in the assistant.
- [x] Test rejected inputs and denial without privileges.
- [ ] In a disposable text login, approve and deny journal reads through polkit. Verify that an approved read excludes unrelated records.
