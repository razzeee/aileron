# 09: Authorize a restricted journal read

**What to build:** When ordinary access is insufficient, let the user authorize a specific read of protected journal evidence and continue the investigation.

**Blocked by:** 08: Compare two boots

**Status:** done

- [x] Explain the target, boot, scope and reason. Require separate authorization even when the user has approved the journal category.
- [x] Restrict the privileged helper to validated, bounded reads. Never elevate the assistant or model. Reject arbitrary commands, paths and unauthorized scope changes.
- [x] Preserve the investigation on refusal, failed authentication or unavailable authorization services. Never collect credentials in the assistant.
- [x] Test rejected inputs and denial without privileges.
- [x] In a disposable text login, approve and deny journal reads through polkit. Verify that an approved read excludes unrelated records.

On Fedora Cloud 45, a standard user on the serial console could not see
either service's marker. With the standalone RPM from `38e8be3`, cancelling
the polkit prompt kept the investigation open. Approving a second request
showed only the selected service's marker. A separate polkit rule denied
the helper with status 127 and no journal output.
