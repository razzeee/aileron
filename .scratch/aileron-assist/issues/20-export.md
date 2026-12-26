# 20: Export a sanitized support report

**What to build:** Preview and export a support report from an active investigation without requiring saved history or network access.

**Blocked by:** 05: Guide an investigation in plain text

**Status:** ready-for-agent

- [ ] Separate observed facts, approved excerpts, hypotheses, skipped checks and open questions. Preserve evidence references when present.
- [ ] Apply stronger redaction for sharing, explain its limits and let the user omit sensitive sections. Confirm the destination and preview before writing.
- [ ] Test recognizable secrets, identifying details, cancellation, existing destinations and write failures. Verify no file appears on cancellation and no automatic upload occurs.
