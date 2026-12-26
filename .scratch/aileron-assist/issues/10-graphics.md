# 10: Trace a graphics startup failure

**What to build:** Use `check graphics` or a guided investigation to compare the kernel, driver and display manager on working and affected boots.

**Blocked by:** 08: Compare two boots

**Status:** done

- [x] Show boot-specific evidence for driver availability, module loading and display manager startup without relying on working GPU acceleration.
- [x] Distinguish a missing module, signature rejection and a desktop failure after successful driver initialization. State when the evidence cannot distinguish them.
- [x] Offer an appropriate read-only check or explain a manual workaround with risks and verification steps.
- [x] Test all three patterns and incomplete records with sanitized fixtures. Verify that a newer kernel alone cannot establish the diagnosis.
