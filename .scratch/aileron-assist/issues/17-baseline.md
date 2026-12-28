# 17: Compare a healthy system baseline

**What to build:** Let a user save selected facts from a known working system, compare them after a failure and remove the saved baseline.

**Blocked by:** 01: Find failed services from a text console

**Status:** done

- [x] Support `baseline save`, `baseline compare` and `baseline remove`. Record target, time and selected facts only on request. Exclude credentials and raw journals.
- [x] Protect the snapshot from other users. Distinguish changed, unchanged and unavailable facts. Flag target mismatches before comparing.
- [x] Test a save, change, comparison and removal, along with missing, corrupt and unwritable storage. A failed save must leave an earlier valid baseline usable.
