# Request cancellation and registration lifetime

The daemon tracks each session's requests with an epoch. Closing the session
advances its epoch. Reopening the same session ID preserves the epoch so an
old request token cannot become valid again. The daemon keeps one map entry
per cancelled or closed session until the process exits. Once the epoch reaches
`u64::MAX`, the daemon rejects all new work for that session.

The cancellation handler holds the epoch mutex while it advances the epoch,
records the active handles and marks them for termination. It then retires
those handles and waits for them. Looking up the handles again could include
a newer request. When taking both locks, acquire the epoch lock before the
closed-session lock.

Each registration receives a unique ID from an atomic counter. Dropping its
guard removes only that ID, even if a newer registration uses the same handle.
If the counter runs out of IDs, the allocator panics before insertion.

Cancellation is cooperative. A request that registers after the snapshot
relies on its guard or polling watcher to detect cancellation. There is no
deadline for termination. Stopping a shared container can interrupt other
sessions. Callers must not reopen a session ID while closing it.

The daemon tests use the same mutexes as the daemon. They check cleanup when
another thread drops a guard, the order of cancellation snapshots, and how
late registrations detect cancellation. They also cover reopening a closed
session and running out of epochs or registration IDs. Run the tests and Clippy:

```sh
cargo test --locked -p aileron-daemon --all-targets
cargo clippy --locked -p aileron-daemon --all-targets -- -D warnings
```
