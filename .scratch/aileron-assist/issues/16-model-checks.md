# 16: Let a model propose diagnostic checks

**What to build:** Let a model request a built-in diagnostic check during an investigation while the assistant enforces the same access rules as a manual check.

**Blocked by:** 15: Ask follow-up questions about approved evidence

**Status:** ready-for-agent

- [ ] Validate each tool name, arguments, target and scope. Reject unknown operations, arbitrary commands and attempts to expand access through log content.
- [ ] Apply category consent and any separate privileged authorization. Return the approved result, refusal or failure with its matching call identifier.
- [ ] Accept an answer without tool calls. If guided requests fail, preserve manual checks and text assistance where permitted. Never bypass denial.
- [ ] Test approved, refused, malformed and repeated calls, a normal answer without a call and cancellation during a follow-up. Bound automatic retries.
