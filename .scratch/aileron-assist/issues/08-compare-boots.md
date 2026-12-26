# 08: Compare two boots

**What to build:** Let users select an affected boot and the last working boot, then compare journal evidence and service failures in a guided investigation.

**Blocked by:** 05: Guide an investigation in plain text

**Status:** ready-for-agent

- [ ] Support the current boot, `check boot --previous` and explicit boot selection. Show dates and stable boot identities before comparison.
- [ ] Ask which boot worked. Use only evidence from the selected target and boot. Distinguish the earliest observed failure from a proven cause.
- [ ] Apply journal approval and output bounds. Explain expired, partial or inaccessible records and offer another check.
- [ ] Test several failed boots in a row, a healthy live service that failed previously, refused access and missing persistent history.
