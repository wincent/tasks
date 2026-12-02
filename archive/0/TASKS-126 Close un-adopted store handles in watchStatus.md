# TASKS-126: Close un-adopted store handles in watchStatus

Status: merged

## Description

## Description

In `internal/store/session.go`, `storeCache.adoptStore` returns `opened.store` directly (with `borrowed == false` and `prospective == false`, and without adding it to `c.opened` or `c.retired`) if `captureCheckoutIdentity` returns `false` (for example, due to a transient concurrent change to `.git`, `gitdir`, or `commondir` right after `openDetailed`).

In `internal/cli/status_watch.go`, `watchStatus` calls `inspector.Inspect(prefix)` on startup and on each poll iteration, but never calls `tasks.Close()`. While `Store.Close()` is a no-op for borrowed and prospective stores (`internal/store/store.go`), skipping `tasks.Close()` leaks the underlying libgit2 `*git.Repository` handle whenever `adoptStore` returns an un-adopted store (or if `watchStatus` exits early when writing `watchEnter` fails).

## Requirements

- In `watchStatus` (`internal/cli/status_watch.go`), ensure `tasks.Close()` is called once each inspected `*store.Store` is no longer needed (after `stateCache.collect`, and on any early return before the first `collect`, such as a `watchEnter` write failure).
- Keep `Store.Close()` behavior unchanged so borrowed and prospective stores continue to be no-ops while un-adopted stores release their libgit2 handle promptly.

## Verification

- Add or extend tests in `internal/cli/command_status_watch_test.go` (and/or `internal/store/watch_cache_test.go`) to verify clean handle closing across watch iterations and early returns.
- Run `go test -race ./internal/cli ./internal/store`, `bin/vet`, and `bin/check-format`.
