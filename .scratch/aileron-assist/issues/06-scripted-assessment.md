# 06: Report system health to scripts

**What to build:** Let scripts run the default assessment, a named check or `check all` with predictable output and exit status.

**Blocked by:** 01: Find failed services from a text console

**Status:** ready-for-agent

- [ ] Support `--full` for deeper checks and `--no-ai` to prevent inference. Neither option authorizes sensitive reads.
- [ ] With `--json`, emit one report on stdout and operational errors on stderr. Include target, boot identity where available, outcomes, evidence references, coverage gaps and AI availability.
- [ ] Never prompt in JSON mode. Report skipped checks and reasons. Missing optional AI alone leaves system health unchanged.
- [ ] Test completed and warning-only reports with exit 0, detected failures with 1, invalid usage with 2 and incomplete coverage without failures with 3. Verify a failure takes precedence over incomplete coverage.
