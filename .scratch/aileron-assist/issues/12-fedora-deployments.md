# 12: Compare atomic Fedora deployments

**What to build:** Help users identify the deployment they booted, compare it with an earlier deployment and understand how to verify a manually selected alternative.

**Blocked by:** 08: Compare two boots

**Status:** ready-for-agent

- [ ] Distinguish booted, pending and previous deployments using local evidence. Associate a deployment with a historical boot only when supported by the records.
- [ ] Explain the scope, risks and expected outcome of selecting an earlier deployment. Never change the boot selection.
- [ ] Test a pending update, a known earlier deployment, unavailable history and no rollback candidate. Keep ordinary boot checks usable when deployment metadata is absent.
