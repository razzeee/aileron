# 11: Correlate Fedora package transactions with boot failures

**What to build:** Show relevant traditional Fedora package changes alongside events from the selected boots so the user can investigate an update regression.

**Blocked by:** 08: Compare two boots

**Status:** ready-for-agent

- [ ] Read local package history within the approved scope without refreshing repositories. Identify changed packages, versions and transaction times where available.
- [ ] Relate transactions to boot evidence and show uncertainty when clocks or records disagree. Explain how to check a suspected change.
- [ ] Test relevant and unrelated updates, incomplete transactions, unavailable history and an unsupported system. Never infer causation from timing alone.
