# 19: Verify a workaround after reboot

**What to build:** Resume a saved investigation after a manual recovery step, repeat pending checks and compare the results with the affected boot.

**Blocked by:** 08: Compare two boots; 18: Save and resume an investigation

**Status:** ready-for-agent

- [ ] Identify whether the boot changed. Present prior evidence separately, request fresh approvals and rerun the selected checks on the intended target.
- [ ] Ask whether the original symptom cleared. Record what improved, what remains unresolved and whether the user is relying on a workaround.
- [ ] Test a restored desktop, persistent symptoms, no intervening reboot and incomplete earlier evidence. Do not label an earlier kernel's successful boot as proof of causation.
