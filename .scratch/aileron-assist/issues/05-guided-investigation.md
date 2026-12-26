# 05: Guide an investigation in plain text

**What to build:** Let a user start from a finding, a symptom or a question and follow a local troubleshooting guide for a failed desktop without AI.

**Blocked by:** 01: Find failed services from a text console

**Status:** ready-for-agent

- [ ] After the quick assessment, offer a symptom list and free text. A direct question starts a focused investigation. Exact command names take precedence and `--` disambiguates a question.
- [ ] Use versioned local guidance to explain a finding, inspect evidence and offer a next check. State what remains unknown and avoid claiming unsupported causes.
- [ ] Describe sensitive reads before requesting approval by category and target. Reuse approval only within that investigation. A refusal skips the read and leaves other actions available.
- [ ] Test scripted conversations with no model or portal, repeated and expanded requests, refusal and an ambiguous question. Noninteractive runs never wait for input.
