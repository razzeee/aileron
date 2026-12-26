# 13: Analyze a supplied log through the public portal

**What to build:** Let users pipe a finite log into `analyze`, optionally ask a question and stream an answer using the profile assigned to `language.analyze`.

**Blocked by:** 01: Find failed services from a text console

**Status:** ready-for-agent

- [ ] Install a distinct Assist host identity with its desktop entry. Register through the shared portal client. Use preconfigured access for integration tests.
- [ ] Bound UTF-8 input, reject empty or malformed data and explain size limits without silent truncation. Separate prompts from stdin. Never add local evidence automatically.
- [ ] Redact recognizable secrets, offer review and exclusion, and treat log content as untrusted evidence. Escape terminal controls even across output chunks.
- [ ] Test with the private portal and stub. Cover missing profile, denial, unreachable portal, partial output, cancellation and closed pipes. Verify output stops and a later request works.
