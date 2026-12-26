# 15: Ask follow-up questions about approved evidence

**What to build:** Let a user ask a local text model to explain findings during an investigation and continue with manual checks whenever inference is unavailable.

**Blocked by:** 05: Guide an investigation in plain text; 13: Analyze a supplied log through the public portal

**Status:** ready-for-agent

- [ ] Offer a redacted preview and let the user exclude evidence. Keep history scoped to the current investigation. Disclose any excerpt selection.
- [ ] Link hypotheses to inspectable observations and distinguish missing evidence from established facts. Preserve an accessible explanation and optional technical detail.
- [ ] Handle a plain text response without requiring tool calls. Keep the user in control after cancellation, revocation, timeout or lost connectivity to local services.
- [ ] Test two follow-ups with a text-only stub, excluded input, a failed request and continued manual investigation. Verify `--no-ai` starts no model request.
